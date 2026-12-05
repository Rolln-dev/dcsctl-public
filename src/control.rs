//! Shared DCS control operations for the CLI and MCP server (Rust port of
//! `dcsctl/control.py`).
//!
//! Execution context: runs on the Windows host, above `client` (the in-DCS hook),
//! `process` (host processes), `harness` (profile logs and file snapshots) and
//! `capture` (window PNGs). Every method returns an ordered JSON value with
//! Python's keys in Python's order for the CLI and MCP layers to render;
//! nothing prints here.
//!
//! Side effects: `start`, `stop` and `restart` launch and terminate DCS
//! processes; `screenshot` writes a PNG; `hooks_install`/`hooks_restore` write
//! files under the profile writedir; `wait_log` reads profile logs; every live
//! method opens a TCP request to the hook.
//! [`DcsControl::mission`] writes `Config/serverSettings.lua` through
//! `serversettings` (and its `.lua.dcsctl.bak`), kills an idle profile's
//! process and launches a new one for `load`/`run`/`next`, and sends hook
//! verbs when the profile is in mission;
//! [`DcsControl::mission_list_edit`] snapshots that file under
//! `.dcsctl-harness/missions/` before editing it, and
//! [`DcsControl::mission_list_restore`] writes the snapshot back.
//!
//! Testing seams replace the four effectful collaborators - [`HookClient`]
//! (network), [`Clock`] (monotonic time), [`process::Host`] (host processes)
//! and [`capture::ScriptRunner`] (the PowerShell capture helper).
//! [`DcsControl::new`] wires the real ones; [`DcsControl::with_seams`] takes
//! scripted ones, so this module's tests touch no network, no process, no
//! desktop and no real time.
//! `serverSettings.lua` needs no seam: the mission tests point a fixture
//! writedir at a temporary directory and read the file back with
//! [`serversettings::read`].
//!
//! Documented deviations from Python: a non-object hook `status` reply leaves
//! `state` as `"reachable"` (Python raises `AttributeError` on `live.get`);
//! `NaN`/`Infinity` cannot be carried by `serde_json`, so a top-level `zoom`
//! or `zoom_steps` sent as one of those arrives as Python's `None` and is
//! accepted (no CLI or MCP path can send them); `processes` reports a
//! [`ProcessError`] where Python lets `json.loads` raise.
//! In the client join/leave and start-mission polls, a non-object reply reads
//! as an object with no keys (Python raises `AttributeError` on `live.get`
//! there), and a non-numeric `model_time` baseline in
//! [`DcsControl::start_mission`] keeps polling (Python raises `TypeError` on
//! the `current > initial` comparison).
//! For a client mission `load`, Python's `Path.resolve()` succeeds on a missing
//! file and `is_file()` then refuses it, while [`fs::canonicalize`] fails on the
//! missing file itself; both end in the same `requires an existing .miz file`
//! text. A file name that is not valid UTF-8 is refused there too (Python
//! compares its surrogate-escaped name, and cannot match `.miz` either).

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::capture::{self, ScriptRunner};
use crate::client::{self, HookError};
use crate::config::{Config, ConfigError, Profile};
use crate::harness;
use crate::process::{self, Host, ProcessError, ServerProcess};
use crate::pyfmt;
use crate::record::{self, RecordBackend, SystemRecordBackend};
use crate::serversettings::{self, SettingsError};

/// Python's `timeout: float = 45.0`, shared with `harness`.
pub const DEFAULT_TIMEOUT: f64 = harness::DEFAULT_TIMEOUT;

/// `client.call` timeout for `camera.zoom`: up to 100 frame-paced inputs plus
/// reset/stop, so slow rendered frames are allowed (Python's `timeout=30.0`).
const ZOOM_TIMEOUT: Duration = Duration::from_secs(30);

/// Replaces a client's no-response hook error when its window is minimized:
/// DCS renders no frames then, so the GameGUI hook never services its socket.
const MINIMIZED_ERROR: &str =
    "DCS window is minimized; the hook only runs while DCS renders (restore the window or pass --restore)";

/// The longest single sleep [`SystemClock::sleep`] performs, so no finite
/// interval can hang the process (Python would wait forever).
const MAX_SLEEP: f64 = 3600.0;

/// What a missing key reads as, mirroring the `None` that Python's
/// `dict.get` default gives: two missing keys compare equal.
const MISSING: &Value = &Value::Null;

/// An operation cannot be completed for the selected profile.
///
/// [`ControlError::Control`] is Python's `ControlError`; the other variants
/// keep their source types because the CLI and MCP layers catch them at
/// different places.
#[derive(Debug, Error)]
pub enum ControlError {
    /// Python's `ControlError`: a refused argument or an uncompleted operation.
    #[error("{0}")]
    Control(String),
    /// The hook refused the request, or no listener answered.
    #[error(transparent)]
    Hook(#[from] HookError),
    /// Process discovery, launch, or termination failed.
    #[error(transparent)]
    Process(#[from] ProcessError),
    /// A log wait, snapshot, install, restore, or capture failed.
    #[error(transparent)]
    Harness(#[from] harness::HarnessError),
    /// The profile behind the request cannot be resolved.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The profile's `serverSettings.lua` is missing, unwritable, or
    /// `luac`-rejected. Python's `SettingsError` escapes `mission` and
    /// `mission_list_edit` uncaught, so the text stays Python's.
    #[error(transparent)]
    Settings(#[from] SettingsError),
}

/// Seam to the hook transport, so no test opens a socket (Python patches
/// `client.call` and `client.probe`).
pub trait HookClient {
    /// Invoke `cmd` on `host`:`port` with the profile `token` and `args`
    /// (`None` serializes as `{}`), waiting at most `timeout`.
    fn call(
        &self,
        host: &str,
        port: u16,
        token: &str,
        cmd: &str,
        args: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, HookError>;

    /// Whether the hook answers `ping` with `"pong"` (used by the mission
    /// jobs' `_state`).
    fn probe(&self, host: &str, port: u16, token: &str, timeout: Duration) -> bool;
}

/// The real [`HookClient`]: one short-lived TCP request per call.
pub struct SystemHook;

impl HookClient for SystemHook {
    fn call(
        &self,
        host: &str,
        port: u16,
        token: &str,
        cmd: &str,
        args: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, HookError> {
        client::call(host, port, token, cmd, args, timeout)
    }

    fn probe(&self, host: &str, port: u16, token: &str, timeout: Duration) -> bool {
        client::probe(host, port, token, timeout)
    }
}

/// Seam to monotonic time, so deadline logic runs in no time at all (Python
/// patches `time.monotonic` and `time.sleep`).
pub trait Clock {
    /// Seconds on a monotonic clock.
    fn now(&self) -> f64;

    /// Block for `seconds`; Python's `time.sleep`.
    fn sleep(&self, seconds: f64);
}

/// The real [`Clock`]: [`Instant`] and [`std::thread::sleep`].
pub struct SystemClock;

/// Origin for [`SystemClock::now`], so the clock stays small and monotonic.
static CLOCK_ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The interval [`SystemClock::sleep`] actually waits: never negative, never
/// non-finite, never longer than [`MAX_SLEEP`]. `Duration::from_secs_f64`
/// panics on the first two, and `stop(timeout = 1e308)` is valid Python.
fn sleep_interval(seconds: f64) -> Duration {
    if !seconds.is_finite() || seconds <= 0.0 {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(seconds.min(MAX_SLEEP))
}

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        Instant::now().duration_since(*CLOCK_ORIGIN).as_secs_f64()
    }

    fn sleep(&self, seconds: f64) {
        std::thread::sleep(sleep_interval(seconds));
    }
}

/// The keyword arguments of Python's `camera`, as JSON values so a scenario
/// file or MCP call with a wrong type gets Python's error text.
///
/// A missing field and `Some(Value::Null)` both mean Python's `None`. Vectors
/// pass through to the wire unchanged, so `100` stays `100` and never becomes
/// `100.0`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CameraArgs {
    /// Camera position in DCS world metres; `set` requires it.
    pub position: Option<Value>,
    /// Point to look at; exactly one of this and `forward`.
    pub target: Option<Value>,
    /// Look direction; exactly one of this and `target`.
    pub forward: Option<Value>,
    /// Rejected on `set`/`get`/`release`: the hook uses `zoom_steps` for `set`.
    /// On `move`, signed external/cockpit zoom steps (-100..100).
    pub zoom: Option<Value>,
    /// External zoom steps, 0..100, applied frame by frame.
    pub zoom_steps: Option<Value>,
    /// Named DCS view for `view` (e.g. `external`, `cockpit`, `map`, `free-jump`).
    pub view: Option<Value>,
    /// Optional unit name for `view` on `external`, `ground`, `ship`, or `static`.
    pub unit: Option<Value>,
    /// Relative yaw in degrees for `move`: positive orbits right in unit views, looks right in F11.
    pub yaw: Option<Value>,
    /// Relative pitch in degrees for `move`: positive orbits up in unit views, looks up in F11.
    pub pitch: Option<Value>,
    /// Relative distance in metres for `move`: positive moves away from the unit, or backward in F11.
    pub distance: Option<Value>,
}

/// Named DCS views accepted by `camera view`.
pub const CAMERA_VIEWS: &[&str] = &[
    "cockpit",
    "external",
    "external-me",
    "flyby",
    "flyby-jump",
    "rear",
    "chase",
    "chase-arcade",
    "fight",
    "fight-ground",
    "ground",
    "ship",
    "lso",
    "map",
    "free",
    "free-jump",
    "static",
    "weapon",
    "weapon-target",
    "traffic",
];

/// Views that support targeting a named unit via `camera view --unit`.
pub const UNIT_CAMERA_VIEWS: &[&str] = &["external", "ground", "ship", "static"];

/// Whether Python would see this keyword argument as not `None`.
fn given(argument: &Option<Value>) -> bool {
    argument.as_ref().is_some_and(|value| !value.is_null())
}

/// Python's `type(value) is int`: a JSON number written without a fraction.
/// `1.0` and `true` are not ints; a `u64` too large for `i64` is.
fn is_py_int(value: &Value) -> bool {
    matches!(value, Value::Number(number) if !number.is_f64())
}

/// Python's `isinstance(value, (int, float)) and math.isfinite(value)`: a
/// number that converts to a finite `f64`. A bool and a string are not numbers.
fn is_finite_number(value: &Value) -> bool {
    matches!(value, Value::Number(number) if number.as_f64().is_some_and(f64::is_finite))
}

/// Python's `isinstance(value, (int, float))` as a number, for the hook keys
/// it gates (`my_player_id`, `model_time`): true for bools, which count as
/// `1` and `0`, and false for a string, `null`, an array or an object.
fn py_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Bool(true) => Some(1.0),
        Value::Bool(false) => Some(0.0),
        _ => None,
    }
}

/// Python's `int` and `bool` as an exact integer, so `py_eq` stays exact past
/// `f64`'s 2^53. A JSON float is not an integer.
fn py_int(value: &Value) -> Option<i128> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from)),
        Value::Bool(true) => Some(1),
        Value::Bool(false) => Some(0),
        _ => None,
    }
}

/// Python's `==` between two hook values: numbers and bools compare
/// numerically - `2 == 2.0` and `1 == true` are true, exactly when both are
/// integers - and everything else compares by [`Value`] equality. Missing keys
/// arrive as [`MISSING`] (`Value::Null`), so two missing keys are equal.
fn py_eq(a: &Value, b: &Value) -> bool {
    if let (Some(a), Some(b)) = (py_int(a), py_int(b)) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (py_number(a), py_number(b)) {
        return a == b;
    }
    a == b
}

/// Python's vector check: an object with exactly the keys `x`, `y` and `z`,
/// each a finite number, carrying Python's per-field message.
fn check_vector(name: &str, vector: &Value) -> Result<(), ControlError> {
    let invalid =
        || ControlError::Control(format!("{name} must contain finite x, y and z numbers"));
    let Some(object) = vector.as_object() else {
        return Err(invalid());
    };
    if object.len() != 3 || !["x", "y", "z"].iter().all(|key| object.contains_key(*key)) {
        return Err(invalid());
    }
    if ["x", "y", "z"]
        .iter()
        .any(|key| !object.get(*key).is_some_and(is_finite_number))
    {
        return Err(invalid());
    }
    Ok(())
}

/// Python's `direction`: the `forward` vector when given, otherwise
/// `target[axis] - position[axis]` in floating point, which overflows to
/// infinity for extreme inputs. A non-numeric input (impossible after
/// [`check_vector`]) reads as `NaN`, which is refused too.
fn look_direction(args: &Map<String, Value>) -> [f64; 3] {
    let axis = |name: &str, key: &str| {
        args.get(name)
            .and_then(|vector| vector.get(key))
            .and_then(Value::as_f64)
            .unwrap_or(f64::NAN)
    };
    if args.contains_key("forward") {
        ["x", "y", "z"].map(|key| axis("forward", key))
    } else {
        ["x", "y", "z"].map(|key| axis("target", key) - axis("position", key))
    }
}

/// Python's `_validate_timeout`: reject unbounded waits before performing any
/// process mutation. Its own text, deliberately not shared with
/// `harness::positive_timeout`.
pub(crate) fn validate_timeout(timeout: f64) -> Result<(), ControlError> {
    if !timeout.is_finite() || timeout <= 0.0 {
        return Err(ControlError::Control(
            "timeout must be a finite positive number of seconds".to_owned(),
        ));
    }
    Ok(())
}

/// Python's `MissionCommand` literal: the commands [`DcsControl::mission`]
/// accepts. An unknown command is refused with its own text, so it stays a
/// `&str` argument rather than a Rust enum.
pub(crate) const MISSION_COMMANDS: [&str; 7] = ["list", "load", "run", "next", "add", "rm", "stop"];

/// Python's refusal when a client `load` names something that is not an
/// existing `.miz` file.
const CLIENT_MIZ_REQUIRED: &str = "client mission load requires an existing .miz file";

/// A hook status that still has a single-player mission loaded.
fn client_in_sim(live: &Value) -> bool {
    let state = live.get("state").and_then(Value::as_str).unwrap_or("");
    let loaded = matches!(live.get("mission_loaded"), Some(Value::Bool(true)));
    loaded || matches!(state, "in_mission" | "paused")
}

/// The main menu, where `DCS.startMission` can load a different `.miz`.
fn client_at_menu(live: &Value) -> bool {
    let state = live.get("state").and_then(Value::as_str).unwrap_or("");
    let loaded = matches!(live.get("mission_loaded"), Some(Value::Bool(true)));
    !loaded && matches!(state, "at_lobby" | "starting")
}

/// The loaded mission is `mission`, by file name or by the mission's own name.
fn client_mission_loaded(live: &Value, mission: &Path) -> bool {
    if !matches!(live.get("mission_loaded"), Some(Value::Bool(true))) {
        return false;
    }
    let want = mission
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let stem = mission
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let filename = live
        .get("mission_filename")
        .and_then(Value::as_str)
        .unwrap_or("");
    let reported = Path::new(filename)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let name = live.get("mission").and_then(Value::as_str).unwrap_or("");
    reported.eq_ignore_ascii_case(want) || name.eq_ignore_ascii_case(stem)
}

/// Python's `not path` for the mission path arguments: both `None` and `""`
/// mean "no mission path".
fn path_missing(path: Option<&str>) -> bool {
    !path.is_some_and(|text| !text.is_empty())
}

/// The live hook verb for a mission command (`add` goes as `append`, `rm` as
/// `delete`), or `None` for a command outside [`MISSION_COMMANDS`].
fn live_verb(command: &str) -> Option<&'static str> {
    match command {
        "list" => Some("list"),
        "load" => Some("load"),
        "run" => Some("run"),
        "next" => Some("next"),
        "add" => Some("append"),
        "rm" => Some("delete"),
        "stop" => Some("stop"),
        _ => None,
    }
}

/// The `mission.<verb>` args Python sends: `{"path"}` for `load`/`add`,
/// `{"index"}` for `run`/`rm`, and `None` for everything else, whatever else
/// the caller passed. Both values are validated before this runs.
fn live_args(command: &str, path: Option<&str>, index: Option<i64>) -> Option<Value> {
    match command {
        "load" | "add" => Some(pyfmt::object(vec![(
            "path".to_owned(),
            json!(path.unwrap_or_default()),
        )])),
        "run" | "rm" => Some(pyfmt::object(vec![(
            "index".to_owned(),
            json!(index.unwrap_or_default()),
        )])),
        _ => None,
    }
}

/// Drop a Windows verbatim (`\\?\`) prefix, mapping `\\?\UNC\server\share` back
/// to `\\server\share`: [`fs::canonicalize`] adds a prefix, Python's
/// `Path.resolve` never returns one.
fn strip_verbatim(path: &Path) -> PathBuf {
    let Some(text) = path.as_os_str().to_str() else {
        return path.to_path_buf();
    };
    let Some(rest) = text.strip_prefix(r"\\?\") else {
        return path.to_path_buf();
    };
    match rest.strip_prefix(r"UNC\") {
        Some(unc) => PathBuf::from(format!(r"\\{unc}")),
        None => PathBuf::from(rest),
    }
}

/// `PurePath.suffix` of `path`'s file name: the last extension, empty for a
/// dotfile (a file named `.miz` has no suffix) and for a name whose last dot is
/// final. A name that is not valid UTF-8 has no readable suffix.
pub(crate) fn py_suffix(path: &Path) -> &str {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return "";
    };
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot < name.len() - 1 => &name[dot..],
        _ => "",
    }
}

/// `Path(path).resolve()` for a file that is there: real case, symlinks
/// resolved, no verbatim prefix. `None` means the resolution failed, which in
/// Python means `is_file()` was false; nothing downstream needs a path that
/// does not exist, because a missing file never reaches a launch.
pub(crate) fn resolve_existing(path: &str) -> Option<PathBuf> {
    fs::canonicalize(Path::new(path))
        .ok()
        .map(|resolved| strip_verbatim(&resolved))
}

/// The client `dcs.log` line proving an MP client spawned the player, as the
/// client writes it: `APP (Main): MissionSpawn:spawnLocalPlayer 1,FA-18C_hornet`.
///
/// `mission.start` runs `net.spawn_player()`, which does nothing while the
/// server's `force_slot` has not reached the client, so this line is the only
/// proof the client was really told to fly. Live checks observed about 9 s
/// of aircraft/cockpit loading after this line, during which the hook cannot
/// answer because its main thread is busy loading the cockpit.
const SPAWN_MARKER: &[u8] = b"MissionSpawn:spawnLocalPlayer";

/// Wrap a client-log read failure the way `harness` wraps I/O that Python leaves
/// unhandled, naming the `action` and the `path`.
fn log_error(action: &str, path: &Path, source: &io::Error) -> ControlError {
    ControlError::Harness(harness::HarnessError(format!(
        "{action} {}: {source}",
        path.display()
    )))
}

/// Whether raw log `bytes` - never assumed UTF-8, because DCS logs hold other
/// bytes - contain [`SPAWN_MARKER`].
fn contains_marker(bytes: &[u8]) -> bool {
    bytes.len() >= SPAWN_MARKER.len()
        && bytes
            .windows(SPAWN_MARKER.len())
            .any(|part| part == SPAWN_MARKER)
}

/// Cursor over a client profile's `Logs/dcs.log` answering "has the MP spawn
/// marker been seen yet?".
///
/// Side effect: every [`SpawnMarker::scan`] reads the bytes the log gained since
/// the last one. Built just before `mission.start`, so a marker an earlier FLY
/// left does not count. A log that ends up shorter than the recorded length
/// (DCS rewrote it) is searched from 0, and the last bytes of a chunk are kept
/// so a marker split across two reads is still found.
struct SpawnMarker {
    /// The log to read, as `harness::log_path` resolves it.
    path: PathBuf,
    /// The next byte offset to read from.
    cursor: u64,
    /// Bytes kept from the end of the last chunk, to catch a split marker.
    tail: Vec<u8>,
    /// Whether the marker has been seen, so one read is enough afterwards.
    seen: bool,
}

impl SpawnMarker {
    /// Record the current length of `profile`'s client log as the search start.
    /// A missing log counts as length 0, so the first scan searches all of it.
    fn record(profile: &Profile) -> Result<Self, ControlError> {
        let path = harness::log_path(profile, harness::DEFAULT_FILE)?;
        let cursor = match fs::metadata(&path) {
            Ok(meta) => meta.len(),
            Err(source) if source.kind() == io::ErrorKind::NotFound => 0,
            Err(source) => return Err(log_error("cannot stat", &path, &source)),
        };
        Ok(Self {
            path,
            cursor,
            tail: Vec::new(),
            seen: false,
        })
    }

    /// Read what the log gained since the last call and report whether the spawn
    /// marker has been seen; once seen, nothing more is read. A log that is
    /// missing reads as no new bytes.
    fn scan(&mut self) -> Result<bool, ControlError> {
        if self.seen {
            return Ok(true);
        }
        let mut log = match fs::File::open(&self.path) {
            Ok(log) => log,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(source) => return Err(log_error("cannot open", &self.path, &source)),
        };
        let length = match log.metadata() {
            Ok(meta) => meta.len(),
            Err(source) => return Err(log_error("cannot stat", &self.path, &source)),
        };
        let start = if length < self.cursor { 0 } else { self.cursor };
        if let Err(source) = log.seek(SeekFrom::Start(start)) {
            return Err(log_error("cannot seek", &self.path, &source));
        }
        let mut chunk = Vec::new();
        if let Err(source) = log.read_to_end(&mut chunk) {
            return Err(log_error("cannot read", &self.path, &source));
        }
        self.cursor = start + chunk.len() as u64;
        let mut window = std::mem::take(&mut self.tail);
        window.extend_from_slice(&chunk);
        self.seen = contains_marker(&window);
        let keep = SPAWN_MARKER.len() - 1;
        self.tail = if window.len() > keep {
            window[window.len() - keep..].to_vec()
        } else {
            window
        };
        Ok(self.seen)
    }
}
/// `stop`'s early return when the profile is not running.
fn already_stopped(profile: &Profile) -> Value {
    pyfmt::object(vec![
        ("profile".to_owned(), json!(profile.name)),
        ("action".to_owned(), json!("already_stopped")),
        (
            "message".to_owned(),
            json!(format!("{} is not running", profile.name)),
        ),
    ])
}

/// The `ControlError` text for a join the hook saw fail, or `None`.
///
/// The hook records every local network disconnect as `last_disconnect`
/// `{join_id, code, reason}`. Only one whose `join_id` is the request's own,
/// compared as integers, proves this join failed: a wrong password arrives as
/// `onNetDisconnect` code 100 about 1 s after the request in live checks.
/// An older record, a missing
/// or non-integer id leave the poll running.
fn join_failure(live: &Value, requested_id: Option<&Value>) -> Option<String> {
    let requested = requested_id?.as_i64()?;
    let record = live.get("last_disconnect")?;
    if record.get("join_id")?.as_i64()? != requested {
        return None;
    }
    let mut text = "join failed: DCS disconnected".to_owned();
    if let Some(code) = record.get("code").and_then(Value::as_i64) {
        text.push_str(&format!(" with code {code}"));
    }
    if let Some(reason) = record
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
    {
        text.push_str(&format!(": {reason}"));
    }
    Some(text)
}

/// `stop`'s graceful success.
fn stopped(profile: &Profile, pid: u32) -> Value {
    pyfmt::object(vec![
        ("profile".to_owned(), json!(profile.name)),
        ("pid".to_owned(), json!(pid)),
        ("action".to_owned(), json!("stopped")),
        (
            "message".to_owned(),
            json!(format!("{} shut down gracefully", profile.name)),
        ),
    ])
}

/// `stop`'s forced result.
fn killed(profile: &Profile, pid: u32) -> Value {
    pyfmt::object(vec![
        ("profile".to_owned(), json!(profile.name)),
        ("pid".to_owned(), json!(pid)),
        ("action".to_owned(), json!("killed")),
        (
            "message".to_owned(),
            json!(format!("{} killed (PID {})", profile.name, pid)),
        ),
    ])
}

/// `start`'s result, which `restart` spreads into its own.
fn started(profile: &Profile, pid: u32) -> Value {
    pyfmt::object(vec![
        ("profile".to_owned(), json!(profile.name)),
        ("pid".to_owned(), json!(pid)),
        ("action".to_owned(), json!("started")),
        (
            "message".to_owned(),
            json!(format!(
                "started {} ({}) as PID {}",
                profile.name, profile.writedir, pid
            )),
        ),
    ])
}

/// Profile routing, lifecycle, and live hook operations for one config.
///
/// Constructed per request by the CLI and MCP layers, like Python's
/// `DCSControl(config)`.
pub struct DcsControl {
    /// The parsed `config.toml` the profiles came from.
    pub config: Config,
    /// Seam to monotonic time, read by `scenario` for each step's `seconds`.
    pub(crate) clock: Box<dyn Clock>,
    hook: Box<dyn HookClient>,
    /// Seam to process discovery and launch, read by `trial` to reclaim a lock.
    pub(crate) host: Box<dyn Host>,
    runner: Box<dyn ScriptRunner>,
    record_backend: Box<dyn RecordBackend>,
}

/// Result of a hook `wait` attempt: matched event, slice timeout (caller should
/// check `status` and loop), or a reason to fall back to plain `status` polling.
pub(crate) enum WaitOutcome {
    Matched,
    TimedOut { seq: Option<u64> },
    Fallback(String),
}

/// Checks whether `live` proves a joined MP mission is ready for `requested_id`.
fn join_ready(live: &Value, requested_id: Option<&Value>) -> bool {
    client::truthy(live.get("multiplayer"))
        && client::truthy(live.get("mission"))
        && client::truthy(live.get("my_player_id"))
        && matches!(live.get("mission_loaded"), Some(Value::Bool(true)))
        && matches!(
            live.get("state").and_then(Value::as_str),
            Some("in_mission" | "paused")
        )
        && requested_id.is_some_and(|value| !value.is_null())
        && py_eq(
            live.get("join_id").unwrap_or(MISSING),
            requested_id.unwrap_or(MISSING),
        )
}

/// Checks whether `live` proves a client has disconnected and is ready to join again.
fn leave_ready(live: &Value, initial: &Value) -> bool {
    matches!(live.get("disconnect_observed"), Some(Value::Bool(true)))
        && matches!(live.get("ready_to_join"), Some(Value::Bool(true)))
        && matches!(live.get("mission_loaded"), Some(Value::Bool(false)))
        && !client::truthy(live.get("my_player_id"))
        && !client::truthy(live.get("multiplayer"))
        && py_eq(
            live.get("join_id").unwrap_or(MISSING),
            initial.get("join_id").unwrap_or(MISSING),
        )
}

/// Format a fallback note for a flow result.
fn fallback_message(reason: &str) -> String {
    format!("fell back to status polling: {reason}")
}

impl DcsControl {
    /// A control surface using the real host: TCP hook calls, the system
    /// clock, CIM process queries, and the PowerShell capture helper.
    pub fn new(config: Config) -> Self {
        Self::with_seams(
            config,
            Box::new(SystemHook),
            Box::new(SystemClock),
            Box::new(process::SystemHost),
            Box::new(capture::SystemRunner),
        )
    }

    /// A control surface with all four effectful collaborators supplied, for
    /// tests that script them.
    pub fn with_seams(
        config: Config,
        hook: Box<dyn HookClient>,
        clock: Box<dyn Clock>,
        host: Box<dyn Host>,
        runner: Box<dyn ScriptRunner>,
    ) -> Self {
        DcsControl {
            config,
            hook,
            clock,
            host,
            runner,
            record_backend: Box::new(SystemRecordBackend),
        }
    }

    /// Replace the WGC / recording backend seam for unit tests.
    pub fn with_record_backend(mut self, backend: Box<dyn RecordBackend>) -> Self {
        self.record_backend = backend;
        self
    }

    /// List configured profiles without exposing hook credentials.
    pub fn profiles(&self) -> Result<Vec<Value>, ControlError> {
        self.config
            .profile_names()
            .into_iter()
            .map(|name| {
                let profile = self.config.profile(Some(&name))?;
                Ok(pyfmt::object(vec![
                    ("name".to_owned(), json!(name)),
                    ("kind".to_owned(), json!(profile.kind)),
                    ("exe".to_owned(), json!(profile.exe.display().to_string())),
                    ("writedir".to_owned(), json!(profile.writedir)),
                    ("port".to_owned(), json!(profile.port)),
                    (
                        "default".to_owned(),
                        json!(name == self.config.default_profile),
                    ),
                ]))
            })
            .collect()
    }

    /// List all running DCS clients and servers on this Windows host.
    pub fn processes(&self) -> Result<Vec<Value>, ControlError> {
        Ok(process::all_processes(&*self.host)?
            .into_iter()
            .map(|proc| {
                pyfmt::object(vec![
                    ("pid".to_owned(), json!(proc.pid)),
                    ("kind".to_owned(), json!(proc.kind)),
                    (
                        "writedir".to_owned(),
                        proc.writedir.map(Value::String).unwrap_or(Value::Null),
                    ),
                    ("exe".to_owned(), json!(proc.exe)),
                    ("cmdline".to_owned(), json!(proc.cmdline)),
                ])
            })
            .collect())
    }

    /// Invoke the existing authenticated hook without changing its protocol.
    ///
    /// `args` is Python's `None` by default: [`client::payload`] turns `None`
    /// into `{}` on the wire, which is what `pause`, `unpause` and `shutdown`
    /// send.
    pub fn call(
        &self,
        profile: &Profile,
        command: &str,
        args: Option<&Value>,
    ) -> Result<Value, ControlError> {
        self.call_with_timeout(
            profile,
            command,
            args,
            client::DEFAULT_TIMEOUT.as_secs_f64(),
        )
    }

    /// [`DcsControl::call`] with an explicit per-request timeout in seconds, as
    /// `call`'s `--timeout` asks for. Every existing caller keeps `call` and
    /// its 5 s default.
    ///
    /// `seconds` is a finite positive number (the CLI checks it, as the polling
    /// flows check theirs through [`validate_timeout`]); a value too large for
    /// a [`Duration`] becomes the longest timeout the transport can take
    /// instead of panicking.
    pub fn call_with_timeout(
        &self,
        profile: &Profile,
        command: &str,
        args: Option<&Value>,
        seconds: f64,
    ) -> Result<Value, ControlError> {
        let timeout = Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX);
        self.hook
            .call(
                &profile.host,
                profile.port,
                &profile.token,
                command,
                args,
                timeout,
            )
            .map_err(|error| {
                if profile.kind == "client" && matches!(error, HookError::Unreachable { .. }) {
                    if let Ok(Some(proc)) = process::find_profile(&*self.host, profile) {
                        if self
                            .record_backend
                            .window_state(proc.pid)
                            .is_some_and(|w| w.minimized)
                        {
                            return ControlError::Hook(HookError::Hook {
                                message: MINIMIZED_ERROR.to_owned(),
                            });
                        }
                    }
                }
                ControlError::Hook(error)
            })
    }

    /// Opt-in client restore, never changing foreground ownership.
    pub fn restore_client_window(
        &self,
        profile: &Profile,
        restore: bool,
    ) -> Result<(), ControlError> {
        if restore && profile.kind == "client" {
            if let Some(proc) = process::find_profile(&*self.host, profile)? {
                if self
                    .record_backend
                    .window_state(proc.pid)
                    .is_some_and(|w| w.minimized)
                {
                    self.record_backend
                        .restore_window(proc.pid)
                        .map_err(ControlError::Control)?;
                }
            }
        }
        Ok(())
    }

    /// Combine OS process state with live hook status when available.
    ///
    /// `state` keeps its original key position when updated; `live` and `hook`
    /// follow it. `hook` is `"reachable"`, or the failure text Python formats
    /// into `unreachable (...)`.
    pub fn status(&self, profile: &Profile) -> Result<Value, ControlError> {
        let proc = process::find_profile(&*self.host, profile)?;
        let mut result = Map::new();
        result.insert("profile".to_owned(), json!(profile.name));
        result.insert("kind".to_owned(), json!(profile.kind));
        result.insert("writedir".to_owned(), json!(profile.writedir));
        result.insert("running".to_owned(), json!(proc.is_some()));
        result.insert(
            "pid".to_owned(),
            proc.as_ref()
                .map(|proc| json!(proc.pid))
                .unwrap_or(Value::Null),
        );
        result.insert("state".to_owned(), json!("stopped"));
        if let Some(proc) = proc {
            if profile.kind == "client" {
                result.insert(
                    "window".to_owned(),
                    self.record_backend
                        .window_state(proc.pid)
                        .map(|w| json!({"minimized": w.minimized, "foreground": w.foreground}))
                        .unwrap_or(Value::Null),
                );
            }
            match self.call(profile, "status", None) {
                Ok(live) => {
                    result.insert("live".to_owned(), live.clone());
                    result.insert("hook".to_owned(), json!("reachable"));
                    // Python's `live.get("state", "reachable")` passes a
                    // non-string through; a non-object `live` raises there.
                    let state = live.get("state").cloned().unwrap_or(json!("reachable"));
                    result.insert("state".to_owned(), state);
                }
                Err(ControlError::Hook(exc)) => {
                    result.insert("hook".to_owned(), json!(format!("unreachable ({exc})")));
                    result.insert("state".to_owned(), json!("idle"));
                }
                Err(other) => return Err(other),
            }
        }
        Ok(Value::Object(result))
    }

    /// Launch the selected profile; a PID does not imply mission readiness.
    pub fn start(&self, profile: &Profile) -> Result<Value, ControlError> {
        let pid = process::start(&*self.host, &self.config, profile)?;
        Ok(started(profile, pid))
    }

    /// Request graceful shutdown, then force termination if necessary; wait for
    /// exit.
    ///
    /// A graceful wait that times out falls through to the kill. Only hook
    /// errors, of either kind, are swallowed there: a [`ProcessError`] from
    /// discovery, including inside [`DcsControl::wait_gone`], propagates.
    pub fn stop(
        &self,
        profile: &Profile,
        force: bool,
        timeout: f64,
    ) -> Result<Value, ControlError> {
        validate_timeout(timeout)?;
        let Some(proc) = process::find_profile(&*self.host, profile)? else {
            return Ok(already_stopped(profile));
        };
        if !force {
            match self.call(profile, "shutdown", None) {
                Ok(_) => {
                    if self.wait_gone(profile, timeout)? {
                        return Ok(stopped(profile, proc.pid));
                    }
                }
                Err(ControlError::Hook(_)) => {}
                Err(other) => return Err(other),
            }
        }
        self.host.kill(proc.pid, true)?;
        if !self.wait_gone(profile, timeout)? {
            return Err(ControlError::Control("DCS did not exit in time".to_owned()));
        }
        Ok(killed(profile, proc.pid))
    }

    /// Wait for shutdown before relaunching the selected profile.
    ///
    /// `{**started, "action": "restarted", "stop": stopped}`: `action` keeps
    /// its position inside `started`, and `stop` is added last.
    pub fn restart(
        &self,
        profile: &Profile,
        force: bool,
        timeout: f64,
    ) -> Result<Value, ControlError> {
        let stop = self.stop(profile, force, timeout)?;
        let started = self.start(profile)?;
        let mut result = match started {
            Value::Object(map) => map,
            other => unreachable!("start returns an object, got {other}"),
        };
        result.insert("action".to_owned(), json!("restarted"));
        result.insert("stop".to_owned(), stop);
        Ok(Value::Object(result))
    }

    /// Kick a numeric player ID from a dedicated server.
    pub fn kick(
        &self,
        profile: &Profile,
        player_id: i64,
        message: &str,
    ) -> Result<Value, ControlError> {
        if profile.kind != "server" {
            return Err(ControlError::Control(
                "kick requires a server profile".to_owned(),
            ));
        }
        self.call(
            profile,
            "players.kick",
            Some(&pyfmt::object(vec![
                ("id".to_owned(), json!(player_id)),
                ("message".to_owned(), json!(message)),
            ])),
        )
    }

    /// Wait for log evidence without contacting DCS or requiring a running
    /// process. The arguments are `harness::wait_log`'s.
    pub fn wait_log(
        &self,
        profile: &Profile,
        pattern: &str,
        timeout: f64,
        file: &str,
        context: i64,
        from_end: bool,
    ) -> Result<Value, ControlError> {
        Ok(harness::wait_log(
            profile, pattern, timeout, file, context, from_end,
        )?)
    }

    /// Python's `client.call(host, port, token, cmd, args, timeout=...)` for
    /// the three polling flows, which name a per-request timeout unlike
    /// [`DcsControl::call`] and its 5 s default. Every `seconds` is at most
    /// `5.0` and at least `0.01` when it arrives, so
    /// [`Duration::from_secs_f64`] cannot panic.
    fn timed_call(
        &self,
        profile: &Profile,
        command: &str,
        args: Option<&Value>,
        seconds: f64,
    ) -> Result<Value, ControlError> {
        self.call_with_timeout(profile, command, args, seconds)
    }

    /// Python's `min(ceiling, max(0.01, deadline - time.monotonic()))`, the
    /// timeout of a request made inside a poll loop: it never spans the whole
    /// remaining deadline, and `0.01` keeps the conversion off a zero timeout.
    /// The clock is read here, as Python reads it inside the call.
    fn poll_timeout(&self, deadline: f64, ceiling: f64) -> f64 {
        (deadline - self.clock.now()).max(0.01).min(ceiling)
    }

    /// Return recorded hook events newer than `after_seq`, or all held events.
    pub fn events(&self, profile: &Profile, after_seq: Option<u64>) -> Result<Value, ControlError> {
        let args = after_seq.map(|seq| pyfmt::object(vec![("after_seq".to_owned(), json!(seq))]));
        self.call(profile, "events", args.as_ref())
    }

    /// Wait for any event in `until` newer than `after_seq` (0 < timeout <= 600).
    /// Uses a socket timeout of `timeout + 5.0` seconds.
    pub fn wait(
        &self,
        profile: &Profile,
        until: &[String],
        after_seq: Option<u64>,
        timeout: f64,
    ) -> Result<Value, ControlError> {
        self.wait_with_margin(profile, until, after_seq, timeout, 5.0)
    }

    fn wait_with_margin(
        &self,
        profile: &Profile,
        until: &[String],
        after_seq: Option<u64>,
        timeout: f64,
        socket_margin: f64,
    ) -> Result<Value, ControlError> {
        if !timeout.is_finite() || timeout <= 0.0 || timeout > 600.0 {
            return Err(ControlError::Control(
                "wait timeout must be between 0 and 600 seconds".to_owned(),
            ));
        }
        if until.is_empty() || until.iter().any(String::is_empty) {
            return Err(ControlError::Control(
                "wait requires at least one nonempty event name".to_owned(),
            ));
        }
        let mut fields = vec![
            ("until".to_owned(), json!(until)),
            ("timeout".to_owned(), json!(timeout)),
        ];
        if let Some(seq) = after_seq {
            fields.push(("after_seq".to_owned(), json!(seq)));
        }
        let args = pyfmt::object(fields);
        self.timed_call(profile, "wait", Some(&args), timeout + socket_margin)
    }

    /// Call `wait` for `until` up to `timeout` seconds (socket timeout
    /// `timeout + 1.0`), classifying ring gaps and hook restarts (`boot_id`
    /// changes) as [`WaitOutcome::Fallback`] so callers can fall back to
    /// `status` polling. Socket timeouts or refused connections count as an
    /// ended slice ([`WaitOutcome::TimedOut`]) so a temporarily frozen hook
    /// does not end event waiting.
    pub(crate) fn wait_for_events(
        &self,
        profile: &Profile,
        until: &[&str],
        after_seq: u64,
        expected_boot_id: Option<&str>,
        timeout: f64,
    ) -> Result<WaitOutcome, ControlError> {
        if !timeout.is_finite() || timeout <= 0.0 {
            return Ok(WaitOutcome::TimedOut { seq: None });
        }
        let names: Vec<String> = until.iter().map(|s| (*s).to_owned()).collect();
        let reply = match self.wait_with_margin(
            profile,
            &names,
            Some(after_seq),
            timeout.clamp(0.01, 600.0),
            1.0,
        ) {
            Ok(reply) => reply,
            Err(ControlError::Hook(HookError::Unreachable { .. })) => {
                return Ok(WaitOutcome::TimedOut { seq: None });
            }
            Err(other) => return Err(other),
        };
        if let (Some(expected), Some(actual)) = (
            expected_boot_id,
            reply.get("boot_id").and_then(Value::as_str),
        ) {
            if actual != expected {
                return Ok(WaitOutcome::Fallback(
                    "hook restarted (boot_id changed)".to_owned(),
                ));
            }
        }
        if matches!(reply.get("gap"), Some(Value::Bool(true))) {
            return Ok(WaitOutcome::Fallback("event ring wrapped (gap)".to_owned()));
        }
        if matches!(reply.get("timed_out"), Some(Value::Bool(true))) {
            return Ok(WaitOutcome::TimedOut {
                seq: reply.get("seq").and_then(Value::as_u64),
            });
        }
        match reply.get("matched").filter(|v| !v.is_null()) {
            Some(_) => Ok(WaitOutcome::Matched),
            None => Ok(WaitOutcome::Fallback(
                "wait returned no matched event".to_owned(),
            )),
        }
    }

    /// Python's `time.sleep(min(step, max(0, deadline - time.monotonic())))`:
    /// every poll iteration ends with a sleep, including one that caught a
    /// [`HookError::Unreachable`] and the one that sent `client.leave`, and
    /// `start_mission` sleeps this way after selecting a role row. A sleep of
    /// 0 is valid.
    fn sleep_to_next_poll(&self, deadline: f64, step: f64) {
        self.clock
            .sleep((deadline - self.clock.now()).max(0.0).min(step));
    }

    /// Request MP join and wait for client hook evidence of a loaded MP mission.
    ///
    /// Checks run in Python's order - timeout, profile kind, then host and
    /// port - and all of them precede the first hook request. `port` is a
    /// [`Value`] so a wrong type from MCP or a scenario file gets Python's
    /// error text, and it reaches the wire and the result as given (`10308`
    /// stays `10308`, never `10308.0`).
    ///
    /// Side effects: one `client.join` request, then `status` polls. The
    /// `password` travels in the `client.join` args and nowhere else: not in a
    /// result, an error, or `Debug` output.
    ///
    /// Exception types: only a `HookUnreachable` `status` is caught, and only
    /// inside the poll loop, which keeps going through an outage; the
    /// `client.join` reply propagates any [`HookError`], and a
    /// [`HookError::Hook`] from a poll propagates too.
    pub fn client_join(
        &self,
        profile: &Profile,
        host: &str,
        port: &Value,
        password: &str,
        timeout: f64,
    ) -> Result<Value, ControlError> {
        validate_timeout(timeout)?;
        if profile.kind != "client" {
            return Err(ControlError::Control(
                "client join requires a client profile".to_owned(),
            ));
        }
        // Python: `not host`, any `c.isspace()` or `':'`, then a port that is
        // not `type(port) is int` in 1..=65535. `str.isspace` is also true for
        // \u{1c}..\u{1f}, which `char::is_whitespace` is not. A `u64` past
        // `i64` is an int, and is still out of range.
        let host_ok = !host.is_empty()
            && !host
                .chars()
                .any(|c| c.is_whitespace() || c == ':' || matches!(c, '\u{1c}'..='\u{1f}'));
        let port_ok = is_py_int(port)
            && port
                .as_u64()
                .is_some_and(|value| (1..=65535).contains(&value));
        if !host_ok || !port_ok {
            return Err(ControlError::Control(
                "host must be a hostname/IPv4 address and port must be 1..65535".to_owned(),
            ));
        }
        let started = self.clock.now();
        let deadline = started + timeout;
        let args = pyfmt::object(vec![
            ("host".to_owned(), json!(host)),
            ("port".to_owned(), port.clone()),
            ("password".to_owned(), json!(password)),
        ]);
        let requested = self.timed_call(profile, "client.join", Some(&args), timeout.min(5.0))?;
        let requested_id = requested.get("join_id");
        let mut after_seq = requested.get("event_seq").and_then(Value::as_u64);
        let boot_id = requested.get("boot_id").and_then(Value::as_str);
        let mut fallback_note: Option<String> = None;

        while let Some(seq) = after_seq {
            let remaining = deadline - self.clock.now();
            if remaining <= 0.0 {
                break;
            }
            match self.wait_for_events(
                profile,
                &["join_end", "net_disconnect"],
                seq,
                boot_id,
                remaining.min(0.25),
            )? {
                outcome @ (WaitOutcome::Matched | WaitOutcome::TimedOut { .. }) => {
                    let next_seq = match outcome {
                        WaitOutcome::TimedOut { seq } => seq,
                        _ => None,
                    };
                    match self.timed_call(profile, "status", None, self.poll_timeout(deadline, 2.0))
                    {
                        Ok(live) => {
                            if let Some(failure) = join_failure(&live, requested_id) {
                                return Err(ControlError::Control(failure));
                            }
                            if join_ready(&live, requested_id) {
                                return Ok(pyfmt::object(vec![
                                    ("joined".to_owned(), json!(true)),
                                    ("loaded".to_owned(), json!(true)),
                                    ("elapsed".to_owned(), json!(self.clock.now() - started)),
                                    ("host".to_owned(), json!(host)),
                                    ("port".to_owned(), port.clone()),
                                    ("live".to_owned(), live),
                                ]));
                            }
                            after_seq = live
                                .get("event_seq")
                                .and_then(Value::as_u64)
                                .or(next_seq)
                                .or(Some(seq));
                        }
                        Err(ControlError::Hook(HookError::Unreachable { .. })) => {
                            after_seq = next_seq.or(Some(seq));
                        }
                        Err(other) => return Err(other),
                    }
                }
                WaitOutcome::Fallback(reason) => {
                    fallback_note = Some(fallback_message(&reason));
                    break;
                }
            }
        }

        while self.clock.now() < deadline {
            let live =
                match self.timed_call(profile, "status", None, self.poll_timeout(deadline, 2.0)) {
                    Ok(live) => live,
                    Err(ControlError::Hook(HookError::Unreachable { .. })) => {
                        self.sleep_to_next_poll(deadline, 0.25);
                        continue;
                    }
                    Err(other) => return Err(other),
                };
            if let Some(failure) = join_failure(&live, requested_id) {
                return Err(ControlError::Control(failure));
            }
            if join_ready(&live, requested_id) {
                let mut fields = vec![
                    ("joined".to_owned(), json!(true)),
                    ("loaded".to_owned(), json!(true)),
                    ("elapsed".to_owned(), json!(self.clock.now() - started)),
                    ("host".to_owned(), json!(host)),
                    ("port".to_owned(), port.clone()),
                    ("live".to_owned(), live),
                ];
                if let Some(note) = fallback_note {
                    fields.push(("note".to_owned(), json!(note)));
                }
                return Ok(pyfmt::object(fields));
            }
            self.sleep_to_next_poll(deadline, 0.25);
        }
        Err(ControlError::Control(
            "join timed out; request may still be loading or rejected; check client logs"
                .to_owned(),
        ))
    }

    /// Disconnect a client and await repeated hook proof that it can join again.
    ///
    /// Two readiness proofs in a row are required; an unready `status`, and any
    /// [`HookError::Unreachable`], resets the streak. Only the first successful
    /// `status` is checked for a connection, and it comes before any
    /// `client.leave`: "client is not connected" is a `ControlError` raised
    /// inside the `try`, so it leaves at once.
    ///
    /// `client.leave` is sent once. `requested` is set before the send, and the
    /// send is inside the same `try` as the read, so an unreachable reply is
    /// swallowed and never resent, and the iteration that sends it skips the
    /// readiness check: it neither counts as confirmed nor resets the count.
    pub fn client_leave(&self, profile: &Profile, timeout: f64) -> Result<Value, ControlError> {
        validate_timeout(timeout)?;
        if profile.kind != "client" {
            return Err(ControlError::Control(
                "client leave requires a client profile".to_owned(),
            ));
        }
        let started = self.clock.now();
        let deadline = started + timeout;
        let mut initial: Option<Value> = None;
        let mut requested = false;
        let mut confirmed = 0usize;
        let mut fallback_note: Option<String> = None;

        // Pre-hook connect-retry loop until initial `status` succeeds.
        while self.clock.now() < deadline && initial.is_none() {
            match self.timed_call(profile, "status", None, self.poll_timeout(deadline, 2.0)) {
                Ok(live) => {
                    let player_id = py_number(live.get("my_player_id").unwrap_or(MISSING));
                    let connected = player_id.is_some_and(|id| id > 0.0)
                        && client::truthy(live.get("multiplayer"))
                        && !client::truthy(live.get("server"));
                    if !connected {
                        return Err(ControlError::Control("client is not connected".to_owned()));
                    }
                    initial = Some(live);
                }
                Err(ControlError::Hook(HookError::Unreachable { .. })) => {
                    self.sleep_to_next_poll(deadline, 0.25);
                }
                Err(other) => return Err(other),
            }
        }

        if let Some(first) = &initial {
            if self.clock.now() < deadline {
                let mut after_seq = first.get("event_seq").and_then(Value::as_u64);
                let mut boot_id = first
                    .get("boot_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                requested = true;
                match self.timed_call(
                    profile,
                    "client.leave",
                    None,
                    self.poll_timeout(deadline, 5.0),
                ) {
                    Ok(leave_reply) => {
                        after_seq = leave_reply
                            .get("event_seq")
                            .and_then(Value::as_u64)
                            .or(after_seq);
                        boot_id = leave_reply
                            .get("boot_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or(boot_id);
                        while let Some(seq) = after_seq {
                            let remaining = deadline - self.clock.now();
                            if remaining <= 0.0 {
                                break;
                            }
                            match self.wait_for_events(
                                profile,
                                &["net_disconnect", "main_menu"],
                                seq,
                                boot_id.as_deref(),
                                remaining.min(0.25),
                            )? {
                                outcome @ (WaitOutcome::Matched | WaitOutcome::TimedOut { .. }) => {
                                    let next_seq = match outcome {
                                        WaitOutcome::TimedOut { seq } => seq,
                                        _ => None,
                                    };
                                    match self.timed_call(
                                        profile,
                                        "status",
                                        None,
                                        self.poll_timeout(deadline, 2.0),
                                    ) {
                                        Ok(live) if leave_ready(&live, first) => {
                                            return Ok(pyfmt::object(vec![
                                                ("left".to_owned(), json!(true)),
                                                ("disconnected".to_owned(), json!(true)),
                                                ("ready_to_join".to_owned(), json!(true)),
                                                (
                                                    "elapsed".to_owned(),
                                                    json!(self.clock.now() - started),
                                                ),
                                                ("live".to_owned(), live),
                                            ]));
                                        }
                                        Ok(live) => {
                                            after_seq = live
                                                .get("event_seq")
                                                .and_then(Value::as_u64)
                                                .or(next_seq)
                                                .or(Some(seq));
                                        }
                                        Err(ControlError::Hook(HookError::Unreachable {
                                            ..
                                        })) => {
                                            after_seq = next_seq.or(Some(seq));
                                        }
                                        Err(other) => return Err(other),
                                    }
                                }
                                WaitOutcome::Fallback(reason) => {
                                    fallback_note = Some(fallback_message(&reason));
                                    break;
                                }
                            }
                        }
                    }
                    Err(ControlError::Hook(HookError::Unreachable { .. })) => {
                        if after_seq.is_some() {
                            fallback_note =
                                Some(fallback_message("hook unreachable on client.leave"));
                        }
                    }
                    Err(other) => return Err(other),
                }
                self.sleep_to_next_poll(deadline, 0.25);
            }
        }

        while self.clock.now() < deadline {
            let pass = self.leave_pass(
                profile,
                started,
                deadline,
                &mut initial,
                &mut requested,
                &mut confirmed,
                fallback_note.as_deref(),
            );
            match pass {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {}
                // Python's `except client.HookUnreachable` covers the whole
                // `try`: an outage in either call costs the streak, and every
                // other error propagates.
                Err(ControlError::Hook(HookError::Unreachable { .. })) => confirmed = 0,
                Err(other) => return Err(other),
            }
            self.sleep_to_next_poll(deadline, 0.25);
        }
        Err(ControlError::Control(
            "leave timed out; client is not proved disconnected and ready to join; check client logs".to_owned(),
        ))
    }

    /// One `client_leave` poll: read `status`, send `client.leave` once, then
    /// score a readiness proof. `Ok(Some(..))` is two proofs in a row;
    /// `Ok(None)` is an iteration worth repeating.
    #[allow(clippy::too_many_arguments)]
    fn leave_pass(
        &self,
        profile: &Profile,
        started: f64,
        deadline: f64,
        initial: &mut Option<Value>,
        requested: &mut bool,
        confirmed: &mut usize,
        fallback_note: Option<&str>,
    ) -> Result<Option<Value>, ControlError> {
        let live = self.timed_call(profile, "status", None, self.poll_timeout(deadline, 2.0))?;
        if initial.is_none() {
            // Python's `isinstance(player_id, (int, float))` counts `true` as
            // connected (it is `1`) and `false` as not (it is `0`).
            let player_id = py_number(live.get("my_player_id").unwrap_or(MISSING));
            let connected = player_id.is_some_and(|id| id > 0.0)
                && client::truthy(live.get("multiplayer"))
                && !client::truthy(live.get("server"));
            if !connected {
                return Err(ControlError::Control("client is not connected".to_owned()));
            }
            *initial = Some(live.clone());
        }
        if !*requested {
            // The disconnect may take effect before its reply arrives, so this
            // request is never resent, and this iteration reads no proof.
            *requested = true;
            self.timed_call(
                profile,
                "client.leave",
                None,
                self.poll_timeout(deadline, 5.0),
            )?;
            return Ok(None);
        }
        // Reaching here means `requested` is set, and only a successful
        // iteration sets it, so `initial` is the first `status` reply.
        let first = initial.as_ref().expect("`initial` is set first");
        if leave_ready(&live, first) {
            *confirmed += 1;
            if *confirmed >= 2 {
                let mut fields = vec![
                    ("left".to_owned(), json!(true)),
                    ("disconnected".to_owned(), json!(true)),
                    ("ready_to_join".to_owned(), json!(true)),
                    ("elapsed".to_owned(), json!(self.clock.now() - started)),
                    ("live".to_owned(), live),
                ];
                if let Some(note) = fallback_note {
                    fields.push(("note".to_owned(), json!(note)));
                }
                return Ok(Some(pyfmt::object(fields)));
            }
        } else {
            *confirmed = 0;
        }
        Ok(None)
    }

    /// Force an exact player name or numeric ID into a server slot (side 0..2).
    ///
    /// Checks run in Python's order: kind, then side and slot, then player.
    /// `player`, `slot` and `side` are forwarded exactly as given.
    pub fn force_slot(
        &self,
        profile: &Profile,
        player: &Value,
        slot: &Value,
        side: &Value,
    ) -> Result<Value, ControlError> {
        if profile.kind != "server" {
            return Err(ControlError::Control(
                "force slot requires a server profile".to_owned(),
            ));
        }
        let side_ok =
            is_py_int(side) && side.as_i64().is_some_and(|value| (0..=2).contains(&value));
        if !side_ok || !slot.is_string() {
            return Err(ControlError::Control(
                "side must be 0..2 and slot must be a string ID".to_owned(),
            ));
        }
        let player_ok = is_py_int(player) || player.as_str().is_some_and(|name| !name.is_empty());
        if !player_ok {
            return Err(ControlError::Control(
                "player must be a numeric ID or an exact nonempty name".to_owned(),
            ));
        }
        self.call(
            profile,
            "players.force_slot",
            Some(&pyfmt::object(vec![
                ("player".to_owned(), player.clone()),
                ("slot".to_owned(), slot.clone()),
                ("side".to_owned(), side.clone()),
            ])),
        )
    }

    /// Request mission pause/resume, including server unpause during scenarios.
    pub fn set_pause(&self, profile: &Profile, paused: bool) -> Result<Value, ControlError> {
        self.call(profile, if paused { "pause" } else { "unpause" }, None)
    }

    /// Invoke FLY on a client and verify a player unit and advancing model time.
    ///
    /// Checks run in Python's order - timeout, profile kind, then `role_row` -
    /// and all of them precede the first hook request. `role_row` is a
    /// [`Value`] so a wrong type from MCP or a scenario file gets Python's
    /// error text, and it reaches `mission.role_select` as given.
    ///
    /// The role select is sent only when `multiplayer` is falsy in the first
    /// `status`. `selected_row` is `selection.get("role_row")` tested with
    /// `is not None`, not truthiness, so `0` counts as selected, is reported in
    /// the result, and earns the `min(1.0, remaining)` sleep; a missing key or
    /// `null` earns neither.
    ///
    /// `initial` is Python's `None` for a missing key and for `null` alike: it
    /// is set from the first numeric `current` reading, that iteration reports
    /// nothing, and it never updates after that. A non-numeric baseline makes
    /// `current > initial` a `TypeError` in Python; here the poll runs to the
    /// timeout.
    ///
    /// The first `status`, `mission.role_select` and `mission.start` propagate
    /// any [`HookError`]. In the poll loop only `HookUnreachable` is caught, and
    /// that iteration sleeps and continues.
    ///
    /// The MP path - a truthy `multiplayer` in that first `status` - is stricter
    /// than the frozen Python, as the `client_join` `state` check is. FLY is not
    /// sent until `status` reports a `player_unit`, because `net.spawn_player()`
    /// does nothing before the server's `force_slot` reaches the client, and the
    /// poll then also needs [`SPAWN_MARKER`] in the client `dcs.log` past the
    /// byte offset recorded just before `mission.start`. That line is the spawn
    /// and the start of the cockpit load, and the hook answers `status` again
    /// only when that load has released the main thread, so `started: true`
    /// means the cockpit is on screen. Side effect: the client log is read from
    /// that offset once per poll. The single-player path - role select and FLY,
    /// including both timeout texts - is Python's, unchanged.
    pub fn start_mission(
        &self,
        profile: &Profile,
        timeout: f64,
        role_row: &Value,
    ) -> Result<Value, ControlError> {
        validate_timeout(timeout)?;
        if profile.kind != "client" {
            return Err(ControlError::Control(
                "start mission requires a rendered client profile".to_owned(),
            ));
        }
        if !is_py_int(role_row) || !role_row.as_f64().is_some_and(|row| row >= 0.0) {
            return Err(ControlError::Control(
                "role row must be a nonnegative integer".to_owned(),
            ));
        }
        let deadline = self.clock.now() + timeout;
        let initial_status = self.timed_call(profile, "status", None, timeout.min(5.0))?;
        let mut initial = initial_status
            .get("model_time")
            .cloned()
            .filter(|value| !value.is_null());
        let mut after_seq = initial_status.get("event_seq").and_then(Value::as_u64);
        let mut boot_id = initial_status
            .get("boot_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut fallback_note: Option<String> = None;
        let multiplayer = client::truthy(initial_status.get("multiplayer"));
        let mut selected_row: Option<Value> = None;
        if !multiplayer {
            let args = pyfmt::object(vec![("role_row".to_owned(), role_row.clone())]);
            let selection = self.timed_call(
                profile,
                "mission.role_select",
                Some(&args),
                self.poll_timeout(deadline, 5.0),
            )?;
            selected_row = selection
                .get("role_row")
                .cloned()
                .filter(|value| !value.is_null());
            if selected_row.is_some() {
                self.sleep_to_next_poll(deadline, 1.0);
            }
        }
        // Rust-only difference from the frozen Python, like the `client_join`
        // `state` check: `mission.start` runs `net.spawn_player()`, which does
        // nothing until the server's `force_slot` reaches the client, so on an
        // MP client FLY is sent only once `status` reports a `player_unit`.
        let mut marker: Option<SpawnMarker> = None;
        if multiplayer {
            let mut slot = client::truthy(initial_status.get("player_unit"));
            while !slot {
                let Some(seq) = after_seq else { break };
                let remaining = deadline - self.clock.now();
                if remaining <= 0.0 {
                    break;
                }
                match self.wait_for_events(
                    profile,
                    &["player_slot"],
                    seq,
                    boot_id.as_deref(),
                    remaining.min(0.1),
                )? {
                    outcome @ (WaitOutcome::Matched | WaitOutcome::TimedOut { .. }) => {
                        let next_seq = match outcome {
                            WaitOutcome::TimedOut { seq } => seq,
                            _ => None,
                        };
                        match self.timed_call(
                            profile,
                            "status",
                            None,
                            self.poll_timeout(deadline, 2.0),
                        ) {
                            Ok(live) => {
                                slot = client::truthy(live.get("player_unit"));
                                after_seq = live
                                    .get("event_seq")
                                    .and_then(Value::as_u64)
                                    .or(next_seq)
                                    .or(Some(seq));
                            }
                            Err(ControlError::Hook(HookError::Unreachable { .. })) => {
                                after_seq = next_seq.or(Some(seq));
                            }
                            Err(other) => return Err(other),
                        }
                    }
                    WaitOutcome::Fallback(reason) => {
                        fallback_note = Some(fallback_message(&reason));
                        break;
                    }
                }
            }
            while !slot {
                self.sleep_to_next_poll(deadline, 0.1);
                if self.clock.now() >= deadline {
                    return Err(ControlError::Control(
                        "start mission: no slot assigned before timeout; force_slot the player first"
                            .to_owned(),
                    ));
                }
                let live = match self.timed_call(
                    profile,
                    "status",
                    None,
                    self.poll_timeout(deadline, 2.0),
                ) {
                    Ok(live) => live,
                    Err(ControlError::Hook(HookError::Unreachable { .. })) => continue,
                    Err(other) => return Err(other),
                };
                slot = client::truthy(live.get("player_unit"));
            }
            // The marker search starts here, so a marker an earlier FLY left in
            // the log never counts for this one.
            marker = Some(SpawnMarker::record(profile)?);
        }
        let start_reply = self.timed_call(
            profile,
            "mission.start",
            None,
            self.poll_timeout(deadline, 5.0),
        )?;
        after_seq = start_reply
            .get("event_seq")
            .and_then(Value::as_u64)
            .or(after_seq);
        boot_id = start_reply
            .get("boot_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(boot_id);

        while let Some(seq) = after_seq {
            let remaining = deadline - self.clock.now();
            if remaining <= 0.0 {
                break;
            }
            match self.wait_for_events(
                profile,
                &["sim_resume", "sim_start"],
                seq,
                boot_id.as_deref(),
                remaining.min(0.1),
            )? {
                outcome @ (WaitOutcome::Matched | WaitOutcome::TimedOut { .. }) => {
                    let next_seq = match outcome {
                        WaitOutcome::TimedOut { seq } => seq,
                        _ => None,
                    };
                    let spawned = match &mut marker {
                        Some(marker) => marker.scan()?,
                        None => true,
                    };
                    match self.timed_call(profile, "status", None, self.poll_timeout(deadline, 2.0))
                    {
                        Ok(live) => {
                            let current = live.get("model_time");
                            if let Some(current_number) = current.and_then(py_number) {
                                if let Some(first) = initial.clone() {
                                    if py_number(&first).is_some_and(|first| current_number > first)
                                        && !client::truthy(live.get("paused"))
                                        && client::truthy(live.get("player_unit"))
                                        && spawned
                                    {
                                        let mut result = vec![
                                            ("started".to_owned(), json!(true)),
                                            (
                                                "model_time".to_owned(),
                                                current.cloned().expect("a number"),
                                            ),
                                            (
                                                "player_unit".to_owned(),
                                                live.get("player_unit").cloned().expect("truthy"),
                                            ),
                                        ];
                                        if let Some(row) = &selected_row {
                                            result.push(("role_row".to_owned(), row.clone()));
                                        }
                                        return Ok(pyfmt::object(result));
                                    }
                                } else {
                                    initial = current.cloned();
                                }
                            }
                            after_seq = live
                                .get("event_seq")
                                .and_then(Value::as_u64)
                                .or(next_seq)
                                .or(Some(seq));
                        }
                        Err(ControlError::Hook(HookError::Unreachable { .. })) => {
                            after_seq = next_seq.or(Some(seq));
                        }
                        Err(other) => return Err(other),
                    }
                }
                WaitOutcome::Fallback(reason) => {
                    fallback_note.get_or_insert_with(|| fallback_message(&reason));
                    break;
                }
            }
        }

        while self.clock.now() < deadline {
            // Read the log before requesting `status`, so a marker that lands
            // while the hook is busy counts for the `status` asked for after it.
            let spawned = match &mut marker {
                Some(marker) => marker.scan()?,
                None => true,
            };
            let live =
                match self.timed_call(profile, "status", None, self.poll_timeout(deadline, 2.0)) {
                    Ok(live) => live,
                    Err(ControlError::Hook(HookError::Unreachable { .. })) => {
                        self.sleep_to_next_poll(deadline, 0.1);
                        continue;
                    }
                    Err(other) => return Err(other),
                };
            let current = live.get("model_time");
            if let Some(current_number) = current.and_then(py_number) {
                if let Some(first) = initial.clone() {
                    if py_number(&first).is_some_and(|first| current_number > first)
                        && !client::truthy(live.get("paused"))
                        && client::truthy(live.get("player_unit"))
                        && spawned
                    {
                        let mut result = vec![
                            ("started".to_owned(), json!(true)),
                            ("model_time".to_owned(), current.cloned().expect("a number")),
                            (
                                "player_unit".to_owned(),
                                live.get("player_unit").cloned().expect("truthy"),
                            ),
                        ];
                        if let Some(row) = &selected_row {
                            result.push(("role_row".to_owned(), row.clone()));
                        }
                        if let Some(note) = fallback_note {
                            result.push(("note".to_owned(), json!(note)));
                        }
                        return Ok(pyfmt::object(result));
                    }
                } else {
                    // The first numeric reading only sets the baseline.
                    initial = current.cloned();
                }
            }
            self.sleep_to_next_poll(deadline, 0.1);
        }
        if marker.as_ref().is_some_and(|marker| !marker.seen) {
            return Err(ControlError::Control(
                "FLY requested but the client never spawned the player (no MissionSpawn:spawnLocalPlayer in dcs.log) before timeout".to_owned(),
            ));
        }
        Err(ControlError::Control(
            "FLY requested but player unit/model time did not become ready before timeout"
                .to_owned(),
        ))
    }

    /// Read (`factor` is `None`) or set a single-player client's model time
    /// multiplier.
    ///
    /// Reading calls the hook's `time.get`. Setting checks that `factor` is a
    /// positive finite number, then calls `time.set`, which validates the
    /// factor against DCS's ladder and drives it there over several frames,
    /// so it gets the same 30 s timeout as `camera.zoom`.
    pub fn time_scale(
        &self,
        profile: &Profile,
        factor: Option<f64>,
    ) -> Result<Value, ControlError> {
        if profile.kind != "client" {
            return Err(ControlError::Control(
                "time-scale requires a single-player client profile".to_owned(),
            ));
        }
        let Some(factor) = factor else {
            return self.call(profile, "time.get", None);
        };
        if !(factor.is_finite() && factor > 0.0) {
            return Err(ControlError::Control(
                "time-scale factor must be a positive finite number".to_owned(),
            ));
        }
        let args = json!({ "factor": factor });
        self.call_with_timeout(profile, "time.set", Some(&args), ZOOM_TIMEOUT.as_secs_f64())
    }

    /// Set/hold, read, or release a rendered client's camera in DCS world metres.
    ///
    /// Checks run in Python's order: kind, action, `zoom`, then the `set` pose
    /// rules or the "pose arguments require set" rule. `args` keys go
    /// `position`, then `target` or `forward`, then `zoom_steps`.
    pub fn camera(
        &self,
        profile: &Profile,
        action: &str,
        pose: &CameraArgs,
    ) -> Result<Value, ControlError> {
        if profile.kind != "client" {
            return Err(ControlError::Control(
                "camera requires a rendered client profile".to_owned(),
            ));
        }
        if !matches!(action, "set" | "get" | "release" | "view" | "move") {
            return Err(ControlError::Control(
                "camera action must be set, get, release, view or move".to_owned(),
            ));
        }
        if action != "move" && given(&pose.zoom) {
            return Err(ControlError::Control(
                "zoom is unsupported; use zoom_steps".to_owned(),
            ));
        }
        let mut args = Map::new();
        if action == "set" {
            if [
                &pose.view,
                &pose.unit,
                &pose.yaw,
                &pose.pitch,
                &pose.distance,
            ]
            .iter()
            .any(|value| given(value))
            {
                return Err(ControlError::Control(
                    "view/move arguments require action view or move".to_owned(),
                ));
            }
            if given(&pose.target) == given(&pose.forward) {
                return Err(ControlError::Control(
                    "provide exactly one of target or forward".to_owned(),
                ));
            }
            for (name, vector) in [
                ("position", &pose.position),
                ("target", &pose.target),
                ("forward", &pose.forward),
            ] {
                if !given(vector) && name != "position" {
                    continue;
                }
                // A missing `position` reaches the check as `None`, which is
                // how Python refuses it.
                let vector = vector.clone().unwrap_or(Value::Null);
                check_vector(name, &vector)?;
                args.insert(name.to_owned(), vector);
            }
            let direction = look_direction(&args);
            if !direction.iter().all(|value| value.is_finite())
                || (direction[0] == 0.0 && direction[2] == 0.0)
            {
                return Err(ControlError::Control(
                    "look direction must be nonzero and not straight up/down".to_owned(),
                ));
            }
            if given(&pose.zoom_steps) {
                let steps = pose.zoom_steps.clone().expect("given() proved a value");
                let in_range = steps
                    .as_f64()
                    .is_some_and(|value| (0.0..=100.0).contains(&value));
                if !is_py_int(&steps) || !in_range {
                    return Err(ControlError::Control(
                        "zoom_steps must be an integer in 0..100".to_owned(),
                    ));
                }
                args.insert("zoom_steps".to_owned(), steps);
            }
        } else if action == "view" {
            if [
                &pose.position,
                &pose.target,
                &pose.forward,
                &pose.zoom_steps,
                &pose.yaw,
                &pose.pitch,
                &pose.distance,
            ]
            .iter()
            .any(|value| given(value))
            {
                return Err(ControlError::Control(
                    "camera view accepts only view and unit".to_owned(),
                ));
            }
            let view = pose
                .view
                .as_ref()
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ControlError::Control("view must be a non-empty view name".to_owned())
                })?;
            if !CAMERA_VIEWS.contains(&view) {
                return Err(ControlError::Control(format!(
                    "unknown camera view: {view} (valid: {})",
                    CAMERA_VIEWS.join(", ")
                )));
            }
            args.insert("view".to_owned(), json!(view));
            if given(&pose.unit) {
                if !UNIT_CAMERA_VIEWS.contains(&view) {
                    return Err(ControlError::Control(
                        "unit selection is only supported for external, ground, ship, and static views"
                            .to_owned(),
                    ));
                }
                let unit = pose
                    .unit
                    .as_ref()
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ControlError::Control("unit must be a non-empty string".to_owned())
                    })?;
                args.insert("unit".to_owned(), json!(unit));
            }
            let args = Value::Object(args);
            return self.call_with_timeout(
                profile,
                "camera.view",
                Some(&args),
                ZOOM_TIMEOUT.as_secs_f64(),
            );
        } else if action == "move" {
            if [
                &pose.position,
                &pose.target,
                &pose.forward,
                &pose.zoom_steps,
                &pose.view,
                &pose.unit,
            ]
            .iter()
            .any(|value| given(value))
            {
                return Err(ControlError::Control(
                    "camera move accepts only yaw, pitch, zoom, and distance".to_owned(),
                ));
            }
            for (name, val) in [
                ("yaw", &pose.yaw),
                ("pitch", &pose.pitch),
                ("distance", &pose.distance),
            ] {
                if given(val) {
                    let v = val.clone().expect("given() proved a value");
                    if !is_finite_number(&v) {
                        return Err(ControlError::Control(format!(
                            "{name} must be a finite number"
                        )));
                    }
                    args.insert(name.to_owned(), v);
                }
            }
            if given(&pose.zoom) {
                let z = pose.zoom.clone().expect("given() proved a value");
                let in_range = z
                    .as_f64()
                    .is_some_and(|value| (-100.0..=100.0).contains(&value));
                if !is_py_int(&z) || !in_range {
                    return Err(ControlError::Control(
                        "zoom must be an integer in -100..100".to_owned(),
                    ));
                }
                args.insert("zoom".to_owned(), z);
            }
            let args = Value::Object(args);
            return self.call_with_timeout(
                profile,
                "camera.move",
                Some(&args),
                ZOOM_TIMEOUT.as_secs_f64(),
            );
        } else if [
            &pose.position,
            &pose.target,
            &pose.forward,
            &pose.zoom_steps,
            &pose.view,
            &pose.unit,
            &pose.yaw,
            &pose.pitch,
            &pose.distance,
        ]
        .iter()
        .any(|value| given(value))
        {
            return Err(ControlError::Control(
                "camera pose arguments require action set".to_owned(),
            ));
        }
        let args = Value::Object(args);
        if given(&pose.zoom_steps) {
            // Python calls `client.call` directly here, with the longer timeout.
            return self.call_with_timeout(
                profile,
                "camera.zoom",
                Some(&args),
                ZOOM_TIMEOUT.as_secs_f64(),
            );
        }
        self.call(profile, &format!("camera.{action}"), Some(&args))
    }

    /// Capture the selected process's window, optionally bringing it forward
    /// first. The process is checked first, and `path` is used as given, like
    /// Python's `Path(path)`.
    pub fn screenshot(
        &self,
        profile: &Profile,
        path: &str,
        focus: bool,
    ) -> Result<Value, ControlError> {
        self.screenshot_with(profile, path, focus, "wgc", false)
    }

    /// Capture the selected process's window using `method` (`"wgc"` or `"desktop"`).
    pub fn screenshot_with(
        &self,
        profile: &Profile,
        path: &str,
        focus: bool,
        method: &str,
        restore: bool,
    ) -> Result<Value, ControlError> {
        let Some(proc) = process::find_profile(&*self.host, profile)? else {
            return Err(ControlError::Control("profile is not running".to_owned()));
        };
        match method {
            "wgc" => {
                let (mut val, foreground) = self
                    .record_backend
                    .screenshot_wgc(proc.pid, Path::new(path), focus, restore)
                    .map_err(ControlError::Control)?;
                if profile.kind == "client" {
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("foreground".to_owned(), json!(foreground));
                    }
                }
                Ok(val)
            }
            "desktop" => {
                let mut val = capture::screenshot(&*self.runner, proc.pid, Path::new(path), focus)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("method".to_owned(), json!("desktop"));
                    if profile.kind == "client" {
                        obj.insert("foreground".to_owned(), json!(true));
                    }
                }
                Ok(val)
            }
            other => Err(ControlError::Control(format!(
                "unsupported screenshot method '{other}' (expected 'wgc' or 'desktop')"
            ))),
        }
    }

    /// Start a background WGC/Media Foundation recording for `profile`.
    pub fn record_start(
        &self,
        profile: &Profile,
        output: &str,
        fps: u32,
        max_seconds: u32,
        restore: bool,
    ) -> Result<Value, ControlError> {
        let Some(proc) = process::find_profile(&*self.host, profile)? else {
            return Err(ControlError::Control("profile is not running".to_owned()));
        };
        self.record_backend
            .start_recording(
                profile,
                proc.pid,
                Path::new(output),
                fps,
                max_seconds,
                restore,
            )
            .map_err(ControlError::Control)
    }

    /// Stop an active recording for `profile` (optionally matching `id`).
    pub fn record_stop(&self, profile: &Profile, id: Option<&str>) -> Result<Value, ControlError> {
        self.record_backend
            .stop_recording(profile, id)
            .map_err(ControlError::Control)
    }

    /// Record for `seconds` or until any hook event in `until` fires (within `timeout`).
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        profile: &Profile,
        output: &str,
        seconds: Option<f64>,
        until: &[String],
        timeout: f64,
        fps: u32,
        max_seconds: u32,
        restore: bool,
    ) -> Result<Value, ControlError> {
        let has_seconds = seconds.is_some();
        let has_until = !until.is_empty();
        if has_seconds == has_until {
            return Err(ControlError::Control(
                "record requires either seconds or until events".to_owned(),
            ));
        }
        if let Some(secs) = seconds {
            if !secs.is_finite() || secs <= 0.0 || secs > f64::from(record::HARD_CAP_SECONDS) {
                return Err(ControlError::Control(format!(
                    "record seconds must be between 0 and {}",
                    record::HARD_CAP_SECONDS
                )));
            }
        }
        if has_until && (!timeout.is_finite() || timeout <= 0.0 || timeout > 600.0) {
            return Err(ControlError::Control(
                "wait timeout must be between 0 and 600 seconds".to_owned(),
            ));
        }

        let after_seq = if has_until {
            self.events(profile, None)
                .ok()
                .and_then(|v| v.get("seq").and_then(Value::as_u64))
        } else {
            None
        };

        let started = self.record_start(profile, output, fps, max_seconds, restore)?;
        let rec_id = started
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let foreground = started.get("foreground").cloned();

        if let Some(secs) = seconds {
            self.clock.sleep(secs);
            let mut stopped = self.record_stop(profile, rec_id.as_deref())?;
            if let (Some(fg), Some(obj)) = (foreground, stopped.as_object_mut()) {
                obj.insert("foreground".to_owned(), fg);
            }
            return Ok(stopped);
        }

        let wait_res = self.wait(profile, until, after_seq, timeout);
        let stop_res = self.record_stop(profile, rec_id.as_deref());
        let wait_reply = wait_res?;
        let mut stopped = stop_res?;
        if let Some(obj) = stopped.as_object_mut() {
            if let Some(fg) = foreground {
                obj.insert("foreground".to_owned(), fg);
            }
            obj.insert(
                "matched".to_owned(),
                wait_reply.get("matched").cloned().unwrap_or(Value::Null),
            );
            if matches!(wait_reply.get("timed_out"), Some(Value::Bool(true))) {
                obj.insert("timed_out".to_owned(), json!(true));
            }
        }
        Ok(stopped)
    }

    /// Protect backup/restore operations from concurrent writes by DCS.
    ///
    /// A [`ProcessError`] from discovery propagates, as in Python.
    pub(crate) fn require_stopped(&self, profile: &Profile) -> Result<(), ControlError> {
        if process::find_profile(&*self.host, profile)?.is_some() {
            return Err(ControlError::Control(
                "stop this profile before changing or restoring test files".to_owned(),
            ));
        }
        Ok(())
    }

    /// The running process behind `profile`, for a caller that must look at the
    /// process before it can call a typed operation: `scenario`'s
    /// `screenshot` with a non-string `path` raises Python's "profile is not
    /// running" first, exactly as [`DcsControl::screenshot`] does.
    pub(crate) fn find_profile(
        &self,
        profile: &Profile,
    ) -> Result<Option<ServerProcess>, ControlError> {
        Ok(process::find_profile(&*self.host, profile)?)
    }

    /// Snapshot `Hooks/` and `autoexec.cfg`, then install destination/source
    /// pairs in the caller's order.
    pub fn hooks_install(
        &self,
        profile: &Profile,
        files: &[(String, String)],
    ) -> Result<Value, ControlError> {
        self.require_stopped(profile)?;
        Ok(harness::hooks_install(profile, files)?)
    }

    /// Restore hook/config bytes and remove files introduced by the test.
    pub fn hooks_restore(&self, profile: &Profile) -> Result<Value, ControlError> {
        self.require_stopped(profile)?;
        Ok(harness::restore(profile, "hooks")?)
    }

    /// Temporarily edit a stopped server's offline mission list, preserving the
    /// original for [`DcsControl::mission_list_restore`].
    ///
    /// `command` is `"add"` or `"rm"`, on a `server` profile, which must not be
    /// running (DCS rewrites `serverSettings.lua` on exit). Checks run in
    /// Python's order: kind and command as one test, the stopped check, the
    /// `add` path, the settings read, the `rm` index bounds - whose text is
    /// `mission index is out of range`, not [`DcsControl::mission`]'s - and
    /// only then the snapshot. `mission` runs with Python's default timeout.
    ///
    /// Side effects: the first edit of a writedir snapshots
    /// `Config/serverSettings.lua` and its `.dcsctl.bak` into
    /// `.dcsctl-harness/missions/`. The snapshot sits outside the part that
    /// restores, so a failed snapshot edits and restores nothing. On a
    /// `mission` error a snapshot this call created is restored and an older
    /// one is left alone; when the restore itself fails it replaces the edit's
    /// error, as Python's bare `raise` inside `except BaseException` lets the
    /// restore's exception escape.
    pub fn mission_list_edit(
        &self,
        profile: &Profile,
        command: &str,
        path: Option<&str>,
        index: Option<i64>,
    ) -> Result<Value, ControlError> {
        if profile.kind != "server" || (command != "add" && command != "rm") {
            return Err(ControlError::Control(
                "temporary mission edits require a server and add/rm".to_owned(),
            ));
        }
        self.require_stopped(profile)?;
        if command == "add" && path_missing(path) {
            return Err(ControlError::Control(
                "a mission path is required".to_owned(),
            ));
        }
        let settings = serversettings::read(profile)?;
        let bounds = i64::try_from(settings.mission_list.len()).unwrap_or(i64::MAX);
        if command == "rm" && !index.is_some_and(|chosen| (1..=bounds).contains(&chosen)) {
            return Err(ControlError::Control(
                "mission index is out of range".to_owned(),
            ));
        }
        let directory = profile
            .writedir_path
            .join(".dcsctl-harness")
            .join("missions");
        let created = !directory.exists();
        if created {
            harness::snapshot(profile, "missions")?;
        }
        let edited = self.mission(profile, command, path, index, DEFAULT_TIMEOUT);
        match edited {
            Ok(result) => Ok(result),
            Err(original) => {
                if created {
                    if let Err(restore) = harness::restore(profile, "missions") {
                        return Err(ControlError::Harness(restore));
                    }
                }
                Err(original)
            }
        }
    }

    /// Restore the `serverSettings.lua` an earlier
    /// [`DcsControl::mission_list_edit`] snapshotted, and drop the snapshot.
    ///
    /// Refuses a client profile and a running one. Side effects: writes the
    /// recorded bytes back under the profile writedir, deletes files the
    /// snapshot does not mention, and removes `.dcsctl-harness/missions/`.
    pub fn mission_list_restore(&self, profile: &Profile) -> Result<Value, ControlError> {
        if profile.kind != "server" {
            return Err(ControlError::Control(
                "mission list restore requires a server profile".to_owned(),
            ));
        }
        self.require_stopped(profile)?;
        Ok(harness::restore(profile, "missions")?)
    }

    /// Python's `_state`: live hook control, an idle server, or stopped.
    ///
    /// The 2 s `probe` runs only when a process exists, so a stopped profile
    /// costs one process listing and no network call.
    fn state(
        &self,
        profile: &Profile,
    ) -> Result<(&'static str, Option<ServerProcess>), ControlError> {
        let Some(proc) = process::find_profile(&*self.host, profile)? else {
            return Ok(("stopped", None));
        };
        let reachable = self.hook.probe(
            &profile.host,
            profile.port,
            &profile.token,
            client::PROBE_TIMEOUT,
        );
        Ok((if reachable { "in_mission" } else { "idle" }, Some(proc)))
    }

    /// Python's `_apply_and_boot`: stop an idle server before editing settings
    /// so DCS cannot overwrite them, apply the edit, then relaunch; returns the
    /// new pid.
    ///
    /// The kill is forced and happens only for `"idle"` with a process: a
    /// `"stopped"` profile goes straight to `apply`, and `"in_mission"` never
    /// reaches here. A process that will not exit within `timeout` gives the
    /// `aborting before editing settings` error with no settings write and no
    /// start; an error from `apply` after the kill leaves the server down, as
    /// Python's does.
    fn apply_and_boot(
        &self,
        profile: &Profile,
        state: &str,
        proc: Option<&ServerProcess>,
        apply: impl FnOnce() -> Result<(), ControlError>,
        timeout: f64,
    ) -> Result<u32, ControlError> {
        if let ("idle", Some(running)) = (state, proc) {
            self.host.kill(running.pid, true)?;
            if !self.wait_gone(profile, timeout)? {
                return Err(ControlError::Control(
                    "server did not exit in time; aborting before editing settings".to_owned(),
                ));
            }
        }
        apply()?;
        Ok(process::start(&*self.host, &self.config, profile)?)
    }

    /// Manage missions live (through the hook) or offline (through
    /// `serverSettings.lua` and a start); indices are one-based.
    ///
    /// Check order, all of it before any process query: the command, the
    /// timeout, the `load`/`add` path, the `run`/`rm` index. A client profile
    /// then takes its own route - `stop` is one `mission.stop` request, every
    /// command but `load` is refused, and `load` checks the file before
    /// anything is stopped - and never reaches [`DcsControl::state`] or
    /// `serverSettings.lua`. An in-place client `load` does query the process
    /// and the hook after that file check.
    ///
    /// Offline order is command-specific and observable: `stop` returns before
    /// any read, `add` appends with no prior read, and every other command
    /// reads first, so a missing file, an out-of-range index, or an empty list
    /// fails before an idle server is killed. `load` appends the mission inside
    /// the apply closure - after the idle process has gone - and writes both
    /// index fields in a second write; `rm` writes only the mission list, and
    /// offline `add`, `rm` and `list` never start or kill a process.
    ///
    /// Side effects: live verbs send one hook request; offline `load`, `run`
    /// and `next` write `Config/serverSettings.lua` (and its `.lua.dcsctl.bak`),
    /// kill an idle profile's process, and launch a new one. A client `load`
    /// tries `DCS.startMission` in the running process first (stop back to the
    /// lobby when a mission is loaded) and, on failure, timeout, or when no
    /// process is running, stops the client and relaunches it with
    /// `--mission <resolved path>`. `restart` forces that relaunch. The
    /// caller's profile is left unchanged. The result carries `method`
    /// `in_place` or `restart`.
    pub fn mission(
        &self,
        profile: &Profile,
        command: &str,
        path: Option<&str>,
        index: Option<i64>,
        timeout: f64,
    ) -> Result<Value, ControlError> {
        self.mission_opts(profile, command, path, index, timeout, false)
    }

    /// [`DcsControl::mission`] with `restart` selecting the client `--mission`
    /// relaunch. Server commands ignore `restart`.
    pub fn mission_opts(
        &self,
        profile: &Profile,
        command: &str,
        path: Option<&str>,
        index: Option<i64>,
        timeout: f64,
        restart: bool,
    ) -> Result<Value, ControlError> {
        if !MISSION_COMMANDS.contains(&command) {
            return Err(ControlError::Control(format!(
                "unknown mission command: {command}"
            )));
        }
        validate_timeout(timeout)?;
        if matches!(command, "load" | "add") && path_missing(path) {
            return Err(ControlError::Control(
                "a mission path is required".to_owned(),
            ));
        }
        if matches!(command, "run" | "rm") && !index.is_some_and(|chosen| chosen >= 1) {
            return Err(ControlError::Control(
                "mission index must be at least 1".to_owned(),
            ));
        }
        if profile.kind == "client" {
            if command == "stop" {
                return self.call(profile, "mission.stop", None);
            }
            if command != "load" {
                return Err(ControlError::Control(
                    "mission lists are server-only; use mission load PATH on a running client"
                        .to_owned(),
                ));
            }
            let mission = match resolve_existing(path.unwrap_or_default()) {
                // Python's `not mission.is_file() or mission.suffix.lower() !=
                // ".miz"`, and the same refusal when the path resolves to
                // nothing at all.
                Some(resolved)
                    if resolved.is_file() && py_suffix(&resolved).eq_ignore_ascii_case(".miz") =>
                {
                    resolved
                }
                _ => return Err(ControlError::Control(CLIENT_MIZ_REQUIRED.to_owned())),
            };
            if !restart {
                if let Ok(Some(loaded)) = self.try_client_in_place(profile, &mission, timeout) {
                    return Ok(loaded);
                }
            }
            self.stop(profile, false, timeout)?;
            let mut launch = profile.clone();
            launch.launch_args.push("--mission".to_owned());
            launch.launch_args.push(mission.display().to_string());
            let mut result = match self.start(&launch)? {
                Value::Object(object) => object,
                other => unreachable!("start returns an object, got {other}"),
            };
            result.insert("mission".to_owned(), json!(mission.display().to_string()));
            result.insert("source".to_owned(), json!("startup"));
            result.insert("method".to_owned(), json!("restart"));
            if let Some(Value::String(text)) = result.get_mut("message") {
                text.push_str(" (method restart)");
            }
            return Ok(Value::Object(result));
        }
        let (state, proc) = self.state(profile)?;
        if state == "in_mission" {
            // `command` is validated, so the verb always exists.
            let verb = live_verb(command).unwrap_or(command);
            return self.call(
                profile,
                &format!("mission.{verb}"),
                live_args(command, path, index).as_ref(),
            );
        }
        if command == "stop" {
            return Ok(pyfmt::object(vec![
                ("profile".to_owned(), json!(profile.name)),
                ("state".to_owned(), json!(state)),
                (
                    "message".to_owned(),
                    json!(format!("no mission running ({state})")),
                ),
            ]));
        }
        if command == "add" {
            let added = serversettings::ensure_mission(profile, path.unwrap_or_default())?;
            return Ok(pyfmt::object(vec![
                ("profile".to_owned(), json!(profile.name)),
                ("index".to_owned(), json!(added)),
                ("state".to_owned(), json!(state)),
                ("source".to_owned(), json!("serverSettings.lua")),
                (
                    "message".to_owned(),
                    json!(format!(
                        "added at index {added} in serverSettings.lua ({state})"
                    )),
                ),
            ]));
        }
        let settings = serversettings::read(profile)?;
        let total = i64::try_from(settings.mission_list.len()).unwrap_or(i64::MAX);
        if command == "list" {
            return Ok(pyfmt::object(vec![
                (
                    "missionList".to_owned(),
                    Value::Array(settings.mission_list.iter().map(|miz| json!(miz)).collect()),
                ),
                (
                    "listStartIndex".to_owned(),
                    json!(settings.list_start_index),
                ),
                ("current".to_owned(), json!(settings.current)),
                ("source".to_owned(), json!("serverSettings.lua")),
                ("state".to_owned(), json!(state)),
            ]));
        }
        let chosen = index.unwrap_or_default();
        if matches!(command, "run" | "rm") && chosen > total {
            return Err(ControlError::Control(format!(
                "index {chosen} out of range (1..{total})"
            )));
        }
        if command == "rm" {
            // Python's `missions[:index - 1] + missions[index:]`.
            let mut missions = settings.mission_list.clone();
            missions.remove(usize::try_from(chosen - 1).unwrap_or_default());
            serversettings::write(profile, Some(&missions), None, None)?;
            return Ok(pyfmt::object(vec![
                ("profile".to_owned(), json!(profile.name)),
                ("index".to_owned(), json!(chosen)),
                ("state".to_owned(), json!(state)),
                ("source".to_owned(), json!("serverSettings.lua")),
                (
                    "message".to_owned(),
                    json!(format!(
                        "removed index {chosen} from serverSettings.lua ({state})"
                    )),
                ),
            ]));
        }
        if command == "next" && settings.mission_list.is_empty() {
            return Err(ControlError::Control("mission list is empty".to_owned()));
        }
        let apply = || -> Result<(), ControlError> {
            let target = match command {
                "load" => serversettings::ensure_mission(profile, path.unwrap_or_default())?,
                // `total` is at least 1 here; Python's `%` floors, so a
                // negative or zero `current` wraps through `rem_euclid`.
                "next" => settings.current.rem_euclid(total) + 1,
                _ => chosen,
            };
            serversettings::write(profile, None, Some(target), Some(target))?;
            Ok(())
        };
        let pid = self.apply_and_boot(profile, state, proc.as_ref(), apply, timeout)?;
        let verb = if state == "idle" {
            "restarting"
        } else {
            "starting"
        };
        let message = format!(
            "{command}: edited serverSettings.lua and {verb} {} (PID {pid}); hook will answer once the mission finishes loading",
            profile.name
        );
        Ok(pyfmt::object(vec![
            ("profile".to_owned(), json!(profile.name)),
            ("pid".to_owned(), json!(pid)),
            ("state".to_owned(), json!(state)),
            ("source".to_owned(), json!("serverSettings.lua")),
            ("action".to_owned(), json!(verb)),
            ("message".to_owned(), json!(message)),
        ]))
    }

    /// Load `mission` with `DCS.startMission` inside the running client.
    ///
    /// A loaded mission is stopped back to the lobby first. `Ok(None)` means
    /// the in-place route did not finish (no process, not at the lobby, the
    /// start call did not return true, the process exited, or `timeout`
    /// elapsed) and the caller relaunches with `--mission`. The caller also
    /// falls back on errors. Hook errors while waiting mean "not ready yet".
    fn try_client_in_place(
        &self,
        profile: &Profile,
        mission: &Path,
        timeout: f64,
    ) -> Result<Option<Value>, ControlError> {
        let Some(proc) = process::find_profile(&*self.host, profile)? else {
            return Ok(None);
        };
        // --mission makes stopMission quit DCS rather than return to the menu.
        // Inspect the actual process, not the profile (load appends launch args).
        if proc.cmdline.split([' ', '\t', '"']).any(|arg| {
            arg.eq_ignore_ascii_case("--mission")
                || arg.to_ascii_lowercase().starts_with("--mission=")
        }) {
            return Ok(None);
        }
        let deadline = self.clock.now() + timeout;
        // A client started a moment ago may still be booting with its hook down. Wait for it to reach the
        // menu or a mission instead of giving up, or the restart fallback adds --mission and every later
        // switch must restart too.
        let live = match self.call(profile, "status", None) {
            Ok(live) => live,
            Err(ControlError::Hook(_)) => {
                if !self.wait_for_client(profile, deadline, |live| {
                    client_at_menu(live) || client_in_sim(live)
                })? {
                    return Ok(None);
                }
                match self.call(profile, "status", None) {
                    Ok(live) => live,
                    Err(ControlError::Hook(_)) => return Ok(None),
                    Err(other) => return Err(other),
                }
            }
            Err(other) => return Err(other),
        };
        if client_in_sim(&live) {
            if self.call(profile, "mission.stop", None).is_err() {
                return Ok(None);
            }
            if !self.wait_for_client(profile, deadline, client_at_menu)? {
                return Ok(None);
            }
        } else if !client_at_menu(&live) {
            return Ok(None);
        }
        let args = pyfmt::object(vec![(
            "path".to_owned(),
            json!(mission.display().to_string()),
        )]);
        let started = match self.call(profile, "mission.start_sp", Some(&args)) {
            Ok(value) => value,
            Err(ControlError::Hook(_)) => return Ok(None),
            Err(other) => return Err(other),
        };
        if started.get("started") != Some(&Value::Bool(true)) {
            return Ok(None);
        }
        let ready = self.wait_for_client(profile, deadline, |live| {
            client_mission_loaded(live, mission)
        })?;
        if !ready {
            return Ok(None);
        }
        let proc = process::find_profile(&*self.host, profile)?;
        let pid = proc.as_ref().map(|proc| proc.pid);
        let path = mission.display().to_string();
        Ok(Some(pyfmt::object(vec![
            ("profile".to_owned(), json!(profile.name)),
            ("pid".to_owned(), json!(pid)),
            ("action".to_owned(), json!("loaded")),
            (
                "message".to_owned(),
                json!(format!(
                    "loaded {path} in {} without restarting (method in_place)",
                    profile.name
                )),
            ),
            ("mission".to_owned(), json!(path)),
            ("source".to_owned(), json!("DCS.startMission")),
            ("method".to_owned(), json!("in_place")),
        ])))
    }

    /// Poll hook `status` until `ready` or `deadline`. A dead process or a
    /// deadline already passed returns `Ok(false)`.
    fn wait_for_client(
        &self,
        profile: &Profile,
        deadline: f64,
        ready: impl Fn(&Value) -> bool,
    ) -> Result<bool, ControlError> {
        loop {
            if self.clock.now() >= deadline {
                return Ok(false);
            }
            if process::find_profile(&*self.host, profile)?.is_none() {
                return Ok(false);
            }
            match self.call(profile, "status", None) {
                Ok(live) if ready(&live) => return Ok(true),
                Ok(_) | Err(ControlError::Hook(_)) => {}
                Err(other) => return Err(other),
            }
            let remaining = deadline - self.clock.now();
            if remaining <= 0.0 {
                return Ok(false);
            }
            self.clock.sleep(remaining.min(1.0));
        }
    }

    /// Python's `_wait_gone`: wait for the selected process to exit against a
    /// monotonic deadline - check the process, then the deadline, then sleep
    /// `min(1.0, remaining)`. Deadlines stay in `f64` arithmetic, because
    /// `stop(timeout = 1e308)` is valid Python and a `Duration` panics on it.
    /// A [`ProcessError`] from discovery propagates.
    fn wait_gone(&self, profile: &Profile, timeout: f64) -> Result<bool, ControlError> {
        let deadline = self.clock.now() + timeout;
        while process::find_profile(&*self.host, profile)?.is_some() {
            let remaining = deadline - self.clock.now();
            if remaining <= 0.0 {
                return Ok(false);
            }
            self.clock.sleep(remaining.min(1.0));
        }
        Ok(true)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::capture::{resolve_py, RunError, ScriptOutput};
    use crate::testutil::temp_dir;
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, VecDeque};
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::sync::Arc;

    /// One recorded hook request.
    #[derive(Debug, Clone, PartialEq)]
    pub(crate) struct HookCall {
        pub(crate) host: String,
        pub(crate) port: u16,
        pub(crate) token: String,
        pub(crate) cmd: String,
        pub(crate) args: Option<Value>,
        pub(crate) timeout: Duration,
    }

    /// A side effect scripted onto one recorded hook call, e.g. appending a
    /// spawn marker to a fixture log in the middle of a poll.
    type HookAction = Box<dyn FnMut()>;

    /// What a scripted hook answered and was asked to do, shared with the test.
    #[derive(Default)]
    pub(crate) struct HookState {
        /// Queued replies, consumed in order.
        pub(crate) replies: RefCell<VecDeque<Result<Value, HookError>>>,
        /// The reply for every call once the queue empties.
        pub(crate) sticky: RefCell<Option<Result<Value, HookError>>>,
        pub(crate) calls: RefCell<Vec<HookCall>>,
        pub(crate) probes: RefCell<Vec<(String, u16)>>,
        /// The timeout of every recorded probe, in order.
        pub(crate) probe_timeouts: RefCell<Vec<Duration>>,
        pub(crate) probe_answer: Cell<bool>,
        /// Actions to run when the hook call with a given 0-based index is
        /// recorded, so a test can grow a fixture log in the middle of a poll.
        pub(crate) actions: RefCell<Vec<(usize, HookAction)>>,
    }

    impl HookState {
        /// Queue one reply.
        pub(crate) fn reply(&self, result: Result<Value, HookError>) {
            self.replies.borrow_mut().push_back(result);
        }

        /// Answer every later call with `value`.
        pub(crate) fn always(&self, value: Value) {
            *self.sticky.borrow_mut() = Some(Ok(value));
        }

        pub(crate) fn calls(&self) -> Vec<HookCall> {
            self.calls.borrow().clone()
        }

        /// Script `action` to run when hook call number `index` (0-based) is
        /// recorded, before its scripted reply is returned. `action` runs after
        /// the call is recorded, and must not call the hook again.
        pub(crate) fn act_on_call(&self, index: usize, action: impl FnMut() + 'static) {
            self.actions.borrow_mut().push((index, Box::new(action)));
        }

        /// Run the action scripted for `index`, if any.
        fn act(&self, index: usize) {
            let position = self
                .actions
                .borrow()
                .iter()
                .position(|(at, _)| *at == index);
            if let Some(position) = position {
                let (_, mut action) = self.actions.borrow_mut().remove(position);
                action();
            }
        }

        fn probe_calls(&self) -> Vec<(String, u16)> {
            self.probes.borrow().clone()
        }

        /// The `timeout` of each recorded probe, in order (Python's
        /// `client.probe` default is 2 s).
        fn probe_timeouts(&self) -> Vec<Duration> {
            self.probe_timeouts.borrow().clone()
        }
    }

    /// A recording hook transport - Python's `patch.object(client, 'call')` -
    /// panicking on a request nothing scripted, so Python's
    /// `call.assert_not_called()` shows up as a test failure.
    struct FakeHook {
        state: Arc<HookState>,
    }

    impl HookClient for FakeHook {
        fn call(
            &self,
            host: &str,
            port: u16,
            token: &str,
            cmd: &str,
            args: Option<&Value>,
            timeout: Duration,
        ) -> Result<Value, HookError> {
            self.state.calls.borrow_mut().push(HookCall {
                host: host.to_owned(),
                port,
                token: token.to_owned(),
                cmd: cmd.to_owned(),
                args: args.cloned(),
                timeout,
            });
            let index = self.state.calls.borrow().len() - 1;
            self.state.act(index);
            if let Some(result) = self.state.replies.borrow_mut().pop_front() {
                return result;
            }
            self.state
                .sticky
                .borrow()
                .clone()
                .unwrap_or_else(|| panic!("unscripted hook call: {cmd}"))
        }

        fn probe(&self, host: &str, port: u16, _token: &str, _timeout: Duration) -> bool {
            self.state.probes.borrow_mut().push((host.to_owned(), port));
            self.state.probe_timeouts.borrow_mut().push(_timeout);
            self.state.probe_answer.get()
        }
    }

    /// What a scripted process host did, shared with the test.
    #[derive(Default)]
    pub(crate) struct HostState {
        /// Scripted CIM listings; `[]` once the queue empties.
        pub(crate) lists: RefCell<VecDeque<String>>,
        list_calls: Cell<usize>,
        kills: RefCell<Vec<(u32, bool)>>,
        pub(crate) spawns: RefCell<Vec<(String, Vec<String>)>>,
        /// The pids [`Host::pid_alive`] reports as running; none by default,
        /// so a lock file naming any pid reads as stale.
        pub(crate) alive: RefCell<Vec<u32>>,
    }

    impl HostState {
        fn kills(&self) -> Vec<(u32, bool)> {
            self.kills.borrow().clone()
        }

        /// Script `pids` as running, so a trial lock read as live or reclaimed.
        pub(crate) fn keep_alive(&self, pids: &[u32]) {
            *self.alive.borrow_mut() = pids.to_vec();
        }

        pub(crate) fn spawns(&self) -> Vec<(String, Vec<String>)> {
            self.spawns.borrow().clone()
        }

        fn list_calls(&self) -> usize {
            self.list_calls.get()
        }
    }

    /// A process host with a queue of process listings. Nothing is spawned or
    /// killed: `spawn` reports a fixed pid, and `kill` only records.
    struct FakeHost {
        state: Arc<HostState>,
    }

    impl Host for FakeHost {
        fn list_processes(&self) -> Result<String, ProcessError> {
            self.state.list_calls.set(self.state.list_calls.get() + 1);
            Ok(self
                .state
                .lists
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| "[]".to_owned()))
        }

        fn spawn(
            &self,
            program: &Path,
            args: &[String],
            _cwd: &Path,
            _creation_flags: u32,
        ) -> io::Result<u32> {
            self.state
                .spawns
                .borrow_mut()
                .push((program.display().to_string(), args.to_vec()));
            Ok(77)
        }

        fn kill(&self, pid: u32, force: bool) -> Result<(), ProcessError> {
            self.state.kills.borrow_mut().push((pid, force));
            Ok(())
        }

        fn pid_alive(&self, pid: u32) -> bool {
            self.state.alive.borrow().contains(&pid)
        }
    }

    /// What a scripted clock did, shared with the test.
    #[derive(Default)]
    pub(crate) struct ClockState {
        now: Cell<f64>,
        sleeps: RefCell<Vec<f64>>,
    }

    impl ClockState {
        pub(crate) fn sleeps(&self) -> Vec<f64> {
            self.sleeps.borrow().clone()
        }

        pub(crate) fn now(&self) -> f64 {
            self.now.get()
        }

        pub(crate) fn advance(&self, seconds: f64) {
            self.now.set(self.now.get() + seconds.max(0.0));
        }
    }

    /// A monotonic clock that `sleep` advances, so a deadline passes in no time
    /// at all (Python patches `time.sleep` and `time.monotonic`).
    struct FakeClock {
        state: Arc<ClockState>,
    }

    impl Clock for FakeClock {
        fn now(&self) -> f64 {
            self.state.now.get()
        }

        fn sleep(&self, seconds: f64) {
            let seconds = seconds.max(0.0);
            self.state.sleeps.borrow_mut().push(seconds);
            self.state.now.set(self.state.now.get() + seconds);
        }
    }

    /// What a scripted capture helper saw, shared with the test.
    #[derive(Default)]
    pub(crate) struct CaptureState {
        calls: Cell<usize>,
        pids: RefCell<Vec<String>>,
        paths: RefCell<Vec<OsString>>,
        focus: RefCell<Vec<bool>>,
    }

    impl CaptureState {
        pub(crate) fn calls(&self) -> usize {
            self.calls.get()
        }

        pub(crate) fn pids(&self) -> Vec<String> {
            self.pids.borrow().clone()
        }

        pub(crate) fn paths(&self) -> Vec<OsString> {
            self.paths.borrow().clone()
        }

        pub(crate) fn focus(&self) -> Vec<bool> {
            self.focus.borrow().clone()
        }
    }

    /// A capture helper that saves a PNG at the destination it finds in the
    /// child environment (the simulated runner of `src/capture.rs`) and records
    /// the routing `control::screenshot` chose.
    struct FakeCapture {
        state: Arc<CaptureState>,
    }

    impl ScriptRunner for FakeCapture {
        fn run(
            &self,
            script: &str,
            env: &BTreeMap<OsString, OsString>,
            _timeout: Duration,
        ) -> Result<ScriptOutput, RunError> {
            self.state.calls.set(self.state.calls.get() + 1);
            let pid = env
                .get(OsStr::new("DCSCTL_CAPTURE_PID"))
                .expect("the pid travels as data");
            let path = env
                .get(OsStr::new("DCSCTL_CAPTURE_PATH"))
                .expect("the destination travels as data");
            let focus = env
                .get(OsStr::new("DCSCTL_CAPTURE_FOCUS"))
                .expect("the focus flag travels as data");
            let text = path.to_string_lossy().into_owned();
            assert!(
                !script.contains(&text),
                "the destination must not reach the command line: {text}"
            );
            self.state
                .pids
                .borrow_mut()
                .push(pid.to_string_lossy().into_owned());
            self.state.paths.borrow_mut().push(path.clone());
            self.state
                .focus
                .borrow_mut()
                .push(focus.to_string_lossy() == "1");
            fs::write(path, b"PNG").expect("write the simulated PNG");
            Ok(ScriptOutput {
                stdout: r#"{"attempts": 2, "width": 16, "height": 16}"#.to_owned(),
                stderr: String::new(),
                code: 0,
            })
        }
    }

    /// A `DcsControl` on scripted seams, with the recording state kept for
    /// assertions.
    pub(crate) struct Rig {
        pub(crate) control: DcsControl,
        pub(crate) hook: Arc<HookState>,
        pub(crate) host: Arc<HostState>,
        pub(crate) clock: Arc<ClockState>,
        pub(crate) capture: Arc<CaptureState>,
    }

    impl Rig {
        /// A rig whose process host returns `lists` in order and then no
        /// processes, whose hook refuses every unscripted request, and whose
        /// capture helper records one call.
        pub(crate) fn new(config: Config, lists: Vec<String>) -> Rig {
            let hook = Arc::<HookState>::default();
            let host = Arc::<HostState>::default();
            *host.lists.borrow_mut() = lists.into();
            let clock = Arc::<ClockState>::default();
            let capture = Arc::<CaptureState>::default();
            let control = DcsControl::with_seams(
                config,
                Box::new(FakeHook {
                    state: Arc::clone(&hook),
                }),
                Box::new(FakeClock {
                    state: Arc::clone(&clock),
                }),
                Box::new(FakeHost {
                    state: Arc::clone(&host),
                }),
                Box::new(FakeCapture {
                    state: Arc::clone(&capture),
                }),
            );
            Rig {
                control,
                hook,
                host,
                clock,
                capture,
            }
        }
    }

    /// A path in TOML string syntax: separators forward, so nothing needs
    /// escaping.
    pub(crate) fn slashes(path: &Path) -> String {
        path.display().to_string().replace('\\', "/")
    }

    /// The `tests/test_control.py` `setUp` config: a `server` and a `client`
    /// profile behind one shared hook token. `install` and `saved_games` point
    /// inside `dir`, and both `bin/DCS_server.exe` and the client's `DCS.exe`
    /// are created there, so `process::start` reaches the fake spawn and
    /// harness paths stay inside the temp dir.
    pub(crate) fn fixture(dir: &Path) -> Config {
        let install = dir.join("install");
        let bin = install.join("bin");
        fs::create_dir_all(&bin).expect("create the fixture install tree");
        fs::write(bin.join("DCS_server.exe"), b"DCS").expect("create the fixture exe");
        let client_dir = dir.join("client");
        fs::create_dir_all(&client_dir).expect("create the fixture client dir");
        fs::write(client_dir.join("DCS.exe"), b"DCS").expect("create the fixture client exe");
        let source = format!(
            r#"
default_profile = "server"

[dcs]
install = "{install}"
saved_games = "{saved}"
launch_args = ["--norender"]

[hook]
token = "secret-test-token"

[profiles.server]
writedir = "DCS.Test"

[profiles.client]
kind = "client"
writedir = "DCS"
exe = "{client_exe}"
"#,
            install = slashes(&install),
            saved = slashes(dir),
            client_exe = slashes(&dir.join("client/DCS.exe")),
        );
        Config::from_value(&toml::from_str(&source).expect("fixture TOML parses"))
    }

    /// One CIM row reporting `profile` running as PID 42, so `find_profile`
    /// matches it.
    pub(crate) fn running_row(profile: &Profile) -> String {
        let exe = profile.exe.display().to_string();
        let name = if profile.kind == "client" {
            "DCS.exe"
        } else {
            "DCS_server.exe"
        };
        pyfmt::dumps(&pyfmt::object(vec![
            ("ProcessId".to_owned(), json!(42)),
            ("Name".to_owned(), json!(name)),
            ("ExecutablePath".to_owned(), json!(exe)),
            (
                "CommandLine".to_owned(),
                json!(format!("\"{exe}\" -w {}", profile.writedir)),
            ),
        ]))
    }

    /// A listing with `profile` running.
    fn running(profile: &Profile) -> String {
        running_row(profile)
    }

    /// A listing with no DCS process running.
    pub(crate) fn gone() -> String {
        "[]".to_owned()
    }

    /// The fixture profile's `Config/serverSettings.lua`.
    pub(crate) fn settings_file(profile: &Profile) -> PathBuf {
        profile
            .writedir_path
            .join("Config")
            .join("serverSettings.lua")
    }

    /// The `.lua.dcsctl.bak` `serversettings::write` makes before each write.
    pub(crate) fn backup_file(profile: &Profile) -> PathBuf {
        settings_file(profile).with_file_name("serverSettings.lua.dcsctl.bak")
    }

    /// A `serverSettings.lua` text with a `missionList` of `missions`,
    /// `listStartIndex`, and `current` (the shape the fixture profiles use).
    fn settings_text(missions: &[&str], list_start_index: i64, current: i64) -> String {
        let mut text = String::from("cfg = {\r\n\t[\"missionList\"] = {\r\n");
        for (position, miz) in missions.iter().enumerate() {
            text.push_str(&format!("\t\t[{}] = \"{miz}\",\r\n", position + 1));
        }
        text.push_str("\t},\r\n");
        text.push_str(&format!(
            "\t[\"listStartIndex\"] = {list_start_index},\r\n\t[\"current\"] = {current},\r\n"
        ));
        text.push_str("\t[\"autoStart\"] = false,\r\n}\r\n");
        text
    }

    /// Write `settings_text` as the fixture profile's settings file, so the
    /// offline mission verbs read real bytes (Python patches `serversettings`).
    pub(crate) fn write_settings(
        profile: &Profile,
        missions: &[&str],
        list_start_index: i64,
        current: i64,
    ) {
        let path = settings_file(profile);
        fs::create_dir_all(path.parent().expect("a Config parent")).expect("create the Config dir");
        fs::write(&path, settings_text(missions, list_start_index, current))
            .expect("write serverSettings.lua");
    }

    /// The settings text on disk, as `serversettings::write` left it.
    pub(crate) fn settings_bytes(profile: &Profile) -> Vec<u8> {
        fs::read(settings_file(profile)).expect("read serverSettings.lua")
    }

    /// The three fields, read back through the real `serversettings`.
    fn read_settings(profile: &Profile) -> serversettings::ServerSettings {
        serversettings::read(profile).expect("read serverSettings.lua")
    }

    /// Python's `str(Path.resolve())` for `path`, the way `mission` resolves it.
    fn resolved(path: &Path) -> String {
        strip_verbatim(&fs::canonicalize(path).expect("canonicalize the fixture path"))
            .display()
            .to_string()
    }

    /// A pose with `position` and the direction vector under `key` (`"target"`
    /// or `"forward"`).
    fn set_pose(position: Value, key: &str, direction: Value) -> CameraArgs {
        CameraArgs {
            position: Some(position),
            target: (key == "target").then_some(direction.clone()),
            forward: (key == "forward").then_some(direction),
            ..CameraArgs::default()
        }
    }

    /// `valid` with one field set to `value`, mirroring Python's
    /// `{**valid, name: value}`.
    fn with_pose(valid: &CameraArgs, field: &str, value: Value) -> CameraArgs {
        let mut pose = valid.clone();
        match field {
            "position" => pose.position = Some(value),
            "target" => pose.target = Some(value),
            "forward" => pose.forward = Some(value),
            "zoom" => pose.zoom = Some(value),
            "zoom_steps" => pose.zoom_steps = Some(value),
            other => panic!("unknown camera argument {other}"),
        }
        pose
    }

    /// `"{name} must contain finite x, y and z numbers"`.
    fn finite(name: &str) -> String {
        format!("{name} must contain finite x, y and z numbers")
    }

    /// The keys of a JSON object, in order.
    pub(crate) fn keys(value: &Value) -> Vec<String> {
        value
            .as_object()
            .expect("an object")
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn test_status_stopped_and_unreachable_hook() {
        let tmp = temp_dir("control-status");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");

        // Stopped: `state` is "stopped", and the hook is not contacted.
        let rig = Rig::new(config.clone(), vec![gone()]);
        let status = rig.control.status(&server).expect("status");
        assert_eq!(status["state"], json!("stopped"));
        assert_eq!(status["running"], json!(false));
        assert_eq!(status["pid"], Value::Null);
        assert!(
            rig.hook.calls().is_empty(),
            "a stopped profile is not probed"
        );
        assert!(
            rig.hook.probe_calls().is_empty(),
            "status reads the hook, it does not probe"
        );

        // Running with an unreachable hook: `state` is "idle", pid kept, and
        // Python has no `live` key at all.
        let rig = Rig::new(config.clone(), vec![running(&server)]);
        rig.hook.reply(Err(HookError::Unreachable {
            host: server.host.clone(),
            port: server.port,
            reason: "offline".to_owned(),
        }));
        let status = rig.control.status(&server).expect("status");
        assert_eq!(status["state"], json!("idle"));
        assert_eq!(status["pid"], json!(42));
        assert_eq!(status["running"], json!(true));
        assert!(
            status.get("live").is_none(),
            "Python adds `live` only on the success path"
        );
        assert_eq!(
            status["hook"],
            json!(format!(
                "unreachable (no response from hook at {}:{} (offline). \
                 Is this DCS profile running with the hook installed?)",
                server.host, server.port
            ))
        );
        assert_eq!(rig.hook.calls().len(), 1, "one status read");
    }

    #[test]
    fn test_status_keeps_key_order_and_live_state() {
        let tmp = temp_dir("control-status-order");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![running(&server)]);
        rig.hook
            .always(json!({"state": "in_mission", "paused": false}));
        let status = rig.control.status(&server).expect("status");
        assert_eq!(
            keys(&status),
            ["profile", "kind", "writedir", "running", "pid", "state", "live", "hook"],
            "`state` keeps its position; `live` and `hook` follow it"
        );
        assert_eq!(status["state"], json!("in_mission"));
        assert_eq!(status["hook"], json!("reachable"));
        assert_eq!(status["live"]["paused"], json!(false));
        let call = &rig.hook.calls()[0];
        assert_eq!(call.cmd, "status");
        assert_eq!(
            call.args, None,
            "`self.call` sends no args, so the wire gets an empty object"
        );
        assert_eq!(call.timeout, client::DEFAULT_TIMEOUT);
    }

    #[test]
    fn test_status_state_defaults_to_reachable() {
        let tmp = temp_dir("control-state-default");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");

        // No `state` key: "reachable".
        let rig = Rig::new(config.clone(), vec![running(&server)]);
        rig.hook.always(json!({"paused": false}));
        assert_eq!(
            rig.control.status(&server).expect("status")["state"],
            json!("reachable")
        );

        // A non-string `state` passes through, as Python's `.get` allows.
        let rig = Rig::new(config.clone(), vec![running(&server)]);
        rig.hook.always(json!({"state": 7}));
        assert_eq!(
            rig.control.status(&server).expect("status")["state"],
            json!(7)
        );

        // A non-object `live`: Python raises `AttributeError` on `live.get`,
        // Rust reports "reachable" (documented deviation).
        let rig = Rig::new(config, vec![running(&server)]);
        rig.hook.always(json!("pong"));
        let status = rig.control.status(&server).expect("status");
        assert_eq!(status["state"], json!("reachable"));
        assert_eq!(status["live"], json!("pong"));
    }

    #[test]
    fn test_profiles_omit_tokens() {
        let tmp = temp_dir("control-profiles");
        let config = fixture(&tmp.0);
        let rig = Rig::new(config.clone(), vec![]);
        let rows = rig.control.profiles().expect("profiles");
        let wire = pyfmt::dumps(&json!(rows));
        assert!(!wire.contains("secret-test-token"), "{wire}");

        let mut names: Vec<&str> = rows
            .iter()
            .map(|row| row["name"].as_str().expect("a name"))
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["client", "server"]);
        assert_eq!(
            keys(&rows[0]),
            ["name", "kind", "exe", "writedir", "port", "default"]
        );
        for row in &rows {
            let name = row["name"].as_str().expect("a name");
            let profile = config.profile(Some(name)).expect("profile");
            assert_eq!(row["kind"], json!(profile.kind));
            assert_eq!(row["writedir"], json!(profile.writedir));
            assert_eq!(row["port"], json!(profile.port));
            assert_eq!(
                row["exe"],
                json!(profile.exe.display().to_string()),
                "the exe is a string, as Python's `str(profile.exe)` gives"
            );
            assert_eq!(
                row["default"],
                json!(name == config.default_profile),
                "only the default profile is flagged"
            );
        }
    }

    #[test]
    fn test_processes_reports_host_rows() {
        let tmp = temp_dir("control-processes");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let client = config.profile(Some("client")).expect("client profile");
        let listing = format!("[{}, {}]", running_row(&server), running_row(&client));
        let rig = Rig::new(config.clone(), vec![listing]);
        let rows = rig.control.processes().expect("processes");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            keys(&rows[0]),
            ["pid", "kind", "writedir", "exe", "cmdline"]
        );
        assert_eq!(rows[0]["pid"], json!(42));
        assert_eq!(rows[0]["kind"], json!("server"));
        assert_eq!(rows[0]["writedir"], json!("DCS.Test"));
        assert_eq!(rows[0]["exe"], json!(server.exe.display().to_string()));
        assert_eq!(rows[1]["kind"], json!("client"));
        assert_eq!(rows[1]["writedir"], json!("DCS"));
        assert!(rows[0]["cmdline"]
            .as_str()
            .expect("a command line")
            .contains("-w DCS.Test"));

        // A row with no `-w` on the command line reports no writedir at all,
        // which Python spells `None`.
        let bare = pyfmt::dumps(&pyfmt::object(vec![
            ("ProcessId".to_owned(), json!(9)),
            ("Name".to_owned(), json!("DCS_server.exe")),
            (
                "ExecutablePath".to_owned(),
                json!("C:/server/bin/DCS_server.exe"),
            ),
            ("CommandLine".to_owned(), json!("")),
        ]));
        let rig = Rig::new(config, vec![format!("[{bare}]")]);
        let rows = rig.control.processes().expect("processes");
        assert_eq!(rows[0]["writedir"], Value::Null);
    }

    #[test]
    fn test_graceful_stop_and_forced_fallback_wait_for_exit() {
        let tmp = temp_dir("control-stop");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");

        // Graceful: `shutdown` is answered and the process exits.
        let rig = Rig::new(config.clone(), vec![running(&server), gone()]);
        rig.hook.always(json!({"requested": true}));
        let result = rig
            .control
            .stop(&server, false, DEFAULT_TIMEOUT)
            .expect("stop");
        assert_eq!(keys(&result), ["profile", "pid", "action", "message"]);
        assert_eq!(result["action"], json!("stopped"));
        assert_eq!(result["pid"], json!(42));
        assert_eq!(result["message"], json!("server shut down gracefully"));
        let calls = rig.hook.calls();
        assert_eq!(calls.len(), 1, "exactly one shutdown request");
        assert_eq!(calls[0].cmd, "shutdown");
        assert_eq!(
            calls[0].args, None,
            "`shutdown` sends no args, so `payload` writes an empty object"
        );
        assert!(
            rig.host.kills().is_empty(),
            "a graceful exit never reaches taskkill"
        );

        // Forced fallback: the hook does not answer, so the kill path runs.
        let rig = Rig::new(config.clone(), vec![running(&server), gone()]);
        rig.hook.reply(Err(HookError::Unreachable {
            host: server.host.clone(),
            port: server.port,
            reason: "offline".to_owned(),
        }));
        let result = rig
            .control
            .stop(&server, false, DEFAULT_TIMEOUT)
            .expect("stop after an unreachable hook");
        assert_eq!(result["action"], json!("killed"));
        assert_eq!(result["message"], json!("server killed (PID 42)"));
        assert_eq!(rig.host.kills(), vec![(42, true)], "one forced kill");
        assert_eq!(
            rig.hook.calls().len(),
            1,
            "the failed shutdown is not retried, and the kill needs no second wait"
        );

        // `force` skips the graceful request entirely.
        let rig = Rig::new(config.clone(), vec![running(&server), gone()]);
        let result = rig
            .control
            .stop(&server, true, DEFAULT_TIMEOUT)
            .expect("forced stop");
        assert_eq!(result["action"], json!("killed"));
        assert!(rig.hook.calls().is_empty(), "force sends no shutdown");
        assert_eq!(rig.host.kills(), vec![(42, true)]);

        // Not running: the early return, with no hook contact and no kill.
        let rig = Rig::new(config, vec![gone()]);
        let result = rig
            .control
            .stop(&server, false, DEFAULT_TIMEOUT)
            .expect("already stopped");
        assert_eq!(keys(&result), ["profile", "action", "message"]);
        assert_eq!(result["action"], json!("already_stopped"));
        assert_eq!(result["message"], json!("server is not running"));
        assert!(rig.hook.calls().is_empty());
        assert!(rig.host.kills().is_empty());
    }

    #[test]
    fn test_stop_graceful_timeout_still_kills() {
        // Python's tests patch `_wait_gone` to succeed; this path is the
        // timeout, scripted through the process listing and the fake clock.
        let tmp = temp_dir("control-stop-timeout");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let lists = vec![
            running(&server),
            running(&server),
            running(&server),
            running(&server),
            gone(),
        ];
        let rig = Rig::new(config, lists);
        rig.hook.always(json!({"requested": true}));
        let result = rig.control.stop(&server, false, 2.0).expect("stop");
        assert_eq!(result["action"], json!("killed"));
        assert_eq!(result["message"], json!("server killed (PID 42)"));
        assert_eq!(rig.host.kills(), vec![(42, true)], "the kill ran");
        assert_eq!(
            rig.clock.sleeps(),
            vec![1.0, 1.0],
            "the graceful wait polls to its deadline, and the exit needs no poll"
        );
        assert_eq!(rig.clock.now(), 2.0, "the kill's wait returned at once");
        assert_eq!(rig.hook.calls().len(), 1);
    }

    #[test]
    fn test_stop_reports_dcs_did_not_exit_when_the_kill_times_out() {
        let tmp = temp_dir("control-stop-stuck");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        // One listing per lookup, so the process is always there.
        let rig = Rig::new(config, vec![running(&server); 7]);
        rig.hook.always(json!({"requested": true}));
        let error = rig
            .control
            .stop(&server, false, 2.0)
            .expect_err("a stuck process must fail");
        assert_eq!(error.to_string(), "DCS did not exit in time");
        assert_eq!(rig.host.kills(), vec![(42, true)], "the kill was attempted");
        assert_eq!(
            rig.clock.sleeps(),
            vec![1.0; 4],
            "both waits ran to their deadlines"
        );
    }

    #[test]
    fn test_restart_never_starts_after_failed_exit() {
        let tmp = temp_dir("control-restart-fail");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        // One listing per lookup: running for the stop, and for every poll of
        // the kill's wait, so the exit times out.
        let rig = Rig::new(config, vec![running(&server); 4]);
        let error = rig
            .control
            .restart(&server, true, 2.0)
            .expect_err("a failed exit must abort");
        assert_eq!(error.to_string(), "DCS did not exit in time");
        assert_eq!(rig.host.kills(), vec![(42, true)]);
        assert!(
            rig.host.spawns().is_empty(),
            "no relaunch after a failed exit"
        );
    }

    #[test]
    fn test_restart_keeps_started_keys_and_appends_stop() {
        let tmp = temp_dir("control-restart");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![gone()]);
        let result = rig.control.restart(&server, false, 1.0).expect("restart");
        assert_eq!(
            keys(&result),
            ["profile", "pid", "action", "message", "stop"],
            "`action` keeps its place in `started`; `stop` is added last"
        );
        assert_eq!(result["profile"], json!("server"));
        assert_eq!(result["pid"], json!(77));
        assert_eq!(result["action"], json!("restarted"));
        assert_eq!(
            result["message"],
            json!("started server (DCS.Test) as PID 77")
        );
        assert_eq!(result["stop"]["action"], json!("already_stopped"));
        let spawns = rig.host.spawns();
        assert_eq!(spawns.len(), 1, "one launch");
        assert_eq!(spawns[0].1, ["--norender", "-w", "DCS.Test"]);
    }

    #[test]
    fn test_start_reports_pid_and_message() {
        let tmp = temp_dir("control-start");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config.clone(), vec![gone()]);
        let result = rig.control.start(&server).expect("start");
        assert_eq!(
            keys(&result),
            ["profile", "pid", "action", "message"],
            "Python's dict order, as `cli` prints `message`"
        );
        assert_eq!(result["action"], json!("started"));
        assert_eq!(result["pid"], json!(77));
        assert_eq!(
            result["message"],
            json!("started server (DCS.Test) as PID 77")
        );

        // Already running: the process host's refusal propagates.
        let rig = Rig::new(config, vec![running(&server)]);
        let error = rig.control.start(&server).expect_err("must refuse");
        assert_eq!(
            error.to_string(),
            "server for server (DCS.Test) already running as PID 42"
        );
        assert!(rig.host.spawns().is_empty());
    }

    #[test]
    fn test_stop_with_invalid_timeout_has_no_effects() {
        // Python's `test_invalid_indices_paths_and_timeouts_have_no_effects`
        // (`stop` with NaN): nothing is looked up, nothing is sent.
        let tmp = temp_dir("control-timeouts");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config.clone(), vec![running(&server)]);
        for timeout in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
            let error = rig
                .control
                .stop(&server, false, timeout)
                .expect_err("must refuse");
            assert_eq!(
                error.to_string(),
                "timeout must be a finite positive number of seconds"
            );
        }
        assert_eq!(
            rig.host.list_calls(),
            0,
            "no process lookup before the timeout check"
        );
        assert!(rig.hook.calls().is_empty());

        // A huge finite timeout is valid Python; keeping deadlines in `f64`
        // arithmetic avoids the `Duration` panic.
        let rig = Rig::new(config, vec![gone()]);
        let result = rig
            .control
            .stop(&server, false, 1e308)
            .expect("a huge timeout is accepted");
        assert_eq!(result["action"], json!("already_stopped"));
    }

    #[test]
    fn test_system_clock_reads_and_sleeps_safely() {
        let clock = SystemClock;
        let now = clock.now();
        assert!(now.is_finite() && now >= 0.0, "a monotonic reading");
        clock.sleep(0.0);
        assert!(clock.now() >= now, "the clock only moves forward");
        clock.sleep(0.001);
        for seconds in [
            f64::NAN,
            f64::INFINITY,
            -1.0,
            0.0,
            1e308,
            f64::MAX,
            f64::MIN,
        ] {
            assert!(
                sleep_interval(seconds).as_secs() <= 3600,
                "{seconds} must not hang"
            );
        }
        assert_eq!(sleep_interval(0.25), Duration::from_millis(250));
        assert_eq!(sleep_interval(1e308), Duration::from_secs(3600));
    }

    #[test]
    fn test_kick_rejects_a_client_profile() {
        // The kick part of Python's `test_client_lists_and_kicks_rejected`.
        let tmp = temp_dir("control-kick");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        let error = rig
            .control
            .kick(&client, 1, "reason")
            .expect_err("a client has no player list");
        assert_eq!(error.to_string(), "kick requires a server profile");
        assert!(
            rig.hook.calls().is_empty(),
            "a rejected kick sends no hook request"
        );
    }

    #[test]
    fn test_kick_routes_a_server_profile() {
        let tmp = temp_dir("control-kick-server");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({"kicked": true}));
        let result = rig.control.kick(&server, 7, "later").expect("kick");
        assert_eq!(result, json!({"kicked": true}));
        let call = &rig.hook.calls()[0];
        assert_eq!(call.cmd, "players.kick");
        assert_eq!(
            pyfmt::dumps(call.args.as_ref().expect("args")),
            r#"{"id": 7, "message": "later"}"#
        );
    }

    #[test]
    fn test_force_slot_validation_precedes_hook_calls() {
        // The two `force_slot` cases of Python's
        // `test_harness_profile_validation_precedes_hook_calls`, plus the
        // remaining refusals and the order the checks run in.
        let tmp = temp_dir("control-force-slot");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        let side_message = "side must be 0..2 and slot must be a string ID";
        let player_message = "player must be a numeric ID or an exact nonempty name";
        let cases = [
            (
                &client,
                json!(2),
                json!("101"),
                json!(2),
                "force slot requires a server profile",
            ),
            // A client profile is refused even with every argument invalid.
            (
                &client,
                json!(true),
                json!(101),
                json!(5),
                "force slot requires a server profile",
            ),
            (&server, json!(2), json!("101"), json!(3), side_message),
            // `type(x) is int` refuses a float, a bool, and a string.
            (&server, json!(2), json!("101"), json!(2.0), side_message),
            (&server, json!(2), json!("101"), json!(true), side_message),
            (&server, json!(2), json!("101"), json!("2"), side_message),
            (&server, json!(2), json!(101), json!(2), side_message),
            // The slot and side check runs before the player check.
            (&server, json!(true), json!("101"), json!(5), side_message),
            (&server, json!(true), json!("101"), json!(2), player_message),
            (&server, json!(1.0), json!("101"), json!(2), player_message),
            (&server, json!(""), json!("101"), json!(2), player_message),
            (&server, json!(null), json!("101"), json!(2), player_message),
            (&server, json!([]), json!("101"), json!(2), player_message),
        ];
        for (profile, player, slot, side, message) in cases {
            let error = rig
                .control
                .force_slot(profile, &player, &slot, &side)
                .expect_err(message);
            assert_eq!(error.to_string(), message);
        }
        assert!(
            rig.hook.calls().is_empty(),
            "no hook request is sent for a refused force_slot"
        );
    }

    #[test]
    fn test_force_slot_forwards_player_slot_side() {
        let tmp = temp_dir("control-force-slot-ok");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({"forced": true}));
        for (player, slot, side) in [
            (json!(2), json!("101"), json!(2)),
            (json!("Pilot"), json!("201"), json!(0)),
            (json!(0), json!("101"), json!(1)),
            // Python checks `isinstance(slot, str)`, so an empty slot is forwarded.
            (json!(2), json!(""), json!(2)),
            (json!(18446744073709551615_u64), json!("101"), json!(2)),
        ] {
            rig.control
                .force_slot(&server, &player, &slot, &side)
                .expect("force_slot");
        }
        let calls = rig.hook.calls();
        assert_eq!(calls.len(), 5);
        let sent: Vec<String> = calls
            .iter()
            .map(|call| pyfmt::dumps(call.args.as_ref().expect("args")))
            .collect();
        assert_eq!(
            sent,
            [
                r#"{"player": 2, "slot": "101", "side": 2}"#,
                r#"{"player": "Pilot", "slot": "201", "side": 0}"#,
                r#"{"player": 0, "slot": "101", "side": 1}"#,
                r#"{"player": 2, "slot": "", "side": 2}"#,
                r#"{"player": 18446744073709551615, "slot": "101", "side": 2}"#,
            ],
            "the values reach the wire exactly as given, in Python's key order"
        );
    }

    #[test]
    fn test_hooks_install_and_restore_require_stopped_process() {
        // The `hooks_install` part of Python's
        // `test_temporary_file_changes_require_stopped_process`, plus
        // `hooks_restore`, which no Python test covers.
        let tmp = temp_dir("control-hooks");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![running(&server); 2]);
        let files = vec![(
            "Scripts/Hooks/test.lua".to_owned(),
            tmp.0.join("source.lua").display().to_string(),
        )];
        let operations = [
            (rig.control.hooks_install(&server, &files), "hooks_install"),
            (rig.control.hooks_restore(&server), "hooks_restore"),
        ];
        for (operation, label) in operations {
            let error = operation.expect_err(label);
            assert_eq!(
                error.to_string(),
                "stop this profile before changing or restoring test files"
            );
        }
        assert!(
            !tmp.0.join("DCS.Test/.dcsctl-harness").exists(),
            "no snapshot was taken"
        );
        assert_eq!(
            rig.host.list_calls(),
            2,
            "one process check per operation, before any harness work"
        );
    }

    #[test]
    fn test_hooks_restore_reports_a_missing_snapshot() {
        let tmp = temp_dir("control-hooks-restore");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![gone()]);
        let error = rig
            .control
            .hooks_restore(&server)
            .expect_err("nothing is snapshotted");
        assert_eq!(error.to_string(), "no hooks snapshot to restore");
        assert!(
            !tmp.0.join("DCS.Test/.dcsctl-harness").exists(),
            "restore reads the snapshot directory, it does not create it"
        );
    }

    #[test]
    fn test_stopped_checks_propagate_process_errors() {
        // The propagation the brief calls out for `_require_stopped` and
        // `_wait_gone`: an uncertain target is a `ProcessError`, not a refusal.
        let tmp = temp_dir("control-hooks-error");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let row = pyfmt::dumps(&pyfmt::object(vec![
            ("ProcessId".to_owned(), json!(42)),
            ("Name".to_owned(), json!("DCS_server.exe")),
            ("ExecutablePath".to_owned(), Value::Null),
            ("CommandLine".to_owned(), json!("-w DCS.Test")),
        ]));
        // One listing per lookup: the three stopped checks and `status`.
        let rig = Rig::new(config.clone(), vec![row.clone(); 4]);
        let files = vec![(
            "Scripts/Hooks/test.lua".to_owned(),
            "missing.lua".to_owned(),
        )];
        let message =
            "cannot verify executable path for profile server; refusing an uncertain target";
        for (operation, label) in [
            (rig.control.hooks_install(&server, &files), "hooks_install"),
            (rig.control.hooks_restore(&server), "hooks_restore"),
            (
                rig.control.stop(&server, false, DEFAULT_TIMEOUT),
                "stop (the lookup before the shutdown)",
            ),
            (rig.control.status(&server), "status"),
        ] {
            assert_eq!(operation.expect_err(label).to_string(), message);
        }

        // The same propagation inside `_wait_gone`: the shutdown is answered,
        // then the listing turns into an uncertain target.
        let rig = Rig::new(config.clone(), vec![running(&server), row.clone()]);
        rig.hook.always(json!({"requested": true}));
        assert_eq!(
            rig.control
                .stop(&server, false, DEFAULT_TIMEOUT)
                .expect_err("the kill's wait must propagate")
                .to_string(),
            message
        );
        assert_eq!(rig.hook.calls().len(), 1);

        // `screenshot` propagates it too, and captures nothing.
        let rig = Rig::new(config, vec![row]);
        assert_eq!(
            rig.control
                .screenshot(&server, "shot.png", false)
                .expect_err("an uncertain target")
                .to_string(),
            message
        );
        assert_eq!(rig.capture.calls(), 0);
    }

    #[test]
    fn test_screenshot_routes_focus_and_selected_pid_to_one_capture() {
        let tmp = temp_dir("control-screenshot");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        for focus in [false, true] {
            let rig = Rig::new(config.clone(), vec![running(&client)]);
            let path = tmp.0.join(format!(
                "shot-{}.png",
                if focus { "focused" } else { "plain" }
            ));
            let result = rig
                .control
                .screenshot_with(
                    &client,
                    path.to_str().expect("utf-8 path"),
                    focus,
                    "desktop",
                    false,
                )
                .expect("capture");
            assert_eq!(rig.capture.calls(), 1, "one capture per request");
            assert_eq!(rig.capture.pids(), vec!["42"], "the selected pid");
            assert_eq!(rig.capture.focus(), vec![focus]);
            assert_eq!(
                rig.capture.paths(),
                vec![resolve_py(&path).as_os_str().to_os_string()],
                "the destination reaches the helper as data"
            );
            assert_eq!(result["attempts"], json!(2));
            assert_eq!(result["pid"], json!(42));
            assert_eq!(fs::read(&path).expect("the simulated PNG"), b"PNG");
        }

        // Not running: the helper never runs, and the path is untouched.
        let rig = Rig::new(config, vec![gone()]);
        let error = rig
            .control
            .screenshot(&client, "test.png", true)
            .expect_err("must refuse");
        assert_eq!(error.to_string(), "profile is not running");
        assert_eq!(rig.capture.calls(), 0);
        assert!(!tmp.0.join("test.png").exists());
    }

    #[test]
    fn test_camera_routes_selected_client_and_pose() {
        let tmp = temp_dir("control-camera-routes");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({"fixture": true}));
        let position = json!({"x": 100, "y": 50, "z": 200});
        let direction = json!({"x": 1, "y": 0, "z": 0});
        for key in ["target", "forward"] {
            let pose = set_pose(position.clone(), key, direction.clone());
            let result = rig.control.camera(&client, "set", &pose).expect("set");
            assert_eq!(result, json!({"fixture": true}));
            let expected = pyfmt::object(vec![
                ("position".to_owned(), position.clone()),
                (key.to_owned(), direction.clone()),
            ]);
            let calls = rig.hook.calls();
            let call = calls.last().expect("one call per pose");
            assert_eq!(
                *call,
                HookCall {
                    host: client.host.clone(),
                    port: client.port,
                    token: client.token.clone(),
                    cmd: "camera.set".to_owned(),
                    args: Some(expected.clone()),
                    timeout: client::DEFAULT_TIMEOUT,
                }
            );
            assert_eq!(
                pyfmt::dumps(&expected),
                format!(
                    "{{\"position\": {{\"x\": 100, \"y\": 50, \"z\": 200}}, \
                     \"{key}\": {{\"x\": 1, \"y\": 0, \"z\": 0}}}}"
                ),
                "`100` reaches the wire as an integer, not `100.0`"
            );
        }

        for action in ["get", "release"] {
            rig.control
                .camera(&client, action, &CameraArgs::default())
                .expect("camera read/release");
            let call = rig.hook.calls().pop().expect("a call");
            assert_eq!(call.cmd, format!("camera.{action}"));
            assert_eq!(
                call.args,
                Some(json!({})),
                "`get`/`release` pass an empty dict, not Python's `None`"
            );
            assert_eq!(call.timeout, client::DEFAULT_TIMEOUT);
        }
    }

    #[test]
    fn test_camera_rejects_invalid_arguments_before_hook_calls() {
        let tmp = temp_dir("control-camera-invalid");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![]);
        let position = json!({"x": 0, "y": 0, "z": 0});
        let forward = json!({"x": 1, "y": 0, "z": 0});
        let valid = set_pose(position.clone(), "forward", forward.clone());
        let provide = "provide exactly one of target or forward";
        let direction = "look direction must be nonzero and not straight up/down";
        let mut cases = vec![
            (CameraArgs::default(), provide.to_owned()),
            (
                CameraArgs {
                    position: Some(position.clone()),
                    ..CameraArgs::default()
                },
                provide.to_owned(),
            ),
            (
                with_pose(&valid, "target", forward.clone()),
                provide.to_owned(),
            ),
            (
                with_pose(&valid, "position", Value::Null),
                finite("position"),
            ),
            (
                with_pose(&valid, "position", json!([1, 2, 3])),
                finite("position"),
            ),
            // `x`, `y` and `z` must be exactly the keys.
            (
                with_pose(&valid, "position", json!({"x": 0, "y": 0})),
                finite("position"),
            ),
            (
                with_pose(&valid, "position", json!({"x": 0, "y": 0, "z": 0, "w": 1})),
                finite("position"),
            ),
            (
                set_pose(position.clone(), "target", json!({"x": 0, "y": 0})),
                finite("target"),
            ),
            (
                with_pose(&valid, "forward", json!({"x": 0, "y": 0, "z": 0})),
                direction.to_owned(),
            ),
            (
                with_pose(&valid, "forward", json!({"x": 0, "y": -1, "z": 0})),
                direction.to_owned(),
            ),
            (
                set_pose(position.clone(), "target", position.clone()),
                direction.to_owned(),
            ),
            (
                set_pose(position.clone(), "target", json!({"x": 0, "y": 1, "z": 0})),
                direction.to_owned(),
            ),
            // Float subtraction overflows to infinity, which is refused.
            (
                set_pose(
                    json!({"x": -1e308, "y": 0.0, "z": 0.0}),
                    "target",
                    json!({"x": 1e308, "y": 0.0, "z": 0.0}),
                ),
                direction.to_owned(),
            ),
        ];
        // Python's `for value in (nan, inf, -inf, True, '1', None)` inside a
        // vector: `serde_json` spells the non-finite ones as `null`, which the
        // same check refuses.
        for value in [
            json!(f64::NAN),
            json!(f64::INFINITY),
            json!(f64::NEG_INFINITY),
            json!(true),
            json!("1"),
            Value::Null,
        ] {
            cases.push((
                with_pose(
                    &valid,
                    "forward",
                    json!({"x": value.clone(), "y": 0, "z": 0}),
                ),
                finite("forward"),
            ));
            cases.push((
                with_pose(&valid, "position", json!({"x": 0, "y": value, "z": 0})),
                finite("position"),
            ));
        }
        // `zoom` is refused for every value Python tried. Its `nan`/`inf` cases
        // cannot be sent through `serde_json`, so they are not ported.
        for zoom in [json!(0), json!(-1.01), json!(1.01), json!(true), json!("0")] {
            cases.push((
                with_pose(&valid, "zoom", zoom),
                "zoom is unsupported; use zoom_steps".to_owned(),
            ));
        }
        // Likewise `zoom_steps`' `nan` case, which Python also tried.
        for steps in [json!(-1), json!(101), json!(1.5), json!(true), json!("1")] {
            cases.push((
                with_pose(&valid, "zoom_steps", steps),
                "zoom_steps must be an integer in 0..100".to_owned(),
            ));
        }
        for (pose, message) in cases {
            let error = rig
                .control
                .camera(&client, "set", &pose)
                .expect_err(&message);
            assert_eq!(error.to_string(), message);
        }

        // Pose arguments with a reading action, and an unknown action.
        for action in ["get", "release"] {
            let error = rig
                .control
                .camera(&client, action, &valid)
                .expect_err("pose arguments");
            assert_eq!(
                error.to_string(),
                "camera pose arguments require action set"
            );
        }
        let error = rig
            .control
            .camera(&client, "invalid", &valid)
            .expect_err("unknown action");
        assert_eq!(
            error.to_string(),
            "camera action must be set, get, release, view or move"
        );

        // A server profile is refused for every action.
        for action in ["set", "get", "release"] {
            let pose = if action == "set" {
                valid.clone()
            } else {
                CameraArgs::default()
            };
            let error = rig
                .control
                .camera(&server, action, &pose)
                .expect_err("a server has no rendered camera");
            assert_eq!(
                error.to_string(),
                "camera requires a rendered client profile"
            );
        }
        assert!(
            rig.hook.calls().is_empty(),
            "no hook request is sent for a refused camera call"
        );
    }

    #[test]
    fn test_camera_zoom_timeout_and_legacy_none() {
        let tmp = temp_dir("control-camera-zoom");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({}));
        let position = json!({"x": 0, "y": 0, "z": 0});
        let direction = json!({"x": 1, "y": 0, "z": 0});
        let args = pyfmt::object(vec![
            ("position".to_owned(), position.clone()),
            ("forward".to_owned(), direction.clone()),
        ]);

        // `zoom=None` is accepted (Python's legacy keyword) and sends no
        // `zoom` key.
        let pose = with_pose(
            &set_pose(position.clone(), "forward", direction.clone()),
            "zoom",
            Value::Null,
        );
        rig.control
            .camera(&client, "set", &pose)
            .expect("legacy None");
        let call = rig.hook.calls().pop().expect("a call");
        assert_eq!(call.cmd, "camera.set");
        assert_eq!(call.args, Some(args));
        assert_eq!(call.timeout, client::DEFAULT_TIMEOUT);

        for steps in [json!(0), json!(18), json!(100)] {
            let pose = with_pose(
                &set_pose(position.clone(), "forward", direction.clone()),
                "zoom_steps",
                steps.clone(),
            );
            rig.control.camera(&client, "set", &pose).expect("zoom");
            let call = rig.hook.calls().pop().expect("a call");
            assert_eq!(call.cmd, "camera.zoom");
            let sent = call.args.as_ref().expect("args");
            assert_eq!(keys(sent), ["position", "forward", "zoom_steps"]);
            assert_eq!(sent["zoom_steps"], steps);
            assert_eq!(
                call.timeout,
                Duration::from_secs(30),
                "camera.zoom gets the 30-second timeout, nothing else does"
            );
        }

        // `zoom = 0` is refused, pointing at `zoom_steps`; only `None` passes.
        let pose = with_pose(&set_pose(position, "forward", direction), "zoom", json!(0));
        let error = rig.control.camera(&client, "set", &pose).expect_err("zoom");
        assert_eq!(error.to_string(), "zoom is unsupported; use zoom_steps");
        assert_eq!(rig.hook.calls().len(), 4, "the refusal sent nothing");
    }

    #[test]
    fn test_time_scale_refuses_servers_and_bad_factors() {
        let tmp = temp_dir("control-time-scale-refuse");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({}));
        for factor in [None, Some(2.0)] {
            let error = rig.control.time_scale(&server, factor).expect_err("server");
            assert_eq!(
                error.to_string(),
                "time-scale requires a single-player client profile"
            );
        }
        for factor in [0.0, -2.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let error = rig
                .control
                .time_scale(&client, Some(factor))
                .expect_err("bad factor");
            assert_eq!(
                error.to_string(),
                "time-scale factor must be a positive finite number"
            );
        }
        assert!(rig.hook.calls().is_empty(), "refusals send nothing");
    }

    #[test]
    fn test_time_scale_forwards_get_and_set() {
        let tmp = temp_dir("control-time-scale-forward");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({"time_scale": 1}));
        let got = rig.control.time_scale(&client, None).expect("get");
        assert_eq!(got, json!({"time_scale": 1}));
        let call = rig.hook.calls().pop().expect("a call");
        assert_eq!(call.cmd, "time.get");
        assert_eq!(call.args, None);
        assert_eq!(call.timeout, client::DEFAULT_TIMEOUT);

        for factor in [0.25, 1.0, 4.0] {
            rig.control.time_scale(&client, Some(factor)).expect("set");
            let call = rig.hook.calls().pop().expect("a call");
            assert_eq!(call.cmd, "time.set");
            assert_eq!(call.args, Some(json!({"factor": factor})));
            assert_eq!(call.timeout, Duration::from_secs(30));
        }
    }

    #[test]
    fn test_json_cannot_carry_non_finite_numbers() {
        // Why Python's top-level `nan`/`inf` `zoom` and `zoom_steps` cases are
        // not ported: `serde_json` turns them into `null`, which `CameraArgs`
        // reads as Python's `None`. Neither the CLI nor MCP can send them.
        assert_eq!(json!(f64::NAN), Value::Null);
        assert_eq!(json!(f64::INFINITY), Value::Null);
        assert_eq!(json!(f64::NEG_INFINITY), Value::Null);
    }

    #[test]
    fn test_call_and_set_pause_send_their_arguments() {
        let tmp = temp_dir("control-call");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({"ok": true}));
        rig.control.set_pause(&server, true).expect("pause");
        rig.control.set_pause(&server, false).expect("unpause");
        rig.control
            .call(&server, "players.list", None)
            .expect("players");
        let args = json!({"message": "hello", "all": true});
        rig.control
            .call(&server, "chat.send", Some(&args))
            .expect("chat");
        let calls = rig.hook.calls();
        let verbs: Vec<&str> = calls.iter().map(|call| call.cmd.as_str()).collect();
        assert_eq!(verbs, ["pause", "unpause", "players.list", "chat.send"]);
        let sent_args: Vec<Option<Value>> =
            calls[..3].iter().map(|call| call.args.clone()).collect();
        assert_eq!(
            sent_args,
            vec![None, None, None],
            "Python's default `args=None` reaches the wire as an empty object"
        );
        assert_eq!(calls[3].args, Some(args));
        for call in &calls {
            assert_eq!(call.host, server.host);
            assert_eq!(call.port, server.port);
            assert_eq!(call.token, server.token);
            assert_eq!(call.timeout, client::DEFAULT_TIMEOUT);
        }
    }

    #[test]
    fn test_no_argument_verbs_serialize_an_empty_args_object() {
        // The wire bytes behind `self.call(profile, "pause")`.
        let payload = client::payload("secret-test-token", "pause", None);
        assert_eq!(
            payload.trim_end(),
            r#"{"token": "secret-test-token", "cmd": "pause", "args": {}}"#
        );
    }

    #[test]
    fn test_wait_log_delegates_to_harness() {
        let tmp = temp_dir("control-wait-log");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![]);
        let error = rig
            .control
            .wait_log(&server, "ready", 0.0, "dcs.log", 2, false)
            .expect_err("harness validates the timeout");
        assert_eq!(
            error.to_string(),
            "timeout must be a finite positive number of seconds"
        );
        let error = rig
            .control
            .wait_log(&server, "ready", 5.0, "dcs.log", 51, false)
            .expect_err("the context is bounded");
        assert_eq!(error.to_string(), "context must be between 0 and 50 lines");
        let error = rig
            .control
            .wait_log(&server, "(", 5.0, "dcs.log", 2, false)
            .expect_err("an un-compilable pattern");
        assert!(
            error.to_string().starts_with("invalid log pattern: "),
            "{error}"
        );
        assert!(rig.hook.calls().is_empty(), "no hook contact");
        assert_eq!(rig.host.list_calls(), 0, "no process check");
    }

    #[test]
    fn test_wait_log_finds_evidence_in_a_profile_log() {
        let tmp = temp_dir("control-wait-log-hit");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let logs = server.writedir_path.join("Logs");
        fs::create_dir_all(&logs).expect("create the Logs dir");
        fs::write(logs.join("dcs.log"), "one line\nmission loaded\n").expect("write the log");
        let rig = Rig::new(config, vec![]);
        let result = rig
            .control
            .wait_log(&server, "mission loaded", 1.0, "dcs.log", 0, false)
            .expect("evidence");
        assert_eq!(result["matched"], json!(true));
        assert_eq!(result["match"], json!("mission loaded"));
        assert_eq!(
            result["file"],
            json!(logs.join("dcs.log").display().to_string()),
            "harness reports the log it read"
        );
        assert!(rig.hook.calls().is_empty(), "no hook contact");
    }

    /// The `cmd` of each recorded hook request, in order.
    pub(crate) fn verbs(calls: &[HookCall]) -> Vec<String> {
        calls.iter().map(|call| call.cmd.clone()).collect()
    }

    /// The `timeout` of each recorded hook request, in order.
    fn timeouts(calls: &[HookCall]) -> Vec<Duration> {
        calls.iter().map(|call| call.timeout).collect()
    }

    /// Count the recorded requests whose `cmd` is `cmd`.
    pub(crate) fn sent(calls: &[HookCall], cmd: &str) -> usize {
        calls.iter().filter(|call| call.cmd == cmd).count()
    }

    /// A [`HookError::Unreachable`] from `profile`'s hook, as the fake
    /// transport reports an outage.
    fn unreachable(profile: &Profile, reason: &str) -> HookError {
        HookError::Unreachable {
            host: profile.host.clone(),
            port: profile.port,
            reason: reason.to_owned(),
        }
    }

    /// A [`HookError::Hook`] reply, which never belongs to a poll loop's catch.
    pub(crate) fn refused() -> HookError {
        HookError::Hook {
            message: "hook refused".to_owned(),
        }
    }

    /// A `status` reply that proves a connected client, as `client_leave`
    /// requires for its first read.
    pub(crate) fn connected() -> Value {
        json!({"my_player_id": 2, "multiplayer": true, "server": false, "join_id": 7})
    }

    /// A `status` reply that proves a disconnected, ready-to-join client.
    pub(crate) fn ready_to_join() -> Value {
        json!({"my_player_id": 0, "multiplayer": false, "disconnect_observed": true,
               "mission_loaded": false, "ready_to_join": true, "join_id": 7})
    }

    #[test]
    fn test_join_waits_for_loaded_multiplayer_client() {
        let tmp = temp_dir("control-join-ready");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        let loaded = |join_id: i64, state: &str| {
            json!({"multiplayer": true, "mission": "flight", "my_player_id": 2,
                   "state": state, "mission_loaded": true, "join_id": join_id})
        };
        rig.hook.reply(Ok(json!({"requested": true, "join_id": 2})));
        rig.hook.reply(Err(unreachable(&client, "loading")));
        rig.hook
            .reply(Ok(json!({"multiplayer": true, "mission": "flight",
                                 "my_player_id": 2, "state": "starting",
                                 "mission_loaded": false, "join_id": 2})));
        rig.hook.reply(Ok(loaded(1, "in_mission")));
        rig.hook.reply(Ok(loaded(2, "starting")));
        rig.hook.reply(Ok(loaded(2, "in_mission")));
        let result = rig
            .control
            .client_join(&client, "127.0.0.1", &json!(10308), "test-password", 45.0)
            .expect("join");
        assert_eq!(result["joined"], json!(true));
        assert_eq!(result["loaded"], json!(true));
        assert!(result["elapsed"].as_f64().expect("elapsed") >= 0.0);
        assert_eq!(
            keys(&result),
            ["joined", "loaded", "elapsed", "host", "port", "live"],
            "Python's key order"
        );
        assert_eq!(result["host"], json!("127.0.0.1"));
        assert_eq!(result["port"], json!(10308), "the port is carried as given");
        assert!(
            !pyfmt::dumps(&result).contains("test-password"),
            "the password never reaches the result: {}",
            pyfmt::dumps(&result)
        );
        let calls = rig.hook.calls();
        assert_eq!(
            verbs(&calls),
            [
                "client.join",
                "status",
                "status",
                "status",
                "status",
                "status"
            ],
            "the outage costs one poll, a foreign `join_id` is not proof, and a load \
             before `onSimulationStart` (`state` still `starting`) is not ready"
        );
        assert_eq!(
            pyfmt::dumps(calls[0].args.as_ref().expect("args")),
            r#"{"host": "127.0.0.1", "port": 10308, "password": "test-password"}"#,
            "the password travels in the `client.join` args, in Python's key order"
        );
        for call in &calls {
            assert_eq!(call.host, client.host);
            assert_eq!(call.port, client.port);
            assert_eq!(call.token, client.token);
        }
        assert!(
            calls[1..].iter().all(|call| call.args.is_none()),
            "`status` is sent with Python's `args=None`, not `{{}}`"
        );
        let sent = timeouts(&calls);
        assert_eq!(sent[0], Duration::from_secs_f64(5.0), "min(5.0, timeout)");
        assert!(
            sent[1..]
                .iter()
                .all(|value| *value == Duration::from_secs_f64(2.0)),
            "polled `status` is capped at 2 s: {sent:?}"
        );
    }

    #[test]
    fn test_join_timeout_never_reports_joined_with_unconfirmed_load() {
        // Python patches `time.monotonic` with a list; here the `FakeClock`
        // advances on each real 0.25 s sleep, so the deadline arrives the same
        // way and the poll runs four times.
        for (loaded, join_id) in [(false, json!(2)), (true, json!(1))] {
            let tmp = temp_dir("control-join-timeout");
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            let status = json!({"multiplayer": true, "mission": "flight",
                                "my_player_id": 2, "mission_loaded": loaded, "state": "in_mission",
                                "join_id": join_id});
            rig.hook.reply(Ok(json!({"requested": true, "join_id": 2})));
            rig.hook.reply(Ok(status.clone()));
            rig.hook.always(status);
            let error = rig
                .control
                .client_join(&client, "localhost", &json!(10308), "", 1.0)
                .expect_err("the load is never confirmed");
            assert_eq!(
                error.to_string(),
                "join timed out; request may still be loading or rejected; check client logs"
            );
            assert_eq!(
                timeouts(&rig.hook.calls()),
                [
                    Duration::from_secs_f64(1.0),
                    Duration::from_secs_f64(1.0),
                    Duration::from_secs_f64(0.75),
                    Duration::from_secs_f64(0.5),
                    Duration::from_secs_f64(0.25),
                ],
                "`min(5.0, timeout)`, then `min(2.0, deadline - now)` each poll"
            );
            assert_eq!(rig.clock.sleeps(), [0.25, 0.25, 0.25, 0.25]);
        }
    }

    #[test]
    fn test_leave_waits_through_outages_and_repeated_readiness() {
        // The second case is Python's unreachable `client.leave` reply: the
        // outage is swallowed, the request is never resent, and readiness is
        // still reached.
        for leave_reply in [
            Ok(json!({"requested": true})),
            Err(unreachable(&client_of("control-leave-ready"), "leaving")),
        ] {
            let tmp = temp_dir("control-leave-ready");
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            let mut ready_elsewhere = ready_to_join();
            ready_elsewhere["join_id"] = json!(8);
            for reply in [
                Err(unreachable(&client, "transition")),
                Ok(connected()),
                leave_reply.clone(),
                Err(unreachable(&client, "leaving")),
                Ok(ready_to_join()),
                Ok(connected()),
                Ok(ready_elsewhere),
                Ok(ready_to_join()),
                Ok(ready_to_join()),
            ] {
                rig.hook.reply(reply);
            }
            let result = rig.control.client_leave(&client, 45.0).expect("leave");
            assert_eq!(result["left"], json!(true));
            assert_eq!(result["disconnected"], json!(true));
            assert_eq!(result["ready_to_join"], json!(true));
            assert!(result["elapsed"].as_f64().expect("elapsed") >= 0.0);
            assert_eq!(
                keys(&result),
                ["left", "disconnected", "ready_to_join", "elapsed", "live"]
            );
            assert_eq!(
                result["live"],
                ready_to_join(),
                "the proof that ended the streak is the `live` it reports"
            );
            let calls = rig.hook.calls();
            assert_eq!(
                verbs(&calls),
                [
                    "status",
                    "status",
                    "client.leave",
                    "status",
                    "status",
                    "status",
                    "status",
                    "status",
                    "status"
                ]
            );
            assert_eq!(sent(&calls, "client.leave"), 1, "sent once, never resent");
            assert_eq!(calls[2].args, None, "Python sends `args=None`");
            assert_eq!(calls[2].timeout, Duration::from_secs_f64(5.0));
            assert!(
                timeouts(&calls)
                    .iter()
                    .enumerate()
                    .all(|(index, value)| *value
                        == Duration::from_secs_f64(if index == 2 { 5.0 } else { 2.0 })),
                "polled `status` is capped at 2 s"
            );
            assert_eq!(
                rig.clock.sleeps().len(),
                7,
                "every iteration but the one that returns sleeps"
            );
        }
    }

    /// The fixture's `client` profile, for building a [`HookError`] before a
    /// rig exists.
    fn client_of(label: &str) -> Profile {
        let tmp = temp_dir(label);
        let config = fixture(&tmp.0);
        config.profile(Some("client")).expect("client profile")
    }

    #[test]
    fn test_leave_timeout_never_claims_disconnected() {
        // Two ways the proof never arrives: a `status` that is never ready, and
        // a `status` that stops answering at all.
        for live in [
            Ok(json!({"my_player_id": 2, "multiplayer": true, "join_id": 1})),
            Err(unreachable(&client_of("control-leave-timeout"), "leaving")),
        ] {
            let tmp = temp_dir("control-leave-timeout");
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            rig.hook.reply(Ok(connected()));
            rig.hook.reply(Ok(json!({})));
            rig.hook.reply(live.clone());
            rig.hook.reply(live.clone());
            rig.hook.reply(live.clone());
            rig.hook.reply(live);
            let error = rig
                .control
                .client_leave(&client, 1.0)
                .expect_err("no proof of a disconnect");
            assert_eq!(
                error.to_string(),
                "leave timed out; client is not proved disconnected and ready to join; check client logs"
            );
            let calls = rig.hook.calls();
            assert_eq!(
                sent(&calls, "client.leave"),
                1,
                "an outage in the disconnect reply never resends it"
            );
            assert_eq!(
                timeouts(&calls),
                [
                    Duration::from_secs_f64(1.0),
                    Duration::from_secs_f64(1.0),
                    Duration::from_secs_f64(0.75),
                    Duration::from_secs_f64(0.5),
                    Duration::from_secs_f64(0.25),
                ],
                "`status` then the one `client.leave`, both `min(5.0, deadline - now)`"
            );
        }
    }

    #[test]
    fn test_leave_refuses_disconnected_and_server_profiles() {
        let tmp = temp_dir("control-leave-refuse");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config.clone(), vec![]);
        let error = rig
            .control
            .client_leave(&server, 45.0)
            .expect_err("a server has no client to disconnect");
        assert_eq!(error.to_string(), "client leave requires a client profile");
        assert!(
            rig.hook.calls().is_empty(),
            "a refused leave sends no request"
        );
        // The connection check is Python's, so each of these reads as not
        // connected: no `my_player_id`, a `0`, no `multiplayer`, a server-side
        // `status`, a non-numeric ID, and the bool `false` (which is `0`).
        for live in [
            json!({}),
            json!({"my_player_id": 0}),
            json!({"my_player_id": 1, "multiplayer": false}),
            json!({"my_player_id": 2, "multiplayer": true, "server": true}),
            json!({"my_player_id": "2", "multiplayer": true}),
            json!({"my_player_id": false, "multiplayer": true}),
        ] {
            let tmp = temp_dir("control-leave-not-connected");
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            rig.hook.always(live);
            let error = rig
                .control
                .client_leave(&client, 45.0)
                .expect_err("not connected");
            assert_eq!(error.to_string(), "client is not connected");
            let calls = rig.hook.calls();
            assert_eq!(
                calls.len(),
                1,
                "it leaves at once, before any `client.leave`"
            );
            assert_eq!(calls[0].cmd, "status");
        }
        // `true` is a number to Python (`1`), so it counts as connected.
        let tmp = temp_dir("control-leave-bool-id");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook
            .always(json!({"my_player_id": true, "multiplayer": true}));
        rig.control
            .client_leave(&client, 45.0)
            .expect_err("a bool ID counts as 1");
    }

    /// One `dcs.log` line with the MP spawn marker, as a client writes it.
    const SPAWN_LINE: &str =
        "2026-11-03 14:12:20.001 INFO    APP (Main): MissionSpawn:spawnLocalPlayer 1,FA-18C_hornet\n";

    /// One `dcs.log` line with no marker, to fill a fixture log.
    const NOISE_LINE: &str = "2026-11-03 14:12:00.001 INFO    App: mission loaded\n";

    /// The client profile's `Logs/dcs.log`, from the path logic `wait_log` uses.
    fn client_log(client: &Profile) -> PathBuf {
        harness::log_path(client, harness::DEFAULT_FILE).expect("the client log path")
    }

    /// Write `text` over the client profile's `Logs/dcs.log`.
    fn write_client_log(client: &Profile, text: &str) {
        let path = client_log(client);
        fs::create_dir_all(path.parent().expect("a Logs directory")).expect("create Logs");
        fs::write(&path, text).expect("write dcs.log");
    }

    /// Empty the client profile's `Logs/` directory: the log is missing, as it
    /// is before a client has ever written one.
    fn empty_client_logs(client: &Profile) {
        let path = client_log(client);
        fs::create_dir_all(path.parent().expect("a Logs directory")).expect("create Logs");
        fs::remove_file(path).ok();
    }

    /// Append `text` to the client profile's `Logs/dcs.log`, as the client does
    /// when FLY reaches its slot.
    fn append_client_log(client: &Profile, text: &str) {
        use std::io::Write;
        let path = client_log(client);
        fs::create_dir_all(path.parent().expect("a Logs directory")).expect("create Logs");
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open dcs.log");
        log.write_all(text.as_bytes()).expect("append to dcs.log");
    }

    /// A hook action that appends one [`SPAWN_LINE`] to `client`'s log.
    fn spawn_after_fly(client: &Profile) -> impl FnMut() + 'static {
        let client = client.clone();
        move || append_client_log(&client, SPAWN_LINE)
    }

    #[test]
    fn test_start_mission_mp_waits_for_a_slot_before_fly() {
        // `net.spawn_player()` on a client whose slot has not arrived does
        // nothing, so the MP flow sends `mission.start` only once a `status`
        // reports a `player_unit`.
        let tmp = temp_dir("control-start-mp-slot");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        write_client_log(&client, NOISE_LINE);
        rig.hook.act_on_call(2, spawn_after_fly(&client));
        rig.hook
            .reply(Ok(json!({"model_time": 10, "multiplayer": true})));
        rig.hook.reply(Ok(
            json!({"model_time": 10, "multiplayer": true, "player_unit": 7}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        rig.hook.reply(Ok(
            json!({"model_time": 11, "paused": false, "player_unit": 7}),
        ));
        let result = rig
            .control
            .start_mission(&client, 45.0, &json!(0))
            .expect("start");
        assert_eq!(
            result,
            json!({"started": true, "model_time": 11, "player_unit": 7})
        );
        let calls = rig.hook.calls();
        assert_eq!(
            verbs(&calls),
            ["status", "status", "mission.start", "status"],
            "`mission.start` follows the first `status` that has a slot"
        );
        assert_eq!(
            timeouts(&calls),
            [
                Duration::from_secs_f64(5.0),
                Duration::from_secs_f64(2.0),
                Duration::from_secs_f64(5.0),
                Duration::from_secs_f64(2.0),
            ],
            "the slot poll is a 2 s poll like the readiness poll"
        );
        assert_eq!(rig.clock.sleeps(), [0.1], "one slot poll was needed");
    }

    #[test]
    fn test_start_mission_mp_without_a_slot_never_sends_fly() {
        let tmp = temp_dir("control-start-mp-no-slot");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook
            .always(json!({"model_time": 10, "multiplayer": true}));
        let error = rig
            .control
            .start_mission(&client, 0.5, &json!(0))
            .expect_err("no slot ever arrives");
        assert_eq!(
            error.to_string(),
            "start mission: no slot assigned before timeout; force_slot the player first"
        );
        let calls = rig.hook.calls();
        assert!(
            verbs(&calls).iter().all(|verb| verb == "status"),
            "`mission.start` is never sent: {}",
            verbs(&calls).join(",")
        );
        assert_eq!(sent(&calls, "mission.start"), 0);
        let sleeps = rig.clock.sleeps();
        assert!(
            sleeps.len() >= 4 && sleeps.iter().all(|value| *value > 0.0 && *value <= 0.1),
            "the slot poll sleeps at most 0.1 s at a time: {sleeps:?}"
        );
        assert!(
            timeouts(&calls)[1..]
                .iter()
                .all(|value| *value <= Duration::from_secs_f64(2.0)),
            "no slot poll outlives `poll_timeout`"
        );
    }

    #[test]
    fn test_start_mission_mp_never_spawning_reports_the_spawn_marker() {
        // Every `status` is ready and the model time advances; only the log line
        // is missing, and a missing log counts as length 0 with nothing to find.
        let tmp = temp_dir("control-start-mp-no-spawn");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        empty_client_logs(&client);
        rig.hook.reply(Ok(
            json!({"model_time": 10, "multiplayer": true, "player_unit": 7}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        for step in 11..30 {
            rig.hook.reply(Ok(
                json!({"model_time": step, "paused": false, "player_unit": 7}),
            ));
        }
        let error = rig
            .control
            .start_mission(&client, 0.5, &json!(0))
            .expect_err("the client never spawns");
        assert_eq!(
            error.to_string(),
            "FLY requested but the client never spawned the player (no MissionSpawn:spawnLocalPlayer in dcs.log) before timeout"
        );
        let calls = rig.hook.calls();
        assert_eq!(
            verbs(&calls)[..2],
            ["status", "mission.start"],
            "FLY was sent, and the polls are the readiness polls"
        );
        assert!(verbs(&calls)[2..].iter().all(|verb| verb == "status"));
    }

    #[test]
    fn test_start_mission_mp_ignores_a_marker_already_in_the_log() {
        // An earlier FLY left its marker in the log. The offset is recorded just
        // before `mission.start`, so the search starts past what is there.
        let tmp = temp_dir("control-start-mp-old-marker");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        write_client_log(&client, &format!("{NOISE_LINE}{SPAWN_LINE}"));
        rig.hook.reply(Ok(
            json!({"model_time": 10, "multiplayer": true, "player_unit": 7}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        for step in 11..30 {
            rig.hook.reply(Ok(
                json!({"model_time": step, "paused": false, "player_unit": 7}),
            ));
        }
        let error = rig
            .control
            .start_mission(&client, 0.5, &json!(0))
            .expect_err("the marker predates this FLY");
        assert_eq!(
            error.to_string(),
            "FLY requested but the client never spawned the player (no MissionSpawn:spawnLocalPlayer in dcs.log) before timeout",
            "the pre-existing marker does not count"
        );
        assert_eq!(sent(&rig.hook.calls(), "mission.start"), 1);
    }

    #[test]
    fn test_start_mission_mp_waits_for_the_marker_then_starts() {
        // The status is ready from the first poll; only the log line is missing,
        // and it arrives between two polls.
        let tmp = temp_dir("control-start-mp-marker");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        write_client_log(&client, NOISE_LINE);
        rig.hook.act_on_call(2, spawn_after_fly(&client));
        rig.hook.reply(Ok(
            json!({"model_time": 10, "multiplayer": true, "player_unit": 7}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        rig.hook.reply(Ok(
            json!({"model_time": 11, "paused": false, "player_unit": 7}),
        ));
        rig.hook.reply(Ok(
            json!({"model_time": 12, "paused": false, "player_unit": 7}),
        ));
        let result = rig
            .control
            .start_mission(&client, 45.0, &json!(0))
            .expect("start");
        assert_eq!(
            result,
            json!({"started": true, "model_time": 12, "player_unit": 7}),
            "the marker seen before this iteration's `status` is what returned"
        );
        assert_eq!(
            verbs(&rig.hook.calls()),
            ["status", "mission.start", "status", "status"],
            "the ready status with no marker in the log kept polling"
        );
        assert_eq!(rig.clock.sleeps(), [0.1], "one poll waited for the spawn");
    }

    #[test]
    fn test_start_mission_mp_rescans_a_shrunk_log() {
        // A log that ends up shorter than the recorded offset is searched from
        // 0, so a marker in the rewritten log is still found.
        let tmp = temp_dir("control-start-mp-shrunk-log");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        write_client_log(&client, &NOISE_LINE.repeat(40));
        rig.hook.act_on_call(1, {
            let client = client.clone();
            move || write_client_log(&client, SPAWN_LINE)
        });
        rig.hook.reply(Ok(
            json!({"model_time": 10, "multiplayer": true, "player_unit": 7}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        rig.hook.reply(Ok(
            json!({"model_time": 11, "paused": false, "player_unit": 7}),
        ));
        let result = rig
            .control
            .start_mission(&client, 45.0, &json!(0))
            .expect("start");
        assert_eq!(result["started"], json!(true));
        assert_eq!(
            verbs(&rig.hook.calls()),
            ["status", "mission.start", "status"]
        );
    }
    #[test]
    fn test_start_mission_verifies_model_time_and_unpause() {
        let tmp = temp_dir("control-start-mission");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        // MP with the slot already assigned, and the spawn marker appended to
        // the log when `mission.start` is sent.
        write_client_log(&client, NOISE_LINE);
        rig.hook.act_on_call(1, spawn_after_fly(&client));
        rig.hook.reply(Ok(
            json!({"model_time": 10, "multiplayer": true, "player_unit": 101}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        rig.hook
            .reply(Ok(json!({"model_time": 10, "paused": true})));
        rig.hook.reply(Ok(
            json!({"model_time": 11, "paused": false, "player_unit": null}),
        ));
        rig.hook.reply(Ok(
            json!({"model_time": 12, "paused": false, "player_unit": 101}),
        ));
        let result = rig
            .control
            .start_mission(&client, 45.0, &json!(0))
            .expect("start");
        assert_eq!(
            result,
            json!({"started": true, "model_time": 12, "player_unit": 101}),
            "the original numbers, with no `role_row` when nothing was selected"
        );
        assert_eq!(keys(&result), ["started", "model_time", "player_unit"]);
        let calls = rig.hook.calls();
        assert_eq!(
            verbs(&calls),
            ["status", "mission.start", "status", "status", "status"],
            "`multiplayer` is truthy, so no role select is sent"
        );
        assert_eq!(calls[1].args, None, "Python sends `args=None`");
        assert_eq!(
            timeouts(&calls),
            [
                Duration::from_secs_f64(5.0),
                Duration::from_secs_f64(5.0),
                Duration::from_secs_f64(2.0),
                Duration::from_secs_f64(2.0),
                Duration::from_secs_f64(2.0),
            ],
            "the first `status` is `min(5.0, timeout)`, the polls `min(2.0, remaining)`"
        );
    }

    #[test]
    fn test_start_mission_reports_selected_role_row() {
        let tmp = temp_dir("control-start-mission-role");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook
            .reply(Ok(json!({"model_time": 10, "multiplayer": false})));
        rig.hook.reply(Ok(json!({"role_row": 2})));
        rig.hook.reply(Ok(json!({"requested": true})));
        rig.hook.reply(Ok(
            json!({"model_time": 11, "paused": false, "player_unit": 1}),
        ));
        let result = rig
            .control
            .start_mission(&client, 45.0, &json!(2))
            .expect("start");
        assert_eq!(
            result,
            json!({"started": true, "model_time": 11, "player_unit": 1, "role_row": 2})
        );
        assert_eq!(
            keys(&result),
            ["started", "model_time", "player_unit", "role_row"],
            "`role_row` is added last"
        );
        let calls = rig.hook.calls();
        assert_eq!(
            verbs(&calls),
            ["status", "mission.role_select", "mission.start", "status"]
        );
        assert_eq!(
            pyfmt::dumps(calls[1].args.as_ref().expect("args")),
            r#"{"role_row": 2}"#,
            "the row reaches the wire as given"
        );
        assert_eq!(
            calls[1].timeout,
            Duration::from_secs_f64(5.0),
            "`min(5.0, max(0.01, deadline - now))`"
        );
        assert_eq!(
            rig.clock.sleeps()[0],
            1.0,
            "a selected row earns a 1 s sleep"
        );
    }

    #[test]
    fn test_harness_profile_validation_precedes_hook_calls() {
        // The `client_join` and `start_mission` cases of Python's
        // `test_harness_profile_validation_precedes_hook_calls`; its
        // `force_slot` cases live in `test_force_slot_validation_precedes_hook_calls`.
        let tmp = temp_dir("control-client-validation");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        let host_message = "host must be a hostname/IPv4 address and port must be 1..65535";
        let refusals: Vec<(Result<Value, ControlError>, &str)> = vec![
            (
                rig.control
                    .client_join(&server, "localhost", &json!(10308), "", 45.0),
                "client join requires a client profile",
            ),
            (
                rig.control
                    .client_join(&client, "localhost", &json!(0), "", 45.0),
                host_message,
            ),
            // The kind check comes before the host and port check.
            (
                rig.control.client_join(&server, "", &json!(0), "", 45.0),
                "client join requires a client profile",
            ),
            // ... and the timeout check comes before both.
            (
                rig.control.client_join(&server, "", &json!(0), "", 0.0),
                "timeout must be a finite positive number of seconds",
            ),
            (
                rig.control.client_leave(&server, 0.0),
                "timeout must be a finite positive number of seconds",
            ),
            (
                rig.control.client_leave(&server, 45.0),
                "client leave requires a client profile",
            ),
            (
                rig.control.start_mission(&server, 45.0, &json!(0)),
                "start mission requires a rendered client profile",
            ),
            // The timeout check precedes the kind check here too.
            (
                rig.control.start_mission(&server, -1.0, &json!(-1)),
                "timeout must be a finite positive number of seconds",
            ),
            (
                rig.control.start_mission(&client, 45.0, &json!(-1)),
                "role row must be a nonnegative integer",
            ),
            (
                rig.control.start_mission(&client, 45.0, &json!(2.0)),
                "role row must be a nonnegative integer",
            ),
            (
                rig.control.start_mission(&client, 45.0, &json!(true)),
                "role row must be a nonnegative integer",
            ),
            (
                rig.control.start_mission(&client, 45.0, &json!("2")),
                "role row must be a nonnegative integer",
            ),
        ];
        for (result, message) in refusals {
            let error = result.expect_err(message);
            assert_eq!(error.to_string(), message);
        }
        assert!(
            rig.hook.calls().is_empty(),
            "all of it comes before any hook call"
        );
    }

    #[test]
    fn test_join_polls_through_outages_and_times_out() {
        // Python has no test where every poll is unreachable: an outage costs
        // a poll, never the loop, and the timeout is the only outcome.
        let tmp = temp_dir("control-join-outage");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(json!({"requested": true, "join_id": 2})));
        for _ in 0..8 {
            rig.hook.reply(Err(unreachable(&client, "loading")));
        }
        let error = rig
            .control
            .client_join(&client, "127.0.0.1", &json!(10308), "hunter2", 1.0)
            .expect_err("the hook never answers");
        assert_eq!(
            error.to_string(),
            "join timed out; request may still be loading or rejected; check client logs"
        );
        assert!(
            !error.to_string().contains("hunter2"),
            "the password stays out of the error: {error}"
        );
        let calls = rig.hook.calls();
        assert_eq!(sent(&calls, "status"), 4, "one poll per 0.25 s sleep");
        assert_eq!(verbs(&calls)[0], "client.join", "the join is never retried");
        assert_eq!(rig.clock.sleeps(), [0.25, 0.25, 0.25, 0.25]);
    }

    /// A `status` reply after a disconnect the hook recorded under `join_id`.
    fn disconnected(join_id: i64, code: i64, reason: &str) -> Value {
        json!({"multiplayer": false, "mission": "", "my_player_id": 0, "state": "at_lobby",
               "mission_loaded": false, "join_id": join_id, "disconnect_observed": true,
               "joining": false,
               "last_disconnect": {"join_id": join_id, "code": code, "reason": reason}})
    }

    #[test]
    fn test_join_fails_fast_on_its_own_disconnect() {
        // A wrong password: DCS accepts the request, then `onNetDisconnect`
        // arrives with code 100 about 1 s later. An older join's record is not
        // proof; this join's own record ends the poll with its reason.
        let tmp = temp_dir("control-join-failed");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        let mut joining = disconnected(2, 104, "kicked");
        joining["join_id"] = json!(3);
        joining["joining"] = json!(true);
        rig.hook.reply(Ok(json!({"requested": true, "join_id": 3})));
        rig.hook.reply(Ok(joining));
        rig.hook.reply(Err(unreachable(&client, "busy")));
        rig.hook.reply(Ok(disconnected(3, 100, "Invalid password")));
        let error = rig
            .control
            .client_join(&client, "127.0.0.1", &json!(10308), "hunter2", 45.0)
            .expect_err("the join failed");
        assert!(matches!(error, ControlError::Control(_)));
        assert_eq!(
            error.to_string(),
            "join failed: DCS disconnected with code 100: Invalid password"
        );
        assert!(!error.to_string().contains("hunter2"));
        assert_eq!(sent(&rig.hook.calls(), "status"), 3);
        assert!(
            rig.clock.now() < 1.0,
            "no wait for the 45 s timeout: {}",
            rig.clock.now()
        );
    }

    #[test]
    fn test_join_failure_text_without_code_or_reason() {
        let requested = json!(5);
        for (record, expected) in [
            (json!({"join_id": 5}), Some("join failed: DCS disconnected")),
            (
                json!({"join_id": 5, "code": 0, "reason": "  "}),
                Some("join failed: DCS disconnected with code 0"),
            ),
            (json!({"join_id": 4, "code": 100}), None),
            (json!({"join_id": "5", "code": 100}), None),
            (json!({"code": 100}), None),
        ] {
            let live = json!({"last_disconnect": record});
            assert_eq!(
                join_failure(&live, Some(&requested)).as_deref(),
                expected,
                "{record}"
            );
        }
        assert_eq!(join_failure(&json!({}), Some(&requested)), None);
        assert_eq!(
            join_failure(&json!({"last_disconnect": {"join_id": 5}}), None),
            None
        );
    }

    #[test]
    fn test_join_retries_after_failed_accepted_join() {
        // The failed join leaves the client at the lobby with no restart, and
        // the next request gets its own `join_id` and loads.
        let tmp = temp_dir("control-join-retry");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(json!({"requested": true, "join_id": 3})));
        rig.hook.reply(Ok(disconnected(3, 100, "Invalid password")));
        rig.control
            .client_join(&client, "127.0.0.1", &json!(10308), "wrong", 45.0)
            .expect_err("wrong password");
        let mut loaded = disconnected(3, 100, "Invalid password");
        for (key, value) in [
            ("multiplayer", json!(true)),
            ("mission", json!("flight")),
            ("my_player_id", json!(2)),
            ("state", json!("in_mission")),
            ("mission_loaded", json!(true)),
            ("join_id", json!(4)),
            ("disconnect_observed", json!(false)),
        ] {
            loaded[key] = value;
        }
        rig.hook.reply(Ok(json!({"requested": true, "join_id": 4})));
        rig.hook.reply(Ok(loaded));
        let result = rig
            .control
            .client_join(&client, "127.0.0.1", &json!(10308), "right", 45.0)
            .expect("the retry loads despite the earlier failure record");
        assert_eq!(result["loaded"], json!(true));
        assert_eq!(result["live"]["join_id"], json!(4));
        assert_eq!(
            verbs(&rig.hook.calls()),
            ["client.join", "status", "client.join", "status"]
        );
    }

    #[test]
    fn test_join_in_progress_refuses_a_second_join() {
        // The hook refuses `client.join` while an accepted one is in progress;
        // the refusal propagates at once and nothing polls.
        let tmp = temp_dir("control-join-in-progress");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Err(HookError::Hook {
            message: "a join is already in progress".to_owned(),
        }));
        let error = rig
            .control
            .client_join(&client, "127.0.0.1", &json!(10308), "", 45.0)
            .expect_err("refused");
        assert!(error.to_string().contains("a join is already in progress"));
        assert_eq!(verbs(&rig.hook.calls()), ["client.join"]);
    }

    #[test]
    fn test_hook_error_propagates_out_of_the_join_poll() {
        // A `HookError::Hook` is not the exception the loop catches.
        let tmp = temp_dir("control-join-hook-error");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(json!({"requested": true, "join_id": 2})));
        rig.hook.reply(Err(refused()));
        let error = rig
            .control
            .client_join(&client, "localhost", &json!(10308), "", 45.0)
            .expect_err("refused");
        assert!(matches!(error, ControlError::Hook(HookError::Hook { .. })));
        assert_eq!(error.to_string(), "hook refused");
        assert_eq!(rig.hook.calls().len(), 2, "it leaves at once");
    }

    #[test]
    fn test_hook_error_propagates_out_of_the_leave_poll() {
        let tmp = temp_dir("control-leave-hook-error");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(connected()));
        rig.hook.reply(Ok(json!({"requested": true})));
        rig.hook.reply(Err(refused()));
        let error = rig
            .control
            .client_leave(&client, 45.0)
            .expect_err("refused");
        assert_eq!(error.to_string(), "hook refused");
        assert_eq!(
            verbs(&rig.hook.calls()),
            ["status", "client.leave", "status"]
        );
    }

    #[test]
    fn test_a_hook_error_reply_to_client_leave_propagates() {
        // The disconnect send is inside the `try`, which catches only
        // `HookUnreachable`.
        let tmp = temp_dir("control-leave-refused");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(connected()));
        rig.hook.reply(Err(refused()));
        let error = rig
            .control
            .client_leave(&client, 45.0)
            .expect_err("refused");
        assert_eq!(error.to_string(), "hook refused");
        assert_eq!(verbs(&rig.hook.calls()), ["status", "client.leave"]);
    }

    #[test]
    fn test_hook_error_propagates_out_of_the_start_mission_poll() {
        let tmp = temp_dir("control-start-hook-error");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        // MP with the slot already assigned, so `mission.start` is sent.
        rig.hook.reply(Ok(
            json!({"model_time": 10, "multiplayer": true, "player_unit": 1}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        rig.hook.reply(Err(refused()));
        let error = rig
            .control
            .start_mission(&client, 45.0, &json!(0))
            .expect_err("refused");
        assert_eq!(error.to_string(), "hook refused");
        assert_eq!(
            verbs(&rig.hook.calls()),
            ["status", "mission.start", "status"]
        );
    }

    #[test]
    fn test_the_first_request_of_each_flow_propagates_any_hook_error() {
        // Only the polling loops catch `HookUnreachable`, so an outage in the
        // `client.join`, the first `status`, `mission.role_select` or
        // `mission.start` reaches the caller, with no retry.
        let tmp = temp_dir("control-first-request");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        for reply in [
            Err(unreachable(&client, "offline")),
            Err(unreachable(&client, "offline")),
            Ok(json!({"model_time": 10, "multiplayer": false})),
            Err(unreachable(&client, "offline")),
            Ok(json!({"model_time": 10, "multiplayer": true})),
            // The MP flow polls for its slot first: this answers the poll, so
            // `mission.start` is the flow's first failing request.
            Ok(json!({"model_time": 10, "multiplayer": true, "player_unit": 1})),
            Err(refused()),
        ] {
            rig.hook.reply(reply);
        }
        let check = |flow: Result<Value, ControlError>| {
            let error = flow.expect_err("the first request fails");
            assert!(matches!(
                error,
                ControlError::Hook(HookError::Unreachable { .. } | HookError::Hook { .. })
            ));
        };
        check(
            rig.control
                .client_join(&client, "localhost", &json!(10308), "", 45.0),
        );
        check(rig.control.start_mission(&client, 45.0, &json!(0)));
        check(rig.control.start_mission(&client, 45.0, &json!(0)));
        check(rig.control.start_mission(&client, 45.0, &json!(0)));
        assert_eq!(
            verbs(&rig.hook.calls()),
            [
                "client.join",
                "status",
                "status",
                "mission.role_select",
                "status",
                "status",
                "mission.start"
            ],
            "nothing is retried, and no readiness poll runs; the MP flow polled for its slot"
        );
    }

    #[test]
    fn test_start_mission_times_out_and_polls_through_outages() {
        // Python has no test of these paths: an unreachable poll sleeps 0.1 s
        // and continues, and the timeout text is the only outcome.
        let tmp = temp_dir("control-start-outage");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        // MP with the slot assigned and the marker appended when FLY is sent, so
        // the outage is the only thing the poll can report.
        write_client_log(&client, NOISE_LINE);
        rig.hook.act_on_call(1, spawn_after_fly(&client));
        rig.hook.reply(Ok(
            json!({"model_time": 10, "multiplayer": true, "player_unit": 101}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        for _ in 0..16 {
            rig.hook.reply(Err(unreachable(&client, "loading")));
        }
        let error = rig
            .control
            .start_mission(&client, 0.5, &json!(0))
            .expect_err("no unit");
        assert_eq!(
            error.to_string(),
            "FLY requested but player unit/model time did not become ready before timeout"
        );
        let calls = rig.hook.calls();
        assert_eq!(
            calls[0].timeout,
            Duration::from_secs_f64(0.5),
            "the first `status` is `min(5.0, timeout)`"
        );
        assert_eq!(
            calls[1].timeout,
            Duration::from_secs_f64(0.5),
            "`mission.start` is `min(5.0, max(0.01, deadline - now))`"
        );
        assert_eq!(
            calls[2].timeout,
            Duration::from_secs_f64(0.5),
            "the first poll is `min(2.0, max(0.01, deadline - now))`"
        );
        assert!(verbs(&calls)[2..].iter().all(|verb| verb == "status"));
        let sleeps = rig.clock.sleeps();
        assert!(
            sleeps.len() >= 4 && sleeps.iter().all(|value| *value > 0.0 && *value <= 0.1),
            "every unreachable poll sleeps at most 0.1 s: {sleeps:?}"
        );
        assert_eq!(
            sleeps.len(),
            calls.len() - 2,
            "the caught outage sleeps, exactly like the plain one"
        );
    }

    #[test]
    fn test_start_mission_times_out_when_the_model_time_never_advances() {
        let tmp = temp_dir("control-start-stuck");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        // MP with the slot assigned and the marker appended when FLY is sent, so
        // the frozen model time is the only thing the poll can report.
        write_client_log(&client, NOISE_LINE);
        rig.hook.act_on_call(1, spawn_after_fly(&client));
        rig.hook.reply(Ok(
            json!({"model_time": 10, "multiplayer": true, "player_unit": 5}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        rig.hook
            .always(json!({"model_time": 10, "paused": false, "player_unit": 5}));
        let error = rig
            .control
            .start_mission(&client, 0.5, &json!(0))
            .expect_err("the model time never moves");
        assert_eq!(
            error.to_string(),
            "FLY requested but player unit/model time did not become ready before timeout"
        );
        assert_eq!(
            rig.hook.calls().len() - 2,
            rig.clock.sleeps().len(),
            "each poll ends with a sleep"
        );
    }

    #[test]
    fn test_start_mission_reports_a_selected_row_including_zero() {
        // `selection.get("role_row") is not None`, so `0` and `false` count as
        // selected: they are reported, and they earn the 1 s sleep. The
        // `role_row` argument is checked on its own, so it stays a valid int.
        for row in [json!(0), json!(false), json!(2)] {
            let tmp = temp_dir("control-start-row");
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            rig.hook
                .reply(Ok(json!({"model_time": 10, "multiplayer": false})));
            rig.hook.reply(Ok(json!({"role_row": row})));
            rig.hook.reply(Ok(json!({"requested": true})));
            rig.hook.reply(Ok(
                json!({"model_time": 11, "paused": false, "player_unit": 1}),
            ));
            let result = rig
                .control
                .start_mission(&client, 45.0, &json!(2))
                .expect("start");
            assert_eq!(result["role_row"], row, "`0` is selected, not falsy");
            assert_eq!(
                keys(&result),
                ["started", "model_time", "player_unit", "role_row"]
            );
            assert_eq!(rig.clock.sleeps()[0], 1.0, "the selected row earns 1 s");
        }
    }

    #[test]
    fn test_start_mission_without_a_selected_row_has_no_key_and_no_sleep() {
        // A missing key and `null` are Python's `None`: nothing is reported,
        // and no 1 s sleep is spent.
        for selection in [json!({}), json!({"role_row": null})] {
            let tmp = temp_dir("control-start-no-row");
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            rig.hook
                .reply(Ok(json!({"model_time": 10, "multiplayer": false})));
            rig.hook.reply(Ok(selection));
            rig.hook.reply(Ok(json!({"requested": true})));
            rig.hook.reply(Ok(
                json!({"model_time": 11, "paused": false, "player_unit": 1}),
            ));
            let result = rig
                .control
                .start_mission(&client, 45.0, &json!(3))
                .expect("start");
            assert_eq!(
                keys(&result),
                ["started", "model_time", "player_unit"],
                "no `role_row` key"
            );
            assert!(
                rig.clock.sleeps().is_empty(),
                "no 1 s sleep is spent for a missing row, and the first poll returns"
            );
            assert_eq!(
                verbs(&rig.hook.calls()),
                ["status", "mission.role_select", "mission.start", "status"],
                "the role select is still sent"
            );
        }
    }

    #[test]
    fn test_start_mission_baseline_comes_from_the_first_numeric_reading() {
        // A missing `model_time` and a `null` one are both Python's `None`, so
        // the first numeric reading only sets the baseline.
        for initial in [
            json!({"multiplayer": true, "player_unit": 7}),
            json!({"model_time": null, "multiplayer": true, "player_unit": 7}),
        ] {
            let tmp = temp_dir("control-start-baseline");
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            // MP with the slot assigned, and the marker appended with FLY.
            write_client_log(&client, NOISE_LINE);
            rig.hook.act_on_call(1, spawn_after_fly(&client));
            rig.hook.reply(Ok(initial));
            rig.hook.reply(Ok(json!({"requested": true})));
            rig.hook.reply(Ok(
                json!({"model_time": 5, "paused": false, "player_unit": 7}),
            ));
            rig.hook.reply(Ok(
                json!({"model_time": 6, "paused": false, "player_unit": 7}),
            ));
            let result = rig
                .control
                .start_mission(&client, 45.0, &json!(0))
                .expect("start");
            assert_eq!(
                result["model_time"],
                json!(6),
                "the reading of 5 set the baseline and reported nothing"
            );
            assert_eq!(
                verbs(&rig.hook.calls()),
                ["status", "mission.start", "status", "status"]
            );
        }
    }

    #[test]
    fn test_start_mission_polls_on_with_a_non_numeric_baseline() {
        // Documented deviation: `current > initial` on a string baseline is a
        // `TypeError` in Python; the Rust poll keeps going to the timeout.
        let tmp = temp_dir("control-start-string-baseline");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        // MP with the slot assigned and the marker appended when FLY is sent, so
        // the baseline is the only thing keeping the poll going.
        write_client_log(&client, NOISE_LINE);
        rig.hook.act_on_call(1, spawn_after_fly(&client));
        rig.hook.reply(Ok(
            json!({"model_time": "10", "multiplayer": true, "player_unit": 1}),
        ));
        rig.hook.reply(Ok(json!({"requested": true})));
        for _ in 0..16 {
            rig.hook.reply(Ok(
                json!({"model_time": 11, "paused": false, "player_unit": 1}),
            ));
        }
        let error = rig
            .control
            .start_mission(&client, 0.5, &json!(0))
            .expect_err("a string baseline");
        assert_eq!(
            error.to_string(),
            "FLY requested but player unit/model time did not become ready before timeout"
        );
        assert!(
            rig.hook.calls().len() >= 5,
            "the poll kept running: {} calls",
            rig.hook.calls().len()
        );
    }

    #[test]
    fn test_join_requires_exactly_true_mission_loaded() {
        // `mission_loaded is True`, so a truthy `1` is not proof of a load.
        for loaded in [json!(1), json!("yes"), json!([1])] {
            let tmp = temp_dir("control-join-loaded");
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            rig.hook.reply(Ok(json!({"requested": true, "join_id": 2})));
            rig.hook
                .always(json!({"multiplayer": true, "mission": "flight",
                                   "my_player_id": 2, "mission_loaded": loaded, "state": "in_mission",
                                   "join_id": 2}));
            let error = rig
                .control
                .client_join(&client, "localhost", &json!(10308), "", 1.0)
                .expect_err("{loaded} is not `True`");
            assert_eq!(
                error.to_string(),
                "join timed out; request may still be loading or rejected; check client logs"
            );
        }
    }

    #[test]
    fn test_leave_requires_exact_bools() {
        // `disconnect_observed is True`, `ready_to_join is True` and
        // `mission_loaded is False`: `1` and `0` never count as proof, so the
        // streak never reaches two.
        for (key, value) in [
            ("disconnect_observed", json!(1)),
            ("ready_to_join", json!(1)),
            ("mission_loaded", json!(0)),
        ] {
            let tmp = temp_dir("control-leave-bools");
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            let mut proof = ready_to_join();
            proof[key] = value;
            rig.hook.reply(Ok(connected()));
            rig.hook.reply(Ok(json!({})));
            for _ in 0..4 {
                rig.hook.reply(Ok(proof.clone()));
            }
            let error = rig
                .control
                .client_leave(&client, 1.0)
                .expect_err("{key} as {value} is not proof");
            assert_eq!(
                error.to_string(),
                "leave timed out; client is not proved disconnected and ready to join; check client logs"
            );
            assert_eq!(sent(&rig.hook.calls(), "client.leave"), 1);
        }
    }

    #[test]
    fn test_join_host_and_port_validation() {
        let tmp = temp_dir("control-join-validation");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        let message = "host must be a hostname/IPv4 address and port must be 1..65535";
        // Python's `str.isspace` is true for \u{1c}..\u{1f} as well as the
        // White_Space characters, so both sets are refused.
        for host in [
            "",
            " ",
            "a b",
            "a\tb",
            "a\nb",
            "a\u{1c}b",
            "a\u{1d}b",
            "a\u{1e}b",
            "a\u{1f}b",
            "a\u{b}b",
            "a\u{a0}b",
            "host:10308",
            "a:b",
        ] {
            let error = rig
                .control
                .client_join(&client, host, &json!(10308), "", 45.0)
                .expect_err("a host with whitespace or a colon is refused");
            assert_eq!(error.to_string(), message, "host {host:?}");
        }
        // A bool, a float, a string, and an integer outside 1..=65535 all fail
        // Python's `type(port) is int and 1 <= port <= 65535`.
        for port in [
            json!(0),
            json!(-1),
            json!(65536),
            json!(10308.0),
            json!(true),
            json!(false),
            json!("10308"),
            json!(null),
            json!([]),
            json!({}),
            json!(18446744073709551615_u64),
            json!(-9223372036854775808_i64),
        ] {
            let error = rig
                .control
                .client_join(&client, "127.0.0.1", &port, "", 45.0)
                .expect_err("a port outside 1..=65535 is refused");
            assert_eq!(error.to_string(), message, "port {port}");
        }
        assert!(rig.hook.calls().is_empty(), "no refusal reaches the hook");
        // Accepted forms, with the port reaching the wire and the result as
        // given. A `u64` past `i64` is an int, so it fails on range only.
        for port in [json!(1), json!(65535), json!(10308)] {
            rig.hook.reply(Ok(json!({"requested": true, "join_id": 2})));
            rig.hook
                .reply(Ok(json!({"multiplayer": true, "mission": "flight",
                                     "my_player_id": 2, "mission_loaded": true, "state": "in_mission",
                                     "join_id": 2})));
            let result = rig
                .control
                .client_join(&client, "localhost", &port, "pw", 45.0)
                .expect("join");
            assert_eq!(result["port"], port);
        }
        assert_eq!(rig.hook.calls().len(), 6, "three joins, each proved once");
    }

    #[test]
    fn test_python_equality_and_number_helpers() {
        // Two missing `join_id`s are equal, which is what lets `client_leave`
        // confirm a client that never reported one.
        let tmp = temp_dir("control-leave-no-join-id");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        let connected = json!({"my_player_id": 2, "multiplayer": true, "server": false});
        let ready = json!({"my_player_id": 0, "multiplayer": false, "disconnect_observed": true,
                           "mission_loaded": false, "ready_to_join": true});
        rig.hook.reply(Ok(connected));
        rig.hook.reply(Ok(json!({})));
        rig.hook.reply(Ok(ready.clone()));
        rig.hook.reply(Ok(ready));
        let result = rig.control.client_leave(&client, 45.0).expect("leave");
        assert_eq!(
            result["left"],
            json!(true),
            "both `join_id`s missing is equal"
        );
        assert_eq!(rig.hook.calls().len(), 4, "two proofs after the send");

        for (a, b) in [
            (json!(2), json!(2.0)),
            (json!(2.0), json!(2)),
            (json!(1), json!(true)),
            (json!(true), json!(1)),
            (json!(false), json!(0)),
            (json!(0.0), json!(false)),
            (json!(2), json!(2)),
            (json!("m"), json!("m")),
            (json!([1, 2]), json!([1, 2])),
            (json!({"k": 1}), json!({"k": 1})),
            (json!(null), json!(null)),
            (json!(9007199254740993_i64), json!(9007199254740993_i64)),
            (
                json!(18446744073709551615_u64),
                json!(18446744073709551615_u64),
            ),
        ] {
            assert!(py_eq(&a, &b), "{a} == {b}");
        }
        for (a, b) in [
            (json!(2), json!(3)),
            (json!(2), json!("2")),
            (json!(true), json!(2)),
            (json!(null), json!(0)),
            (json!(null), json!(false)),
            (json!([1]), json!([2])),
            (json!({"k": 1}), json!({"k": "1"})),
            (json!({}), json!([])),
            (json!(9007199254740993_i64), json!(9007199254740992_i64)),
            (
                json!(18446744073709551615_u64),
                json!(18446744073709551614_u64),
            ),
        ] {
            assert!(!py_eq(&a, &b), "{a} != {b}");
        }
        assert!(py_eq(MISSING, MISSING), "two missing keys are equal");
        assert!(
            !py_eq(MISSING, &json!(false)),
            "a missing key is not `False`"
        );
        // `py_int` is exact past `f64`'s 2^53, which the number comparison
        // above is not.
        assert_eq!(py_int(&json!(9007199254740993_i64)), Some(9007199254740993));
        assert_eq!(py_int(&json!(true)), Some(1));
        assert_eq!(py_int(&json!(2.0)), None, "a float is not an int");
        // `py_number` is Python's `isinstance(x, (int, float))`: bools count.
        assert_eq!(py_number(&json!(true)), Some(1.0));
        assert_eq!(py_number(&json!(false)), Some(0.0));
        assert_eq!(py_number(&json!(12)), Some(12.0));
        assert_eq!(py_number(&json!(-1.5)), Some(-1.5));
        for value in [json!("2"), json!(null), json!([]), json!({})] {
            assert_eq!(py_number(&value), None, "{value} is not a number");
        }
    }

    #[test]
    fn test_a_non_object_reply_reads_as_an_object_with_no_keys() {
        // Documented deviation: Python raises `AttributeError` on `live.get`
        // for a non-object reply; here it reads as an object with no keys.
        let tmp = temp_dir("control-non-object");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!([]));
        let error = rig
            .control
            .client_leave(&client, 45.0)
            .expect_err("no `my_player_id` to read");
        assert_eq!(error.to_string(), "client is not connected");

        let tmp = temp_dir("control-non-object-join");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        // A `client.join` reply with no `join_id` key can never be matched.
        rig.hook.reply(Ok(json!("ok")));
        rig.hook
            .always(json!({"multiplayer": true, "mission": "flight",
                               "my_player_id": 2, "mission_loaded": true, "state": "in_mission",
                               "join_id": 2}));
        let error = rig
            .control
            .client_join(&client, "localhost", &json!(10308), "", 1.0)
            .expect_err("the request reported no `join_id`");
        assert_eq!(
            error.to_string(),
            "join timed out; request may still be loading or rejected; check client logs"
        );
    }

    #[test]
    fn test_join_needs_a_non_null_join_id_in_the_request_reply() {
        // `requested.get("join_id") is not None` runs before the comparison, so
        // a `null` reply ID never matches, even against a `null` status ID.
        let tmp = temp_dir("control-join-null-id");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook
            .reply(Ok(json!({"requested": true, "join_id": null})));
        rig.hook
            .always(json!({"multiplayer": true, "mission": "flight",
                               "my_player_id": 2, "mission_loaded": true}));
        let error = rig
            .control
            .client_join(&client, "localhost", &json!(10308), "", 1.0)
            .expect_err("a null `join_id` is not proof");
        assert_eq!(
            error.to_string(),
            "join timed out; request may still be loading or rejected; check client logs"
        );
    }

    #[test]
    fn test_all_live_mission_verbs_route_to_selected_hook() {
        // Python's test of the same name: a running, reachable server sends every
        // verb to the hook and writes no settings.
        let tmp = temp_dir("control-mission-live");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        let untouched = settings_bytes(&server);
        let rig = Rig::new(config.clone(), vec![running(&server); 7]);
        rig.hook.probe_answer.set(true);
        rig.hook.always(json!({"success": true}));
        let path_arg = || Some(pyfmt::object(vec![("path".to_owned(), json!("one.miz"))]));
        let index_arg = || Some(pyfmt::object(vec![("index".to_owned(), json!(1))]));
        let cases = [
            ("list", "list", None),
            ("load", "load", path_arg()),
            ("run", "run", index_arg()),
            ("next", "next", None),
            ("add", "append", path_arg()),
            ("rm", "delete", index_arg()),
            ("stop", "stop", None),
        ];
        for (command, verb, args) in cases {
            let result = rig
                .control
                .mission(&server, command, Some("one.miz"), Some(1), DEFAULT_TIMEOUT)
                .expect(command);
            assert_eq!(
                result,
                json!({"success": true}),
                "the hook reply passes through"
            );
            let calls = rig.hook.calls();
            let call = calls.last().expect("one call per verb");
            assert_eq!(
                call.cmd,
                format!("mission.{verb}"),
                "`{command}` goes as `{verb}`"
            );
            assert_eq!(
                (call.host.as_str(), call.port, call.token.as_str()),
                (server.host.as_str(), server.port, server.token.as_str()),
                "the selected profile's hook"
            );
            assert_eq!(call.args, args, "the args of `{command}`");
            assert_eq!(
                call.timeout,
                client::DEFAULT_TIMEOUT,
                "live verbs keep the 5 s default"
            );
        }
        assert_eq!(rig.hook.calls().len(), 7);
        assert_eq!(rig.hook.probe_calls().len(), 7, "each verb probes once");
        assert!(
            rig.host.kills().is_empty(),
            "a server in mission is never killed"
        );
        assert!(
            rig.host.spawns().is_empty(),
            "a server in mission is never started"
        );
        assert_eq!(rig.host.list_calls(), 7, "one process query per verb");
        assert_eq!(
            settings_bytes(&server),
            untouched,
            "`serversettings::write` is never reached (Python's `write.assert_not_called()`)"
        );
    }

    #[test]
    fn test_idle_load_waits_before_settings_edits_and_start() {
        // Python records `['kill', 'ensure', 'write', 'start']`; here the same
        // order is observed through the process host, the fake clock, and the
        // bytes the real `serversettings` left behind.
        let tmp = temp_dir("control-mission-idle-load");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz"], 1, 1);
        let lists = vec![
            running(&server),
            running(&server),
            running(&server),
            gone(),
            gone(),
        ];
        let rig = Rig::new(config, lists);
        rig.hook.probe_answer.set(false);
        let result = rig
            .control
            .mission(&server, "load", Some("two.miz"), None, 2.0)
            .expect("idle load");
        assert_eq!(
            keys(&result),
            ["profile", "pid", "state", "source", "action", "message"]
        );
        assert_eq!(result["state"], json!("idle"));
        assert_eq!(result["source"], json!("serverSettings.lua"));
        assert_eq!(
            result["action"],
            json!("restarting"),
            "an idle server comes back"
        );
        assert_eq!(result["pid"], json!(77));
        assert_eq!(
            result["message"],
            json!("load: edited serverSettings.lua and restarting server (PID 77); hook will answer once the mission finishes loading")
        );
        assert_eq!(rig.host.kills(), vec![(42, true)], "the kill is forced");
        assert_eq!(rig.clock.sleeps(), vec![1.0, 1.0], "the exit is waited for");
        assert!(
            rig.hook.calls().is_empty(),
            "an idle server is not contacted"
        );
        assert_eq!(
            rig.host.list_calls(),
            5,
            "the state probe, two exit polls, then the start's own check: the writes sit between the kill and the spawn"
        );
        let spawns = rig.host.spawns();
        assert_eq!(spawns.len(), 1, "one relaunch");
        assert!(spawns[0].0.ends_with("DCS_server.exe"));
        assert_eq!(spawns[0].1, ["--norender", "-w", "DCS.Test"]);
        let settings = read_settings(&server);
        assert_eq!(
            settings.mission_list,
            ["one.miz", "two.miz"],
            "`ensure_mission` appended the new mission"
        );
        assert_eq!(
            (settings.list_start_index, settings.current),
            (2, 2),
            "the appended index went into both fields (Python's `write(list_start_index=2, current=2)`)"
        );
    }

    #[test]
    fn test_exit_timeout_aborts_settings_edits_and_relaunch() {
        let tmp = temp_dir("control-mission-exit-timeout");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        let untouched = settings_bytes(&server);
        let rig = Rig::new(config, vec![running(&server); 4]);
        rig.hook.probe_answer.set(false);
        let error = rig
            .control
            .mission(&server, "run", None, Some(2), 2.0)
            .expect_err("a server that will not exit aborts");
        assert_eq!(
            error.to_string(),
            "server did not exit in time; aborting before editing settings"
        );
        assert!(matches!(error, ControlError::Control(_)));
        assert_eq!(rig.host.kills(), vec![(42, true)], "the kill ran first");
        assert_eq!(rig.clock.sleeps(), vec![1.0, 1.0], "the wait ran out");
        assert!(
            rig.host.spawns().is_empty(),
            "no relaunch (Python's `start.assert_not_called()`)"
        );
        assert_eq!(settings_bytes(&server), untouched, "no settings write");
        assert!(
            !backup_file(&server).exists(),
            "no backup either, so no write was even attempted"
        );
    }

    #[test]
    fn test_stopped_next_wraps_and_starts_server() {
        // `current` 2 with two entries: Python's `2 % 2 + 1` is 1.
        let tmp = temp_dir("control-mission-next");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz", "two.miz"], 1, 2);
        let rig = Rig::new(config, vec![gone(), gone()]);
        let result = rig
            .control
            .mission(&server, "next", None, None, DEFAULT_TIMEOUT)
            .expect("next");
        assert_eq!(
            keys(&result),
            ["profile", "pid", "state", "source", "action", "message"]
        );
        assert_eq!(result["state"], json!("stopped"));
        assert_eq!(result["action"], json!("starting"));
        assert_eq!(
            result["message"],
            json!("next: edited serverSettings.lua and starting server (PID 77); hook will answer once the mission finishes loading")
        );
        let settings = read_settings(&server);
        assert_eq!(
            (settings.list_start_index, settings.current),
            (1, 1),
            "Python's `write(list_start_index=1, current=1)`"
        );
        assert_eq!(
            settings.mission_list,
            ["one.miz", "two.miz"],
            "`next` leaves the list alone"
        );
        assert!(
            rig.host.kills().is_empty(),
            "Python's `kill.assert_not_called()`"
        );
        assert_eq!(rig.host.spawns().len(), 1, "the server starts");
        assert!(
            rig.hook.probe_calls().is_empty(),
            "a stopped profile is not probed"
        );
    }

    #[test]
    fn test_offline_list_add_remove_never_start_server() {
        // Python mocks `ensure_mission`, so its `write` fires once there; here
        // the `add` write is real, so the assertions read the file back.
        let tmp = temp_dir("control-mission-offline-edits");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        let rig = Rig::new(config, vec![gone(), gone(), gone()]);
        let listed = rig
            .control
            .mission(&server, "list", None, None, DEFAULT_TIMEOUT)
            .expect("list");
        assert_eq!(
            keys(&listed),
            [
                "missionList",
                "listStartIndex",
                "current",
                "source",
                "state"
            ]
        );
        assert_eq!(listed["missionList"], json!(["one.miz", "two.miz"]));
        assert_eq!(listed["listStartIndex"], json!(1));
        assert_eq!(listed["current"], json!(1));
        assert_eq!(listed["source"], json!("serverSettings.lua"));
        assert_eq!(listed["state"], json!("stopped"));
        let added = rig
            .control
            .mission(&server, "add", Some("three.miz"), None, DEFAULT_TIMEOUT)
            .expect("add");
        assert_eq!(
            keys(&added),
            ["profile", "index", "state", "source", "message"]
        );
        assert_eq!(added["index"], json!(3), "the appended entry's index");
        assert_eq!(
            added["message"],
            json!("added at index 3 in serverSettings.lua (stopped)")
        );
        let removed = rig
            .control
            .mission(&server, "rm", None, Some(1), DEFAULT_TIMEOUT)
            .expect("rm");
        assert_eq!(
            keys(&removed),
            ["profile", "index", "state", "source", "message"]
        );
        assert_eq!(
            removed["message"],
            json!("removed index 1 from serverSettings.lua (stopped)")
        );
        let settings = read_settings(&server);
        assert_eq!(
            settings.mission_list,
            ["two.miz", "three.miz"],
            "Python's `write(mission_list=['two.miz'])`, over the real append"
        );
        assert_eq!(
            (settings.list_start_index, settings.current),
            (1, 1),
            "`rm` writes only the mission list"
        );
        assert!(
            rig.host.spawns().is_empty(),
            "Python's `start.assert_not_called()`"
        );
        assert!(
            rig.host.kills().is_empty(),
            "offline list/add/rm touch no process"
        );
        assert_eq!(rig.host.list_calls(), 3, "one state lookup per verb");
    }

    #[test]
    fn test_client_load_uses_startup_without_server_settings() {
        let tmp = temp_dir("control-mission-client-load");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let miz = tmp.0.join("flight.miz");
        fs::write(&miz, b"MIZ").expect("write the fixture miz");
        let rig = Rig::new(config, vec![running(&client), gone(), gone()]);
        rig.hook.always(json!({"requested": true}));
        let result = rig
            .control
            .mission_opts(
                &client,
                "load",
                Some(&miz.display().to_string()),
                Some(1),
                5.0,
                true,
            )
            .expect("client load");
        assert_eq!(
            keys(&result),
            ["profile", "pid", "action", "message", "mission", "source", "method"],
            "`{{**start_result, 'mission', 'source', 'method'}}`"
        );
        assert_eq!(result["method"], json!("restart"));
        assert_eq!(result["source"], json!("startup"));
        assert_eq!(result["action"], json!("started"));
        assert_eq!(result["pid"], json!(77));
        let mission = result["mission"]
            .as_str()
            .expect("a mission path")
            .to_owned();
        assert_eq!(mission, resolved(&miz), "Python's `str(mission.resolve())`");
        assert!(
            !mission.starts_with(r"\\?\"),
            "no verbatim prefix: {mission}"
        );
        assert!(mission.ends_with("flight.miz"), "absolute: {mission}");
        let spawns = rig.host.spawns();
        assert_eq!(spawns.len(), 1, "one relaunch");
        assert!(spawns[0].0.ends_with("DCS.exe"), "the client exe");
        assert_eq!(
            spawns[0].1,
            ["--mission", mission.as_str(), "-w", "DCS"],
            "`--mission` and the resolved path are appended to the launch args"
        );
        assert!(
            client.launch_args.is_empty(),
            "the caller's profile keeps its own launch args"
        );
        assert_eq!(
            verbs(&rig.hook.calls()),
            ["shutdown"],
            "the client is stopped first, with no hook mission verb"
        );
        assert_eq!(sent(&rig.hook.calls(), "mission.stop"), 0);
        assert!(
            rig.hook.probe_calls().is_empty(),
            "a client never reaches `_state`"
        );
        assert!(
            rig.clock.sleeps().is_empty(),
            "the exit was seen on the first poll"
        );
        assert!(
            !tmp.0
                .join("DCS")
                .join("Config")
                .join("serverSettings.lua")
                .exists(),
            "no `serverSettings.lua` is read or written for a client"
        );
    }

    #[test]
    fn test_client_load_in_place_from_the_lobby() {
        let tmp = temp_dir("control-mission-client-inplace");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let miz = tmp.0.join("flight.miz");
        fs::write(&miz, b"MIZ").expect("write the fixture miz");
        let path = miz.display().to_string();
        let rig = Rig::new(config, vec![running(&client); 8]);
        rig.hook
            .reply(Ok(json!({"state": "at_lobby", "mission_loaded": false})));
        rig.hook.reply(Ok(json!({"started": true})));
        rig.hook.reply(Ok(json!({
            "state": "in_mission",
            "mission_loaded": true,
            "mission_filename": path,
            "mission": "flight"
        })));
        let result = rig
            .control
            .mission(&client, "load", Some(&path), None, 5.0)
            .expect("in-place load");
        assert_eq!(result["method"], json!("in_place"));
        assert_eq!(result["source"], json!("DCS.startMission"));
        assert_eq!(result["pid"], json!(42));
        assert!(rig.host.spawns().is_empty(), "the client process stays up");
        assert!(rig.host.kills().is_empty());
        assert_eq!(
            verbs(&rig.hook.calls()),
            ["status", "mission.start_sp", "status"]
        );
        let start = &rig.hook.calls()[1];
        assert_eq!(
            start.args.as_ref().and_then(|args| args.get("path")),
            Some(&json!(resolved(&miz)))
        );
        assert!(
            rig.clock.sleeps().is_empty(),
            "the first status poll was enough"
        );
    }

    #[test]
    fn test_client_load_stops_then_starts_in_place() {
        let tmp = temp_dir("control-mission-client-switch");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let miz = tmp.0.join("next.miz");
        fs::write(&miz, b"MIZ").expect("write the fixture miz");
        let path = resolved(&miz);
        let rig = Rig::new(config, vec![running(&client); 8]);
        rig.hook.reply(Ok(
            json!({"state": "in_mission", "mission_loaded": true, "mission": "old"}),
        ));
        rig.hook.reply(Ok(json!({"stopped": true})));
        rig.hook
            .reply(Ok(json!({"state": "at_lobby", "mission_loaded": false})));
        rig.hook.reply(Ok(json!({"started": true})));
        rig.hook.reply(Ok(json!({
            "state": "in_mission",
            "mission_loaded": true,
            "mission_filename": path,
            "mission": "next"
        })));
        let result = rig
            .control
            .mission(&client, "load", Some(&miz.display().to_string()), None, 5.0)
            .expect("switch");
        assert_eq!(result["method"], json!("in_place"));
        assert_eq!(
            verbs(&rig.hook.calls()),
            [
                "status",
                "mission.stop",
                "status",
                "mission.start_sp",
                "status"
            ]
        );
        assert!(rig.host.spawns().is_empty());
    }

    #[test]
    fn test_client_load_falls_back_to_restart_when_start_fails() {
        let tmp = temp_dir("control-mission-client-fallback");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let miz = tmp.0.join("flight.miz");
        fs::write(&miz, b"MIZ").expect("write the fixture miz");
        let rig = Rig::new(
            config,
            vec![
                running(&client),
                running(&client),
                running(&client),
                gone(),
                gone(),
            ],
        );
        rig.hook
            .reply(Ok(json!({"state": "at_lobby", "mission_loaded": false})));
        rig.hook.reply(Ok(json!({"started": false})));
        rig.hook.always(json!({"requested": true}));
        let result = rig
            .control
            .mission(&client, "load", Some(&miz.display().to_string()), None, 5.0)
            .expect("fallback restart");
        assert_eq!(result["method"], json!("restart"));
        assert_eq!(result["source"], json!("startup"));
        assert_eq!(rig.host.spawns().len(), 1);
        assert_eq!(
            verbs(&rig.hook.calls()),
            ["status", "mission.start_sp", "shutdown"]
        );
    }

    #[test]
    fn test_client_mission_launch_skips_stop_and_restarts() {
        let tmp = temp_dir("control-client-mission-launch");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).unwrap();
        let miz = tmp.0.join("next.miz");
        fs::write(&miz, b"MIZ").unwrap();
        let mut row: Value = serde_json::from_str(&running(&client)).unwrap();
        row["CommandLine"] = json!(format!(
            "{} --mission old.miz",
            row["CommandLine"].as_str().unwrap()
        ));
        let rig = Rig::new(
            config,
            vec![
                row.to_string(),
                running(&client),
                running(&client),
                gone(),
                gone(),
            ],
        );
        rig.hook.always(json!({"requested": true}));
        let result = rig
            .control
            .mission(&client, "load", Some(&miz.display().to_string()), None, 5.0)
            .unwrap();
        assert_eq!(result["method"], "restart");
        assert_eq!(verbs(&rig.hook.calls()), ["shutdown"]);
        assert_eq!(rig.host.spawns().len(), 1);
    }

    #[test]
    fn test_client_in_place_deadline_falls_back() {
        let tmp = temp_dir("control-client-load-timeout");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).unwrap();
        let miz = tmp.0.join("next.miz");
        fs::write(&miz, b"MIZ").unwrap();
        let rig = Rig::new(
            config,
            vec![
                running(&client),
                running(&client),
                running(&client),
                running(&client),
                gone(),
                gone(),
            ],
        );
        rig.hook.reply(Ok(json!({"state":"at_lobby"})));
        rig.hook.reply(Ok(json!({"started":true})));
        rig.hook.always(json!({"state":"at_lobby"}));
        let result = rig
            .control
            .mission(&client, "load", Some(&miz.display().to_string()), None, 1.0)
            .unwrap();
        assert_eq!(result["method"], "restart");
        assert_eq!(rig.host.spawns().len(), 1);
        assert_eq!(
            verbs(&rig.hook.calls()),
            ["status", "mission.start_sp", "status", "shutdown"]
        );
    }

    #[test]
    fn test_client_invalid_path_rejected_before_shutdown() {
        let tmp = temp_dir("control-mission-client-missing");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        let error = rig
            .control
            .mission(&client, "load", Some("missing.txt"), None, DEFAULT_TIMEOUT)
            .expect_err("a missing file is refused");
        assert_eq!(
            error.to_string(),
            "client mission load requires an existing .miz file"
        );
        assert!(matches!(error, ControlError::Control(_)));
        assert_eq!(
            rig.host.list_calls(),
            0,
            "no process query at all (Python's `stop.assert_not_called()`)"
        );
        assert!(rig.hook.calls().is_empty());
        assert!(rig.host.spawns().is_empty());
    }

    #[test]
    fn test_client_lists_and_kicks_rejected() {
        // The `mission` part of Python's test of the same name; its `kick` part
        // is `test_kick_rejects_a_client_profile`.
        let tmp = temp_dir("control-mission-client-list");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        for command in ["list", "run", "next", "add", "rm"] {
            let error = rig
                .control
                .mission(&client, command, Some("one.miz"), Some(1), DEFAULT_TIMEOUT)
                .expect_err("a client has no mission list");
            assert_eq!(
                error.to_string(),
                "mission lists are server-only; use mission load PATH on a running client"
            );
        }
        assert_eq!(
            rig.host.list_calls(),
            0,
            "no process query, so no `serversettings.read` either"
        );
        assert!(
            rig.hook.calls().is_empty(),
            "Python's `call.assert_not_called()`"
        );
    }

    #[test]
    fn test_invalid_indices_paths_and_timeouts_have_no_effects() {
        // The `mission` cases of Python's test of the same name, where
        // `find.assert_not_called()` is the point. Its `stop` case is
        // `test_stop_with_invalid_timeout_has_no_effects`.
        let tmp = temp_dir("control-mission-invalid");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let cases = [
            (
                "run",
                None,
                Some(0),
                DEFAULT_TIMEOUT,
                "mission index must be at least 1",
            ),
            (
                "rm",
                None,
                Some(-1),
                DEFAULT_TIMEOUT,
                "mission index must be at least 1",
            ),
            (
                "load",
                None,
                None,
                DEFAULT_TIMEOUT,
                "a mission path is required",
            ),
            (
                "add",
                Some(""),
                None,
                DEFAULT_TIMEOUT,
                "a mission path is required",
            ),
            (
                "next",
                None,
                None,
                f64::INFINITY,
                "timeout must be a finite positive number of seconds",
            ),
            (
                "next",
                None,
                None,
                0.0,
                "timeout must be a finite positive number of seconds",
            ),
            (
                "next",
                None,
                None,
                f64::NAN,
                "timeout must be a finite positive number of seconds",
            ),
            (
                "bogus",
                None,
                None,
                DEFAULT_TIMEOUT,
                "unknown mission command: bogus",
            ),
        ];
        for (command, path, index, timeout, text) in cases {
            let rig = Rig::new(config.clone(), vec![running(&server); 3]);
            rig.hook.probe_answer.set(true);
            let error = rig
                .control
                .mission(&server, command, path, index, timeout)
                .expect_err(command);
            assert_eq!(error.to_string(), text, "`{command}` is refused");
            assert!(
                matches!(error, ControlError::Control(_)),
                "`{command}` is a refusal"
            );
            assert_eq!(rig.host.list_calls(), 0, "`{command}` queries no process");
            assert!(
                rig.hook.probe_calls().is_empty(),
                "`{command}` probes nothing"
            );
            assert!(rig.hook.calls().is_empty(), "`{command}` sends nothing");
            assert!(rig.host.kills().is_empty(), "`{command}` kills nothing");
            assert!(rig.host.spawns().is_empty(), "`{command}` starts nothing");
        }
    }

    #[test]
    fn test_temporary_file_changes_require_stopped_process() {
        // The `mission_list_edit` case of Python's test of the same name; the
        // `hooks_install` case is in
        // `test_hooks_install_and_restore_require_stopped_process`.
        let tmp = temp_dir("control-mission-edit-running");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        let rig = Rig::new(config, vec![running(&server)]);
        let error = rig
            .control
            .mission_list_edit(&server, "add", Some("one.miz"), None)
            .expect_err("a running profile refuses the edit");
        assert_eq!(
            error.to_string(),
            "stop this profile before changing or restoring test files"
        );
        assert!(
            !tmp.0.join("DCS.Test").join(".dcsctl-harness").exists(),
            "Python's `snapshot.assert_not_called()`"
        );
        assert_eq!(
            rig.host.list_calls(),
            1,
            "one stopped check, then the refusal"
        );
    }

    #[test]
    fn test_state_reports_stopped_in_mission_and_idle() {
        // Python has no test for `_state`; all three answers and the probe cost
        // are checked directly.
        let tmp = temp_dir("control-state");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");

        // Stopped: one listing, and no probe at all.
        let rig = Rig::new(config.clone(), vec![gone()]);
        let (state, proc) = rig.control.state(&server).expect("state");
        assert_eq!(state, "stopped");
        assert!(proc.is_none(), "no process to act on");
        assert!(
            rig.hook.probe_calls().is_empty(),
            "a stopped profile is never probed"
        );
        assert_eq!(rig.host.list_calls(), 1, "one process query");

        // In mission: the ping is answered.
        let rig = Rig::new(config.clone(), vec![running(&server)]);
        rig.hook.probe_answer.set(true);
        let (state, proc) = rig.control.state(&server).expect("state");
        assert_eq!(state, "in_mission");
        assert_eq!(proc.expect("the running process").pid, 42);
        assert_eq!(
            rig.hook.probe_calls(),
            vec![(server.host.clone(), server.port)],
            "the selected profile is probed once"
        );
        assert_eq!(
            rig.hook.probe_timeouts(),
            vec![Duration::from_secs(2)],
            "Python's `client.probe` default timeout is 2 s"
        );

        // Idle: a process with no hook answer.
        let rig = Rig::new(config, vec![running(&server)]);
        let (state, proc) = rig.control.state(&server).expect("state");
        assert_eq!(state, "idle");
        assert_eq!(proc.expect("the running process").pid, 42);
        assert_eq!(
            rig.hook.probe_timeouts(),
            vec![client::PROBE_TIMEOUT],
            "the probe uses the shared 2 s constant"
        );
    }

    #[test]
    fn test_offline_stop_needs_no_settings_file() {
        // Python has no test here: `stop` answers before `serversettings.read`,
        // so a profile with no `serverSettings.lua` at all still succeeds.
        let tmp = temp_dir("control-mission-stop-offline");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        assert!(
            !settings_file(&server).exists(),
            "the fixture profile has no settings file"
        );
        let rig = Rig::new(config.clone(), vec![gone()]);
        let result = rig
            .control
            .mission(&server, "stop", None, None, DEFAULT_TIMEOUT)
            .expect("offline stop");
        assert_eq!(keys(&result), ["profile", "state", "message"]);
        assert_eq!(result["state"], json!("stopped"));
        assert_eq!(result["message"], json!("no mission running (stopped)"));

        // An idle profile answers the same way, and is left running.
        let rig = Rig::new(config, vec![running(&server)]);
        rig.hook.probe_answer.set(false);
        let result = rig
            .control
            .mission(&server, "stop", None, None, DEFAULT_TIMEOUT)
            .expect("idle stop");
        assert_eq!(result["state"], json!("idle"));
        assert_eq!(result["message"], json!("no mission running (idle)"));
        assert!(
            rig.host.kills().is_empty(),
            "`stop` returns before `_apply_and_boot` can kill"
        );
        assert!(rig.host.spawns().is_empty());
        assert!(
            rig.hook.calls().is_empty(),
            "offline `stop` sends no request"
        );
        assert!(
            !settings_file(&server).exists(),
            "`serversettings::read` is never reached"
        );
    }

    #[test]
    fn test_out_of_range_indices_and_an_empty_list_fail_before_the_kill() {
        // Python has no test for these: every command but `stop` and `add`
        // reads first, so the failure precedes the kill of an idle server.
        let tmp = temp_dir("control-mission-bounds");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        let untouched = settings_bytes(&server);
        for (command, index) in [("run", 3), ("rm", 3)] {
            let rig = Rig::new(config.clone(), vec![running(&server)]);
            rig.hook.probe_answer.set(false);
            let error = rig
                .control
                .mission(&server, command, None, Some(index), DEFAULT_TIMEOUT)
                .expect_err(command);
            assert_eq!(
                error.to_string(),
                format!("index {index} out of range (1..2)")
            );
            assert!(
                rig.host.kills().is_empty(),
                "`{command}` reads the list before it kills"
            );
            assert!(rig.host.spawns().is_empty());
            assert_eq!(
                rig.host.list_calls(),
                1,
                "the state lookup, and nothing after"
            );
        }
        assert_eq!(
            settings_bytes(&server),
            untouched,
            "a range failure writes nothing"
        );

        // `next` with an empty list.
        write_settings(&server, &[], 1, 1);
        let rig = Rig::new(config.clone(), vec![running(&server)]);
        rig.hook.probe_answer.set(false);
        let error = rig
            .control
            .mission(&server, "next", None, None, DEFAULT_TIMEOUT)
            .expect_err("an empty list");
        assert_eq!(error.to_string(), "mission list is empty");
        assert!(rig.host.kills().is_empty(), "caught before the kill");
        assert_eq!(rig.host.list_calls(), 1);

        // The same bounds apply to a stopped profile.
        write_settings(&server, &["one.miz"], 1, 1);
        let rig = Rig::new(config, vec![gone()]);
        assert_eq!(
            rig.control
                .mission(&server, "rm", None, Some(2), DEFAULT_TIMEOUT)
                .expect_err("past the end")
                .to_string(),
            "index 2 out of range (1..1)"
        );
    }

    #[test]
    fn test_load_appends_the_mission_before_the_index_write() {
        // Python has no test here. `load` calls `ensure_mission` inside the
        // apply closure, then writes the index fields in a second call; the
        // backup that second write makes shows both, in order.
        let tmp = temp_dir("control-mission-load-append");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        let rig = Rig::new(config, vec![gone(), gone()]);
        let result = rig
            .control
            .mission(
                &server,
                "load",
                Some("C:/Missions/three.miz"),
                None,
                DEFAULT_TIMEOUT,
            )
            .expect("load");
        assert_eq!(
            result["action"],
            json!("starting"),
            "a stopped profile starts"
        );
        assert_eq!(result["pid"], json!(77));
        let settings = read_settings(&server);
        assert_eq!(
            settings.mission_list,
            ["one.miz", "two.miz", "C:/Missions/three.miz"],
            "`ensure_mission` appended the new mission"
        );
        assert_eq!(
            (settings.list_start_index, settings.current),
            (3, 3),
            "both index fields point at the appended entry"
        );
        let backup = fs::read_to_string(backup_file(&server)).expect("read the backup");
        assert!(
            backup.contains("three.miz") && backup.contains("[\"current\"] = 1"),
            "the backup is the list write, taken before the index write: {backup}"
        );
        assert_eq!(
            rig.host.list_calls(),
            2,
            "the state lookup, then the start check"
        );
    }

    #[test]
    fn test_next_wraps_python_style_for_zero_and_negative_current() {
        // Python has no test here. `current % len + 1` with Python's flooring
        // `%`, so zero and negatives wrap forward, never backward.
        let tmp = temp_dir("control-mission-next-wrap");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        for (current, expected) in [(0, 1), (-1, 2), (-3, 2), (2, 1), (3, 2), (5, 2)] {
            write_settings(&server, &["one.miz", "two.miz"], 1, current);
            let rig = Rig::new(config.clone(), vec![gone(), gone()]);
            rig.control
                .mission(&server, "next", None, None, DEFAULT_TIMEOUT)
                .expect("next");
            let settings = read_settings(&server);
            assert_eq!(
                (settings.list_start_index, settings.current),
                (expected, expected),
                "`current` {current} wraps to {expected} in a two-entry list"
            );
            assert!(rig.host.kills().is_empty());
        }
    }

    #[test]
    fn test_client_stop_reaches_the_hook() {
        // Python has no test here: a client `stop` is one `mission.stop` request
        // with `None` args, whatever else the caller passed.
        let tmp = temp_dir("control-mission-client-stop");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({"requested": true}));
        let result = rig
            .control
            .mission(&client, "stop", Some("one.miz"), Some(9), DEFAULT_TIMEOUT)
            .expect("client stop");
        assert_eq!(
            result,
            json!({"requested": true}),
            "the hook reply passes through"
        );
        let calls = rig.hook.calls();
        assert_eq!(verbs(&calls), ["mission.stop"]);
        assert_eq!(calls[0].args, None, "`mission.stop` is sent with no args");
        assert_eq!(calls[0].timeout, client::DEFAULT_TIMEOUT);
        assert_eq!(rig.host.list_calls(), 0, "a client never reaches `_state`");
        assert!(rig.hook.probe_calls().is_empty());
        assert!(rig.host.spawns().is_empty(), "`stop` does not relaunch");
    }

    #[test]
    fn test_client_load_refuses_paths_that_are_not_an_existing_miz() {
        // Python has no test here: a non-`.miz` file, a file named `.miz`
        // (which `pathlib` says has no suffix), a directory, and a missing path
        // are all refused before anything is stopped.
        let tmp = temp_dir("control-mission-client-suffix");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        fs::write(tmp.0.join("flight.txt"), b"MIZ").expect("write a .txt file");
        fs::write(tmp.0.join(".miz"), b"MIZ").expect("write a dotfile named .miz");
        fs::create_dir_all(tmp.0.join("folder.miz")).expect("create a directory");
        let cases = [
            tmp.0.join("flight.txt"),
            tmp.0.join(".miz"),
            tmp.0.join("folder.miz"),
            tmp.0.join("gone.miz"),
        ];
        for path in cases {
            let rig = Rig::new(config.clone(), vec![running(&client), gone(), gone()]);
            rig.hook.always(json!({"requested": true}));
            let error = rig
                .control
                .mission(
                    &client,
                    "load",
                    Some(&path.display().to_string()),
                    None,
                    DEFAULT_TIMEOUT,
                )
                .expect_err("refused");
            assert_eq!(
                error.to_string(),
                "client mission load requires an existing .miz file",
                "{}",
                path.display()
            );
            assert_eq!(
                rig.host.list_calls(),
                0,
                "refused before any stop: {}",
                path.display()
            );
            assert!(rig.hook.calls().is_empty());
            assert!(rig.host.spawns().is_empty());
        }

        // An upper-case suffix passes, as Python's `.lower()` comparison allows.
        let miz = tmp.0.join("FLIGHT.MIZ");
        fs::write(&miz, b"MIZ").expect("write a .MIZ file");
        let rig = Rig::new(config, vec![running(&client), gone(), gone()]);
        rig.hook.always(json!({"requested": true}));
        let result = rig
            .control
            .mission(&client, "load", Some(&miz.display().to_string()), None, 5.0)
            .expect("FLIGHT.MIZ loads");
        assert_eq!(result["source"], json!("startup"));
        assert!(result["mission"]
            .as_str()
            .expect("a mission path")
            .ends_with("FLIGHT.MIZ"));
    }

    #[test]
    fn test_mission_list_edit_refusals_in_python_order() {
        // Python has no test for these refusals beyond the running profile; the
        // checks are pinned to their order by what each one does not reach.
        let tmp = temp_dir("control-mission-edit-refusals");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let client = config.profile(Some("client")).expect("client profile");
        let harness = tmp.0.join("DCS.Test").join(".dcsctl-harness");

        // Kind and command are one test, and run before any process query.
        for (profile, command, label) in [(&client, "add", "a client"), (&server, "list", "`list`")]
        {
            let rig = Rig::new(config.clone(), vec![running(profile)]);
            let error = rig
                .control
                .mission_list_edit(profile, command, Some("one.miz"), Some(1))
                .expect_err(label);
            assert_eq!(
                error.to_string(),
                "temporary mission edits require a server and add/rm"
            );
            assert_eq!(
                rig.host.list_calls(),
                0,
                "{label} is refused before any check"
            );
        }

        // A running profile is refused next, before any settings work.
        let rig = Rig::new(config.clone(), vec![running(&server)]);
        assert_eq!(
            rig.control
                .mission_list_edit(&server, "add", Some("one.miz"), None)
                .expect_err("running")
                .to_string(),
            "stop this profile before changing or restoring test files"
        );
        assert!(!harness.exists(), "no snapshot");

        // The `add` path is checked before the settings read: with no settings
        // file, a read would report that first.
        let rig = Rig::new(config.clone(), vec![gone()]);
        assert_eq!(
            rig.control
                .mission_list_edit(&server, "add", Some(""), None)
                .expect_err("no path")
                .to_string(),
            "a mission path is required"
        );
        assert!(!harness.exists(), "no snapshot");

        // `rm` bounds are read from the file, so a missing file is reported
        // first, and a bound failure snapshots nothing.
        let rig = Rig::new(config.clone(), vec![gone()]);
        assert_eq!(
            rig.control
                .mission_list_edit(&server, "rm", None, Some(9))
                .expect_err("no settings file")
                .to_string(),
            format!(
                "serverSettings.lua not found: {}",
                settings_file(&server).display()
            )
        );
        write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        for index in [None, Some(0), Some(3)] {
            let rig = Rig::new(config.clone(), vec![gone()]);
            let error = rig
                .control
                .mission_list_edit(&server, "rm", None, index)
                .expect_err("out of range");
            assert_eq!(error.to_string(), "mission index is out of range");
            assert_eq!(rig.host.list_calls(), 1, "one stopped check for {index:?}");
        }
        assert!(!harness.exists(), "a bound refusal snapshots nothing");
        assert_eq!(
            settings_bytes(&server),
            settings_text(&["one.miz", "two.miz"], 1, 1).into_bytes(),
            "nothing was edited"
        );

        // The snapshot sits outside the part that restores, so a snapshot that
        // cannot be made fails the edit with nothing written and nothing to
        // restore: `.dcsctl-harness` is a file, so `.dcsctl-harness/missions`
        // cannot be created and `exists()` was false.
        fs::write(
            tmp.0.join("DCS.Test").join(".dcsctl-harness"),
            b"not a directory",
        )
        .expect("occupy the snapshot root");
        let rig = Rig::new(config, vec![gone()]);
        let error = rig
            .control
            .mission_list_edit(&server, "add", Some("three.miz"), None)
            .expect_err("the snapshot cannot be made");
        assert!(
            matches!(error, ControlError::Harness(_)),
            "a snapshot failure keeps its own variant: {error}"
        );
        assert!(
            error.to_string().starts_with("cannot create "),
            "Python's io error text: {error}"
        );
        assert_eq!(
            settings_bytes(&server),
            settings_text(&["one.miz", "two.miz"], 1, 1).into_bytes(),
            "a failed snapshot edits nothing, and restores nothing"
        );
    }

    #[test]
    fn test_mission_list_edit_restores_a_snapshot_it_created() {
        // `require_stopped` sees nothing running, then `_state` sees a process
        // whose hook answers `ping` and refuses the list edit, so the inner
        // `mission` fails after the snapshot.
        let tmp = temp_dir("control-mission-edit-restore");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        let untouched = settings_bytes(&server);
        let cases = [
            ("add", Some("three.miz"), None, "mission.append"),
            ("rm", None, Some(1), "mission.delete"),
        ];
        for (command, path, index, verb) in cases {
            let rig = Rig::new(config.clone(), vec![gone(), running(&server)]);
            rig.hook.probe_answer.set(true);
            rig.hook.reply(Err(refused()));
            let error = rig
                .control
                .mission_list_edit(&server, command, path, index)
                .expect_err(command);
            assert_eq!(error.to_string(), "hook refused");
            assert_eq!(
                verbs(&rig.hook.calls()),
                [verb],
                "the live verb was refused"
            );
            assert_eq!(
                rig.host.list_calls(),
                2,
                "the stopped check, then the state lookup"
            );
            assert_eq!(
                settings_bytes(&server),
                untouched,
                "the snapshot was restored"
            );
            assert!(
                !tmp.0
                    .join("DCS.Test")
                    .join(".dcsctl-harness")
                    .join("missions")
                    .exists(),
                "the snapshot this call created is gone"
            );
        }
    }

    #[test]
    fn test_mission_list_edit_leaves_an_older_snapshot_in_place() {
        // `created` is decided before the snapshot: a snapshot from an earlier
        // call is neither restored nor removed by a failing edit.
        let tmp = temp_dir("control-mission-edit-older-snapshot");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz"], 1, 1);
        let original = settings_bytes(&server);
        harness::snapshot(&server, "missions").expect("snapshot the original");
        write_settings(&server, &["one.miz", "two.miz"], 1, 2);
        let current = settings_bytes(&server);
        let rig = Rig::new(config, vec![gone(), running(&server)]);
        rig.hook.probe_answer.set(true);
        rig.hook.reply(Err(refused()));
        let error = rig
            .control
            .mission_list_edit(&server, "add", Some("three.miz"), None)
            .expect_err("refused");
        assert_eq!(error.to_string(), "hook refused");
        assert_eq!(
            settings_bytes(&server),
            current,
            "the older snapshot was not restored over the current file"
        );
        assert!(
            tmp.0
                .join("DCS.Test")
                .join(".dcsctl-harness")
                .join("missions")
                .join("snapshot.json")
                .is_file(),
            "the older snapshot is intact"
        );
        // It restores when asked.
        let restored = rig
            .control
            .mission_list_restore(&server)
            .expect("restore the older snapshot");
        assert_eq!(keys(&restored), ["restored", "verified", "files"]);
        assert_eq!(
            settings_bytes(&server),
            original,
            "the original bytes came back"
        );
    }

    #[test]
    fn test_mission_list_restore_needs_a_stopped_server() {
        // Python has no test for `mission_list_restore`.
        let tmp = temp_dir("control-mission-restore");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config.clone(), vec![gone()]);
        assert_eq!(
            rig.control
                .mission_list_restore(&client)
                .expect_err("a client")
                .to_string(),
            "mission list restore requires a server profile"
        );
        assert_eq!(rig.host.list_calls(), 0, "the kind test comes first");

        let rig = Rig::new(config.clone(), vec![running(&server)]);
        assert_eq!(
            rig.control
                .mission_list_restore(&server)
                .expect_err("running")
                .to_string(),
            "stop this profile before changing or restoring test files"
        );

        write_settings(&server, &["one.miz"], 1, 1);
        let original = settings_bytes(&server);
        harness::snapshot(&server, "missions").expect("snapshot the settings");
        write_settings(&server, &["one.miz", "two.miz"], 2, 2);
        let rig = Rig::new(config, vec![gone()]);
        let restored = rig
            .control
            .mission_list_restore(&server)
            .expect("restore the settings");
        assert_eq!(keys(&restored), ["restored", "verified", "files"]);
        assert_eq!(restored["restored"], json!(true));
        assert_eq!(restored["verified"], json!(true));
        assert_eq!(
            restored["files"],
            json!([
                "Config/serverSettings.lua",
                "Config/serverSettings.lua.dcsctl.bak"
            ])
        );
        assert_eq!(settings_bytes(&server), original, "the edited list is gone");
        assert!(
            !tmp.0
                .join("DCS.Test")
                .join(".dcsctl-harness")
                .join("missions")
                .exists(),
            "the snapshot directory is removed"
        );
    }

    #[test]
    fn test_settings_errors_reach_the_caller_as_settings() {
        // Python raises `SettingsError` straight through `mission` and
        // `mission_list_edit`; the text is the whole contract.
        let tmp = temp_dir("control-mission-settings-error");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let text = format!(
            "serverSettings.lua not found: {}",
            settings_file(&server).display()
        );
        let rig = Rig::new(config.clone(), vec![gone()]);
        let error = rig
            .control
            .mission(&server, "list", None, None, DEFAULT_TIMEOUT)
            .expect_err("no settings file");
        assert!(
            matches!(error, ControlError::Settings(_)),
            "a settings failure keeps its own variant"
        );
        assert_eq!(error.to_string(), text, "Python's `SettingsError` text");

        let rig = Rig::new(config.clone(), vec![gone()]);
        let error = rig
            .control
            .mission(&server, "add", Some("one.miz"), None, DEFAULT_TIMEOUT)
            .expect_err("no settings file");
        assert!(matches!(error, ControlError::Settings(_)));
        assert_eq!(error.to_string(), text);

        let rig = Rig::new(config, vec![gone()]);
        let error = rig
            .control
            .mission_list_edit(&server, "rm", None, Some(1))
            .expect_err("no settings file");
        assert!(matches!(error, ControlError::Settings(_)));
        assert_eq!(error.to_string(), text);
        assert_eq!(
            rig.host.list_calls(),
            1,
            "the stopped check ran, then the read failed"
        );
    }

    #[test]
    fn test_events_and_wait_socket_timeout_and_validation() {
        let tmp = temp_dir("control-events-wait");
        let config = fixture(&tmp.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config, vec![]);
        rig.hook
            .reply(Ok(json!({ "seq": 3, "boot_id": "b1", "events": [] })));
        rig.hook.reply(Ok(
            json!({ "matched": { "seq": 4, "name": "sim_pause" }, "seq": 4, "boot_id": "b1" }),
        ));

        let ev = rig.control.events(&server, Some(2)).expect("events");
        assert_eq!(ev["seq"], json!(3));
        let w = rig
            .control
            .wait(&server, &["sim_pause".to_owned()], Some(3), 12.0)
            .expect("wait");
        assert_eq!(w["matched"]["name"], json!("sim_pause"));

        let calls = rig.hook.calls();
        assert_eq!(calls[0].cmd, "events");
        assert_eq!(calls[0].args, Some(json!({ "after_seq": 2 })));
        assert_eq!(calls[1].cmd, "wait");
        assert_eq!(
            calls[1].timeout,
            Duration::from_secs_f64(17.0),
            "wait socket timeout is wait timeout + 5 s"
        );

        assert!(rig.control.wait(&server, &[], None, 5.0).is_err());
        assert!(rig
            .control
            .wait(&server, &["sim_pause".to_owned()], None, 0.0)
            .is_err());
        assert!(rig
            .control
            .wait(&server, &["sim_pause".to_owned()], None, 601.0)
            .is_err());
    }

    #[test]
    fn test_client_join_ends_on_event_without_polling() {
        let tmp = temp_dir("control-join-event");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(json!({
            "requested": true, "code": 0, "join_id": 5, "event_seq": 10, "boot_id": "boot-a"
        })));
        rig.hook.reply(Ok(json!({
            "matched": { "seq": 11, "name": "join_end", "data": { "outcome": "sim_start", "join_id": 5 } },
            "seq": 11,
            "boot_id": "boot-a"
        })));
        rig.hook.reply(Ok(json!({
            "multiplayer": true,
            "mission": "MP",
            "my_player_id": 2,
            "mission_loaded": true,
            "state": "in_mission",
            "join_id": 5
        })));

        let result = rig
            .control
            .client_join(&client, "127.0.0.1", &json!(10308), "", 10.0)
            .expect("join via event");
        assert_eq!(result["joined"], json!(true));
        assert!(
            result.get("note").is_none(),
            "no fallback note on event path"
        );
        assert!(
            rig.clock.sleeps().is_empty(),
            "no polling sleep on event path"
        );
        let calls = rig.hook.calls();
        assert_eq!(calls[0].cmd, "client.join");
        assert_eq!(calls[1].cmd, "wait");
        assert_eq!(calls[1].args.as_ref().unwrap()["after_seq"], json!(10));
        assert_eq!(calls[2].cmd, "status");
    }

    #[test]
    fn test_client_join_already_ready_after_one_slice() {
        let tmp = temp_dir("control-join-slice");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(json!({
            "requested": true, "code": 0, "join_id": 5, "event_seq": 10, "boot_id": "boot-a"
        })));
        rig.hook.reply(Ok(json!({
            "matched": null, "seq": 10, "boot_id": "boot-a", "timed_out": true
        })));
        rig.hook.reply(Ok(json!({
            "multiplayer": true,
            "mission": "MP",
            "my_player_id": 2,
            "mission_loaded": true,
            "state": "in_mission",
            "join_id": 5
        })));

        let result = rig
            .control
            .client_join(&client, "127.0.0.1", &json!(10308), "", 30.0)
            .expect("already-ready state returns after one slice");
        assert_eq!(result["joined"], json!(true));
        assert!(
            result.get("note").is_none(),
            "slice timeout + ready status is not a polling fallback: {result}"
        );
        let calls = rig.hook.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1].cmd, "wait");
        assert_eq!(
            calls[1].args.as_ref().unwrap()["timeout"],
            json!(0.25),
            "wait slice equals client_join's 0.25 s poll step"
        );
        assert_eq!(
            calls[1].timeout,
            Duration::from_secs_f64(1.25),
            "wait socket timeout is slice + 1 s"
        );
        assert_eq!(calls[2].cmd, "status");
    }

    #[test]
    fn test_client_join_fallbacks_add_note() {
        for (name, wait_reply) in [
            (
                "gap",
                Ok(json!({ "gap": true, "oldest_seq": 12, "seq": 75, "boot_id": "boot-a" })),
            ),
            (
                "boot_id",
                Ok(json!({
                    "matched": { "seq": 1, "name": "join_end" },
                    "seq": 1,
                    "boot_id": "boot-new"
                })),
            ),
        ] {
            let tmp = temp_dir(&format!("control-join-fb-{name}"));
            let config = fixture(&tmp.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec![]);
            rig.hook.reply(Ok(json!({
                "requested": true, "code": 0, "join_id": 1, "event_seq": 10, "boot_id": "boot-a"
            })));
            rig.hook.reply(wait_reply);
            rig.hook.reply(Ok(json!({
                "multiplayer": true,
                "mission": "MP",
                "my_player_id": 2,
                "mission_loaded": true,
                "state": "in_mission",
                "join_id": 1
            })));

            let result = rig
                .control
                .client_join(&client, "127.0.0.1", &json!(10308), "", 10.0)
                .unwrap_or_else(|e| panic!("{name} fallback failed: {e}"));
            assert_eq!(result["joined"], json!(true), "{name}");
            assert!(
                result["note"]
                    .as_str()
                    .is_some_and(|s| s.contains("fell back to status polling")),
                "{name} must record fallback note: {result}"
            );
        }
    }

    #[test]
    fn test_client_leave_prehook_retry_and_event_path() {
        let tmp = temp_dir("control-leave-event");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        // Pre-hook connect-retry: first status is unreachable, second succeeds.
        rig.hook.reply(Err(HookError::Unreachable {
            host: "127.0.0.1".to_owned(),
            port: 7791,
            reason: "refused".to_owned(),
        }));
        rig.hook.reply(Ok(json!({
            "my_player_id": 2,
            "multiplayer": true,
            "server": false,
            "join_id": 4,
            "event_seq": 20,
            "boot_id": "b1"
        })));
        rig.hook.reply(Ok(json!({
            "requested": true, "join_id": 4, "event_seq": 20, "boot_id": "b1"
        })));
        rig.hook.reply(Ok(json!({
            "matched": { "seq": 21, "name": "net_disconnect" },
            "seq": 21,
            "boot_id": "b1"
        })));
        rig.hook.reply(Ok(json!({
            "disconnect_observed": true,
            "ready_to_join": true,
            "mission_loaded": false,
            "my_player_id": 0,
            "multiplayer": false,
            "join_id": 4
        })));

        let result = rig
            .control
            .client_leave(&client, 10.0)
            .expect("leave via event");
        assert_eq!(result["left"], json!(true));
        assert!(result.get("note").is_none());
        assert_eq!(rig.clock.sleeps().len(), 1, "only the pre-hook retry slept");
        let cmds: Vec<_> = rig.hook.calls().into_iter().map(|c| c.cmd).collect();
        assert_eq!(cmds, ["status", "status", "client.leave", "wait", "status"]);
    }

    #[test]
    fn test_start_mission_mp_uses_player_slot_and_sim_resume_events() {
        let tmp = temp_dir("control-start-event");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        fs::create_dir_all(client.writedir_path.join("Logs")).expect("logs dir");
        fs::write(client.writedir_path.join("Logs").join("dcs.log"), "").expect("empty log");

        let rig = Rig::new(config, vec![]);
        // Initial status: MP, no player_unit yet.
        rig.hook.reply(Ok(json!({
            "multiplayer": true,
            "model_time": 10.0,
            "paused": true,
            "player_unit": null,
            "event_seq": 30,
            "boot_id": "b1"
        })));
        // Wait for player_slot.
        rig.hook.reply(Ok(json!({
            "matched": { "seq": 31, "name": "player_slot" },
            "seq": 31,
            "boot_id": "b1"
        })));
        // Status confirms player_unit.
        rig.hook.reply(Ok(json!({
            "player_unit": 9,
            "event_seq": 31,
            "boot_id": "b1"
        })));
        // mission.start
        rig.hook.reply(Ok(json!({
            "requested": true,
            "event_seq": 31,
            "boot_id": "b1"
        })));
        // Wait for sim_resume, and write spawn marker to dcs.log when wait is called.
        let log_path = client.writedir_path.join("Logs").join("dcs.log");
        rig.hook.act_on_call(4, move || {
            fs::write(
                &log_path,
                "2026-11-23 20:00:00.000 INFO    APP (Main): MissionSpawn:spawnLocalPlayer 9\n",
            )
            .expect("write spawn marker");
        });
        rig.hook.reply(Ok(json!({
            "matched": { "seq": 32, "name": "sim_resume" },
            "seq": 32,
            "boot_id": "b1"
        })));
        // Status after sim_resume shows advancing model_time, unpaused, player_unit.
        rig.hook.reply(Ok(json!({
            "model_time": 10.5,
            "paused": false,
            "player_unit": 9
        })));

        let result = rig
            .control
            .start_mission(&client, 10.0, &json!(0))
            .expect("start_mission via events");
        assert_eq!(result["started"], json!(true));
        assert_eq!(result["player_unit"], json!(9));
        assert!(result.get("note").is_none());
        assert!(
            rig.clock.sleeps().is_empty(),
            "no polling sleep on event path"
        );
        let cmds: Vec<_> = rig.hook.calls().into_iter().map(|c| c.cmd).collect();
        assert_eq!(
            cmds,
            [
                "status",
                "wait",
                "status",
                "mission.start",
                "wait",
                "status"
            ]
        );
    }

    #[test]
    fn test_wait_socket_timeout_keeps_using_wait_without_fallback_note() {
        let tmp = temp_dir("control-wait-timeout-continues");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(json!({
            "requested": true, "code": 0, "join_id": 5, "event_seq": 10, "boot_id": "boot-a"
        })));
        // First wait slice and post-slice status both time out (frozen hook).
        rig.hook.reply(Err(HookError::Unreachable {
            host: "127.0.0.1".to_owned(),
            port: 7791,
            reason: "timed out".to_owned(),
        }));
        rig.hook.reply(Err(HookError::Unreachable {
            host: "127.0.0.1".to_owned(),
            port: 7791,
            reason: "timed out".to_owned(),
        }));
        // Next slice still uses `wait` and succeeds without a fallback note.
        rig.hook.reply(Ok(json!({
            "matched": { "seq": 11, "name": "join_end", "data": { "outcome": "sim_start", "join_id": 5 } },
            "seq": 11,
            "boot_id": "boot-a"
        })));
        rig.hook.reply(Ok(json!({
            "multiplayer": true,
            "mission": "MP",
            "my_player_id": 2,
            "mission_loaded": true,
            "state": "in_mission",
            "join_id": 5
        })));

        let result = rig
            .control
            .client_join(&client, "127.0.0.1", &json!(10308), "", 10.0)
            .expect("join continues waiting on events after socket timeout");
        assert_eq!(result["joined"], json!(true));
        assert!(
            result.get("note").is_none(),
            "socket timeout during wait must not add fallback note: {result}"
        );
        let cmds: Vec<_> = rig.hook.calls().into_iter().map(|c| c.cmd).collect();
        assert_eq!(cmds, ["client.join", "wait", "status", "wait", "status"]);
    }

    #[test]
    fn test_start_mission_no_ending_event_finishes_within_one_poll_step() {
        let tmp = temp_dir("control-start-no-event-slice");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        fs::create_dir_all(client.writedir_path.join("Logs")).expect("logs dir");
        let log_path = client.writedir_path.join("Logs").join("dcs.log");
        fs::write(&log_path, "").expect("empty log");

        let rig = Rig::new(config, vec![]);
        // Initial status: MP, already slotted, model_time 10.0.
        rig.hook.reply(Ok(json!({
            "multiplayer": true,
            "model_time": 10.0,
            "paused": false,
            "player_unit": 9,
            "event_seq": 30,
            "boot_id": "b1"
        })));
        // mission.start
        rig.hook.reply(Ok(json!({
            "requested": true,
            "event_seq": 30,
            "boot_id": "b1"
        })));
        // First wait slice (0.1 s): no event, advances clock by 0.1 s, status not ready yet.
        let clock_1 = Arc::clone(&rig.clock);
        rig.hook.act_on_call(2, move || clock_1.advance(0.1));
        rig.hook.reply(Ok(json!({
            "matched": null, "seq": 30, "boot_id": "b1", "timed_out": true
        })));
        rig.hook.reply(Ok(json!({
            "model_time": 10.0, "paused": false, "player_unit": 9, "event_seq": 30
        })));
        // Second wait slice (0.1 s): spawn marker lands at t=0.1, slice ends at t=0.2, no event.
        let clock_2 = Arc::clone(&rig.clock);
        rig.hook.act_on_call(4, move || {
            clock_2.advance(0.1);
            fs::write(
                &log_path,
                "2026-11-23 20:00:00.000 INFO    APP (Main): MissionSpawn:spawnLocalPlayer 9\n",
            )
            .expect("write spawn marker");
        });
        rig.hook.reply(Ok(json!({
            "matched": null, "seq": 30, "boot_id": "b1", "timed_out": true
        })));
        rig.hook.reply(Ok(json!({
            "model_time": 10.5, "paused": false, "player_unit": 9, "event_seq": 30
        })));

        let result = rig
            .control
            .start_mission(&client, 10.0, &json!(0))
            .expect("start_mission finishes without ending event");
        assert_eq!(result["started"], json!(true));
        assert!(result.get("note").is_none());
        assert!(
            rig.clock.now() <= 0.2 + 1e-9,
            "finished within one 0.1 s step of becoming ready at 0.1 s, got {}",
            rig.clock.now()
        );
        let calls = rig.hook.calls();
        assert_eq!(calls[2].cmd, "wait");
        assert_eq!(calls[2].args.as_ref().unwrap()["timeout"], json!(0.1));
        assert_eq!(calls[2].timeout, Duration::from_secs_f64(1.1));
    }

    #[test]
    fn minimized_client_error_and_restore() {
        let tmp = temp_dir("minimized-client");
        let config = fixture(&tmp.0);
        for kind in ["client", "server"] {
            let profile = config.profile(Some(kind)).unwrap();
            let mut rig = Rig::new(config.clone(), vec![running(&profile); 12]);
            let backend = FakeRecordBackend::new();
            let state = backend.minimized.clone();
            state.set(true);
            rig.control = rig.control.with_record_backend(Box::new(backend));
            rig.hook.reply(Err(HookError::Unreachable {
                host: "localhost".into(),
                port: 1,
                reason: "timeout".into(),
            }));
            let error = rig
                .control
                .call(&profile, "ping", None)
                .unwrap_err()
                .to_string();
            assert_eq!(
                error.starts_with("DCS window is minimized;"),
                kind == "client"
            );
            rig.control.restore_client_window(&profile, true).unwrap();
            assert_eq!(state.get(), kind == "server");
            rig.hook.always(json!({}));
            let status = rig.control.status(&profile).unwrap();
            assert_eq!(status.get("window").is_some(), kind == "client");
        }
    }

    #[test]
    fn window_restore_failure_and_success_fast_path() {
        let tmp = temp_dir("window-fast-path");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).unwrap();
        let mut rig = Rig::new(config, vec![running(&client); 10]);
        let mut backend = FakeRecordBackend::new();
        let queries = backend.queries.clone();
        let state = backend.minimized.clone();
        backend.fail_restore = true;
        rig.control = rig.control.with_record_backend(Box::new(backend));
        rig.hook.always(json!({}));
        rig.control.call(&client, "ping", None).unwrap();
        assert_eq!(queries.get(), 0);
        rig.control.restore_client_window(&client, true).unwrap();
        state.set(true);
        assert_eq!(
            rig.control
                .restore_client_window(&client, true)
                .unwrap_err()
                .to_string(),
            "DCS window remained minimized after restore"
        );
        assert_eq!(rig.hook.calls().len(), 1);
        state.set(false);
        rig.hook.reply(Err(HookError::Unreachable {
            host: "localhost".into(),
            port: 1,
            reason: "timeout".into(),
        }));
        assert!(rig
            .control
            .call(&client, "ping", None)
            .unwrap_err()
            .to_string()
            .starts_with("no response from hook"));
    }

    struct FakeRecordBackend {
        calls: std::sync::Mutex<Vec<String>>,
        minimized: std::rc::Rc<Cell<bool>>,
        queries: std::rc::Rc<Cell<usize>>,
        fail_restore: bool,
    }

    impl FakeRecordBackend {
        fn new() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
                minimized: std::rc::Rc::new(Cell::new(false)),
                queries: std::rc::Rc::new(Cell::new(0)),
                fail_restore: false,
            }
        }
    }

    impl RecordBackend for FakeRecordBackend {
        fn window_state(&self, _pid: u32) -> Option<record::WindowState> {
            self.queries.set(self.queries.get() + 1);
            Some(record::WindowState {
                minimized: self.minimized.get(),
                foreground: false,
            })
        }
        fn restore_window(&self, _pid: u32) -> Result<(), String> {
            if self.fail_restore {
                return Err("DCS window remained minimized after restore".to_owned());
            }
            self.minimized.set(false);
            Ok(())
        }
        fn screenshot_wgc(
            &self,
            pid: u32,
            path: &Path,
            _focus: bool,
            _restore: bool,
        ) -> Result<(Value, bool), String> {
            self.calls.lock().unwrap().push("wgc".to_owned());
            Ok((
                json!({
                    "path": path.display().to_string(),
                    "pid": pid,
                    "width": 1920,
                    "height": 1200,
                    "method": "wgc"
                }),
                false,
            ))
        }

        fn start_recording(
            &self,
            _profile: &Profile,
            _pid: u32,
            output: &Path,
            fps: u32,
            _max_seconds: u32,
            _restore: bool,
        ) -> Result<Value, String> {
            self.calls.lock().unwrap().push("start".to_owned());
            Ok(json!({
                "id": "rec-fake",
                "pid": 9001,
                "output": output.display().to_string(),
                "width": 1920,
                "height": 1200,
                "fps": fps,
                "encoder": "software",
                "foreground": false
            }))
        }

        fn stop_recording(&self, _profile: &Profile, id: Option<&str>) -> Result<Value, String> {
            self.calls.lock().unwrap().push("stop".to_owned());
            Ok(json!({
                "id": id.unwrap_or("rec-fake"),
                "output": "out.mp4",
                "size": 4096,
                "duration": 2.0,
                "frames_written": 60,
                "frames_repeated": 12,
                "encoder": "software"
            }))
        }
    }

    #[test]
    fn test_record_seconds_and_until_with_fake_hook() {
        let tmp = temp_dir("control-record");
        let config = fixture(&tmp.0);
        let client = config.profile(Some("client")).expect("client profile");
        let rig = Rig::new(config.clone(), vec![running(&client), running(&client)]);
        let control = rig
            .control
            .with_record_backend(Box::new(FakeRecordBackend::new()));

        let sec_res = control
            .record(&client, "a.mp4", Some(3.0), &[], 45.0, 30, 600, false)
            .expect("record --seconds");
        assert_eq!(sec_res["frames_written"], json!(60));
        assert_eq!(sec_res["foreground"], json!(false));
        assert_eq!(rig.clock.sleeps(), vec![3.0]);

        rig.hook
            .reply(Ok(json!({ "seq": 10, "boot_id": "b1", "events": [] })));
        rig.hook.reply(Ok(json!({
            "matched": { "seq": 11, "name": "sim_pause" },
            "seq": 11,
            "boot_id": "b1"
        })));
        let until_res = control
            .record(
                &client,
                "b.mp4",
                None,
                &["sim_pause".to_owned()],
                20.0,
                30,
                600,
                false,
            )
            .expect("record --until");
        assert_eq!(until_res["matched"]["name"], json!("sim_pause"));
        assert_eq!(until_res["foreground"], json!(false));
        let calls = rig.hook.calls();
        assert_eq!(calls[0].cmd, "events");
        assert_eq!(calls[1].cmd, "wait");
        assert_eq!(
            calls[1].args,
            Some(json!({ "until": ["sim_pause"], "timeout": 20.0, "after_seq": 10 }))
        );
    }
}
