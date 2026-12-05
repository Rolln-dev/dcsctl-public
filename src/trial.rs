//! Lua trials: run Lua against an unchanged mission on a dedicated server.
//!
//! Execution context: library code reached by the CLI (`dcsctl trial`), the MCP
//! server (`dcs_lua_trial`, `dcs_lua`) and `scenario` (operation `lua_trial`).
//! A trial loads `mission` unchanged through the ordinary `mission load` path
//! (a live switch when the hook answers, otherwise a `serverSettings.lua` edit
//! plus a start), pauses the simulation, injects each step through the hook's
//! `lua.exec` in state `mission-env`, unpauses, then polls the model clock and
//! the new log bytes until a stop condition. Afterwards it pauses the mission
//! and leaves the server running, or stops the server when `stop` is set.
//!
//! Side effects: a mission load, pause/unpause and stop on the selected
//! profile; `<writedir>/.dcsctl-trial.lock` held for the whole run, which
//! serializes trials between separate dcsctl and dcsctl-mcp processes; reads of
//! the profile's `Logs/dcs.log`, of the mission, of each step file, and of the
//! optional `<mission>.try.json` sidecar. The mission archive is never copied
//! or edited, so what runs is exactly what the caller named.
//!
//! Every check that can fail without DCS - profile kind, mission file, step
//! files, sidecar, number ranges, event regex - runs before the first request,
//! so an invalid trial never touches the simulator. A step that fails to
//! compile or raise is a normal result (`ok: false`); transport, process,
//! settings and readiness failures are infrastructure failures, which stop the
//! server this run started before returning an error.
//!
//! The readiness signal is a `Loading mission:` line appearing in the log past
//! the offset recorded before the load, combined with `status` reporting
//! `paused` or `in_mission` after that line, so a previous mission's state can
//! never satisfy a new trial.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use fancy_regex::Regex;
use serde_json::{json, Map, Value};

use crate::config::Profile;
use crate::control::{py_suffix, resolve_existing, ControlError, DcsControl, DEFAULT_TIMEOUT};
use crate::harness;
use crate::pyfmt;

/// Model seconds to run when `seconds` is not given.
pub const DEFAULT_SECONDS: i64 = 60;

/// Model seconds to wait after the `until_event` event.
pub const DEFAULT_UNTIL_GRACE: f64 = 5.0;

/// Default `event_pattern`: the MMCP observer's event lines.
pub const DEFAULT_EVENT_PATTERN: &str = r"\[MMCP\]";

/// Largest accepted `seconds`, so a trial cannot hold a profile for a day.
pub const MAX_SECONDS: i64 = 3600;

/// Largest accepted `until_grace`.
pub const MAX_UNTIL_GRACE: f64 = 60.0;

/// Wall-clock seconds allowed for one injected step: a 5 MB MOOSE load through
/// the hook's own file read is far past the 5 s default hook timeout.
pub const INJECT_TIMEOUT: f64 = 60.0;

/// Seconds between polls of status and the log.
pub const POLL_SECONDS: f64 = 0.5;

/// Wall seconds added to `seconds` for the run after unpausing: a slow or
/// stuttering simulation still reaches its model-time target.
pub const DEADLINE_EXTRA: f64 = 150.0;

/// Wall seconds allowed from the load until the mission is ready. A cold
/// dedicated server boot plus mission load can take minutes, so readiness has
/// its own budget, separate from the run's deadline.
pub const READY_TIMEOUT: f64 = 300.0;

/// Distinct script errors reported before `errors_dropped` counts the rest.
pub const MAX_ERRORS: usize = 50;

/// Event lines reported before `events_dropped` counts the rest.
pub const MAX_EVENTS: usize = 200;

/// Traceback lines kept per script error.
pub const MAX_TRACEBACK: usize = 40;

/// How many log lines after an error still count as its traceback.
pub const TRACEBACK_WINDOW: usize = 100;

/// Name of the per-profile exclusive trial lock under the profile writedir.
pub const LOCK_NAME: &str = ".dcsctl-trial.lock";

/// Hook states that mean a mission is loaded and controllable.
pub const READY_STATES: [&str; 2] = ["paused", "in_mission"];

/// The DCS log line that marks a mission start, on a cold boot and on a warm
/// live switch alike (moose-mcp `sim_log` reads the same line as the session
/// mission): `INFO ASYNCNET (Main): Loading mission: "<path>"`.
pub const MISSION_MARKER: &str = "Loading mission:";

/// Mission-env Lua sent before the first step: DCS's modal script error box
/// freezes a dedicated server until someone clicks OK (seen live 2026-11-04).
pub const ERROR_BOX_OFF: &str = "env.setErrorMessageBoxEnabled(false)";

/// `Mission script error:` at level `ERROR`: an unprotected script error.
const MISSION_ERROR_PREFIX: &str = "Mission script error:";

/// `Error in timer function:` at level `INFO`: a protected call's error.
const TIMER_ERROR_PREFIX: &str = "Error in timer function:";

/// The first traceback line, logged as its own `SCRIPTING` line.
const STACK_TRACE: &str = "stack traceback:";

/// Refusal text for a step list that is not an array of step objects.
const STEPS_SHAPE: &str = "steps must be an array of {file} or {code} objects";

/// A DCS log line prefix: `YYYY-MM-DD HH:MM:SS.mmm LEVEL SUBSYS (Thread): text`.
/// Lines without it are continuations (tracebacks, config dumps) belonging to
/// the timestamped line above, exactly as moose-mcp `sim_log` treats them.
static TS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{3}) (\S+)[ \t]+(.*?) ?\(([^)]*)\):(.*)$")
        .expect("the DCS log line pattern is valid")
});

/// `SCRIPTING` as a subsystem, in any case, which is where script errors come from.
static SCRIPTING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^SCRIPTING$").expect("the subsystem pattern is valid"));

/// Digits, collapsed to `#` when two script errors are compared.
static DIGITS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d+").expect("the digit pattern is valid"));

/// Whitespace runs, collapsed to one space in a deduplication key.
static SPACES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("the space pattern is valid"));

/// One `key=value` field of an event line.
static FIELD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z_][A-Za-z0-9_]*)=([^=\s]*)$").expect("the field pattern is valid")
});

/// One injection step of a trial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// A Lua file the hook reads itself, so a multi-megabyte framework never
    /// crosses the socket.
    File(PathBuf),
    /// Inline Lua, sent as `lua.exec` `code`.
    Code(String),
}

impl Step {
    /// The name the result reports for this step: the file path, or `code`.
    pub fn source(&self) -> String {
        match self {
            Step::File(path) => path.display().to_string(),
            Step::Code(_) => "code".to_owned(),
        }
    }

    /// The `lua.exec` arguments for this step. A file step names the file and
    /// lets the hook derive the chunk name, so a traceback cites the file.
    fn exec_args(&self) -> Value {
        match self {
            Step::File(path) => {
                pyfmt::object(vec![("file".to_owned(), json!(path.display().to_string()))])
            }
            Step::Code(code) => pyfmt::object(vec![("code".to_owned(), json!(code))]),
        }
    }
}

/// One Lua trial, as the CLI, MCP and scenario front ends express it.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// The `.miz` to load unchanged.
    pub mission: String,
    /// Steps to inject, in load order (the sidecar's steps go around these).
    pub steps: Vec<Step>,
    /// Model seconds to run after injection.
    pub seconds: i64,
    /// Event name that ends the run, when given.
    pub until_event: Option<String>,
    /// Model seconds after `until_event` before the run returns.
    pub until_grace: f64,
    /// Stop at the first script error; false is `--keep-going`.
    pub stop_on_error: bool,
    /// Regex selecting the event lines to collect.
    pub event_pattern: String,
    /// Stop the server at the end instead of pausing the mission.
    pub stop: bool,
    /// Seconds per process-exit wait, as `mission load` takes it.
    pub timeout: f64,
}

/// Build [`Options`] from the named arguments the MCP tool and the scenario
/// step send, applying the documented defaults. Types arrive pydantic-lax, so
/// an integral float reads as the integer the schema promised and a value is
/// tested for truthiness the way `scenario` tests its own.
pub fn options_from_args(args: &Map<String, Value>) -> Result<Options, ControlError> {
    let mission = args
        .get("mission")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ControlError::Control("mission must be a path".to_owned()))?
        .to_owned();
    let steps = steps_from_value(args.get("steps").unwrap_or(&Value::Null))?;
    let want = |name: &str, range: &str| ControlError::Control(format!("{name} must be {range}"));
    let seconds = match args.get("seconds") {
        None => DEFAULT_SECONDS,
        Some(value) => {
            let whole = as_py_int(value)
                .filter(|whole| (0..=MAX_SECONDS).contains(whole))
                .ok_or_else(|| {
                    want(
                        "seconds",
                        &format!("a whole number of seconds from 0 to {MAX_SECONDS}"),
                    )
                })?;
            whole
        }
    };
    let until_event = match args.get("until_event") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(_) => return Err(want("until_event", "an event name")),
    };
    let until_grace = match args.get("until_grace") {
        None => DEFAULT_UNTIL_GRACE,
        Some(value) => {
            let grace = py_real(value)
                .ok()
                .filter(|grace| (0.0..=MAX_UNTIL_GRACE).contains(grace))
                .ok_or_else(|| {
                    want(
                        "until_grace",
                        &format!("a finite number of model seconds from 0 to {MAX_UNTIL_GRACE}"),
                    )
                })?;
            grace
        }
    };
    let event_pattern = match args.get("event_pattern") {
        None | Some(Value::Null) => DEFAULT_EVENT_PATTERN.to_owned(),
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(_) => return Err(want("event_pattern", "a regex")),
    };
    compile_pattern(&event_pattern)?;
    Ok(Options {
        mission,
        steps,
        seconds,
        until_event,
        until_grace,
        stop_on_error: truthy(args.get("stop_on_error").unwrap_or(&json!(true))),
        event_pattern,
        stop: truthy(args.get("stop").unwrap_or(&json!(false))),
        timeout: match args.get("timeout") {
            None | Some(Value::Null) => DEFAULT_TIMEOUT,
            Some(value) => py_real(value)?,
        },
    })
}

/// Compile the caller's event pattern, with a refusal that names it.
fn compile_pattern(pattern: &str) -> Result<Regex, ControlError> {
    Regex::new(pattern).map_err(|e| {
        ControlError::Control(format!(
            "event_pattern is not a valid regex: {pattern} ({e})"
        ))
    })
}

/// One step list as JSON: an array where each item has exactly one of `file`
/// and `code`. Every `file` is resolved and read here, so a missing or
/// non-UTF-8 script fails before DCS is touched.
pub fn steps_from_value(value: &Value) -> Result<Vec<Step>, ControlError> {
    let items = value
        .as_array()
        .ok_or_else(|| ControlError::Control(STEPS_SHAPE.to_owned()))?;
    let mut steps = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let fields = item.as_object();
        let code = fields.and_then(|fields| fields.get("code"));
        let file = fields.and_then(|fields| fields.get("file"));
        match (code, file) {
            (Some(Value::String(text)), None) if !text.is_empty() => {
                steps.push(Step::Code(text.clone()));
            }
            (None, Some(value)) => steps.push(Step::File(existing_script(value, index)?)),
            _ => {
                return Err(ControlError::Control(format!(
                    "steps[{index}] needs exactly one of file or code"
                )));
            }
        }
    }
    Ok(steps)
}

/// A step file that exists and reads as UTF-8, resolved to an absolute path.
fn existing_script(value: &Value, index: usize) -> Result<PathBuf, ControlError> {
    let text = value
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ControlError::Control(format!("steps[{index}] needs a file path")))?;
    let path = resolve_existing(text).ok_or_else(|| {
        ControlError::Control(format!(
            "steps[{index}] file is not an existing file: {text}"
        ))
    })?;
    pyfmt::read_text_py(&path).map_err(|e| {
        ControlError::Control(format!(
            "steps[{index}] file is not readable UTF-8: {} ({e})",
            path.display()
        ))
    })?;
    Ok(path)
}

/// `<mission>.try.json`, the scenario sidecar: steps loaded before and after
/// the caller's, with no mission editing. Files resolve against the sidecar's
/// folder, exactly as try-script read them.
#[derive(Debug, PartialEq, Eq)]
struct Sidecar {
    /// The sidecar path, named in every refusal and note.
    path: PathBuf,
    /// Steps loaded before the caller's.
    before: Vec<Step>,
    /// Steps loaded after the caller's.
    after: Vec<Step>,
}

/// Read the sidecar beside `mission`: `None` when there is none, an error
/// naming the file when it is malformed, so a bad sidecar never reaches DCS.
fn sidecar(mission: &Path) -> Result<Option<Sidecar>, ControlError> {
    let path = PathBuf::from(format!("{}.try.json", mission.display()));
    if !path.is_file() {
        return Ok(None);
    }
    let text = pyfmt::read_text_py(&path)
        .map_err(|e| ControlError::Control(sidecar_text(&path, &format!("cannot read: {e}"))))?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|e| ControlError::Control(sidecar_text(&path, &format!("not valid JSON: {e}"))))?;
    let fields = root
        .as_object()
        .ok_or_else(|| ControlError::Control(sidecar_text(&path, "not a JSON object")))?;
    let mut scenario = Sidecar {
        path: path.clone(),
        before: Vec::new(),
        after: Vec::new(),
    };
    sidecar_steps(&mut scenario.before, fields.get("before"), "before", &path)?;
    sidecar_steps(&mut scenario.after, fields.get("after"), "after", &path)?;
    Ok(Some(scenario))
}

/// One sidecar list (`before` or `after`), accepting `{"file"}` and
/// `{"inline"}` items.
fn sidecar_steps(
    steps: &mut Vec<Step>,
    value: Option<&Value>,
    key: &str,
    path: &Path,
) -> Result<(), ControlError> {
    let items = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Err(ControlError::Control(sidecar_text(
                path,
                &format!("{key} must be an array"),
            )))
        }
    };
    for (index, item) in items.iter().enumerate() {
        steps.push(sidecar_step(item, index, key, path)?);
    }
    Ok(())
}

/// One sidecar step: `{"file": relative}` under the sidecar's folder, or
/// `{"inline": LUA}`.
fn sidecar_step(item: &Value, index: usize, key: &str, path: &Path) -> Result<Step, ControlError> {
    let refusal = |reason: String| {
        ControlError::Control(sidecar_text(path, &format!("{key}[{index}] {reason}")))
    };
    let fields = item.as_object();
    let inline = fields.and_then(|fields| fields.get("inline"));
    let file = fields.and_then(|fields| fields.get("file"));
    match (inline, file) {
        (Some(Value::String(text)), None) => Ok(Step::Code(text.clone())),
        (None, Some(Value::String(text))) => {
            let joined = path
                .parent()
                .unwrap_or(Path::new("."))
                .join(text)
                .display()
                .to_string();
            let resolved = resolve_existing(&joined)
                .ok_or_else(|| refusal(format!("file is not an existing file: {joined}")))?;
            pyfmt::read_text_py(&resolved).map_err(|e| {
                ControlError::Control(sidecar_text(
                    path,
                    &format!(
                        "{key}[{index}] file is not readable UTF-8: {} ({e})",
                        resolved.display()
                    ),
                ))
            })?;
            Ok(Step::File(resolved))
        }
        _ => Err(refusal("needs exactly one of file or inline".to_owned())),
    }
}

/// A sidecar refusal: the file, then the reason.
fn sidecar_text(path: &Path, reason: &str) -> String {
    format!("{}: {reason}", path.display())
}

/// Python's `bool(value)` for an argument MCP or scenario supplied.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(on) => *on,
        Value::Number(number) => number.as_f64().is_some_and(|float| float != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// Python's `int(value)` for an argument that promised an integer: an integer,
/// an integral float, a bool, or a plain integer in a string.
fn as_py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(on) => Some(i64::from(*on)),
        Value::Number(number) if !number.is_f64() => number.as_i64(),
        Value::Number(number) => number
            .as_f64()
            .filter(|float| float.fract() == 0.0 && float.is_finite())
            .map(|float| float as i64),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// A finite number for an argument that promised one, as `scenario` reads one.
fn py_real(value: &Value) -> Result<f64, ControlError> {
    let number = match value {
        Value::Bool(on) => f64::from(*on),
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => text.trim().parse::<f64>().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    if number.is_finite() {
        Ok(number)
    } else {
        Err(ControlError::Control(
            "timeout must be a finite positive number of seconds".to_owned(),
        ))
    }
}

/// What a trial lock file records: the owning process and when it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LockOwner {
    /// The process holding the lock.
    pid: u32,
    /// Whole seconds since the Unix epoch, as the owner wrote them.
    started: u64,
}

/// The per-profile exclusive trial lock: `<writedir>/.dcsctl-trial.lock`.
///
/// Created exclusively for the whole run, so a trial started from another
/// process is refused; an owner whose PID is gone is reclaimed, with a note.
/// Released when the guard drops, including on an infrastructure failure.
struct Lock {
    path: PathBuf,
}

impl Lock {
    /// Take the lock for `profile`. A live owner is refused; a stale one, or a
    /// file that cannot be parsed, is taken over and noted.
    fn acquire(
        control: &DcsControl,
        profile: &Profile,
        notes: &mut Vec<String>,
    ) -> Result<Lock, ControlError> {
        let path = profile.writedir_path.join(LOCK_NAME);
        let failure = |source: &std::io::Error| {
            ControlError::Control(format!(
                "cannot create the trial lock {}: {source}",
                path.display()
            ))
        };
        if let Err(e) = fs::create_dir_all(&profile.writedir_path) {
            return Err(failure(&e));
        }
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                write_owner(&mut file, LockOwner::now());
                return Ok(Lock { path });
            }
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(failure(&e)),
            Err(_) => {}
        }
        let owner = fs::read_to_string(&path).ok().and_then(read_owner);
        let Some(owner) = owner else {
            notes.push(format!(
                "replaced the unreadable trial lock file {}",
                path.display()
            ));
            return take_over(&path);
        };
        if control.host.pid_alive(owner.pid) {
            return Err(ControlError::Control(format!(
                "profile {} is locked for a Lua trial by PID {}",
                profile.name, owner.pid
            )));
        }
        notes.push(format!(
            "reclaimed the trial lock of PID {}, which is not running",
            owner.pid
        ));
        take_over(&path)
    }
}

/// Replace a lock nobody owns with this process as the owner.
fn take_over(path: &Path) -> Result<Lock, ControlError> {
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| {
            ControlError::Control(format!(
                "cannot create the trial lock {}: {e}",
                path.display()
            ))
        })?;
    write_owner(&mut file, LockOwner::now());
    Ok(Lock {
        path: path.to_path_buf(),
    })
}

impl Drop for Lock {
    /// Remove the lock file, leaving nothing for the next trial to find.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl LockOwner {
    /// An owner for this process, right now.
    fn now() -> LockOwner {
        LockOwner {
            pid: std::process::id(),
            started: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_secs())
                .unwrap_or_default(),
        }
    }
}

/// Write the owner as JSON, the form [`Lock::acquire`] reads back.
fn write_owner(file: &mut File, owner: LockOwner) {
    let text = pyfmt::dumps(&pyfmt::object(vec![
        ("pid".to_owned(), json!(owner.pid)),
        ("started".to_owned(), json!(owner.started)),
    ]));
    let _ = file.write_all(text.as_bytes());
    let _ = file.flush();
}
/// The owner recorded in a lock file: `{"pid": N, "started": S}`, tolerating a
/// `started` the writer did not supply. `None` covers every unreadable file.
fn read_owner(text: String) -> Option<LockOwner> {
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let pid = parsed.get("pid").and_then(Value::as_u64)?;
    Some(LockOwner {
        pid: u32::try_from(pid).ok()?,
        started: parsed
            .get("started")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    })
}

/// One deduplicated script error read from the log.
#[derive(Debug, PartialEq, Eq)]
struct ScriptError {
    /// `mission` (a `Mission script error:`), `protected` (a timer error), or
    /// `scripting` (any other `SCRIPTING` error, a `LuaGameError` style line).
    kind: &'static str,
    /// The message with its prefix removed.
    message: String,
    /// Times the same normalized message was seen.
    count: usize,
    /// Timestamp of the first and of the latest occurrence.
    first_ts: String,
    last_ts: String,
    /// Continuation lines of the first occurrence, traceback lines included.
    traceback: Vec<String>,
}

impl ScriptError {
    /// The reported record.
    fn value(&self) -> Value {
        pyfmt::object(vec![
            ("kind".to_owned(), json!(self.kind)),
            ("message".to_owned(), json!(self.message)),
            ("count".to_owned(), json!(self.count)),
            ("first_ts".to_owned(), json!(self.first_ts)),
            ("last_ts".to_owned(), json!(self.last_ts)),
            (
                "traceback".to_owned(),
                Value::Array(self.traceback.iter().cloned().map(Value::String).collect()),
            ),
        ])
    }
}

/// The running parse of a profile log's new bytes.
///
/// Lines are fed as they arrive, so a poll never rescans the whole window.
/// `open` is the error whose traceback lines are still arriving, which is how
/// an untimestamped `stack traceback:` block is attached to its error.
struct Scan {
    /// The byte offset in the log reached so far.
    read_to: u64,
    /// Bytes held between polls because they ended mid-line.
    pending: Vec<u8>,
    /// Complete lines read so far, 1-based, counting from the window start.
    lines: usize,
    /// Distinct script errors, in order of first appearance.
    errors: Vec<ScriptError>,
    /// Deduplication key to index into `errors`.
    index: HashMap<String, usize>,
    /// Script errors past [`MAX_ERRORS`].
    errors_dropped: usize,
    /// Event lines, in order.
    events: Vec<Value>,
    /// Event lines past [`MAX_EVENTS`].
    events_dropped: usize,
    /// Whether a `Loading mission:` line appeared in the window.
    marker: bool,
    /// Index into `errors` of the error whose traceback is arriving.
    open: Option<usize>,
    /// Line number where that error was seen.
    open_line: usize,
}

impl Scan {
    /// A scan starting at byte `start` of the log.
    fn new(start: u64) -> Scan {
        Scan {
            read_to: start,
            pending: Vec::new(),
            lines: 0,
            errors: Vec::new(),
            index: HashMap::new(),
            errors_dropped: 0,
            events: Vec::new(),
            events_dropped: 0,
            marker: false,
            open: None,
            open_line: 0,
        }
    }

    /// Start over from byte 0, after the log was replaced.
    fn reset(&mut self) {
        self.read_to = 0;
        self.pending.clear();
        self.open = None;
    }

    /// Feed newly read bytes, holding a trailing partial line.
    fn feed(&mut self, bytes: &[u8], pattern: &Regex) {
        self.pending.extend_from_slice(bytes);
        while let Some(cut) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=cut).collect();
            self.line(&line, pattern);
        }
    }

    /// Report the held bytes when the log ends without a newline.
    fn finish(&mut self, pattern: &Regex) {
        if self.pending.is_empty() {
            return;
        }
        let line = std::mem::take(&mut self.pending);
        self.line(&line, pattern);
    }

    /// Parse one raw log line, its trailing newline included.
    fn line(&mut self, raw: &[u8], pattern: &Regex) {
        let text = String::from_utf8_lossy(raw);
        let text = text.trim_end_matches(['\r', '\n']);
        self.lines += 1;
        let Ok(Some(captures)) = TS_RE.captures(text) else {
            self.continuation(text);
            return;
        };
        let ts = captures[1].to_owned();
        let level = captures[2].to_owned();
        let subsys = captures[3].to_owned();
        let body = captures[5].trim_start().to_owned();
        let previous = self.open.take();
        if let Some(index) = previous {
            if is_scripting(&subsys) && body == STACK_TRACE {
                self.open_line = self.lines;
                self.open = Some(index);
                self.push_traceback(index, STACK_TRACE);
            }
        }
        if !self.marker && body.starts_with(MISSION_MARKER) {
            self.marker = true;
        }
        if let Some(event) = self.event(&body, pattern, &ts) {
            self.push_event(event);
        }
        if let Some((kind, message)) = script_error(&level, &subsys, &body) {
            self.open_line = self.lines;
            self.open = Some(self.record(kind, message, &ts));
        }
    }

    /// Attach an untimestamped line to the error that is still open.
    fn continuation(&mut self, text: &str) {
        let Some(index) = self.open else { return };
        if self.lines - self.open_line > TRACEBACK_WINDOW || text.trim().is_empty() {
            return;
        }
        self.push_traceback(index, text.trim());
    }

    /// Append one traceback line, bounded by [`MAX_TRACEBACK`].
    fn push_traceback(&mut self, index: usize, line: &str) {
        if self.errors[index].traceback.len() < MAX_TRACEBACK {
            self.errors[index].traceback.push(line.to_owned());
        }
    }

    /// Record one script error, merging repeats of the same normalized message.
    /// The index a caller should treat as open is returned.
    fn record(&mut self, kind: &'static str, message: String, ts: &str) -> usize {
        let key = format!("{}:{}", kind, normalize(&message));
        if let Some(index) = self.index.get(&key).copied() {
            let error = &mut self.errors[index];
            error.count += 1;
            error.last_ts = ts.to_owned();
            return index;
        }
        if self.errors.len() >= MAX_ERRORS {
            self.errors_dropped += 1;
            return self.errors.len().saturating_sub(1);
        }
        self.errors.push(ScriptError {
            kind,
            message,
            count: 1,
            first_ts: ts.to_owned(),
            last_ts: ts.to_owned(),
            traceback: Vec::new(),
        });
        let index = self.errors.len() - 1;
        self.index.insert(key, index);
        index
    }

    /// Add one event record, bounded by [`MAX_EVENTS`].
    fn push_event(&mut self, event: Value) {
        if self.events.len() < MAX_EVENTS {
            self.events.push(event);
        } else {
            self.events_dropped += 1;
        }
    }

    /// An event record when `body` matches the event pattern.
    fn event(&self, body: &str, pattern: &Regex, ts: &str) -> Option<Value> {
        if !pattern.is_match(body).unwrap_or(false) {
            return None;
        }
        Some(pyfmt::object(vec![
            ("line".to_owned(), json!(self.lines)),
            ("ts".to_owned(), json!(ts)),
            ("text".to_owned(), json!(body)),
            ("fields".to_owned(), Value::Object(event_fields(body))),
        ]))
    }

    /// Whether any collected event names `name`, as `until_event` reads it.
    fn first_named(&self, name: &str) -> bool {
        self.events.iter().any(|event| {
            event["fields"]["event"].as_str() == Some(name)
                || event["text"]
                    .as_str()
                    .is_some_and(|text| has_word(text, name))
        })
    }
}

/// Whether `subsys` is the `SCRIPTING` subsystem.
fn is_scripting(subsys: &str) -> bool {
    SCRIPTING_RE.is_match(subsys).unwrap_or(false)
}

/// The script error a timestamped log line reports, as moose-mcp `sim_log`
/// recognises them: `Mission script error:` at `ERROR`, a protected
/// `Error in timer function:` at `INFO`, and any other `SCRIPTING` line at
/// `ERROR` or `ERROR_ONCE` as a `scripting` error of its own.
fn script_error(level: &str, subsys: &str, body: &str) -> Option<(&'static str, String)> {
    if !is_scripting(subsys) {
        return None;
    }
    if level == "ERROR" && body.starts_with(MISSION_ERROR_PREFIX) {
        let rest = &body[MISSION_ERROR_PREFIX.len()..];
        return Some(("mission", rest.trim().to_owned()));
    }
    if level == "INFO" && body.starts_with(TIMER_ERROR_PREFIX) {
        let rest = &body[TIMER_ERROR_PREFIX.len()..];
        return Some(("protected", rest.trim().to_owned()));
    }
    if level == "ERROR" || level == "ERROR_ONCE" {
        return Some(("scripting", body.to_owned()));
    }
    None
}

/// A message normalized for deduplication: digits become `#` and whitespace
/// collapses, as moose-mcp's `normalizeMessage` does.
fn normalize(message: &str) -> String {
    let digits = DIGITS_RE.replace_all(message, "#");
    SPACES_RE.replace_all(&digits, " ").trim().to_owned()
}

/// The `key=value` fields of an event line, `%XX` decoded. Tokens that are not
/// a field are ignored, so a draft's own log line still reports its text.
fn event_fields(text: &str) -> Map<String, Value> {
    let mut fields = Map::new();
    for token in text.split_whitespace() {
        let Ok(Some(captures)) = FIELD_RE.captures(token) else {
            continue;
        };
        let key = captures[1].to_owned();
        if fields.contains_key(&key) {
            continue;
        }
        fields.insert(key, json!(unquote(&captures[2])));
    }
    fields
}

/// Decode `%XX` escapes in an event field value.
fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = index + 2 < bytes.len() && bytes[index] == b'%';
        if hex {
            if let Ok(byte) = std::str::from_utf8(&bytes[index + 1..index + 3])
                .map_err(|_| ())
                .and_then(|text| u8::from_str_radix(text, 16).map_err(|_| ()))
            {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether `name` appears in `text` as a word (bounded by anything other than
/// a letter, digit, `_`, `-`, `:`, `/`), which is how a non-MMCP event named by
/// `until_event` is recognized.
fn has_word(text: &str, name: &str) -> bool {
    let bound = |byte: u8| {
        !matches!(
            byte,
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b':' | b'/'
        )
    };
    let haystack = text.as_bytes();
    let needle = name.as_bytes();
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    (0..=haystack.len() - needle.len()).any(|at| {
        haystack[at..at + needle.len()] == *needle
            && (at == 0 || bound(haystack[at - 1]))
            && (at + needle.len() == haystack.len() || bound(haystack[at + needle.len()]))
    })
}

/// Bytes in `path`, 0 when it is missing (a profile that has not logged yet).
fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// Read the log's new bytes into `scan`, resetting the window to byte 0 when
/// the file shrank, which means DCS replaced or truncated it.
fn read_window(
    path: &Path,
    scan: &mut Scan,
    pattern: &Regex,
    notes: &mut Vec<String>,
) -> Result<(), ControlError> {
    let length = file_len(path);
    if length < scan.read_to {
        scan.reset();
        notes.push(format!(
            "{} was replaced or truncated; the log window was reset to byte 0",
            path.display()
        ));
    }
    if length <= scan.read_to {
        return Ok(());
    }
    let mut file = File::open(path).map_err(|e| io_failure("read", path, &e))?;
    file.seek(SeekFrom::Start(scan.read_to))
        .map_err(|e| io_failure("seek", path, &e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| io_failure("read", path, &e))?;
    scan.read_to = length;
    scan.feed(&bytes, pattern);
    Ok(())
}

/// Wrap a log read failure in the action and path, as `harness` phrases them.
fn io_failure(action: &str, path: &Path, source: &std::io::Error) -> ControlError {
    harness::HarnessError(format!("{action} {}: {source}", path.display())).into()
}

/// The numeric live field of one `status` reply, e.g. `model_time`.
fn live_number(status: &Value, key: &str) -> Option<f64> {
    status
        .get("live")
        .and_then(|live| live.get(key))
        .and_then(Value::as_f64)
}

/// Round a wall or model duration to milliseconds.
fn round3(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}

/// Whether one `status` reply reports a mission this run can control.
fn is_ready(status: &Value) -> bool {
    status.get("running").and_then(Value::as_bool) == Some(true)
        && status
            .get("state")
            .and_then(Value::as_str)
            .is_some_and(|state| READY_STATES.contains(&state))
}

/// What a run accumulates as it goes: the notes that end up in the report, and
/// what it launched, so an infrastructure failure can undo that.
#[derive(Debug, Default)]
struct Session {
    /// Everything the run has to say that is not a number.
    notes: Vec<String>,
    /// The run started the server (a settings edit, or a start of a stopped profile).
    started_server: bool,
}

/// What the trial report states, gathered once the run ends.
struct Report<'a> {
    /// One record per executed step.
    steps: &'a [Value],
    /// The finished log parse.
    scan: &'a Scan,
    /// The profile's `Logs/dcs.log`.
    log: &'a Path,
    /// Byte offset of the window's start.
    log_start: u64,
    /// The last model clock read.
    sim_seconds: f64,
    /// Wall seconds of the load, the injection, and the wait.
    load: f64,
    inject: f64,
    wait: f64,
    /// Wall seconds of the whole run.
    total: f64,
    /// `seconds`, `error`, `event` or `deadline`.
    stopped_by: &'a str,
    /// Everything the run has to say that is not a number.
    notes: &'a [String],
}

impl Report<'_> {
    /// The result object, in the documented key order.
    fn value(&self) -> Value {
        let clean = self.scan.errors.is_empty()
            && self.scan.errors_dropped == 0
            && self.steps.iter().all(|step| step["ok"] == json!(true));
        pyfmt::object(vec![
            ("ok".to_owned(), json!(clean)),
            ("steps".to_owned(), Value::Array(self.steps.to_vec())),
            ("sim_seconds".to_owned(), json!(self.sim_seconds)),
            (
                "wall_seconds".to_owned(),
                pyfmt::object(vec![
                    ("load".to_owned(), json!(self.load)),
                    ("inject".to_owned(), json!(self.inject)),
                    ("wait".to_owned(), json!(self.wait)),
                    ("total".to_owned(), json!(self.total)),
                ]),
            ),
            ("stopped_by".to_owned(), json!(self.stopped_by)),
            ("log_path".to_owned(), json!(self.log.display().to_string())),
            ("log_start".to_owned(), json!(self.log_start)),
            ("log_end".to_owned(), json!(self.scan.read_to)),
            (
                "errors".to_owned(),
                Value::Array(self.scan.errors.iter().map(ScriptError::value).collect()),
            ),
            ("errors_dropped".to_owned(), json!(self.scan.errors_dropped)),
            ("events".to_owned(), Value::Array(self.scan.events.clone())),
            ("events_dropped".to_owned(), json!(self.scan.events_dropped)),
            (
                "notes".to_owned(),
                Value::Array(self.notes.iter().cloned().map(Value::String).collect()),
            ),
        ])
    }
}

/// Run one Lua trial and report it. Everything that can be checked is checked
/// here, before the profile lock and the mission load.
pub fn run(
    control: &DcsControl,
    profile: &Profile,
    options: &Options,
) -> Result<Value, ControlError> {
    if profile.kind != "server" {
        return Err(ControlError::Control(
            "lua trial requires a server profile".to_owned(),
        ));
    }
    let pattern = compile_pattern(&options.event_pattern)?;
    let mission = resolve_existing(&options.mission)
        .filter(|path| path.is_file())
        .filter(|path| py_suffix(path).eq_ignore_ascii_case(".miz"))
        .ok_or_else(|| {
            ControlError::Control(format!(
                "mission is not an existing .miz file: {}",
                options.mission
            ))
        })?;
    let scenario = sidecar(&mission)?;
    let mut steps = Vec::new();
    if let Some(before) = &scenario {
        steps.extend(before.before.iter().cloned());
    }
    steps.extend(options.steps.iter().cloned());
    if let Some(after) = &scenario {
        steps.extend(after.after.iter().cloned());
    }
    if steps.is_empty() {
        return Err(ControlError::Control(
            "a Lua trial needs at least one step: a --script, a --code, or a sidecar step"
                .to_owned(),
        ));
    }
    let mut session = Session::default();
    if let Some(scenario) = &scenario {
        session.notes.push(format!(
            "sidecar {} added {} before and {} after steps",
            scenario.path.display(),
            scenario.before.len(),
            scenario.after.len()
        ));
    }
    let lock = Lock::acquire(control, profile, &mut session.notes)?;
    let outcome = drive(
        control,
        profile,
        options,
        &mission,
        &steps,
        &pattern,
        &mut session,
    );
    if outcome.is_err() && session.started_server {
        stop_started(control, profile, options, &mut session.notes);
    }
    drop(lock);
    outcome
}

/// Stop the server this run launched, after an infrastructure failure. The
/// notes are the caller's last words, because an error result carries none.
fn stop_started(
    control: &DcsControl,
    profile: &Profile,
    options: &Options,
    notes: &mut Vec<String>,
) {
    match control.stop(profile, false, options.timeout) {
        Ok(stopped) => notes.push(format!(
            "stopped the server this run started: {}",
            stopped
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("stopped")
        )),
        Err(e) => notes.push(format!("the server this run started was left running: {e}")),
    }
}

/// Load, inject, run and report. Every failure here is an infrastructure
/// failure, except a step that fails to compile or raise, which returns its
/// own report with `stopped_by: "error"` and never unpauses the sim.
fn drive(
    control: &DcsControl,
    profile: &Profile,
    options: &Options,
    mission: &Path,
    steps: &[Step],
    pattern: &Regex,
    session: &mut Session,
) -> Result<Value, ControlError> {
    let log = harness::log_path(profile, harness::DEFAULT_FILE)?;
    let mut scan = Scan::new(file_len(&log));
    let log_start = scan.read_to;
    let wall_start = control.clock.now();
    let ready_deadline = wall_start + READY_TIMEOUT;

    let load = control.mission(
        profile,
        "load",
        Some(&mission.display().to_string()),
        None,
        options.timeout,
    )?;
    match load.get("pid").and_then(Value::as_u64) {
        Some(pid) => {
            session.started_server = true;
            session.notes.push(format!(
                "started the server (PID {pid}) to load the mission; readiness is proved by a fresh `{MISSION_MARKER}` line in {}",
                log.display()
            ));
        }
        None => session.notes.push(format!(
            "switched the mission on the running server; readiness is proved by a fresh `{MISSION_MARKER}` line in {}",
            log.display()
        )),
    }

    let mut status = loop {
        match control.status(profile) {
            Ok(status) => break status,
            Err(ControlError::Hook(crate::client::HookError::Unreachable { .. }))
                if control.clock.now() < ready_deadline =>
            {
                control.clock.sleep(POLL_SECONDS);
            }
            Err(other) => return Err(other),
        }
    };
    let mut ready = false;
    if let Some(mut seq) = status
        .get("live")
        .and_then(|live| live.get("event_seq"))
        .and_then(Value::as_u64)
    {
        read_window(&log, &mut scan, pattern, &mut session.notes)?;
        ready = scan.marker && is_ready(&status);
        while !ready {
            let remaining = ready_deadline - control.clock.now();
            if remaining <= 0.0 {
                break;
            }
            let boot_id = status
                .get("live")
                .and_then(|live| live.get("boot_id"))
                .and_then(Value::as_str);
            match control.wait_for_events(
                profile,
                &["sim_start", "mission_load_end"],
                seq,
                boot_id,
                remaining.min(POLL_SECONDS),
            )? {
                outcome @ (crate::control::WaitOutcome::Matched
                | crate::control::WaitOutcome::TimedOut { .. }) => {
                    let next_seq = match outcome {
                        crate::control::WaitOutcome::TimedOut { seq } => seq,
                        _ => None,
                    };
                    read_window(&log, &mut scan, pattern, &mut session.notes)?;
                    match control.status(profile) {
                        Ok(next_status) => {
                            status = next_status;
                            ready = scan.marker && is_ready(&status);
                            seq = status
                                .get("live")
                                .and_then(|live| live.get("event_seq"))
                                .and_then(Value::as_u64)
                                .or(next_seq)
                                .unwrap_or(seq);
                        }
                        Err(ControlError::Hook(crate::client::HookError::Unreachable {
                            ..
                        })) => {
                            seq = next_seq.unwrap_or(seq);
                        }
                        Err(other) => return Err(other),
                    }
                }
                crate::control::WaitOutcome::Fallback(reason) => {
                    session.notes.push(format!(
                        "readiness wait fell back to status polling: {reason}"
                    ));
                    break;
                }
            }
        }
    }
    if !ready {
        loop {
            read_window(&log, &mut scan, pattern, &mut session.notes)?;
            if scan.marker {
                status = control.status(profile)?;
                if is_ready(&status) {
                    break;
                }
            }
            if control.clock.now() >= ready_deadline {
                return Err(ControlError::Control(format!(
                    "the mission never became ready within {READY_TIMEOUT} s: no `{MISSION_MARKER}` line after byte {log_start} of {}, last state {}",
                    log.display(),
                    status
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                )));
            }
            control.clock.sleep(POLL_SECONDS);
        }
    }
    // Load time runs until the mission is ready, so a cold boot shows here
    // and is comparable with a warm live switch.
    let load_seconds = round3(control.clock.now() - wall_start);
    let paused = status
        .get("live")
        .and_then(|live| live.get("paused"))
        .cloned()
        .unwrap_or(Value::Null);
    if !truthy(&paused) {
        control.set_pause(profile, true)?;
    }

    let inject_start = control.clock.now();
    quiet_error_box(control, profile, &mut session.notes)?;
    let mut report = Vec::new();
    let mut failed: Option<usize> = None;
    for (index, step) in steps.iter().enumerate() {
        let args = step.exec_args();
        let reply = control.call_with_timeout(profile, "lua.exec", Some(&args), INJECT_TIMEOUT)?;
        let record = step_record(index, step, &reply);
        let ok = record["ok"] == json!(true);
        report.push(record);
        if !ok {
            failed = Some(index);
            break;
        }
    }
    let inject_seconds = round3(control.clock.now() - inject_start);
    if let Some(index) = failed {
        session.notes.push(format!(
            "step {index} failed to load, so the simulation was never unpaused"
        ));
        pause_after(control, profile, &mut session.notes);
        return Ok(Report {
            steps: &report,
            scan: &scan,
            log: &log,
            log_start,
            sim_seconds: 0.0,
            load: load_seconds,
            inject: inject_seconds,
            wait: 0.0,
            total: round3(control.clock.now() - wall_start),
            stopped_by: "error",
            notes: session.notes.as_slice(),
        }
        .value());
    }

    control.set_pause(profile, false)?;
    let wait_start = control.clock.now();
    let deadline = wait_start + options.seconds as f64 + DEADLINE_EXTRA;
    let mut model: Option<f64> = None;
    let mut baseline: Option<f64> = None;
    let mut event_at: Option<f64> = None;
    let stopped_by: &str;
    loop {
        status = control.status(profile)?;
        model = live_number(&status, "model_time").or(model);
        baseline = baseline.or(model);
        read_window(&log, &mut scan, pattern, &mut session.notes)?;
        if options.stop_on_error && !scan.errors.is_empty() {
            stopped_by = "error";
            break;
        }
        if let Some(name) = &options.until_event {
            if event_at.is_none() && scan.first_named(name) {
                event_at = Some(model.unwrap_or_default());
            }
            if let (Some(seen), Some(clock)) = (event_at, model) {
                if clock >= seen + options.until_grace {
                    stopped_by = "event";
                    break;
                }
            }
        }
        if let (Some(base), Some(clock)) = (baseline, model) {
            if clock >= base + options.seconds as f64 {
                stopped_by = "seconds";
                break;
            }
        }
        if control.clock.now() >= deadline {
            stopped_by = "deadline";
            session.notes.push(format!(
                "the wall deadline of {} s passed before the model clock reached the target",
                round3(options.seconds as f64 + DEADLINE_EXTRA)
            ));
            break;
        }
        control.clock.sleep(POLL_SECONDS);
    }
    let sim_seconds = round3(model.unwrap_or_default());
    let wait_seconds = round3(control.clock.now() - wait_start);
    if options.stop {
        control.stop(profile, false, options.timeout)?;
        session.notes.push("stopped the server as asked".to_owned());
    } else {
        pause_after(control, profile, &mut session.notes);
    }
    read_window(&log, &mut scan, pattern, &mut session.notes)?;
    scan.finish(pattern);
    Ok(Report {
        steps: &report,
        scan: &scan,
        log: &log,
        log_start,
        sim_seconds,
        load: load_seconds,
        inject: inject_seconds,
        wait: wait_seconds,
        total: round3(control.clock.now() - wall_start),
        stopped_by,
        notes: session.notes.as_slice(),
    }
    .value())
}

/// Pause the mission at the end; a hook that cannot answer is only noted.
fn pause_after(control: &DcsControl, profile: &Profile, notes: &mut Vec<String>) {
    if let Err(e) = control.set_pause(profile, true) {
        notes.push(format!("the mission was left unpaused: {e}"));
    }
}

/// Turn off DCS's modal "Mission script error" box for this mission, before
/// any step runs. On a dedicated server that box blocks the main thread, so
/// the hook stops answering and the trial cannot pause or report; with it off,
/// the error still reaches `dcs.log`, which is what the trial reads. A refusal
/// is noted and the run goes on; a hook that does not answer is an
/// infrastructure failure, as for any step.
///
/// # Errors
///
/// Returns the hook error when the `lua.exec` call itself fails.
fn quiet_error_box(
    control: &DcsControl,
    profile: &Profile,
    notes: &mut Vec<String>,
) -> Result<(), ControlError> {
    let args = json!({ "code": ERROR_BOX_OFF });
    let reply = control.call_with_timeout(profile, "lua.exec", Some(&args), INJECT_TIMEOUT)?;
    let record = step_record(0, &Step::Code(ERROR_BOX_OFF.to_owned()), &reply);
    if record["ok"] != json!(true) {
        notes.push(format!(
            "could not turn off the script error box, so a script error may freeze the server: {}",
            record["error"].as_str().unwrap_or("unknown error")
        ));
    }
    Ok(())
}

/// The report for one injected step, with the hook's inner `json` decoded. A
/// compile failure, a raised error and an unreadable reply are all reported
/// here as `ok: false`, with the step index and its source.
fn step_record(index: usize, step: &Step, reply: &Value) -> Value {
    let (ok, error) = match reply.get("json").and_then(Value::as_str) {
        None => (
            false,
            Some(format!("no json in the reply: {}", pyfmt::dumps(reply))),
        ),
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(decoded) if decoded.get("ok").and_then(Value::as_bool) == Some(true) => (true, None),
            Ok(decoded) => {
                let phase = decoded
                    .get("phase")
                    .and_then(Value::as_str)
                    .unwrap_or("run");
                let message = decoded
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                let mut detail = format!("{phase}: {message}");
                if let Some(traceback) = decoded.get("traceback").and_then(Value::as_str) {
                    detail.push('\n');
                    detail.push_str(traceback);
                }
                (false, Some(detail))
            }
            Err(e) => (false, Some(format!("no json in the reply: {e}"))),
        },
    };
    pyfmt::object(vec![
        ("index".to_owned(), json!(index)),
        ("source".to_owned(), json!(step.source())),
        ("ok".to_owned(), json!(ok)),
        (
            "error".to_owned(),
            error.map(Value::String).unwrap_or(Value::Null),
        ),
    ])
}

/// Run one Lua payload through the hook's `lua.exec` and return its decoded
/// result.
///
/// Exactly one of `code` and `file` is sent: a `file` is resolved and checked
/// here, then read by the hook on this host, so a large script never crosses
/// the socket. `state` defaults to `mission-env`, and the inner `json` string
/// the hook answers is decoded, so the caller sees `ok`, `values`, `count` and
/// captured `output` as a value rather than as text.
pub fn exec(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let code = args.get("code").filter(|value| !value.is_null());
    let file = args.get("file").filter(|value| !value.is_null());
    let mut exec_args = Map::new();
    match (code, file) {
        (Some(Value::String(text)), None) => {
            exec_args.insert("code".to_owned(), json!(text));
        }
        (None, Some(value)) => {
            let given = value
                .as_str()
                .filter(|text| !text.is_empty())
                .unwrap_or_default();
            let path = resolve_existing(given).ok_or_else(|| {
                ControlError::Control(format!("file is not an existing file: {given}"))
            })?;
            exec_args.insert("file".to_owned(), json!(path.display().to_string()));
        }
        (Some(_), Some(_)) | (None, None) => {
            return Err(ControlError::Control(
                "supply exactly one of code and file".to_owned(),
            ));
        }
        (Some(_), None) => {
            return Err(ControlError::Control("code must be Lua text".to_owned()));
        }
    }
    let state = match args.get("state") {
        None | Some(Value::Null) => "mission-env".to_owned(),
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(_) => {
            return Err(ControlError::Control(
                "state must be a state name".to_owned(),
            ));
        }
    };
    exec_args.insert("state".to_owned(), json!(state));
    let timeout = match args.get("timeout") {
        None | Some(Value::Null) => DEFAULT_TIMEOUT,
        Some(value) => py_real(value)?,
    };
    let reply = control.call_with_timeout(
        profile,
        "lua.exec",
        Some(&Value::Object(exec_args)),
        timeout,
    )?;
    let text = reply.get("json").and_then(Value::as_str).ok_or_else(|| {
        ControlError::Control(format!(
            "lua.exec returned no json: {}",
            pyfmt::dumps(&reply)
        ))
    })?;
    serde_json::from_str(text)
        .map_err(|e| ControlError::Control(format!("lua.exec returned no json: {e}")))
}

/// The `tests/test_control.py` fakes, driving one trial end to end.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::control::tests::{fixture, running_row, write_settings, Rig};
    use crate::testutil::{temp_dir, TempDir};

    /// A fixture: a `server` profile in a temp `Saved Games`, a `.miz` beside
    /// it, and a `Logs/dcs.log` seeded with `seed` lines, so a trial has real
    /// byte offsets to report.
    struct Setup {
        /// Keeps the temp tree alive for as long as the test runs.
        tmp: TempDir,
        config: Config,
        server: Profile,
        mission: PathBuf,
        log: PathBuf,
    }

    impl Setup {
        /// Build the fixture and write `seed` into the profile log.
        fn new(label: &str, seed: &[&str]) -> Setup {
            let tmp = temp_dir(label);
            let config = fixture(&tmp.0);
            let server = config
                .profile(Some("server"))
                .expect("server profile")
                .to_owned();
            let mission = tmp.0.join("flight.miz");
            fs::write(&mission, b"MIZ").expect("write the fixture miz");
            let log = harness::log_path(&server, harness::DEFAULT_FILE).expect("a log path");
            fs::create_dir_all(log.parent().expect("a Logs dir")).expect("create the Logs dir");
            // A server profile always has its settings file; a cold load edits it.
            write_settings(&server, &[], 1, 1);
            let setup = Setup {
                tmp,
                config,
                server,
                mission,
                log,
            };
            setup.write(seed);
            setup
        }

        /// The profile's trial lock file path.
        fn lock(&self) -> PathBuf {
            self.server.writedir_path.join(LOCK_NAME)
        }

        /// A script file in the fixture, so a `file` step resolves.
        fn script(&self, name: &str, text: &str) -> PathBuf {
            let path = self.tmp.0.join(name);
            fs::write(&path, text).expect("write the fixture script");
            path
        }

        /// Replace the profile log with `lines`.
        fn write(&self, lines: &[&str]) {
            fs::write(&self.log, format!("{}\n", lines.join("\n"))).expect("write the fixture log");
        }

        /// A rig whose server runs for `listings` process reads, answering every
        /// hook request with `answer` once its queued replies run out.
        fn rig(&self, listings: usize, answer: Value) -> Rig {
            let rig = Rig::new(
                self.config.clone(),
                vec![running_row(&self.server); listings],
            );
            rig.hook.probe_answer.set(true);
            rig.hook.always(answer);
            rig
        }

        /// Bytes currently in the profile log.
        fn log_len(&self) -> u64 {
            file_len(&self.log)
        }

        /// A rig with no server running: a load edits settings and starts it.
        fn rig_stopped(&self, listings: Vec<String>, answer: Value) -> Rig {
            let rig = Rig::new(self.config.clone(), listings);
            rig.hook.always(answer);
            rig
        }
    }

    /// The `Loading mission:` line DCS writes per load, the readiness marker.
    const MARKER: &str = r#"2026-11-04 11:22:31.861 INFO    ASYNCNET (Main): Loading mission: "C:\tests\Missions\flight.miz""#;

    /// A `SCRIPTING` script-error line, in the shape moose-mcp `sim_log` reads.
    const SCRIPT_ERROR: &str = r#"2026-11-04 11:21:33.011 ERROR   SCRIPTING (Main): Mission script error: [string "l10n/DEFAULT/draft.lua"]:1: attempt to call global 'log' (a table value)"#;

    /// The untimestamped traceback lines that follow a script error.
    const TRACEBACK: [&str; 3] = [
        "stack traceback:",
        "\t[C]: in function 'log'",
        "\t[string \"l10n/DEFAULT/draft.lua\"]:1: in main chunk",
    ];

    /// One `[MMCP]` event line, with fields.
    fn event_line(ts: &str, name: &str, unit: u32) -> String {
        format!("{ts} INFO    SCRIPTING (Main): [MMCP] event={name} unit={unit}")
    }

    /// The `status` reply scripted for every hook request, merged with the inner
    /// `json` a `lua.exec` reply needs, so one scripted answer serves both.
    fn live(state: &str, paused: bool, model: f64) -> Value {
        json!({
            "state": state,
            "paused": paused,
            "model_time": model,
            "json": "{\"ok\":true,\"count\":0}",
        })
    }

    /// [`Options`] with the documented defaults, for `run` directly.
    fn trial_options(mission: &Path, steps: Vec<Step>) -> Options {
        Options {
            mission: mission.display().to_string(),
            steps,
            seconds: DEFAULT_SECONDS,
            until_event: None,
            until_grace: DEFAULT_UNTIL_GRACE,
            stop_on_error: true,
            event_pattern: DEFAULT_EVENT_PATTERN.to_owned(),
            stop: false,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// The hook commands the rig recorded, in order.
    fn cmds(rig: &Rig) -> Vec<String> {
        rig.hook
            .calls()
            .iter()
            .map(|call| call.cmd.clone())
            .collect()
    }

    /// The `args` of every recorded call of `cmd`, in order.
    fn sent(rig: &Rig, cmd: &str) -> Vec<Value> {
        rig.hook
            .calls()
            .iter()
            .filter(|call| call.cmd == cmd)
            .map(|call| call.args.clone().unwrap_or(Value::Null))
            .collect()
    }

    /// The report fields every test expects to find, in the documented order.
    const REPORT_KEYS: [&str; 13] = [
        "ok",
        "steps",
        "sim_seconds",
        "wall_seconds",
        "stopped_by",
        "log_path",
        "log_start",
        "log_end",
        "errors",
        "errors_dropped",
        "events",
        "events_dropped",
        "notes",
    ];

    /// Script the readiness marker (plus `extra` lines) to appear when hook call
    /// `at` is recorded, which is what a real load writes into the log.
    fn mark_ready(setup: &Setup, rig: &Rig, at: usize, extra: &[&str]) {
        let log = setup.log.clone();
        let extra: Vec<String> = extra.iter().map(|line| (*line).to_owned()).collect();
        rig.hook.act_on_call(at, move || {
            let mut lines = vec![MARKER];
            lines.extend(extra.iter().map(String::as_str));
            append_log(&log, &lines);
        });
    }
    /// Append `lines` to a log, as DCS writing a mission start does.
    fn append_log(log: &Path, lines: &[&str]) {
        let mut file = OpenOptions::new()
            .append(true)
            .open(log)
            .expect("open the log to append");
        file.write_all(format!("{}\n", lines.join("\n")).as_bytes())
            .expect("append to the log");
    }

    /// The object keys of a report, in document order.
    fn keys(value: &Value) -> Vec<String> {
        value
            .as_object()
            .expect("an object")
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn test_trial_runs_sidecar_and_cli_steps_in_order() {
        let setup = Setup::new(
            "trial-order",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): before the trial"],
        );
        // The sidecar wraps the caller's steps: a pinned Moose before, a check after.
        let sidecar = PathBuf::from(format!("{}.try.json", setup.mission.display()));
        fs::write(
            &sidecar,
            r#"{"before":[{"inline":"moose = 1"}],"after":[{"file":"check.lua"}]}"#,
        )
        .expect("write the sidecar");
        let pinned = setup.script("pinned.lua", "return 1");
        let check = setup.script("check.lua", "return 2");
        let seeded = setup.log_len();
        let rig = setup.rig(40, live("paused", true, 0.0));
        mark_ready(
            &setup,
            &rig,
            0,
            &[&event_line("2026-11-04 11:22:40.000", "TRIAL_DONE", 1)],
        );
        // The model clock reaches the 5 s target on the second poll.
        rig.hook.act_on_call(10, {
            let hook = rig.hook.clone();
            move || hook.always(live("in_mission", true, 5.0))
        });
        let mut options = trial_options(
            &setup.mission,
            vec![
                Step::File(pinned.clone()),
                Step::Code("env.info('draft')".to_owned()),
            ],
        );
        options.seconds = 5;
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(keys(&report), REPORT_KEYS, "the documented key order");
        assert_eq!(
            cmds(&rig),
            [
                "mission.load",
                "status",
                "status",
                "lua.exec",
                "lua.exec",
                "lua.exec",
                "lua.exec",
                "lua.exec",
                "unpause",
                "status",
                "status",
                "pause"
            ],
            "load, settle, inject in order, run, pause"
        );
        let injections = sent(&rig, "lua.exec");
        assert_eq!(
            injections,
            vec![
                json!({"code": ERROR_BOX_OFF}),
                json!({"code": "moose = 1"}),
                json!({"file": pinned.display().to_string()}),
                json!({"code": "env.info('draft')"}),
                json!({"file": check.display().to_string()}),
            ],
            "the error box goes off first; CLI order is load order, with the sidecar \
             around it; a file step names the file and leaves the chunk name to the hook"
        );
        assert!(
            rig.hook
                .calls()
                .iter()
                .all(|call| call.cmd != "lua.exec"
                    || call.timeout == std::time::Duration::from_secs(60)),
            "injection gets the long 60 s timeout, not the 5 s default"
        );
        let steps = report["steps"].as_array().expect("a step list");
        assert_eq!(steps.len(), 4, "one record per step");
        assert_eq!(
            keys(&steps[0]),
            ["index", "source", "ok", "error"],
            "the documented step keys"
        );
        assert_eq!(
            steps
                .iter()
                .map(|step| step["source"].as_str().unwrap().to_owned())
                .collect::<Vec<String>>(),
            [
                "code".to_owned(),
                pinned.display().to_string(),
                "code".to_owned(),
                check.display().to_string(),
            ],
            "a file step reports its path, inline Lua reports `code`"
        );
        assert!(
            steps
                .iter()
                .all(|step| step["ok"] == json!(true) && step["error"].is_null()),
            "every step succeeded"
        );
        assert_eq!(report["ok"], json!(true), "no errors, no failed step");
        assert_eq!(report["stopped_by"], json!("seconds"));
        assert_eq!(
            report["sim_seconds"],
            json!(5.0),
            "the last model clock read"
        );
        assert_eq!(
            keys(&report["wall_seconds"]),
            ["load", "inject", "wait", "total"]
        );
        assert_eq!(
            report["log_start"],
            json!(seeded),
            "the window starts at the length the run recorded"
        );
        assert_eq!(
            report["log_end"],
            json!(setup.log_len()),
            "and ends at the last byte read"
        );
        assert_eq!(report["log_path"], json!(setup.log.display().to_string()));
        assert!(
            report["errors"].as_array().unwrap().is_empty(),
            "no script errors"
        );
        let events = report["events"].as_array().expect("an event list");
        assert_eq!(events.len(), 1, "the [MMCP] line was collected");
        assert_eq!(keys(&events[0]), ["line", "ts", "text", "fields"]);
        assert_eq!(events[0]["fields"]["event"], json!("TRIAL_DONE"));
        assert_eq!(events[0]["fields"]["unit"], json!("1"));
        let notes = report["notes"].as_array().expect("notes");
        assert!(
            notes
                .iter()
                .any(|note| note.as_str().unwrap().contains("sidecar")
                    && note.as_str().unwrap().contains("1 before and 1 after")),
            "the sidecar is reported: {notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|note| note.as_str().unwrap().contains("switched the mission")),
            "a live load is reported: {notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|note| note.as_str().unwrap().contains("Loading mission:")),
            "the readiness signal chosen is named: {notes:?}"
        );
        assert!(
            !setup.lock().exists(),
            "the trial lock is released at the end"
        );
    }

    #[test]
    fn test_trial_pauses_before_injecting_an_unpaused_mission() {
        let setup = Setup::new(
            "trial-pause",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        let rig = setup.rig(40, live("in_mission", false, 0.0));
        mark_ready(&setup, &rig, 0, &[]);
        rig.hook.act_on_call(8, {
            let hook = rig.hook.clone();
            move || hook.always(live("in_mission", false, 3.0))
        });
        let mut options = trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())]);
        options.seconds = 3;
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(
            cmds(&rig),
            [
                "mission.load",
                "status",
                "status",
                "pause",
                "lua.exec",
                "lua.exec",
                "unpause",
                "status",
                "status",
                "pause"
            ],
            "an unpaused mission is paused before the step runs"
        );
        assert_eq!(report["stopped_by"], json!("seconds"));
    }

    #[test]
    fn test_a_refused_error_box_call_is_noted_and_the_run_goes_on() {
        let setup = Setup::new(
            "trial-error-box",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        let rig = setup.rig(40, live("paused", true, 0.0));
        mark_ready(&setup, &rig, 0, &[]);
        // DCS refuses the error-box call (call 3), then answers normally.
        rig.hook.act_on_call(3, {
            let hook = rig.hook.clone();
            move || {
                hook.always(json!({"json": "{\"ok\":false,\"phase\":\"run\",\"error\":\"attempt to call field 'setErrorMessageBoxEnabled' (a nil value)\"}"}))
            }
        });
        rig.hook.act_on_call(4, {
            let hook = rig.hook.clone();
            move || hook.always(live("paused", true, 0.0))
        });
        rig.hook.act_on_call(7, {
            let hook = rig.hook.clone();
            move || hook.always(live("in_mission", true, 3.0))
        });
        let mut options = trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())]);
        options.seconds = 3;
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(
            sent(&rig, "lua.exec")[0],
            json!({"code": ERROR_BOX_OFF}),
            "the error box is turned off before the first step"
        );
        assert_eq!(
            report["ok"],
            json!(true),
            "the refusal is not a step failure"
        );
        assert_eq!(report["stopped_by"], json!("seconds"));
        assert_eq!(
            report["steps"].as_array().expect("steps").len(),
            1,
            "the error-box call is not reported as a step"
        );
        assert!(
            report["notes"].as_array().unwrap().iter().any(|note| note
                .as_str()
                .unwrap()
                .contains("could not turn off the script error box")),
            "the refusal is noted: {:?}",
            report["notes"]
        );
    }

    #[test]
    fn test_step_failure_is_a_report_and_never_unpauses() {
        let setup = Setup::new(
            "trial-step-fail",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        let broken = setup.script("broken.lua", "return )");
        let rig = setup.rig(40, live("paused", true, 0.0));
        mark_ready(&setup, &rig, 0, &[]);
        // The hook answers step 0 (after the error-box call) with a compile
        // failure in its inner json.
        rig.hook.act_on_call(4, {
            let hook = rig.hook.clone();
            move || {
                hook.always(json!({"json": "{\"ok\":false,\"phase\":\"compile\",\"error\":\"=broken.lua:1: ')' expected near ')'\"}"}))
            }
        });
        let options = trial_options(
            &setup.mission,
            vec![
                Step::File(broken.clone()),
                Step::Code("return 2".to_owned()),
            ],
        );
        let report =
            run(&rig.control, &setup.server, &options).expect("a step failure is a result");
        assert_eq!(report["ok"], json!(false));
        assert_eq!(report["stopped_by"], json!("error"));
        let steps = report["steps"].as_array().expect("a step list");
        assert_eq!(steps.len(), 1, "the run stops at the failing step");
        assert_eq!(steps[0]["index"], json!(0));
        assert_eq!(steps[0]["source"], json!(broken.display().to_string()));
        assert_eq!(steps[0]["ok"], json!(false));
        assert_eq!(
            steps[0]["error"].as_str().unwrap(),
            "compile: =broken.lua:1: ')' expected near ')'",
            "the phase and the hook's message, with the step index beside them"
        );
        assert_eq!(
            sent(&rig, "lua.exec"),
            vec![
                json!({"code": ERROR_BOX_OFF}),
                json!({"file": broken.display().to_string()}),
            ],
            "later steps are not injected"
        );
        assert!(
            !cmds(&rig).contains(&"unpause".to_owned()),
            "the simulation was never unpaused: {:?}",
            cmds(&rig)
        );
        assert!(
            cmds(&rig).last().is_some_and(|cmd| cmd == "pause"),
            "the mission is left paused"
        );
        assert!(
            report["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note.as_str().unwrap().contains("never unpaused")),
            "the report says the sim never ran: {:?}",
            report["notes"]
        );
        assert!(
            !setup.lock().exists(),
            "the lock is released after a failed step"
        );
    }
    #[test]
    fn test_validation_failures_touch_nothing() {
        let setup = Setup::new(
            "trial-validate",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        let rig = setup.rig(40, live("paused", true, 0.0));
        let seeded = setup.log_len();
        let good = trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())]);
        let missing = setup.tmp.0.join("nowhere.miz");
        for (options, want) in [
            (
                Options {
                    mission: missing.display().to_string(),
                    ..good.clone()
                },
                "mission is not an existing .miz file".to_owned(),
            ),
            (
                Options {
                    steps: Vec::new(),
                    ..good.clone()
                },
                "needs at least one step".to_owned(),
            ),
            (
                Options {
                    event_pattern: "(".to_owned(),
                    ..good.clone()
                },
                "event_pattern is not a valid regex".to_owned(),
            ),
        ] {
            let error = run(&rig.control, &setup.server, &options).expect_err("refused");
            assert!(error.to_string().contains(&want), "{want} in {error}");
        }
        // A sidecar that cannot be parsed fails before the lock and before DCS.
        let sidecar = PathBuf::from(format!("{}.try.json", setup.mission.display()));
        fs::write(&sidecar, r#"{"before": "not-an-array"}"#).expect("write the sidecar");
        let error = run(&rig.control, &setup.server, &good).expect_err("refused");
        assert!(
            error
                .to_string()
                .contains(&format!("{}: before must be an array", sidecar.display())),
            "the malformed sidecar is named: {error}"
        );
        fs::remove_file(&sidecar).expect("remove the sidecar");
        // A client profile has no mission to control.
        let client = setup
            .config
            .profile(Some("client"))
            .expect("client profile")
            .to_owned();
        let error = run(&rig.control, &client, &good).expect_err("client refused");
        assert!(
            error
                .to_string()
                .contains("lua trial requires a server profile"),
            "{error}"
        );
        assert!(rig.hook.calls().is_empty(), "no request reached DCS");
        assert!(rig.hook.probes.borrow().is_empty(), "no probe reached DCS");
        assert!(rig.host.spawns().is_empty(), "no process was started");
        assert!(!setup.lock().exists(), "no lock file was written");
        assert_eq!(setup.log_len(), seeded, "the log was not touched");
    }

    #[test]
    fn test_step_lists_are_checked_before_the_run() {
        let setup = Setup::new(
            "trial-step-files",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        let binary = setup.script("binary.lua", "x");
        fs::write(&binary, [0xff_u8, 0xfe, 0x00, 0x41]).expect("write non-UTF-8 Lua");
        let missing = setup.tmp.0.join("gone.lua");
        let good = setup.script("good.lua", "return 1");
        for (value, want) in [
            (json!("nope"), STEPS_SHAPE.to_owned()),
            (
                json!([{}]),
                "steps[0] needs exactly one of file or code".to_owned(),
            ),
            (
                json!([{"file": "a.lua", "code": "return 1"}]),
                "steps[0] needs exactly one of file or code".to_owned(),
            ),
            (
                json!([{"code": ""}]),
                "steps[0] needs exactly one of file or code".to_owned(),
            ),
            (
                json!([{"file": missing.display().to_string()}]),
                "steps[0] file is not an existing file".to_owned(),
            ),
            (
                json!([{"code": "return 1"}, {"file": binary.display().to_string()}]),
                "steps[1] file is not readable UTF-8".to_owned(),
            ),
        ] {
            let error = steps_from_value(&value).expect_err("refused");
            assert!(error.to_string().contains(&want), "{want} in {error}");
        }
        let steps = steps_from_value(&json!([
            {"code": "return 1"},
            {"file": good.display().to_string()},
        ]))
        .expect("a valid list");
        assert_eq!(
            steps,
            vec![
                Step::Code("return 1".to_owned()),
                // A step file is resolved to an absolute path, so the hook
                // reads the same file the caller named.
                Step::File(resolve_existing(&good.display().to_string()).expect("resolved")),
            ],
            "the list order is kept"
        );
    }

    #[test]
    fn test_options_from_args_applies_defaults_and_ranges() {
        let args = |pairs: Vec<(&str, Value)>| {
            let mut map = Map::new();
            map.insert("mission".to_owned(), json!("flight.miz"));
            map.insert("steps".to_owned(), json!([{"code": "return 1"}]));
            for (key, value) in pairs {
                map.insert(key.to_owned(), value);
            }
            map
        };
        let options = options_from_args(&args(Vec::new())).expect("defaults");
        assert_eq!(options.mission, "flight.miz");
        assert_eq!(options.seconds, DEFAULT_SECONDS);
        assert_eq!(options.until_grace, DEFAULT_UNTIL_GRACE);
        assert_eq!(options.event_pattern, DEFAULT_EVENT_PATTERN);
        assert_eq!(options.until_event, None);
        assert!(options.stop_on_error, "a script error stops by default");
        assert!(!options.stop, "the server keeps running by default");
        assert_eq!(options.timeout, DEFAULT_TIMEOUT);
        // pydantic-lax types: an integral float reads as the integer promised.
        let options = options_from_args(&args(vec![
            ("seconds", json!(10.0)),
            ("until_grace", json!("2.5")),
            ("until_event", json!("TRIAL_DONE")),
            ("stop", json!("yes")),
            ("stop_on_error", json!(false)),
            ("event_pattern", json!("MYEVENT")),
            ("timeout", json!(30)),
        ]))
        .expect("accepted");
        assert_eq!((options.seconds, options.until_grace), (10, 2.5));
        assert_eq!(options.until_event.as_deref(), Some("TRIAL_DONE"));
        assert!(options.stop);
        assert!(
            !options.stop_on_error,
            "--keep-going is stop_on_error false"
        );
        assert_eq!(options.event_pattern, "MYEVENT");
        assert_eq!(options.timeout, 30.0);
        let mut no_steps = args(Vec::new());
        no_steps.remove("steps");
        for (map, want) in [
            (
                args(vec![("seconds", json!(3601))]),
                "seconds must be a whole number of seconds from 0 to 3600",
            ),
            (
                args(vec![("seconds", json!("sixty"))]),
                "seconds must be a whole number of seconds from 0 to 3600",
            ),
            (
                args(vec![("until_grace", json!(61.0))]),
                "until_grace must be a finite number of model seconds from 0 to 60",
            ),
            (
                args(vec![("until_event", json!(5))]),
                "until_event must be an event name",
            ),
            (
                args(vec![("event_pattern", json!("["))]),
                "event_pattern is not a valid regex",
            ),
            (no_steps, STEPS_SHAPE),
        ] {
            let error = options_from_args(&map).expect_err("refused");
            assert!(error.to_string().contains(want), "{want} in {error}");
        }
    }

    #[test]
    fn test_a_live_lock_refuses_and_a_stale_one_is_reclaimed() {
        let setup = Setup::new(
            "trial-lock",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        fs::write(setup.lock(), r#"{"pid": 42, "started": 100}"#).expect("write a lock held by 42");
        let rig = setup.rig(40, live("paused", true, 0.0));
        rig.host.keep_alive(&[42]);
        let options = trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())]);
        let error = run(&rig.control, &setup.server, &options).expect_err("locked");
        assert!(
            error
                .to_string()
                .contains("server is locked for a Lua trial by PID 42"),
            "{error}"
        );
        assert!(rig.hook.calls().is_empty(), "a refused trial touches DCS");
        assert!(setup.lock().exists(), "the owner's lock file is left alone");
        // The same lock, with an owner that is gone, is taken over.
        let rig = setup.rig(40, live("paused", true, 0.0));
        mark_ready(&setup, &rig, 0, &[]);
        let quick = trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())]);
        let quick = Options {
            seconds: 0,
            ..quick.clone()
        };
        let report = run(&rig.control, &setup.server, &quick).expect("reclaimed");
        assert_eq!(report["stopped_by"], json!("seconds"));
        assert!(
            report["notes"].as_array().unwrap().iter().any(|note| note
                .as_str()
                .unwrap()
                .contains("reclaimed the trial lock of PID 42")),
            "the note names the dead owner: {:?}",
            report["notes"]
        );
        assert!(
            !setup.lock().exists(),
            "the run released the lock it took over"
        );
        // Unreadable garbage is replaced, with a note.
        fs::write(setup.lock(), "not json").expect("write unreadable garbage");
        let third = setup.rig(40, live("paused", true, 0.0));
        mark_ready(&setup, &third, 0, &[]);
        let report = run(&third.control, &setup.server, &quick).expect("replaced");
        assert!(
            report["notes"].as_array().unwrap().iter().any(|note| note
                .as_str()
                .unwrap()
                .contains("unreadable trial lock file")),
            "the note says the lock was unreadable: {:?}",
            report["notes"]
        );
    }
    #[test]
    fn test_a_script_error_stops_the_run() {
        let setup = Setup::new(
            "trial-error",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        let rig = setup.rig(40, live("paused", true, 0.0));
        mark_ready(&setup, &rig, 0, &[]);
        // The draft raises 3 s in: the error line, its traceback, then the same
        // error again with a different line number.
        rig.hook.act_on_call(6, {
            let log = setup.log.clone();
            move || {
                append_log(
                    &log,
                    &[
                        SCRIPT_ERROR,
                        &TRACEBACK.join("\n"),
                        r#"2026-11-04 11:21:36.500 ERROR   SCRIPTING (Main): Mission script error: [string "l10n/DEFAULT/draft.lua"]:2: attempt to call global 'log' (a table value)"#,
                    ],
                );
            }
        });
        let options = trial_options(&setup.mission, vec![Step::Code("env.info('x')".to_owned())]);
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(
            report["ok"],
            json!(false),
            "a runtime error makes the trial fail"
        );
        assert_eq!(report["stopped_by"], json!("error"));
        assert!(
            cmds(&rig).last().is_some_and(|cmd| cmd == "pause"),
            "the mission is paused, the server keeps running"
        );
        let errors = report["errors"].as_array().expect("an error list");
        assert_eq!(
            errors.len(),
            1,
            "the repeat is deduplicated into one record"
        );
        assert_eq!(
            keys(&errors[0]),
            [
                "kind",
                "message",
                "count",
                "first_ts",
                "last_ts",
                "traceback"
            ]
        );
        assert_eq!(errors[0]["kind"], json!("mission"));
        assert_eq!(
            errors[0]["message"],
            json!("[string \"l10n/DEFAULT/draft.lua\"]:1: attempt to call global 'log' (a table value)"),
            "the `Mission script error:` prefix is removed"
        );
        assert_eq!(
            errors[0]["count"],
            json!(2),
            "digits normalize, so :1: and :2: merge"
        );
        assert_eq!(errors[0]["first_ts"], json!("2026-11-04 11:21:33.011"));
        assert_eq!(errors[0]["last_ts"], json!("2026-11-04 11:21:36.500"));
        assert_eq!(
            errors[0]["traceback"],
            json!([
                "stack traceback:",
                "[C]: in function 'log'",
                "[string \"l10n/DEFAULT/draft.lua\"]:1: in main chunk"
            ]),
            "the untimestamped continuation lines belong to the error above"
        );
        assert_eq!(report["errors_dropped"], json!(0));
        assert_eq!(
            report["log_end"],
            json!(setup.log_len()),
            "the caller can hand this to sim_log"
        );
    }

    #[test]
    fn test_keep_going_runs_out_the_seconds_despite_an_error() {
        let setup = Setup::new(
            "trial-keep-going",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        let rig = setup.rig(40, live("paused", true, 0.0));
        mark_ready(&setup, &rig, 0, &[]);
        rig.hook.act_on_call(6, {
            let log = setup.log.clone();
            move || append_log(&log, &[SCRIPT_ERROR])
        });
        rig.hook.act_on_call(7, {
            let hook = rig.hook.clone();
            move || hook.always(live("in_mission", true, 5.0))
        });
        let options = Options {
            seconds: 5,
            stop_on_error: false,
            ..trial_options(&setup.mission, vec![Step::Code("env.info('x')".to_owned())])
        };
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(
            report["stopped_by"],
            json!("seconds"),
            "--keep-going ignores the error and runs the full model time"
        );
        assert_eq!(report["ok"], json!(false), "the error is still reported");
        assert_eq!(report["errors"].as_array().expect("errors").len(), 1);
        assert_eq!(report["sim_seconds"], json!(5.0));
    }

    #[test]
    fn test_until_event_returns_after_its_grace() {
        let setup = Setup::new(
            "trial-event",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        let rig = setup.rig(40, live("paused", true, 0.0));
        mark_ready(
            &setup,
            &rig,
            0,
            &[&event_line("2026-11-04 11:22:40.000", "TRIAL_DONE", 1)],
        );
        rig.hook.act_on_call(7, {
            let hook = rig.hook.clone();
            move || hook.always(live("in_mission", true, 2.0))
        });
        let options = Options {
            until_event: Some("TRIAL_DONE".to_owned()),
            until_grace: 2.0,
            ..trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())])
        };
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(report["stopped_by"], json!("event"));
        assert_eq!(report["ok"], json!(true));
        assert_eq!(
            report["sim_seconds"],
            json!(2.0),
            "the grace of 2 model seconds after the event"
        );
        assert_eq!(report["events"].as_array().expect("events").len(), 1);
    }

    #[test]
    fn test_a_frozen_model_clock_hits_the_wall_deadline() {
        let setup = Setup::new(
            "trial-deadline",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        // The model clock never moves past 1.0, so only the wall deadline ends it.
        let rig = setup.rig(500, live("in_mission", true, 1.0));
        mark_ready(&setup, &rig, 0, &[]);
        let options = Options {
            seconds: 1,
            ..trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())])
        };
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(report["stopped_by"], json!("deadline"));
        assert_eq!(report["ok"], json!(true), "no error, so the trial is ok");
        assert_eq!(report["sim_seconds"], json!(1.0));
        assert!(
            report["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note.as_str().unwrap().contains("wall deadline")),
            "the note explains the early stop: {:?}",
            report["notes"]
        );
    }

    #[test]
    fn test_a_truncated_log_resets_the_window() {
        let setup = Setup::new(
            "trial-truncate",
            &[
                "2026-11-04 11:00:00.000 INFO    WORLD (Main): old",
                "2026-11-04 11:00:01.000 INFO    WORLD (Main): old two",
                "2026-11-04 11:00:02.000 INFO    WORLD (Main): old three",
            ],
        );
        let seeded = setup.log_len();
        let rig = setup.rig(40, live("paused", true, 0.0));
        mark_ready(&setup, &rig, 0, &[]);
        // DCS restarts and replaces the log with a shorter one.
        rig.hook.act_on_call(6, {
            let log = setup.log.clone();
            move || {
                fs::write(
                    &log,
                    "2026-11-04 11:30:00.000 INFO    WORLD (Main): new log\n",
                )
                .expect("replace the log");
            }
        });
        rig.hook.act_on_call(7, {
            let hook = rig.hook.clone();
            move || hook.always(live("in_mission", true, 5.0))
        });
        let options = Options {
            seconds: 5,
            ..trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())])
        };
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(
            report["log_start"],
            json!(seeded),
            "the offset recorded before the load"
        );
        assert_eq!(
            report["log_end"],
            json!(setup.log_len()),
            "the window ended at byte 0 onward"
        );
        assert!(
            report["notes"].as_array().unwrap().iter().any(|note| note
                .as_str()
                .unwrap()
                .contains("was replaced or truncated; the log window was reset to byte 0")),
            "the truncation is reported: {:?}",
            report["notes"]
        );
    }

    #[test]
    fn test_stop_shuts_the_server_down() {
        let setup = Setup::new(
            "trial-stop",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        // Eight process listings: the run's four, then a few so the exit is seen.
        let rig = setup.rig(8, live("paused", true, 0.0));
        mark_ready(&setup, &rig, 0, &[]);
        let options = Options {
            seconds: 0,
            stop: true,
            ..trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())])
        };
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(report["stopped_by"], json!("seconds"));
        assert_eq!(
            cmds(&rig).last().expect("a call"),
            "shutdown",
            "the server was asked to exit, and not paused"
        );
        assert!(
            report["notes"].as_array().unwrap().iter().any(|note| note
                .as_str()
                .unwrap()
                .contains("stopped the server as asked")),
            "the stop is reported: {:?}",
            report["notes"]
        );
        assert!(
            !setup.lock().exists(),
            "the lock is released after the stop"
        );
    }

    #[test]
    fn test_a_previous_mission_never_satisfies_readiness() {
        // The marker sits in the log from the previous mission, before the
        // offset this run records, so it cannot make the trial ready.
        let setup = Setup::new("trial-stale", &[MARKER]);
        let rig = setup.rig(40, live("paused", true, 0.0));
        let options = Options {
            seconds: 0,
            ..trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())])
        };
        let error = run(&rig.control, &setup.server, &options).expect_err("never ready");
        assert!(
            error.to_string().contains("the mission never became ready")
                && error.to_string().contains("Loading mission:"),
            "{error}"
        );
        assert_eq!(
            cmds(&rig),
            ["mission.load", "status"],
            "a mission that is not ready is polled in the log, not by asking DCS forever"
        );
        assert!(
            !setup.lock().exists(),
            "the lock is released after the failure"
        );
    }

    #[test]
    fn test_load_time_runs_until_the_mission_is_ready() {
        let setup = Setup::new(
            "trial-load-time",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        // The marker lands at once, but status reports `loading` until call 4,
        // so readiness takes two polls (1 s on the fake clock).
        let rig = setup.rig(40, live("loading", true, 0.0));
        mark_ready(&setup, &rig, 0, &[]);
        rig.hook.act_on_call(4, {
            let hook = rig.hook.clone();
            move || hook.always(live("paused", true, 0.0))
        });
        let options = Options {
            seconds: 0,
            ..trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())])
        };
        let report = run(&rig.control, &setup.server, &options).expect("trial");
        assert_eq!(
            report["wall_seconds"]["load"],
            json!(1.0),
            "load covers the readiness wait, not just the load request (a cold \
             boot read 0.6 s of 52 s live)"
        );
    }

    #[test]
    fn test_a_cold_load_that_never_becomes_ready_stops_the_server_it_started() {
        let setup = Setup::new("trial-cold", &[MARKER]);
        let rig = setup.rig_stopped(Vec::new(), live("paused", true, 0.0));
        let options = Options {
            seconds: 0,
            ..trial_options(&setup.mission, vec![Step::Code("return 1".to_owned())])
        };
        let error = run(&rig.control, &setup.server, &options).expect_err("never ready");
        assert!(
            error.to_string().contains("the mission never became ready"),
            "{error}"
        );
        assert_eq!(rig.host.spawns().len(), 1, "the trial started the server");
        assert!(
            rig.hook.calls().is_empty(),
            "an offline load edits settings, and the hook never answered"
        );
        assert!(
            !setup.lock().exists(),
            "the lock is released after the failure"
        );
    }
    #[test]
    fn test_exec_runs_one_payload_and_decodes_the_json() {
        let setup = Setup::new(
            "trial-exec",
            &["2026-11-04 11:00:00.000 INFO    WORLD (Main): old"],
        );
        let rig = setup.rig(
            4,
            json!({"json": "{\"ok\":true,\"values\":[7],\"count\":1}"}),
        );
        let mut args = Map::new();
        args.insert("code".to_owned(), json!("return 7"));
        let result = exec(&rig.control, &setup.server, &args).expect("a code step");
        assert_eq!(result["ok"], json!(true));
        assert_eq!(
            result["values"],
            json!([7]),
            "the inner json is decoded, not text"
        );
        assert_eq!(
            sent(&rig, "lua.exec"),
            vec![json!({"code": "return 7", "state": "mission-env"})],
            "the state defaults to mission-env, and only the given keys travel"
        );
        assert_eq!(
            rig.hook.calls()[0].timeout,
            std::time::Duration::from_secs(45),
            "the default call timeout"
        );
        // A file is checked here and read by the hook, in a chosen state.
        let script = setup.script("draft.lua", "return 1");
        let mut args = Map::new();
        args.insert("file".to_owned(), json!(script.display().to_string()));
        args.insert("state".to_owned(), json!("gui-local"));
        args.insert("timeout".to_owned(), json!(5));
        exec(&rig.control, &setup.server, &args).expect("a file step");
        assert_eq!(
            sent(&rig, "lua.exec")[1],
            json!({"file": script.display().to_string(), "state": "gui-local"}),
            "the hook reads the file, so a 5 MB Moose.lua never crosses the socket"
        );
        assert_eq!(
            rig.hook.calls()[1].timeout,
            std::time::Duration::from_secs(5),
            "the caller's timeout is used"
        );
        for (pairs, want) in [
            (
                json!({"code": "x", "file": "y"}),
                "supply exactly one of code and file",
            ),
            (json!({}), "supply exactly one of code and file"),
            (
                json!({"file": "missing.lua"}),
                "file is not an existing file: missing.lua",
            ),
            (
                json!({"code": "x", "state": 5}),
                "state must be a state name",
            ),
        ] {
            let fields = pairs.as_object().expect("an object");
            let error = exec(&rig.control, &setup.server, fields).expect_err("refused");
            assert!(error.to_string().contains(want), "{want} in {error}");
        }
        assert_eq!(
            rig.hook.calls().len(),
            2,
            "a refused dcs_lua never reaches DCS"
        );
        // A reply with no inner json is an infrastructure failure, named.
        let rig = setup.rig(4, json!({"state": "mission-env"}));
        let mut args = Map::new();
        args.insert("code".to_owned(), json!("return 1"));
        let error = exec(&rig.control, &setup.server, &args).expect_err("no json");
        assert!(
            error
                .to_string()
                .contains(r#"lua.exec returned no json: {"state": "mission-env"}"#),
            "{error}"
        );
    }

    #[test]
    fn test_scan_reads_script_errors_the_way_sim_log_does() {
        let pattern = Regex::new(r"\[MMCP\]").expect("a pattern");
        let mut scan = Scan::new(0);
        scan.feed(
            format!("{SCRIPT_ERROR}\n{}\n", TRACEBACK.join("\n")).as_bytes(),
            &pattern,
        );
        scan.feed(
            b"2026-11-04 11:21:34.000 INFO    SCRIPTING (Main): Error in timer function: boom\n",
            &pattern,
        );
        scan.feed(
            b"2026-11-04 11:21:35.000 ERROR_ONCE SCRIPTING (Main): LuaGameError: bad unit\n",
            &pattern,
        );
        scan.feed(b"a line with no timestamp at all\n", &pattern);
        scan.finish(&pattern);
        assert_eq!(
            scan.errors
                .iter()
                .map(|error| error.kind)
                .collect::<Vec<_>>(),
            ["mission", "protected", "scripting"],
            "a mission error, a protected timer call, and any other SCRIPTING error"
        );
        assert_eq!(
            scan.errors[0].message,
            "[string \"l10n/DEFAULT/draft.lua\"]:1: attempt to call global 'log' (a table value)",
            "the `Mission script error:` prefix is removed"
        );
        assert_eq!(
            scan.errors[0]
                .traceback
                .iter()
                .map(String::as_str)
                .collect::<Vec<&str>>(),
            [
                "stack traceback:",
                "[C]: in function 'log'",
                "[string \"l10n/DEFAULT/draft.lua\"]:1: in main chunk"
            ],
            "the untimestamped block belongs to the error above it"
        );
        assert_eq!(
            scan.errors[2].traceback[0],
            "a line with no timestamp at all"
        );
        // A repeat that differs only in digits is the same error.
        let mut scan = Scan::new(0);
        for (ts, line) in [("11:21:33.011", 1), ("11:21:36.500", 24)] {
            scan.feed(
                format!(
                    "2026-11-04 {ts} ERROR   SCRIPTING (Main): Mission script error: \
                     [string \"draft.lua\"]:1: bad call in {line} seconds\n"
                )
                .as_bytes(),
                &pattern,
            );
        }
        scan.finish(&pattern);
        assert_eq!(
            scan.errors.len(),
            1,
            "digits normalize to `#`, so the pair merges"
        );
        assert_eq!(scan.errors[0].count, 2);
        assert_eq!(scan.errors[0].first_ts, "2026-11-04 11:21:33.011");
        assert_eq!(scan.errors[0].last_ts, "2026-11-04 11:21:36.500");
        // The readiness marker is a log body, in any subsystem.
        let mut scan = Scan::new(0);
        scan.feed(format!("{MARKER}\n").as_bytes(), &pattern);
        assert!(scan.marker, "a fresh `Loading mission:` line is the marker");
    }

    #[test]
    fn test_scan_caps_records_and_parses_event_fields() {
        let pattern = Regex::new(r"\[MMCP\]").expect("a pattern");
        let mut scan = Scan::new(0);
        // 60 distinct errors and 205 event lines: the caps and drop counts.
        let text: String = (0..60)
            .map(|n| {
                format!(
                    "2026-11-04 11:21:33.000 ERROR   SCRIPTING (Main): Mission script error: {}\n",
                    "x".repeat(n + 1)
                )
            })
            .chain((0..205).map(|n| {
                format!("2026-11-04 11:22:33.000 INFO    SCRIPTING (Main): [MMCP] event=STEP step={n}\n")
            }))
            .collect();
        scan.feed(text.as_bytes(), &pattern);
        scan.finish(&pattern);
        assert_eq!(scan.errors.len(), MAX_ERRORS, "errors are capped");
        assert_eq!(scan.errors_dropped, 10);
        assert_eq!(scan.events.len(), MAX_EVENTS, "events are capped");
        assert_eq!(scan.events_dropped, 5);
        // Fields: `key=value` tokens, `%XX` decoded, junk tokens ignored.
        let mut scan = Scan::new(0);
        scan.feed(
            b"2026-11-04 11:22:40.000 INFO    SCRIPTING (Main): [MMCP] event=UNIT_SPAWN unit=7 name=%C3%A9pilot note=1=2\n",
            &pattern,
        );
        scan.finish(&pattern);
        let event = &scan.events[0];
        assert_eq!(event["line"], json!(1), "the line number within the window");
        assert_eq!(event["ts"], json!("2026-11-04 11:22:40.000"));
        assert_eq!(
            event["text"],
            json!("[MMCP] event=UNIT_SPAWN unit=7 name=%C3%A9pilot note=1=2")
        );
        assert_eq!(event["fields"]["event"], json!("UNIT_SPAWN"));
        assert_eq!(event["fields"]["unit"], json!("7"));
        assert_eq!(
            event["fields"]["name"],
            json!("épilot"),
            "%XX escapes decode"
        );
        assert!(
            !event["fields"].as_object().unwrap().contains_key("note"),
            "a token that is not a field is ignored"
        );
        assert!(
            scan.first_named("UNIT_SPAWN"),
            "an event is named by its field"
        );
        // A plain log line names an event by a word in its text.
        let plain = Regex::new("TRIAL_DONE").expect("a pattern");
        let mut scan = Scan::new(0);
        scan.feed(
            b"2026-11-04 11:22:41.000 INFO    SCRIPTING (Main): trial TRIAL_DONE fired\n",
            &plain,
        );
        scan.finish(&plain);
        assert!(scan.first_named("TRIAL_DONE"), "a word in the line counts");
        assert!(
            !scan.first_named("DONE"),
            "a name inside a longer word does not count"
        );
    }

    #[test]
    fn test_trial_readiness_uses_events_and_falls_back_with_note() {
        let setup = Setup::new("trial-event-ready", &[]);
        let check = setup.script("check.lua", "return 1");
        let rig = setup.rig(20, live("in_mission", true, 5.0));
        // mission.load + initial status (has event_seq + boot_id, not yet ready).
        rig.hook.reply(Ok(json!({ "loaded": true })));
        rig.hook.reply(Ok(json!({
            "state": "at_lobby",
            "paused": true,
            "model_time": 0.0,
            "event_seq": 5,
            "boot_id": "b1"
        })));
        // When `wait` runs, write the mission marker to dcs.log and return sim_start.
        let log_path = setup.log.clone();
        rig.hook.act_on_call(2, move || {
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&log_path)
                .expect("open log");
            writeln!(f, "{MARKER}").expect("write marker");
        });
        rig.hook.reply(Ok(json!({
            "matched": { "seq": 6, "name": "sim_start" },
            "seq": 6,
            "boot_id": "b1"
        })));
        // Post-event status is ready.
        rig.hook.reply(Ok(live("in_mission", true, 0.0)));
        // quiet_error_box + lua.exec + unpause + run loop status (model_time=5.0) + pause.
        rig.hook
            .reply(Ok(json!({ "json": "{\"ok\":true,\"values\":[\"none\"]}" })));
        rig.hook
            .reply(Ok(json!({ "json": "{\"ok\":true,\"values\":[1]}" })));
        rig.hook.reply(Ok(json!({ "paused": false })));
        rig.hook.reply(Ok(live("in_mission", false, 0.0)));
        rig.hook.reply(Ok(live("in_mission", false, 5.0)));
        rig.hook.reply(Ok(json!({ "paused": true })));

        let mut options = trial_options(&setup.mission, vec![Step::File(check.clone())]);
        options.seconds = 5;
        let report = run(&rig.control, &setup.server, &options).expect("trial via event");
        assert_eq!(report["stopped_by"], json!("seconds"));
        let notes = report["notes"].as_array().expect("notes");
        assert!(
            !notes
                .iter()
                .any(|n| n.as_str().unwrap_or("").contains("fell back")),
            "no fallback note on event path: {notes:?}"
        );

        // Now test fallback on ring gap.
        let setup_fb = Setup::new("trial-event-fb", &[]);
        let check_fb = setup_fb.script("check.lua", "return 1");
        let rig_fb = setup_fb.rig(20, live("in_mission", true, 5.0));
        rig_fb.hook.reply(Ok(json!({ "loaded": true })));
        rig_fb.hook.reply(Ok(json!({
            "state": "at_lobby",
            "paused": true,
            "model_time": 0.0,
            "event_seq": 5,
            "boot_id": "b1"
        })));
        let log_fb = setup_fb.log.clone();
        rig_fb.hook.act_on_call(2, move || {
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&log_fb)
                .expect("open log");
            writeln!(f, "{MARKER}").expect("write marker");
        });
        rig_fb.hook.reply(Ok(json!({
            "gap": true, "oldest_seq": 10, "seq": 73, "boot_id": "b1"
        })));
        rig_fb.hook.reply(Ok(live("in_mission", true, 0.0)));
        rig_fb
            .hook
            .reply(Ok(json!({ "json": "{\"ok\":true,\"values\":[\"none\"]}" })));
        rig_fb
            .hook
            .reply(Ok(json!({ "json": "{\"ok\":true,\"values\":[1]}" })));
        rig_fb.hook.reply(Ok(json!({ "paused": false })));
        rig_fb.hook.reply(Ok(live("in_mission", false, 0.0)));
        rig_fb.hook.reply(Ok(live("in_mission", false, 5.0)));
        rig_fb.hook.reply(Ok(json!({ "paused": true })));

        let mut options_fb = trial_options(&setup_fb.mission, vec![Step::File(check_fb)]);
        options_fb.seconds = 5;
        let report_fb =
            run(&rig_fb.control, &setup_fb.server, &options_fb).expect("trial fallback");
        let notes_fb = report_fb["notes"].as_array().expect("notes");
        assert!(
            notes_fb.iter().any(|n| n
                .as_str()
                .unwrap_or("")
                .contains("fell back to status polling")),
            "fallback note recorded: {notes_fb:?}"
        );
    }
}
