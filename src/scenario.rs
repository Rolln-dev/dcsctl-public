//! Declarative scenario runs (Rust port of `dcsctl/scenario.py`).
//!
//! Execution context: the CLI's `scenario` command parses a JSON step file and
//! calls [`run`] once. Every step is dispatched by [`invoke`] to the typed
//! [`control`] operation named by its `operation`, so profile routing, hook
//! protocol, process control, log reading and file edits all stay in
//! `control`/`harness`/`process`/`capture`; this module owns only the step
//! script, the report, and cleanup.
//!
//! Side effects: the run reserves `<summary>` (the report file) before its
//! first external effect, rewrites it atomically after every step and after
//! every cleanup action, snapshots `Config/serverSettings.lua` before mission
//! edits and `Hooks/` + `autoexec.cfg` before a hook install, starts and stops
//! DCS processes, and restores both snapshot kinds. Recovery snapshots stay on
//! disk when cleanup fails, so a later run can restore them by hand.
//!
//! Only stopped profiles with no active snapshot may participate. Clients are
//! stopped before servers. Submitted passwords are removed from the report and
//! from the returned value.
//!
//! Documented deviations from Python, all of them accepted by the port brief:
//! a mission `path` that is not a string is refused before any process query
//! (Python forwards it to a live hook, or kills an idle server first); a float
//! mission `index` of 1 or more always fails with Python's `slice indices`
//! text (Python may report `out of range`, or `run` a float); `rm` with
//! `index: true` reports `index` 1 where Python reports `True`; a
//! `client_join` `host` that is a list or dict, and a `password` that is not a
//! string, are refused (Python sends both to the hook); a non-string
//! `hooks_install` source is reported even when an earlier destination is
//! invalid; `wait_log` reports a wrong-typed `file` before an invalid regex; a
//! `wait_log` result with no `matched` key reads as falsy
//! (Python raises `KeyError`); a non-string camera `action`, and a
//! `client_join` host/password pair where Python's one combined host/port test
//! fires first, reach Python's control-layer text in that check order (a
//! non-client profile still reports the kind, as Python does); OS
//! failures carry this crate's `action path: reason` text rather than Python's
//! `[WinError N]` form; and a mission `index` past `i64` is clamped, so its
//! range text differs.

use std::cmp::Reverse;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::capture::resolve_py;
use crate::config::{ConfigError, Profile};
use crate::control::{validate_timeout, CameraArgs, ControlError, DcsControl, MISSION_COMMANDS};
use crate::harness::{self, HarnessError};
use crate::pyfmt;
use crate::trial;

/// Python's `_OPERATIONS`: every accepted scenario operation, each naming the
/// [`DcsControl`] method it dispatches to. `lua_trial` is a Rust-only addition
/// and runs a Lua trial through [`crate::trial`].
const OPERATIONS: [&str; 17] = [
    "call",
    "start",
    "status",
    "mission",
    "wait_log",
    "events",
    "wait",
    "client_join",
    "client_leave",
    "force_slot",
    "start_mission",
    "screenshot",
    "hooks_install",
    "set_pause",
    "camera",
    "time_scale",
    "lua_trial",
];

/// Python's `timeout: float = 45.0` default for a step's `args`.
fn timeout_default() -> Value {
    json!(45.0)
}

/// A cleanup action, taking the control surface and the profile it restores.
type Restore = fn(&DcsControl, &Profile) -> Result<Value, ControlError>;

/// What a run created and therefore must undo: profiles it started, and the two
/// snapshot kinds it took. Each holds profile names, in first-marked order.
#[derive(Default)]
struct Created {
    /// Profiles whose `serverSettings.lua` was snapshotted.
    missions: Vec<String>,
    /// Profiles whose hooks were snapshotted, marked before the install.
    hooks: Vec<String>,
    /// Profiles the run started, and so must stop.
    owned: Vec<String>,
}

/// One validated step, kept as data: the resolved profile, the operation, and
/// its arguments exactly as the file gave them (minus a resolved
/// `password_env`).
struct Step {
    /// The profile this step runs against.
    profile: Profile,
    /// The operation name, validated against [`OPERATIONS`].
    operation: String,
    /// The step arguments, in file order.
    args: Map<String, Value>,
}

/// The run report, in Python's key order.
struct Report {
    /// True only when every step ran and no save has failed.
    success: bool,
    /// One row per step, in run order.
    steps: Vec<Value>,
    /// One row per cleanup action, in cleanup order.
    cleanup: Vec<Value>,
    /// The resolved report path, as Python writes it.
    path: String,
    /// The text of the last report-write failure, once one happens.
    report_error: Option<String>,
}

impl Report {
    /// The report as a JSON object: `success`, `steps`, `cleanup`, `path`, then
    /// `report_error` when a save has failed.
    fn value(&self) -> Value {
        let mut pairs: Vec<(String, Value)> = vec![
            ("success".to_owned(), json!(self.success)),
            ("steps".to_owned(), Value::Array(self.steps.clone())),
            ("cleanup".to_owned(), Value::Array(self.cleanup.clone())),
            ("path".to_owned(), json!(self.path)),
        ];
        if let Some(text) = &self.report_error {
            pairs.push(("report_error".to_owned(), json!(text)));
        }
        pyfmt::object(pairs)
    }
}

/// Run `steps` (parsed JSON, so Python's own type checks can run on it) against
/// `control`, reporting to `path`.
///
/// `steps` is never mutated. An error is returned for a preflight refusal, for
/// a failure to reserve the report, and when a settings snapshot cannot be
/// taken; a step that fails is recorded in the report instead, which is then
/// returned with `success: false`.
pub fn run(control: &DcsControl, steps: &Value, path: &str) -> Result<Value, ControlError> {
    let items = steps
        .as_array()
        .filter(|items| !items.is_empty() && items.len() <= 100)
        .ok_or_else(|| HarnessError("scenario requires 1..100 steps".to_owned()))?;
    let destination = resolve_py(Path::new(path));
    if destination.exists() {
        return Err(HarnessError("summary destination already exists".to_owned()).into());
    }

    let mut prepared: Vec<Step> = Vec::new();
    let mut selected: Vec<Profile> = Vec::new();
    let mut passwords: Vec<String> = Vec::new();
    for item in items {
        let Some(step) = item.as_object() else {
            return Err(HarnessError(
                "steps require profile, operation and optional args".to_owned(),
            )
            .into());
        };
        if step
            .keys()
            .any(|key| !matches!(key.as_str(), "profile" | "operation" | "args"))
        {
            return Err(HarnessError(
                "steps require profile, operation and optional args".to_owned(),
            )
            .into());
        }
        let profile = resolve_profile(control, step.get("profile"))?;
        let operation = match step.get("operation") {
            Some(Value::String(name)) if OPERATIONS.contains(&name.as_str()) => name.clone(),
            other => {
                return Err(HarnessError(format!(
                    "unsupported scenario operation: {}",
                    py_str(other.unwrap_or(&Value::Null))
                ))
                .into())
            }
        };
        let mut args = match step.get("args") {
            None => Map::new(),
            Some(Value::Object(args)) => args.clone(),
            Some(_) => return Err(HarnessError("step args must be an object".to_owned()).into()),
        };
        take_password_env(&mut args, &operation, &mut passwords)?;
        bind(&operation, &args)?;
        if !selected.iter().any(|known| known.name == profile.name) {
            selected.push(profile.clone());
        }
        prepared.push(Step {
            profile,
            operation,
            args,
        });
    }

    // Windows path equality ignores case and separators, as `PurePath` does.
    let roots: Vec<PathBuf> = selected
        .iter()
        .map(|profile| resolve_py(&profile.writedir_path))
        .collect();
    for (position, root) in roots.iter().enumerate() {
        if roots[position + 1..]
            .iter()
            .any(|other| same_path(root, other))
        {
            return Err(
                HarnessError("scenario profiles must have distinct writedirs".to_owned()).into(),
            );
        }
    }
    if roots.iter().any(|root| is_relative_to(&destination, root)) {
        return Err(HarnessError(
            "scenario summary must be outside participating profile directories".to_owned(),
        )
        .into());
    }
    for profile in &selected {
        control.require_stopped(profile)?;
        for kind in ["hooks", "missions"] {
            if snapshot_dir(profile, kind).exists() {
                return Err(HarnessError(format!(
                    "restore active {kind} snapshot for {} first",
                    profile.name
                ))
                .into());
            }
        }
    }

    let mut report = Report {
        success: false,
        steps: Vec::new(),
        cleanup: Vec::new(),
        path: destination.display().to_string(),
        report_error: None,
    };
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|e| io_failure("cannot create", parent, &e))?;
    }
    reserve(&destination, &report)?;

    // Longest password first, so a password inside another is fully removed.
    passwords.sort_by_key(|password| Reverse(password.len()));

    let mut created = Created::default();
    let mut aborted: Option<ControlError> = None;

    // Capture mission settings before any step can start a server, even when
    // `load` follows `start`. A failure is fatal, and cleanup still runs.
    for step in &prepared {
        if step.operation != "mission"
            || step.profile.kind != "server"
            || step.args.get("command") == Some(&json!("list"))
            || created.missions.contains(&step.profile.name)
        {
            continue;
        }
        if let Err(error) = harness::snapshot(&step.profile, "missions") {
            aborted = Some(error.into());
            break;
        }
        created.missions.push(step.profile.name.clone());
    }

    let mut completed = true;
    if aborted.is_none() {
        for step in &prepared {
            let started = control.clock.now();
            report.steps.push(pyfmt::object(vec![
                ("profile".to_owned(), json!(step.profile.name)),
                ("operation".to_owned(), json!(step.operation)),
            ]));
            let row = report.steps.len() - 1;
            let name = step.profile.name.clone();
            // Marked before the call: a failed step must still be cleaned up.
            if step.operation == "hooks_install" {
                created.hooks.push(name.clone());
            }
            if step.operation == "start"
                || (step.operation == "mission"
                    && step
                        .args
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(|command| matches!(command, "load" | "run" | "next")))
            {
                created.owned.push(name);
            }
            let outcome = invoke(control, &step.profile, &step.operation, &step.args);
            let seconds = round3(control.clock.now() - started);
            {
                let row = report.steps[row]
                    .as_object_mut()
                    .expect("a step row is an object");
                match outcome {
                    Ok(result) => {
                        let matched = result.get("matched").cloned().unwrap_or(Value::Null);
                        row.insert("result".to_owned(), result);
                        // A failed log match aborts the run after its result is
                        // recorded, so the row keeps it.
                        let unmatched = step.operation == "wait_log" && !py_truthy(&matched);
                        if unmatched {
                            row.insert("success".to_owned(), json!(false));
                            row.insert(
                                "error".to_owned(),
                                json!(redact_text(
                                    "required log pattern did not appear",
                                    &passwords
                                )),
                            );
                            completed = false;
                        } else {
                            row.insert("success".to_owned(), json!(true));
                        }
                    }
                    Err(error) => {
                        row.insert("success".to_owned(), json!(false));
                        row.insert(
                            "error".to_owned(),
                            json!(redact_text(&error.to_string(), &passwords)),
                        );
                        completed = false;
                    }
                }
                row.insert("seconds".to_owned(), json!(seconds));
            }
            save(&destination, &mut report, &passwords);
            if !completed {
                break;
            }
        }
    }
    if completed && aborted.is_none() {
        report.success = report.report_error.is_none();
    }

    cleanup(
        control,
        &mut report,
        &selected,
        &created,
        &destination,
        &passwords,
    );
    match aborted {
        Some(error) => Err(error),
        None => Ok(redact(&report.value(), &passwords)),
    }
}

/// Resolve a step's `profile` key: any falsy value (or no key) is the default
/// profile; a string is looked up; a list or dict is Python's unhashable
/// `dict` lookup; anything else is an unknown profile named by `str()`.
fn resolve_profile(control: &DcsControl, name: Option<&Value>) -> Result<Profile, ControlError> {
    let name = name.unwrap_or(&Value::Null);
    if !py_truthy(name) {
        return Ok(control.config.profile(None)?);
    }
    match name {
        Value::String(text) => Ok(control.config.profile(Some(text))?),
        Value::Array(_) => Err(HarnessError("unhashable type: 'list'".to_owned()).into()),
        Value::Object(_) => Err(HarnessError("unhashable type: 'dict'".to_owned()).into()),
        other => Err(ConfigError::UnknownProfile {
            name: py_str(other),
            known: known_profiles(control),
        }
        .into()),
    }
}

/// Python's `", ".join(sorted(profiles)) or "(none)"`.
fn known_profiles(control: &DcsControl) -> String {
    let mut names = control.config.profile_names();
    names.sort_unstable();
    let known = names.join(", ");
    if known.is_empty() {
        "(none)".to_owned()
    } else {
        known
    }
}

/// Python's `password_env` step: pop the key, validate it, and resolve it into
/// `password`. A non-empty `password` (resolved or given) joins the redaction
/// set, whether or not it was used.
fn take_password_env(
    args: &mut Map<String, Value>,
    operation: &str,
    passwords: &mut Vec<String>,
) -> Result<(), ControlError> {
    if let Some(variable) = args.remove("password_env") {
        let Some(variable) = variable.as_str() else {
            return Err(HarnessError(
                "password_env must be a string environment variable name".to_owned(),
            )
            .into());
        };
        if operation != "client_join" {
            return Err(HarnessError(format!(
                "password_env {} requires client_join",
                pyfmt::repr_str(variable)
            ))
            .into());
        }
        if args.contains_key("password") {
            return Err(HarnessError(format!(
                "password_env {} cannot be used with password",
                pyfmt::repr_str(variable)
            ))
            .into());
        }
        // A value that is not valid Unicode reads as unset, as Python's
        // `os.environ` cannot hand one back.
        let password = std::env::var(variable).unwrap_or_default();
        if password.is_empty() {
            return Err(HarnessError(format!(
                "password_env {} is unset or empty",
                pyfmt::repr_str(variable)
            ))
            .into());
        }
        args.insert("password".to_owned(), json!(password));
    }
    if let Some(Value::String(password)) = args.get("password") {
        if !password.is_empty() && !passwords.contains(password) {
            passwords.push(password.clone());
        }
    }
    Ok(())
}

/// Python's `inspect.signature(method).bind(profile, **args)`, reproduced from
/// each method's parameters: the `profile` collision first, then a missing
/// required argument, then the first unexpected key in file order.
fn bind(operation: &str, args: &Map<String, Value>) -> Result<(), ControlError> {
    let (required, optional) = signature(operation);
    if args.contains_key("profile") {
        return Err(HarnessError(format!(
            "invalid {operation} arguments: multiple values for argument 'profile'"
        ))
        .into());
    }
    if let Some(missing) = required.iter().find(|name| !args.contains_key(**name)) {
        return Err(HarnessError(format!(
            "invalid {operation} arguments: missing a required argument: '{missing}'"
        ))
        .into());
    }
    if let Some(key) = args
        .keys()
        .find(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
    {
        return Err(HarnessError(format!(
            "invalid {operation} arguments: got an unexpected keyword argument '{key}'"
        ))
        .into());
    }
    Ok(())
}

/// Each operation's parameters as `inspect.signature` sees them (the bound
/// method's own `profile` is always passed positionally): `(required, optional)`
/// in Python's declaration order.
#[cfg(test)]
mod restore_contract {
    use super::*;
    #[test]
    fn matching_operations_accept_restore() {
        for operation in ["wait", "start_mission", "camera", "time_scale", "call"] {
            assert!(signature(operation).1.contains(&"restore"));
        }
        assert!(!signature("status").1.contains(&"restore"));
    }
}

fn signature(operation: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match operation {
        "start" | "status" => (&[], &[]),
        "call" => (&["command"], &["args", "timeout", "restore"]),
        "mission" => (&["command"], &["path", "index", "timeout"]),
        "wait_log" => (&["pattern"], &["timeout", "file", "context", "from_end"]),
        "events" => (&[], &["after_seq"]),
        "wait" => (&["until"], &["after_seq", "timeout", "restore"]),
        "client_join" => (&["host"], &["port", "password", "timeout"]),
        "client_leave" => (&[], &["timeout"]),
        "force_slot" => (&["player", "slot"], &["side"]),
        "start_mission" => (&[], &["timeout", "role_row", "restore"]),
        "screenshot" => (&["path"], &["focus", "method", "restore"]),
        "record_start" => (&["output"], &["fps", "max_seconds", "restore"]),
        "record_stop" => (&[], &["id"]),
        "record" => (
            &["output"],
            &[
                "seconds",
                "until",
                "timeout",
                "fps",
                "max_seconds",
                "restore",
            ],
        ),
        "hooks_install" => (&["files"], &[]),
        "set_pause" => (&["paused"], &[]),
        "camera" => (
            &["action"],
            &[
                "position",
                "target",
                "forward",
                "zoom",
                "zoom_steps",
                "restore",
            ],
        ),
        "time_scale" => (&[], &["factor", "restore"]),
        "lua_trial" => (
            &["mission", "steps"],
            &[
                "seconds",
                "until_event",
                "until_grace",
                "stop_on_error",
                "event_pattern",
                "stop",
            ],
        ),
        _ => (&[], &[]),
    }
}

/// Run one step, converting JSON arguments to the typed operation's parameters
/// at call time, in Python's check order, so a wrong-typed argument a command
/// ignores stays ignored.
fn invoke(
    control: &DcsControl,
    profile: &Profile,
    operation: &str,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    if matches!(
        operation,
        "wait" | "start_mission" | "camera" | "time_scale" | "call"
    ) {
        control.restore_client_window(profile, py_truthy(&taken(args, "restore", json!(false))))?;
    }
    match operation {
        "call" => {
            let command = args["command"]
                .as_str()
                .ok_or_else(|| HarnessError("call command must be a string".to_owned()))?;
            let timeout = py_real(&taken(args, "timeout", json!(5.0)))?;
            control.call_with_timeout(profile, command, args.get("args"), timeout)
        }
        "start" => control.start(profile),
        "status" => control.status(profile),
        "mission" => mission(control, profile, args),
        "wait_log" => wait_log(control, profile, args),
        "events" => events_op(control, profile, args),
        "wait" => wait_op(control, profile, args),
        "client_join" => client_join(control, profile, args),
        "client_leave" => {
            let timeout = py_real(&taken(args, "timeout", timeout_default()))?;
            control.client_leave(profile, timeout)
        }
        "force_slot" => control.force_slot(
            profile,
            &taken(args, "player", Value::Null),
            &taken(args, "slot", Value::Null),
            &taken(args, "side", json!(2)),
        ),
        "start_mission" => {
            let timeout = py_real(&taken(args, "timeout", timeout_default()))?;
            control.start_mission(profile, timeout, &taken(args, "role_row", json!(0)))
        }
        "screenshot" => screenshot(control, profile, args),
        "record_start" => record_start_op(control, profile, args),
        "record_stop" => record_stop_op(control, profile, args),
        "record" => record_op(control, profile, args),
        "hooks_install" => hooks_install(control, profile, args),
        "set_pause" => {
            let paused = py_truthy(&taken(args, "paused", json!(false)));
            control.set_pause(profile, paused)
        }
        "camera" => camera(control, profile, args),
        "time_scale" => time_scale_op(control, profile, args),
        "lua_trial" => {
            let options = trial::options_from_args(args)?;
            trial::run(control, profile, &options)
        }
        other => Err(HarnessError(format!("unsupported scenario operation: {other}")).into()),
    }
}

/// `time_scale`: an omitted or `null` factor reads the multiplier, a number
/// sets it; any other JSON type is refused before the hook is called.
fn time_scale_op(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let factor = match taken(args, "factor", Value::Null) {
        Value::Null => None,
        Value::Number(number) => number.as_f64(),
        other => {
            return Err(ControlError::Control(format!(
                "time_scale factor must be a number or null, not {}",
                py_type(&other)
            )))
        }
    };
    control.time_scale(profile, factor)
}

/// A step argument, with Python's default when the key is absent. A key present
/// as JSON `null` is Python's `None`, not the default.
fn taken(args: &Map<String, Value>, key: &str, default: Value) -> Value {
    args.get(key).cloned().unwrap_or(default)
}

/// `mission`: the command is set-tested first (a list or dict is unhashable),
/// then the timeout, then the `load`/`add` path, then the `run`/`rm` index.
fn mission(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let command = taken(args, "command", Value::Null);
    match command {
        Value::Array(_) => return Err(unhashable("list")),
        Value::Object(_) => return Err(unhashable("dict")),
        _ => {}
    }
    let command = py_str(&command);
    if !MISSION_COMMANDS.contains(&command.as_str()) {
        return Err(ControlError::Control(format!(
            "unknown mission command: {command}"
        )));
    }
    let timeout = py_real(&taken(args, "timeout", timeout_default()))?;
    validate_timeout(timeout)?;
    let path = taken(args, "path", Value::Null);
    let path_text = match &path {
        Value::String(text) => Some(text.clone()),
        other if matches!(command.as_str(), "load" | "add") => {
            if !py_truthy(other) {
                return Err(ControlError::Control(
                    "a mission path is required".to_owned(),
                ));
            }
            return Err(ControlError::Control(format!(
                "expected str, bytes or os.PathLike object, not {}",
                py_type(other)
            )));
        }
        // Commands that take no path ignore a value of any type, as Python does.
        _ => None,
    };
    let index = taken(args, "index", Value::Null);
    let index_number = if matches!(command.as_str(), "run" | "rm") {
        Some(py_index(&index)?)
    } else {
        index.as_i64()
    };
    control.mission(
        profile,
        &command,
        path_text.as_deref(),
        index_number,
        timeout,
    )
}

/// Python's `index is None or index < 1` gate for `run`/`rm`, and the integer it
/// needs: `true` acts as `1`, a float of 1 or more fails with Python's slice
/// text, and any other type fails with Python's comparison text.
fn py_index(value: &Value) -> Result<i64, ControlError> {
    const AT_LEAST_ONE: &str = "mission index must be at least 1";
    match value {
        Value::Null | Value::Bool(false) => Err(ControlError::Control(AT_LEAST_ONE.to_owned())),
        Value::Bool(true) => Ok(1),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            match number
                .as_i64()
                .or_else(|| number.as_u64().map(|_| i64::MAX))
            {
                Some(chosen) if chosen >= 1 => Ok(chosen),
                _ => Err(ControlError::Control(AT_LEAST_ONE.to_owned())),
            }
        }
        Value::Number(number) => {
            if number.as_f64().is_some_and(|value| value < 1.0) {
                Err(ControlError::Control(AT_LEAST_ONE.to_owned()))
            } else {
                Err(ControlError::Control(
                    "slice indices must be integers or None or have an __index__ method".to_owned(),
                ))
            }
        }
        other => Err(ControlError::Control(format!(
            "'<' not supported between instances of '{}' and 'int'",
            py_type(other)
        ))),
    }
}

/// `wait_log`, in `harness.wait_log`'s order: the timeout, the `context` range,
/// the pattern, then the `file` join. `from_end` is a truth value.
fn wait_log(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let timeout = py_real(&taken(args, "timeout", timeout_default()))?;
    harness::positive_timeout(timeout)?;
    let context = taken(args, "context", json!(2));
    let context = match &context {
        Value::Bool(present) => Some(i64::from(*present)),
        Value::Number(number) if number.is_i64() || number.is_u64() => number
            .as_i64()
            .or_else(|| number.as_u64().map(|_| i64::MAX)),
        Value::Number(_) => {
            return Err(ControlError::Control("an integer is required".to_owned()));
        }
        other => {
            return Err(ControlError::Control(format!(
                "'<=' not supported between instances of 'int' and '{}'",
                py_type(other)
            )));
        }
    };
    // A count past `i64` is past 50, which is Python's own refusal.
    let Some(context) = context.filter(|lines| (0..=50).contains(lines)) else {
        return Err(HarnessError("context must be between 0 and 50 lines".to_owned()).into());
    };
    let pattern = taken(args, "pattern", Value::Null);
    let Some(pattern) = pattern.as_str() else {
        return Err(ControlError::Control(
            "first argument must be string or compiled pattern".to_owned(),
        ));
    };
    let file = taken(args, "file", json!("dcs.log"));
    let Some(file) = file.as_str() else {
        return Err(ControlError::Control(format!(
            "unsupported operand type(s) for /: 'WindowsPath' and '{}'",
            py_type(&file)
        )));
    };
    let from_end = py_truthy(&taken(args, "from_end", json!(false)));
    control.wait_log(profile, pattern, timeout, file, context, from_end)
}

/// Parse an optional `after_seq` nonnegative integer from scenario args.
fn opt_after_seq(args: &Map<String, Value>) -> Result<Option<u64>, ControlError> {
    match args.get("after_seq") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            ControlError::Control("after_seq must be a nonnegative integer".to_owned())
        }),
    }
}

/// `events`: return recorded hook events newer than `after_seq`.
fn events_op(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let after_seq = opt_after_seq(args)?;
    control.events(profile, after_seq)
}

/// `wait`: wait for any named hook event newer than `after_seq`.
fn wait_op(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let timeout = py_real(&taken(args, "timeout", timeout_default()))?;
    let after_seq = opt_after_seq(args)?;
    let until_val = taken(args, "until", Value::Null);
    let until = until_val
        .as_array()
        .ok_or_else(|| ControlError::Control("until must be a list of event names".to_owned()))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| ControlError::Control("event name must be a string".to_owned()))
        })
        .collect::<Result<Vec<String>, _>>()?;
    control.wait(profile, &until, after_seq, timeout)
}

/// `client_join`: the timeout, then the profile kind, then Python's `host` test
/// (a falsy host reaches the control layer as `""`, a number is not iterable, a
/// list or dict is refused), then a `password` that must be a string. `port` is
/// passed through.
fn client_join(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let timeout = py_real(&taken(args, "timeout", timeout_default()))?;
    validate_timeout(timeout)?;
    if profile.kind != "client" {
        // Python tests the profile kind before it touches host, port or
        // password, so a non-client profile is reported by `control` alone.
        return control.client_join(profile, "", &json!(10308), "", timeout);
    }
    let host = taken(args, "host", Value::Null);
    let host_text = match &host {
        Value::String(text) => text.clone(),
        other if !py_truthy(other) => String::new(),
        Value::Array(_) | Value::Object(_) => {
            return Err(ControlError::Control(
                "host must be a hostname/IPv4 address and port must be 1..65535".to_owned(),
            ));
        }
        other => {
            return Err(ControlError::Control(format!(
                "'{}' object is not iterable",
                py_type(other)
            )));
        }
    };
    let password = taken(args, "password", json!(""));
    let Some(password) = password.as_str() else {
        return Err(ControlError::Control(
            "password must be a string".to_owned(),
        ));
    };
    control.client_join(
        profile,
        &host_text,
        &taken(args, "port", json!(10308)),
        password,
        timeout,
    )
}

/// `screenshot`: Python looks the process up before `Path(path)` can raise, so
/// a non-string path on a stopped profile reports the process, not the type.
fn screenshot(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let path = taken(args, "path", Value::Null);
    let focus = py_truthy(&taken(args, "focus", json!(false)));
    let method_val = taken(args, "method", json!("wgc"));
    let restore = py_truthy(&taken(args, "restore", json!(false)));
    let Some(text) = path.as_str() else {
        if control.find_profile(profile)?.is_none() {
            return Err(ControlError::Control("profile is not running".to_owned()));
        }
        return Err(ControlError::Control(format!(
            "expected str, bytes or os.PathLike object, not {}",
            py_type(&path)
        )));
    };
    let method = method_val.as_str().ok_or_else(|| {
        ControlError::Control(format!("method must be str, not {}", py_type(&method_val)))
    })?;
    control.screenshot_with(profile, text, focus, method, restore)
}

fn record_start_op(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let output_val = taken(args, "output", Value::Null);
    let output = output_val.as_str().ok_or_else(|| {
        ControlError::Control(format!("output must be str, not {}", py_type(&output_val)))
    })?;
    let fps = u32::try_from(
        taken(args, "fps", json!(30))
            .as_i64()
            .ok_or_else(|| ControlError::Control("fps must be an integer".to_owned()))?,
    )
    .map_err(|_| ControlError::Control("fps must be a positive integer".to_owned()))?;
    let max_seconds = u32::try_from(
        taken(args, "max_seconds", json!(600))
            .as_i64()
            .ok_or_else(|| ControlError::Control("max_seconds must be an integer".to_owned()))?,
    )
    .map_err(|_| ControlError::Control("max_seconds must be a positive integer".to_owned()))?;
    let restore = py_truthy(&taken(args, "restore", json!(false)));
    control.record_start(profile, output, fps, max_seconds, restore)
}

fn record_stop_op(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let id_val = taken(args, "id", Value::Null);
    let id = match &id_val {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        other => {
            return Err(ControlError::Control(format!(
                "id must be str or null, not {}",
                py_type(other)
            )));
        }
    };
    control.record_stop(profile, id)
}

fn record_op(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let output_val = taken(args, "output", Value::Null);
    let output = output_val.as_str().ok_or_else(|| {
        ControlError::Control(format!("output must be str, not {}", py_type(&output_val)))
    })?;
    let seconds = match taken(args, "seconds", Value::Null) {
        Value::Null => None,
        other => Some(py_real(&other)?),
    };
    let until: Vec<String> = match taken(args, "until", Value::Null) {
        Value::Null => Vec::new(),
        Value::Array(items) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        other => {
            return Err(ControlError::Control(format!(
                "until must be a list of strings, not {}",
                py_type(&other)
            )));
        }
    };
    let timeout = py_real(&taken(args, "timeout", timeout_default()))?;
    let fps = u32::try_from(
        taken(args, "fps", json!(30))
            .as_i64()
            .ok_or_else(|| ControlError::Control("fps must be an integer".to_owned()))?,
    )
    .map_err(|_| ControlError::Control("fps must be a positive integer".to_owned()))?;
    let max_seconds = u32::try_from(
        taken(args, "max_seconds", json!(600))
            .as_i64()
            .ok_or_else(|| ControlError::Control("max_seconds must be an integer".to_owned()))?,
    )
    .map_err(|_| ControlError::Control("max_seconds must be a positive integer".to_owned()))?;
    let restore = py_truthy(&taken(args, "restore", json!(false)));
    control.record(
        profile,
        output,
        seconds,
        &until,
        timeout,
        fps,
        max_seconds,
        restore,
    )
}

/// `hooks_install`: Python's `_require_stopped` runs first, then
/// `files.items()` and each source. Every source is checked before any
/// destination, so a non-string source is reported even beside an invalid
/// destination.
fn hooks_install(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let files = taken(args, "files", Value::Null);
    control.require_stopped(profile)?;
    let pairs: Vec<(String, String)> = match &files {
        Value::Object(map) => {
            for value in map.values() {
                if !value.is_string() {
                    return Err(ControlError::Control(format!(
                        "expected str, bytes or os.PathLike object, not {}",
                        py_type(value)
                    )));
                }
            }
            map.iter()
                .map(|(key, value)| {
                    (
                        key.clone(),
                        value.as_str().expect("checked above").to_owned(),
                    )
                })
                .collect()
        }
        other if !py_truthy(other) => Vec::new(),
        other => {
            return Err(ControlError::Control(format!(
                "'{}' object has no attribute 'items'",
                py_type(other)
            )));
        }
    };
    control.hooks_install(profile, &pairs)
}

/// `camera`: Python's kind check precedes the `action` set test, so an
/// unhashable action is only reachable on a client profile; every other
/// non-string action reaches the control layer as `""`.
fn camera(
    control: &DcsControl,
    profile: &Profile,
    args: &Map<String, Value>,
) -> Result<Value, ControlError> {
    let pose = CameraArgs {
        position: args.get("position").cloned(),
        target: args.get("target").cloned(),
        forward: args.get("forward").cloned(),
        zoom: args.get("zoom").cloned(),
        zoom_steps: args.get("zoom_steps").cloned(),
        view: args.get("view").cloned(),
        unit: args.get("unit").cloned(),
        yaw: args.get("yaw").cloned(),
        pitch: args.get("pitch").cloned(),
        distance: args.get("distance").cloned(),
    };
    if profile.kind != "client" {
        return control.camera(profile, "", &pose);
    }
    match taken(args, "action", Value::Null) {
        Value::String(action) => control.camera(profile, &action, &pose),
        Value::Array(_) => Err(unhashable("list")),
        Value::Object(_) => Err(unhashable("dict")),
        _ => control.camera(profile, "", &pose),
    }
}

/// Python's `TypeError` for set membership with a list or dict.
fn unhashable(kind: &str) -> ControlError {
    ControlError::Control(format!("unhashable type: '{kind}'"))
}

/// Python's `type(...).__name__` for a JSON value.
fn py_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) => {
            if number.is_i64() || number.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python's `bool(value)` for a JSON value.
fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(present) => *present,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python's `str(value)`: strings as they are, and every other value as its
/// `repr`, which is what an f-string shows for a container
/// (`['a']`, `{'a': 1}`).
fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => py_repr(other),
    }
}

/// Python's `repr(value)` for a JSON value.
fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer.to_string()
            } else if let Some(unsigned) = number.as_u64() {
                unsigned.to_string()
            } else {
                pyfmt::py_float(number.as_f64().unwrap_or(f64::NAN))
            }
        }
        Value::String(text) => pyfmt::repr_str(text),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(key, item)| format!("{}: {}", py_repr(&json!(key)), py_repr(item)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// Python's `math.isfinite(value)` on a number: bools count as `1.0` and `0.0`,
/// and anything else gives `must be real number, not <type>`.
fn py_real(value: &Value) -> Result<f64, ControlError> {
    match value {
        Value::Number(number) => Ok(number.as_f64().unwrap_or(f64::INFINITY)),
        Value::Bool(true) => Ok(1.0),
        Value::Bool(false) => Ok(0.0),
        other => Err(ControlError::Control(format!(
            "must be real number, not {}",
            py_type(other)
        ))),
    }
}

/// Python's `round(seconds, 3)`, as text rounded to three places and read back.
fn round3(seconds: f64) -> f64 {
    format!("{seconds:.3}").parse().unwrap_or(seconds)
}

/// `<writedir>/.dcsctl-harness/<kind>`, the directory `harness` snapshots into.
fn snapshot_dir(profile: &Profile, kind: &str) -> PathBuf {
    profile.writedir_path.join(".dcsctl-harness").join(kind)
}

/// `PurePath.as_posix` casing and separators, with no trailing separator, for
/// comparisons that ignore both.
fn normcase(path: &Path) -> String {
    let text = path.display().to_string().replace('/', "\\");
    let trimmed = text.trim_end_matches('\\');
    if trimmed.is_empty() {
        text.to_lowercase()
    } else {
        trimmed.to_lowercase()
    }
}

/// `PurePath.__eq__` on Windows: the same path ignoring case and separators.
fn same_path(a: &Path, b: &Path) -> bool {
    normcase(a) == normcase(b)
}

/// `Path.is_relative_to` on Windows, with a component boundary so `C:\Logs2`
/// does not fall under `C:\Logs`.
fn is_relative_to(path: &Path, root: &Path) -> bool {
    let path = normcase(path);
    let root = normcase(root);
    path == root || path.starts_with(&format!("{}\\", root.trim_end_matches('\\')))
}

/// Replace every password in `text`, longest first.
fn redact_text(text: &str, passwords: &[String]) -> String {
    let mut out = text.to_owned();
    for password in passwords {
        out = out.replace(password, "[redacted]");
    }
    out
}

/// Remove every submitted password from nested results, keys, and items.
fn redact(value: &Value, passwords: &[String]) -> Value {
    match value {
        Value::String(text) => Value::String(redact_text(text, passwords)),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (redact_text(key, passwords), redact(item, passwords)))
                .collect(),
        ),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| redact(item, passwords)).collect())
        }
        other => other.clone(),
    }
}

/// The text this port gives an OS failure: an action, the path, and the reason.
fn io_failure_text(action: &str, path: &Path, error: &std::io::Error) -> String {
    format!("{action} {}: {error}", path.display())
}

/// An OS failure, as Python's unhandled `OSError` reaches the caller.
fn io_failure(action: &str, path: &Path, error: &std::io::Error) -> ControlError {
    HarnessError(io_failure_text(action, path, error)).into()
}

/// Reserve the report with `create_new` and Python's compact `json.dump`, so no
/// external effect happens before the report exists.
fn reserve(destination: &Path, report: &Report) -> Result<(), ControlError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|e| io_failure("cannot write", destination, &e))?;
    file.write_all(pyfmt::dumps(&report.value()).as_bytes())
        .map_err(|e| io_failure("cannot write", destination, &e))?;
    Ok(())
}

/// Atomically replace the report with its redacted, indented text. A failure
/// never interrupts the run: it sets `success` false and records `report_error`.
fn save(destination: &Path, report: &mut Report, passwords: &[String]) {
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("summary.json");
    let temporary = destination.with_file_name(format!("{name}.tmp"));
    let text = pyfmt::dumps_indent(&redact(&report.value(), passwords));
    let written =
        pyfmt::write_text_py(&temporary, &text).and_then(|()| fs::rename(&temporary, destination));
    if let Err(error) = written {
        report.success = false;
        report.report_error = Some(io_failure_text("cannot write", &temporary, &error));
    }
}

/// Stop what the run started (clients first), then restore each snapshot this
/// run created, saving the report after every action. A cleanup failure sets
/// `success` false and leaves its snapshot on disk.
fn cleanup(
    control: &DcsControl,
    report: &mut Report,
    selected: &[Profile],
    created: &Created,
    destination: &Path,
    passwords: &[String],
) {
    let mut ordered: Vec<&Profile> = selected.iter().collect();
    ordered.sort_by_key(|profile| usize::from(profile.kind != "client"));
    for profile in &ordered {
        if !created.owned.contains(&profile.name) {
            continue;
        }
        let row = cleanup_row(control, report, profile, "stop", |control, profile| {
            control.stop(profile, false, 45.0)
        });
        report.cleanup.push(row);
        save(destination, report, passwords);
    }
    for profile in &ordered {
        let restores: [(&str, &[String], Restore); 2] = [
            (
                "missions",
                &created.missions,
                DcsControl::mission_list_restore,
            ),
            ("hooks", &created.hooks, DcsControl::hooks_restore),
        ];
        for (kind, names, restore) in restores {
            if !names.contains(&profile.name) || !snapshot_dir(profile, kind).exists() {
                continue;
            }
            let row = cleanup_row(
                control,
                report,
                profile,
                &format!("{kind}_restore"),
                restore,
            );
            report.cleanup.push(row);
            save(destination, report, passwords);
        }
    }
    save(destination, report, passwords);
}

/// One cleanup row: `profile`, `operation`, then `result` or the raw `error`,
/// never `success` or `seconds`. A failure sets the report's `success` false.
fn cleanup_row(
    control: &DcsControl,
    report: &mut Report,
    profile: &Profile,
    operation: &str,
    action: impl Fn(&DcsControl, &Profile) -> Result<Value, ControlError>,
) -> Value {
    let mut row = pyfmt::object(vec![
        ("profile".to_owned(), json!(profile.name)),
        ("operation".to_owned(), json!(operation)),
    ]);
    let object = row.as_object_mut().expect("a cleanup row is an object");
    match action(control, profile) {
        Ok(result) => object.insert("result".to_owned(), result),
        Err(error) => {
            report.success = false;
            // Redaction happens on every save and on the returned value.
            object.insert("error".to_owned(), json!(error.to_string()))
        }
    };
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::HookError;
    use crate::config::Config;
    use crate::control::tests::{
        backup_file, connected, keys, ready_to_join, running_row, sent, settings_bytes, slashes,
        verbs, write_settings, Rig,
    };
    use crate::testutil::temp_dir;
    use std::path::Path;

    /// A config with two servers, a `twin` sharing the first writedir
    /// case-insensitively, and a client, all under `dir`. Both executables are
    /// created there, so a fake `start` reaches the fake spawn.
    fn fixture(dir: &Path) -> Config {
        fs::write(dir.join("server.exe"), b"DCS").expect("create the server exe");
        let client_dir = dir.join("client");
        fs::create_dir_all(&client_dir).expect("create the client dir");
        fs::write(client_dir.join("client.exe"), b"DCS").expect("create the client exe");
        let source = format!(
            r#"
default_profile = "server"

[dcs]
install = "{install}"
saved_games = "{saved}"
exe = "server.exe"

[hook]
token = "hook-token"

[profiles.server]
writedir = "Server"

[profiles.twin]
writedir = "server"

[profiles.server2]
writedir = "Server2"

[profiles.client]
kind = "client"
writedir = "Client"
exe = "{client_exe}"
"#,
            install = slashes(dir),
            saved = slashes(dir),
            client_exe = slashes(&client_dir.join("client.exe")),
        );
        Config::from_value(&toml::from_str(&source).expect("fixture TOML parses"))
    }

    /// The report path every test uses, outside every profile writedir.
    fn summary_path(dir: &Path) -> PathBuf {
        dir.join("summary.json")
    }

    /// Run `steps` into `dir`'s report path, unwrapping the report.
    fn run_ok(control: &DcsControl, steps: Value, dir: &Path) -> Value {
        run(
            control,
            &steps,
            summary_path(dir).to_str().expect("a utf-8 summary path"),
        )
        .expect("the run must report")
    }

    /// Run `steps` and take the text of the refusal.
    fn run_err(control: &DcsControl, steps: Value, dir: &Path) -> String {
        run(
            control,
            &steps,
            summary_path(dir).to_str().expect("a utf-8 summary path"),
        )
        .expect_err("the run must refuse")
        .to_string()
    }

    /// The report as it stands on disk.
    fn summary(dir: &Path) -> Value {
        let text = pyfmt::read_text_py(&summary_path(dir)).expect("read the summary");
        serde_json::from_str(&text).expect("the summary is JSON")
    }

    /// The `profile:operation` of every cleanup row, in order.
    fn cleanup_rows(report: &Value) -> Vec<String> {
        report["cleanup"]
            .as_array()
            .expect("cleanup rows")
            .iter()
            .map(|row| {
                format!(
                    "{}:{}",
                    row["profile"].as_str().expect("a profile"),
                    row["operation"].as_str().expect("an operation")
                )
            })
            .collect()
    }

    /// The `profile:operation` of every step row, in order.
    fn step_rows(report: &Value) -> Vec<String> {
        report["steps"]
            .as_array()
            .expect("step rows")
            .iter()
            .map(|row| {
                format!(
                    "{}:{}",
                    row["profile"].as_str().expect("a profile"),
                    row["operation"].as_str().expect("an operation")
                )
            })
            .collect()
    }

    /// The `error` text of the last step row.
    fn last_step_error(report: &Value) -> String {
        let rows = report["steps"].as_array().expect("step rows");
        let row = rows.last().expect("at least one row");
        row["error"]
            .as_str()
            .expect("the row carries an error")
            .to_owned()
    }

    /// The last step row.
    fn last_step(report: &Value) -> Value {
        report["steps"]
            .as_array()
            .expect("step rows")
            .last()
            .expect("at least one row")
            .clone()
    }

    /// The client profile's `Logs/dcs.log`, with `text`.
    fn write_log(dir: &Path, text: &str) {
        let path = dir.join("Client").join("Logs").join("dcs.log");
        fs::create_dir_all(path.parent().expect("a Logs parent")).expect("create Logs");
        fs::write(&path, text).expect("write dcs.log");
    }

    #[test]
    fn test_failure_stops_clients_first_then_restores_settings() {
        let dir = temp_dir("scenario-stop-order");
        let config = fixture(&dir.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz"], 1, 1);
        let original = settings_bytes(&server);
        write_log(&dir.0, "nothing here\n");
        let rig = Rig::new(config, vec![]);
        let steps = json!([
            {"profile": "server", "operation": "mission", "args": {"command": "add", "path": "two.miz"}},
            {"profile": "server", "operation": "start"},
            {"profile": "client", "operation": "start"},
            {"profile": "client", "operation": "wait_log", "args": {"pattern": "ready", "timeout": 0.05}},
            {"profile": "client", "operation": "start_mission"},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(
            report["success"],
            json!(false),
            "a failed log match fails the run"
        );
        assert_eq!(
            cleanup_rows(&report),
            vec!["client:stop", "server:stop", "server:missions_restore"],
            "clients stop first, then snapshots are restored"
        );
        assert_eq!(
            settings_bytes(&server),
            original,
            "the settings snapshot is written back"
        );
        assert!(
            !backup_file(&server).exists(),
            "the settings backup the edit made is removed with the snapshot"
        );
        assert_eq!(
            step_rows(&report).len(),
            4,
            "the run stops at the log step, so FLY never runs"
        );
        assert!(rig.hook.calls().is_empty(), "no step reached the hook");
        assert_eq!(
            last_step(&report)["error"].as_str(),
            Some("required log pattern did not appear")
        );
        assert_eq!(
            last_step(&report)["result"]["matched"],
            json!(false),
            "the failed match keeps its result"
        );
        assert_eq!(
            summary(&dir.0),
            report,
            "the report on disk is the report returned"
        );
    }

    #[test]
    fn test_cleanup_failure_retains_snapshot_and_reports_failure() {
        let dir = temp_dir("scenario-restore-failure");
        let config = fixture(&dir.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz"], 1, 1);
        // The third listing answers the restore's `_require_stopped`: a running
        // profile makes the restore fail (Python patches it to raise `OSError`).
        let rig = Rig::new(
            config,
            vec!["[]".to_owned(), "[]".to_owned(), running_row(&server)],
        );
        let steps = json!([
            {"profile": "server", "operation": "mission", "args": {"command": "add", "path": "two.miz"}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(
            report["success"],
            json!(false),
            "a failed cleanup fails the run"
        );
        assert_eq!(cleanup_rows(&report), vec!["server:missions_restore"]);
        assert_eq!(
            report["cleanup"][0]["error"].as_str(),
            Some("stop this profile before changing or restoring test files")
        );
        assert!(
            dir.0
                .join("Server/.dcsctl-harness/missions/snapshot.json")
                .exists(),
            "the recovery snapshot stays on disk"
        );
        assert!(
            !report["cleanup"][0].get("seconds").is_some(),
            "cleanup rows carry no seconds"
        );
    }

    #[test]
    fn test_preflight_refuses_running_profiles_and_invalid_steps() {
        let dir = temp_dir("scenario-preflight-running");
        let config = fixture(&dir.0);
        let server = config.profile(Some("server")).expect("server profile");
        let rig = Rig::new(config.clone(), vec![running_row(&server)]);
        let text = run_err(&rig.control, json!([{"operation": "start"}]), &dir.0);
        assert!(text.contains("stop this profile"), "{text}");
        assert!(rig.host.spawns().is_empty(), "nothing starts");
        assert!(!summary_path(&dir.0).exists(), "no report is written");

        let rig = Rig::new(config, vec![]);
        let text = run_err(
            &rig.control,
            json!([{"operation": "start", "args": {"wrong": 1}}]),
            &dir.0,
        );
        assert_eq!(
            text,
            "invalid start arguments: got an unexpected keyword argument 'wrong'"
        );
        assert!(!summary_path(&dir.0).exists(), "no report is written");
    }

    #[test]
    fn test_report_write_failure_does_not_prevent_cleanup() {
        let dir = temp_dir("scenario-report-write");
        let config = fixture(&dir.0);
        // A directory where the atomic write's temporary belongs: every `save`
        // fails (Python patches `Path.replace` to raise).
        fs::create_dir_all(dir.0.join("summary.json.tmp")).expect("block the atomic write");
        let rig = Rig::new(config, vec![]);
        let steps = json!([
            {"profile": "server", "operation": "start"},
            {"profile": "client", "operation": "start"},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(
            cleanup_rows(&report),
            vec!["client:stop", "server:stop"],
            "cleanup runs after every failing save"
        );
        assert_eq!(report["success"], json!(false));
        assert!(
            report["report_error"]
                .as_str()
                .expect("a report error")
                .contains("cannot write"),
            "{}",
            report["report_error"]
        );
        let on_disk = summary(&dir.0);
        assert_eq!(
            on_disk["steps"].as_array().expect("rows").len(),
            0,
            "the reserved report is never replaced"
        );
        assert_eq!(on_disk["success"], json!(false));
    }

    #[test]
    fn test_camera_and_screenshot_focus_route_through_scenario() {
        let dir = temp_dir("scenario-camera-screenshot");
        let config = fixture(&dir.0);
        let client = config.profile(Some("client")).expect("client profile");
        // The first listing answers the preflight ("stopped"); the second is the
        // screenshot process lookup.
        let rig = Rig::new(config, vec!["[]".to_owned(), running_row(&client)]);
        rig.hook.always(json!({}));
        let shot = dir.0.join("view.png");
        let pose =
            json!({"position": {"x": 10, "y": 20, "z": 30}, "forward": {"x": 1, "y": 0, "z": 0}});
        let steps = json!([
            {"profile": "client", "operation": "camera", "args": {"action": "set", "position": pose["position"], "forward": pose["forward"]}},
            {"profile": "client", "operation": "camera", "args": {"action": "get"}},
            {"profile": "client", "operation": "screenshot", "args": {"path": shot.display().to_string(), "focus": true, "method": "desktop"}},
            {"profile": "client", "operation": "camera", "args": {"action": "release"}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(report["success"], json!(true), "{report}");
        let calls = rig.hook.calls();
        assert_eq!(
            verbs(&calls),
            vec!["camera.set", "camera.get", "camera.release"],
            "the camera verbs run in step order"
        );
        assert_eq!(
            calls[0].args,
            Some(pose),
            "the pose reaches the hook exactly as the step gave it"
        );
        assert_eq!(
            rig.capture.calls(),
            1,
            "one capture for the screenshot step"
        );
        assert_eq!(
            rig.capture.focus(),
            vec![true],
            "the focus flag routes to the helper"
        );
        assert_eq!(rig.capture.pids(), vec!["42"]);
        assert_eq!(fs::read(&shot).expect("the simulated PNG"), b"PNG");
    }

    #[test]
    fn test_time_scale_binds_and_routes_through_scenario() {
        let dir = temp_dir("scenario-time-scale");
        let config = fixture(&dir.0);
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({"time_scale": 1}));
        let steps = json!([
            {"profile": "client", "operation": "time_scale"},
            {"profile": "client", "operation": "time_scale", "args": {"factor": null}},
            {"profile": "client", "operation": "time_scale", "args": {"factor": 4}},
            {"profile": "client", "operation": "time_scale", "args": {"factor": 0.25}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(report["success"], json!(true), "{report}");
        let calls = rig.hook.calls();
        assert_eq!(
            verbs(&calls),
            vec!["time.get", "time.get", "time.set", "time.set"]
        );
        assert_eq!(calls[2].args, Some(json!({"factor": 4.0})));
        assert_eq!(calls[3].args, Some(json!({"factor": 0.25})));

        let dir = temp_dir("scenario-time-scale-bad");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        rig.hook.always(json!({}));
        let steps = json!([
            {"profile": "client", "operation": "time_scale", "args": {"factor": "fast"}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(report["success"], json!(false), "{report}");
        assert!(
            report
                .to_string()
                .contains("time_scale factor must be a number or null, not str"),
            "{report}"
        );
        assert!(rig
            .hook
            .calls()
            .iter()
            .all(|call| !call.cmd.starts_with("time.")));
    }

    #[test]
    fn test_client_leave_routes_through_scenario() {
        let dir = temp_dir("scenario-client-leave");
        let config = fixture(&dir.0);
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(connected()));
        rig.hook.reply(Ok(json!({})));
        rig.hook.reply(Ok(ready_to_join()));
        rig.hook.reply(Ok(ready_to_join()));
        let steps = json!([
            {"profile": "client", "operation": "client_leave", "args": {"timeout": 12}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(report["success"], json!(true), "{report}");
        assert_eq!(last_step(&report)["result"]["left"], json!(true));
        let calls = rig.hook.calls();
        assert_eq!(
            sent(&calls, "client.leave"),
            1,
            "the disconnect is sent once"
        );
        assert_eq!(sent(&calls, "status"), 3, "one read per poll");
        assert_eq!(
            rig.clock.now(),
            0.5,
            "the fake clock advances by two 0.25 polls"
        );
    }

    #[test]
    fn test_password_env_resolves_without_changing_spec() {
        let dir = temp_dir("scenario-password-env");
        let config = fixture(&dir.0);
        let variable = "DCSCTL_TEST_PW_RESOLVE";
        std::env::set_var(variable, "secret-value");
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(json!({"join_id": 7})));
        rig.hook.reply(Ok(json!({
            "multiplayer": true, "mission": "flight", "my_player_id": 2,
            "mission_loaded": true, "state": "in_mission", "join_id": 7,
        })));
        let steps = json!([
            {"profile": "client", "operation": "client_join",
             "args": {"host": "127.0.0.1", "password_env": variable}},
        ]);
        let report = run_ok(&rig.control, steps.clone(), &dir.0);
        std::env::remove_var(variable);
        assert_eq!(report["success"], json!(true), "{report}");
        assert_eq!(
            rig.hook.calls()[0].args,
            Some(json!({"host": "127.0.0.1", "port": 10308, "password": "secret-value"})),
            "the resolved password reaches the hook"
        );
        assert_eq!(
            steps,
            json!([
                {"profile": "client", "operation": "client_join",
                 "args": {"host": "127.0.0.1", "password_env": variable}},
            ]),
            "the step spec is never mutated"
        );
        assert!(
            !summary(&dir.0).to_string().contains("secret-value"),
            "the password never enters the report"
        );
    }

    #[test]
    fn test_password_env_validation_precedes_all_side_effects() {
        let cases: [(&str, Value, &str, &str); 5] = [
            (
                "client_join",
                json!({"host": "localhost", "password_env": 42}),
                "DCSCTL_TEST_PW_NOTASTRING",
                "password_env must be a string environment variable name",
            ),
            (
                "status",
                json!({"password_env": "DCSCTL_TEST_PW_NOTJOIN"}),
                "DCSCTL_TEST_PW_NOTJOIN",
                "password_env \'DCSCTL_TEST_PW_NOTJOIN\' requires client_join",
            ),
            (
                "client_join",
                json!({"host": "localhost", "password_env": "DCSCTL_TEST_PW_BOTH", "password": "plain"}),
                "DCSCTL_TEST_PW_BOTH",
                "password_env \'DCSCTL_TEST_PW_BOTH\' cannot be used with password",
            ),
            (
                "client_join",
                json!({"host": "localhost", "password_env": "DCSCTL_TEST_PW_UNSET"}),
                "DCSCTL_TEST_PW_UNSET",
                "password_env \'DCSCTL_TEST_PW_UNSET\' is unset or empty",
            ),
            (
                "client_join",
                json!({"host": "localhost", "password_env": "DCSCTL_TEST_PW_EMPTY"}),
                "DCSCTL_TEST_PW_EMPTY",
                "password_env \'DCSCTL_TEST_PW_EMPTY\' is unset or empty",
            ),
        ];
        for (operation, arguments, variable, expected) in cases {
            let dir = temp_dir(&format!("scenario-pw-validate-{}", &variable[14..]));
            let config = fixture(&dir.0);
            let rig = Rig::new(config, vec![]);
            // Cases 3 has a value to leak; 4 is unset; 5 is set to "".
            if variable.ends_with("BOTH") {
                std::env::set_var(variable, "secret-value");
            } else if variable.ends_with("EMPTY") {
                std::env::set_var(variable, "");
            }
            let steps = json!([
                {"profile": "server", "operation": "start"},
                {"profile": "client", "operation": operation, "args": arguments},
            ]);
            let text = run_err(&rig.control, steps, &dir.0);
            std::env::remove_var(variable);
            assert_eq!(text, expected, "the refusal text");
            assert!(
                !text.contains("secret-value"),
                "the resolved password never reaches the error"
            );
            assert!(rig.hook.calls().is_empty(), "no hook call");
            assert!(rig.host.spawns().is_empty(), "no process starts");
            assert!(
                !dir.0.join("Server/.dcsctl-harness").exists()
                    && !dir.0.join("Client/.dcsctl-harness").exists(),
                "no snapshot is taken"
            );
            assert!(!summary_path(&dir.0).exists(), "no report is written");
        }
    }

    #[test]
    fn test_plain_and_resolved_passwords_are_redacted_from_errors_and_results() {
        for use_environment in [false, true] {
            for failure in [false, true] {
                let dir = temp_dir(&format!(
                    "scenario-redact-{}-{}",
                    if use_environment { "env" } else { "plain" },
                    if failure { "fail" } else { "ok" }
                ));
                let config = fixture(&dir.0);
                let variable = "DCSCTL_TEST_PW_REDACT";
                std::env::set_var(variable, "secret-value");
                let credential = if use_environment {
                    json!({"password_env": variable})
                } else {
                    json!({"password": "secret-value"})
                };
                let mut args = json!({"host": "localhost"});
                for (key, value) in credential.as_object().expect("a credential") {
                    args.as_object_mut()
                        .expect("args")
                        .insert(key.clone(), value.clone());
                }
                let rig = Rig::new(config, vec![]);
                if failure {
                    rig.hook.reply(Err(HookError::Hook {
                        message: "rejected secret-value".to_owned(),
                    }));
                } else {
                    rig.hook.reply(Ok(json!({"join_id": 7})));
                    rig.hook.reply(Ok(json!({
                        "multiplayer": true, "mission": "flight", "my_player_id": 2,
                        "mission_loaded": true, "state": "in_mission", "join_id": 7,
                        "secret-value": 1, "nested": ["secret-value"],
                    })));
                }
                let report = run_ok(
                    &rig.control,
                    json!([{"profile": "client", "operation": "client_join", "args": args}]),
                    &dir.0,
                );
                std::env::remove_var(variable);
                assert_eq!(report["success"], json!(!failure), "{report}");
                let text = pyfmt::dumps(&report);
                assert!(!text.contains("secret-value"), "the report redacts: {text}");
                assert!(text.contains("[redacted]"), "the marker is present: {text}");
                let on_disk = pyfmt::read_text_py(&summary_path(&dir.0)).expect("read the summary");
                assert!(!on_disk.contains("secret-value"), "the file redacts");
                assert!(
                    on_disk.contains("[redacted]"),
                    "the file carries the marker"
                );
                if failure {
                    assert_eq!(
                        last_step(&report)["error"].as_str(),
                        Some("rejected [redacted]"),
                        "the step error text is redacted"
                    );
                } else {
                    assert_eq!(
                        last_step(&report)["result"]["live"]["nested"],
                        json!(["[redacted]"]),
                        "nested results are redacted"
                    );
                    assert!(
                        !keys(&last_step(&report)["result"]["live"])
                            .contains(&"secret-value".to_owned()),
                        "result keys are redacted too"
                    );
                }
            }
        }
    }

    /// One preflight refusal: the step list, the exact refusal text, and whether
    /// the report would sit inside `server`'s writedir.
    struct Refusal {
        steps: Value,
        expected: &'static str,
        in_writedir: bool,
    }

    /// Every preflight refusal, each leaving no report behind.
    #[test]
    fn test_preflight_refusals_leave_no_report() {
        let known = "known profiles: client, server, server2, twin";
        let mut over_limit = Vec::new();
        for _ in 0..101 {
            over_limit.push(json!({"profile": "server", "operation": "status"}));
        }
        let cases = vec![
            Refusal {
                steps: json!([]),
                expected: "scenario requires 1..100 steps",
                in_writedir: false,
            },
            Refusal {
                steps: json!({"operation": "start"}),
                expected: "scenario requires 1..100 steps",
                in_writedir: false,
            },
            Refusal {
                steps: json!(over_limit),
                expected: "scenario requires 1..100 steps",
                in_writedir: false,
            },
            Refusal {
                steps: json!(["x"]),
                expected: "steps require profile, operation and optional args",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"operation": "start", "argz": {}}]),
                expected: "steps require profile, operation and optional args",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"profile": [1], "operation": "start"}]),
                expected: "unhashable type: 'list'",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"profile": {"a": 1}, "operation": "start"}]),
                expected: "unhashable type: 'dict'",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"profile": 7, "operation": "start"}]),
                expected: "unknown profile 7; ",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"profile": true, "operation": "start"}]),
                expected: "unknown profile True; ",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"profile": 1.5, "operation": "start"}]),
                expected: "unknown profile 1.5; ",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"profile": "nope", "operation": "start"}]),
                expected: "unknown profile 'nope'; ",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{}]),
                expected: "unsupported scenario operation: None",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"operation": 5}]),
                expected: "unsupported scenario operation: 5",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"operation": "kick"}]),
                expected: "unsupported scenario operation: kick",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"operation": ["status"]}]),
                expected: "unsupported scenario operation: ['status']",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"profile": null, "operation": "bogus"}]),
                expected: "unsupported scenario operation: bogus",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"operation": "status", "args": "x"}]),
                expected: "step args must be an object",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"operation": "status", "args": [1]}]),
                expected: "step args must be an object",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"operation": "status", "args": {"timeout": 1}}]),
                expected: "invalid status arguments: got an unexpected keyword argument 'timeout'",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"profile": "server", "operation": "status"}, {"profile": "twin", "operation": "status"}]),
                expected: "scenario profiles must have distinct writedirs",
                in_writedir: false,
            },
            Refusal {
                steps: json!([{"profile": "server", "operation": "status"}]),
                expected: "scenario summary must be outside participating profile directories",
                in_writedir: true,
            },
        ];
        for case in cases {
            let dir = temp_dir("scenario-preflight");
            let config = fixture(&dir.0);
            let rig = Rig::new(config, vec![]);
            let path = if case.in_writedir {
                dir.0.join("Server/inside.json")
            } else {
                summary_path(&dir.0)
            };
            let text = run(
                &rig.control,
                &case.steps,
                path.to_str().expect("a utf-8 path"),
            )
            .expect_err("the preflight must refuse")
            .to_string();
            assert!(text.starts_with(case.expected), "{text}");
            if case.expected.starts_with("unknown profile") {
                assert!(text.contains(known), "{text}");
            }
            assert!(!path.exists(), "no report for: {text}");
            assert!(!summary_path(&dir.0).exists(), "no report for: {text}");
            assert!(
                rig.hook.calls().is_empty() && rig.host.spawns().is_empty(),
                "no side effect for: {text}"
            );
        }
    }

    /// A destination that exists, and each active snapshot kind, are refused.
    #[test]
    fn test_preflight_refuses_an_existing_destination_and_active_snapshots() {
        let dir = temp_dir("scenario-preflight-destination");
        fs::write(summary_path(&dir.0), "{}").expect("reserve the destination");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        let text = run_err(&rig.control, json!([{"operation": "status"}]), &dir.0);
        assert_eq!(text, "summary destination already exists");

        for kind in ["hooks", "missions"] {
            let dir = temp_dir(&format!("scenario-preflight-{kind}"));
            fs::create_dir_all(dir.0.join(format!("Server/.dcsctl-harness/{kind}")))
                .expect("create an active snapshot");
            let rig = Rig::new(fixture(&dir.0), vec![]);
            let text = run_err(
                &rig.control,
                json!([{"profile": "server", "operation": "status"}]),
                &dir.0,
            );
            assert_eq!(
                text,
                format!("restore active {kind} snapshot for server first")
            );
            assert!(!summary_path(&dir.0).exists(), "no report is written");
        }
    }

    /// The three `inspect.signature.bind` refusals, and their precedence.
    #[test]
    fn test_signature_errors_and_their_precedence() {
        let cases = vec![
            (
                json!([{"profile": "client", "operation": "client_join", "args": {}}]),
                "invalid client_join arguments: missing a required argument: 'host'",
            ),
            (
                json!([{"profile": "client", "operation": "client_join", "args": {"wrong": 1}}]),
                "invalid client_join arguments: missing a required argument: 'host'",
            ),
            (
                json!([{"profile": "client", "operation": "client_join", "args": {"host": "h", "wrong": 1, "also": 2}}]),
                "invalid client_join arguments: got an unexpected keyword argument 'wrong'",
            ),
            (
                json!([{"profile": "client", "operation": "client_join", "args": {"profile": "server", "host": "h"}}]),
                "invalid client_join arguments: multiple values for argument 'profile'",
            ),
            (
                json!([{"operation": "start", "args": {"profile": "server", "zz": 1}}]),
                "invalid start arguments: multiple values for argument 'profile'",
            ),
            (
                json!([{"profile": "server", "operation": "force_slot", "args": {"player": 1}}]),
                "invalid force_slot arguments: missing a required argument: 'slot'",
            ),
            (
                json!([{"profile": "client", "operation": "camera", "args": {"zz": 1}}]),
                "invalid camera arguments: missing a required argument: 'action'",
            ),
            (
                json!([{"profile": "client", "operation": "set_pause"}]),
                "invalid set_pause arguments: missing a required argument: 'paused'",
            ),
            (
                json!([{"profile": "server", "operation": "hooks_install"}]),
                "invalid hooks_install arguments: missing a required argument: 'files'",
            ),
            (
                json!([{"profile": "server", "operation": "mission", "args": {"path": "x"}}]),
                "invalid mission arguments: missing a required argument: 'command'",
            ),
            (
                json!([{"profile": "client", "operation": "screenshot", "args": {"focus": true}}]),
                "invalid screenshot arguments: missing a required argument: 'path'",
            ),
            (
                json!([{"profile": "client", "operation": "wait_log", "args": {"timeout": 1}}]),
                "invalid wait_log arguments: missing a required argument: 'pattern'",
            ),
            (
                json!([{"profile": "client", "operation": "start_mission", "args": {"row": 1}}]),
                "invalid start_mission arguments: got an unexpected keyword argument 'row'",
            ),
            (
                json!([{"profile": "client", "operation": "client_leave", "args": {"timeout": 1, "extra": 2}}]),
                "invalid client_leave arguments: got an unexpected keyword argument 'extra'",
            ),
        ];
        for (steps, expected) in cases {
            let dir = temp_dir("scenario-signature");
            let rig = Rig::new(fixture(&dir.0), vec![]);
            let text = run_err(&rig.control, steps, &dir.0);
            assert_eq!(text, expected);
            assert!(!summary_path(&dir.0).exists(), "no report is written");
        }
    }

    /// A key present as `null` is Python's `None`, not the parameter's
    /// default.
    #[test]
    fn test_null_beats_a_parameter_default() {
        let dir = temp_dir("scenario-null-port");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        let report = run_ok(
            &rig.control,
            json!([{"profile": "client", "operation": "client_join", "args": {"host": "localhost", "port": null}}]),
            &dir.0,
        );
        assert_eq!(
            last_step_error(&report),
            "host must be a hostname/IPv4 address and port must be 1..65535",
            "a null port is not 10308"
        );
        assert!(rig.hook.calls().is_empty(), "a null port is never sent");

        let dir = temp_dir("scenario-null-timeout");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        let report = run_ok(
            &rig.control,
            json!([{"profile": "client", "operation": "client_leave", "args": {"timeout": null}}]),
            &dir.0,
        );
        assert_eq!(
            last_step_error(&report),
            "must be real number, not NoneType",
            "a null timeout is not 45.0"
        );
    }

    /// One step in a wrong-type table: the profile, the operation, the args, and
    /// the exact row `error` (`None` means the step must succeed).
    #[derive(Debug)]
    struct Case {
        profile: &'static str,
        operation: &'static str,
        args: Value,
        expected: Option<&'static str>,
        /// Script `profile` as running for the step's own process lookup,
        /// after the preflight saw it stopped.
        running: bool,
    }

    /// A case whose step must succeed.
    fn case(profile: &'static str, operation: &'static str, args: Value) -> Case {
        Case {
            profile,
            operation,
            args,
            expected: None,
            running: false,
        }
    }

    /// A case whose row must fail with `expected`.
    fn refused(
        profile: &'static str,
        operation: &'static str,
        args: Value,
        expected: &'static str,
    ) -> Case {
        Case {
            profile,
            operation,
            args,
            expected: Some(expected),
            running: false,
        }
    }

    /// Run every case in its own fixture, asserting the row outcome, the run's
    /// `success`, and that no step reached the hook.
    fn check_cases(label: &str, cases: &[Case], prepare: impl Fn(&Path, &Config)) {
        for (index, case) in cases.iter().enumerate() {
            let dir = temp_dir(&format!("{label}-{index}"));
            let config = fixture(&dir.0);
            prepare(&dir.0, &config);
            let lists = if case.running {
                let profile = config
                    .profile(Some(case.profile))
                    .expect("the case profile");
                vec!["[]".to_owned(), running_row(&profile)]
            } else {
                vec![]
            };
            let rig = Rig::new(config, lists);
            let steps = json!([
                {"profile": case.profile, "operation": case.operation, "args": case.args},
            ]);
            let report = run_ok(&rig.control, steps, &dir.0);
            let row = last_step(&report);
            let described = format!(
                "case {index}: {} {} {case:?} => {row}",
                case.profile, case.operation
            );
            match case.expected {
                Some(text) => {
                    assert_eq!(row["error"].as_str(), Some(text), "{described}");
                    assert_eq!(row["success"], json!(false), "{described}");
                }
                None => assert_eq!(row["success"], json!(true), "{described}"),
            }
            assert_eq!(
                report["success"],
                json!(case.expected.is_none()),
                "the run mirrors its only row: {described}"
            );
            assert!(rig.hook.calls().is_empty(), "no hook call: {described}");
        }
    }

    /// A refused timeout or `context` outranks every later wrong-typed argument,
    /// as measured on Python.
    #[test]
    fn test_validation_order_matches_python() {
        const TIMEOUT: &str = "timeout must be a finite positive number of seconds";
        const CONTEXT: &str = "context must be between 0 and 50 lines";
        let cases = vec![
            refused(
                "server",
                "mission",
                json!({"command": "add", "path": 7, "timeout": 0}),
                TIMEOUT,
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": "x", "timeout": 0}),
                TIMEOUT,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": 7, "timeout": 0}),
                TIMEOUT,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "h", "password": 7, "timeout": 0}),
                TIMEOUT,
            ),
            refused(
                "server",
                "wait_log",
                json!({"pattern": 7, "timeout": 0}),
                TIMEOUT,
            ),
            refused(
                "server",
                "wait_log",
                json!({"pattern": 7, "timeout": 1, "context": -1}),
                CONTEXT,
            ),
            refused(
                "server",
                "wait_log",
                json!({"pattern": 7, "timeout": 1, "file": 7, "context": "c"}),
                "'<=' not supported between instances of 'int' and 'str'",
            ),
            refused(
                "server",
                "wait_log",
                json!({"pattern": 7, "timeout": 1, "file": 7}),
                "first argument must be string or compiled pattern",
            ),
        ];
        check_cases("order", &cases, |_, _| {});
    }

    /// Every `mission` argument the brief's table refuses, in Python's order.
    #[test]
    fn test_mission_wrong_types() {
        let cases = vec![
            refused(
                "server",
                "mission",
                json!({"command": ["list"]}),
                "unhashable type: 'list'",
            ),
            refused(
                "server",
                "mission",
                json!({"command": {}}),
                "unhashable type: 'dict'",
            ),
            refused(
                "server",
                "mission",
                json!({"command": 5}),
                "unknown mission command: 5",
            ),
            refused(
                "server",
                "mission",
                json!({"command": null}),
                "unknown mission command: None",
            ),
            refused(
                "server",
                "mission",
                json!({"command": true}),
                "unknown mission command: True",
            ),
            refused(
                "server",
                "mission",
                json!({"command": 1.5}),
                "unknown mission command: 1.5",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "bogus", "timeout": "x"}),
                "unknown mission command: bogus",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "list", "timeout": "x"}),
                "must be real number, not str",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "list", "timeout": null}),
                "must be real number, not NoneType",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "list", "timeout": []}),
                "must be real number, not list",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "list", "timeout": 0}),
                "timeout must be a finite positive number of seconds",
            ),
            case(
                "server",
                "mission",
                json!({"command": "list", "timeout": true}),
            ),
            case("server", "mission", json!({"command": "list", "path": 5})),
            refused(
                "server",
                "mission",
                json!({"command": "load", "path": null}),
                "a mission path is required",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "load", "path": ""}),
                "a mission path is required",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "add", "path": 0}),
                "a mission path is required",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "add", "path": 5}),
                "expected str, bytes or os.PathLike object, not int",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "add", "path": [1]}),
                "expected str, bytes or os.PathLike object, not list",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": null}),
                "mission index must be at least 1",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": false}),
                "mission index must be at least 1",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": 0}),
                "mission index must be at least 1",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": -3}),
                "mission index must be at least 1",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": 0.5}),
                "mission index must be at least 1",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": "1"}),
                "'<' not supported between instances of 'str' and 'int'",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": []}),
                "'<' not supported between instances of 'list' and 'int'",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": {}}),
                "'<' not supported between instances of 'dict' and 'int'",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "rm", "index": 2.0}),
                "slice indices must be integers or None or have an __index__ method",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": 2.0}),
                "slice indices must be integers or None or have an __index__ method",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "rm", "index": 5.0}),
                "slice indices must be integers or None or have an __index__ method",
            ),
            refused(
                "server",
                "mission",
                json!({"command": "run", "index": 3}),
                "index 3 out of range (1..2)",
            ),
            case(
                "server",
                "mission",
                json!({"command": "run", "index": true}),
            ),
        ];
        check_cases("scenario-mission-types", &cases, |_, config| {
            let server = config.profile(Some("server")).expect("server profile");
            write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        });
    }

    /// Every `wait_log` argument the brief's table refuses, in Python's order.
    #[test]
    fn test_wait_log_wrong_types() {
        let host_and_port = "unsupported operand type(s) for /: 'WindowsPath' and 'int'";
        let cases = vec![
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "timeout": "x"}),
                "must be real number, not str",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "[", "timeout": "x"}),
                "must be real number, not str",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": 5}),
                "first argument must be string or compiled pattern",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": null}),
                "first argument must be string or compiled pattern",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "file": 5}),
                host_and_port,
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "file": null}),
                "unsupported operand type(s) for /: 'WindowsPath' and 'NoneType'",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "[", "file": 5}),
                host_and_port,
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "context": 2.5}),
                "an integer is required",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "context": "2"}),
                "'<=' not supported between instances of 'int' and 'str'",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "context": null}),
                "'<=' not supported between instances of 'int' and 'NoneType'",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "context": []}),
                "'<=' not supported between instances of 'int' and 'list'",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "context": {}}),
                "'<=' not supported between instances of 'int' and 'dict'",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "context": 60}),
                "context must be between 0 and 50 lines",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "context": -1}),
                "context must be between 0 and 50 lines",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "file": "../outside.log", "timeout": 0.05}),
                "log file must be inside the profile's Logs directory",
            ),
            refused(
                "client",
                "wait_log",
                json!({"pattern": "ready", "file": "gone.log", "timeout": 0.05}),
                "required log pattern did not appear",
            ),
        ];
        check_cases("scenario-waitlog-types", &cases, |dir, config| {
            let _ = config;
            write_log(dir, "alpha\nready\nomega\n");
        });
    }

    /// Every `client_join` argument the brief's table refuses, in Python's order.
    #[test]
    fn test_client_join_wrong_types() {
        let host_and_port = "host must be a hostname/IPv4 address and port must be 1..65535";
        let cases = vec![
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "timeout": "x"}),
                "must be real number, not str",
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "timeout": null}),
                "must be real number, not NoneType",
            ),
            refused("client", "client_join", json!({"host": ""}), host_and_port),
            refused(
                "client",
                "client_join",
                json!({"host": null}),
                host_and_port,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": false}),
                host_and_port,
            ),
            refused("client", "client_join", json!({"host": 0}), host_and_port),
            refused("client", "client_join", json!({"host": 0.0}), host_and_port),
            refused("client", "client_join", json!({"host": []}), host_and_port),
            refused("client", "client_join", json!({"host": {}}), host_and_port),
            refused(
                "client",
                "client_join",
                json!({"host": 5}),
                "'int' object is not iterable",
            ),
            refused(
                "client",
                "client_join",
                json!({"host": 1.5}),
                "'float' object is not iterable",
            ),
            refused(
                "client",
                "client_join",
                json!({"host": true}),
                "'bool' object is not iterable",
            ),
            refused(
                "client",
                "client_join",
                json!({"host": ["a"]}),
                host_and_port,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": {"a": 1}}),
                host_and_port,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "local host"}),
                host_and_port,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "127.0.0.1:10308"}),
                host_and_port,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "password": 5}),
                "password must be a string",
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "password": null}),
                "password must be a string",
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "password": ["s"]}),
                "password must be a string",
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "port": 10308.5}),
                host_and_port,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "port": true}),
                host_and_port,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "port": "10308"}),
                host_and_port,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "port": 0}),
                host_and_port,
            ),
            refused(
                "client",
                "client_join",
                json!({"host": "localhost", "port": 70000}),
                host_and_port,
            ),
            refused(
                "server",
                "client_join",
                json!({"host": 5}),
                "client join requires a client profile",
            ),
        ];
        check_cases("scenario-join-types", &cases, |_, _| {});
    }

    /// The `screenshot`, `hooks_install` and `camera` rows of the brief's table.
    #[test]
    fn test_screenshot_hooks_install_and_camera_wrong_types() {
        let not_path = "expected str, bytes or os.PathLike object, not int";
        let cases = vec![
            Case {
                profile: "client",
                operation: "screenshot",
                args: json!({"path": 5}),
                expected: Some("profile is not running"),
                running: false,
            },
            Case {
                profile: "client",
                operation: "screenshot",
                args: json!({"path": 5}),
                expected: Some(not_path),
                running: true,
            },
            Case {
                profile: "client",
                operation: "screenshot",
                args: json!({"path": null}),
                expected: Some("profile is not running"),
                running: false,
            },
            Case {
                profile: "client",
                operation: "screenshot",
                args: json!({"path": ["x"]}),
                expected: Some("expected str, bytes or os.PathLike object, not list"),
                running: true,
            },
            refused(
                "server",
                "hooks_install",
                json!({"files": {}}),
                "at least one destination/source pair is required",
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": []}),
                "at least one destination/source pair is required",
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": null}),
                "at least one destination/source pair is required",
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": 0}),
                "at least one destination/source pair is required",
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": [1]}),
                "'list' object has no attribute 'items'",
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": "x"}),
                "'str' object has no attribute 'items'",
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": 3}),
                "'int' object has no attribute 'items'",
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": true}),
                "'bool' object has no attribute 'items'",
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": {"Config/nope.lua": 5}}),
                not_path,
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": {"Scripts/Hooks/x.lua": 5}}),
                not_path,
            ),
            refused(
                "server",
                "hooks_install",
                json!({"files": {"Config/autoexec.cfg": ["x"]}}),
                "expected str, bytes or os.PathLike object, not list",
            ),
            refused(
                "client",
                "camera",
                json!({"action": []}),
                "unhashable type: 'list'",
            ),
            refused(
                "client",
                "camera",
                json!({"action": {}}),
                "unhashable type: 'dict'",
            ),
            refused(
                "client",
                "camera",
                json!({"action": 5}),
                "camera action must be set, get, release, view or move",
            ),
            refused(
                "client",
                "camera",
                json!({"action": null}),
                "camera action must be set, get, release, view or move",
            ),
            refused(
                "client",
                "camera",
                json!({"action": true}),
                "camera action must be set, get, release, view or move",
            ),
            refused(
                "server",
                "camera",
                json!({"action": []}),
                "camera requires a rendered client profile",
            ),
            refused(
                "server",
                "camera",
                json!({"action": "get"}),
                "camera requires a rendered client profile",
            ),
        ];
        check_cases("scenario-shot-hook-camera-types", &cases, |_, _| {});
    }

    /// Truth-valued arguments, the pose pass-through, and the texts Python's own
    /// layer adds after the scenario checks.
    #[test]
    fn test_truthy_and_pass_through_arguments() {
        for (paused, verb) in [
            (json!("yes"), "pause"),
            (json!(""), "unpause"),
            (json!(0), "unpause"),
            (json!(1), "pause"),
            (json!([]), "unpause"),
            (json!([0]), "pause"),
            (json!({}), "unpause"),
            (json!(null), "unpause"),
            (json!(true), "pause"),
        ] {
            let dir = temp_dir("scenario-truthy-pause");
            let rig = Rig::new(fixture(&dir.0), vec![]);
            rig.hook.always(json!({}));
            let report = run_ok(
                &rig.control,
                json!([{"profile": "client", "operation": "set_pause", "args": {"paused": paused}}]),
                &dir.0,
            );
            assert_eq!(report["success"], json!(true), "{report}");
            assert_eq!(verbs(&rig.hook.calls()), vec![verb], "`paused` {paused}");
        }

        for (focus, expected) in [
            (json!("no"), true),
            (json!(""), false),
            (json!(2), true),
            (json!(null), false),
        ] {
            let dir = temp_dir("scenario-truthy-focus");
            let config = fixture(&dir.0);
            let client = config.profile(Some("client")).expect("client profile");
            let rig = Rig::new(config, vec!["[]".to_owned(), running_row(&client)]);
            let shot = dir.0.join("shot.png");
            let report = run_ok(
                &rig.control,
                json!([
                    {"profile": "client", "operation": "screenshot",
                     "args": {"path": shot.display().to_string(), "focus": focus, "method": "desktop"}},
                ]),
                &dir.0,
            );
            assert_eq!(report["success"], json!(true), "{report}");
            assert_eq!(rig.capture.focus(), vec![expected], "`focus` {focus}");
        }

        for (context, lines) in [(json!(true), 3), (json!(false), 1)] {
            let dir = temp_dir("scenario-truthy-context");
            write_log(&dir.0, "alpha\nready\nomega\n");
            let rig = Rig::new(fixture(&dir.0), vec![]);
            let report = run_ok(
                &rig.control,
                json!([
                    {"profile": "client", "operation": "wait_log",
                     "args": {"pattern": "ready", "context": context, "timeout": 0.05}},
                ]),
                &dir.0,
            );
            assert_eq!(report["success"], json!(true), "{report}");
            assert_eq!(
                last_step(&report)["result"]["lines"]
                    .as_array()
                    .expect("lines")
                    .len(),
                lines,
                "`context` {context} acts as its int"
            );
        }

        // A truthy `from_end` ignores what the log already holds.
        let dir = temp_dir("scenario-truthy-from-end");
        write_log(&dir.0, "ready\n");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        let report = run_ok(
            &rig.control,
            json!([
                {"profile": "client", "operation": "wait_log",
                 "args": {"pattern": "ready", "from_end": "yes", "timeout": 0.05}},
            ]),
            &dir.0,
        );
        assert_eq!(
            last_step(&report)["error"].as_str(),
            Some("required log pattern did not appear"),
            "a truthy string is `True`"
        );
        let dir = temp_dir("scenario-truthy-from-end-off");
        write_log(&dir.0, "ready\n");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        let report = run_ok(
            &rig.control,
            json!([
                {"profile": "client", "operation": "wait_log",
                 "args": {"pattern": "ready", "from_end": "", "timeout": 0.05}},
            ]),
            &dir.0,
        );
        assert_eq!(
            report["success"],
            json!(true),
            "an empty string is `False`: {report}"
        );

        // `rm` with `index: true` reports 1, where Python reports `True`.
        let dir = temp_dir("scenario-truthy-rm-index");
        let config = fixture(&dir.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz", "two.miz"], 1, 1);
        let rig = Rig::new(config, vec![]);
        let report = run_ok(
            &rig.control,
            json!([
                {"profile": "server", "operation": "mission", "args": {"command": "rm", "index": true}},
            ]),
            &dir.0,
        );
        assert_eq!(report["success"], json!(true), "{report}");
        assert_eq!(
            last_step(&report)["result"]["index"],
            json!(1),
            "the accepted difference reports 1, not True"
        );

        // A JSON `null` pose field is Python's `None`: no pose is sent.
        let dir = temp_dir("scenario-camera-null-pose");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        rig.hook.always(json!({}));
        let report = run_ok(
            &rig.control,
            json!([
                {"profile": "client", "operation": "camera",
                 "args": {"action": "get", "position": null, "zoom_steps": null}},
            ]),
            &dir.0,
        );
        assert_eq!(report["success"], json!(true), "{report}");
        assert_eq!(verbs(&rig.hook.calls()), vec!["camera.get"]);
        assert_eq!(rig.hook.calls()[0].args, Some(json!({})));

        // An invalid regex is `harness`'s own text, after the scenario checks.
        let dir = temp_dir("scenario-invalid-regex");
        write_log(&dir.0, "alpha\n");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        let report = run_ok(
            &rig.control,
            json!([
                {"profile": "client", "operation": "wait_log", "args": {"pattern": "[", "timeout": 0.05}},
            ]),
            &dir.0,
        );
        let text = last_step_error(&report);
        assert!(text.starts_with("invalid log pattern: "), "{text}");

        // `player`, `slot` and `side` reach the hook as given, and a `null`
        // side is Python's `None`, not the `2` default.
        let dir = temp_dir("scenario-force-slot-pass-through");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        rig.hook.always(json!({}));
        let report = run_ok(
            &rig.control,
            json!([
                {"profile": "server", "operation": "force_slot",
                 "args": {"player": 3, "slot": "Main Tank A-1", "side": 0}},
            ]),
            &dir.0,
        );
        assert_eq!(report["success"], json!(true), "{report}");
        assert_eq!(verbs(&rig.hook.calls()), vec!["players.force_slot"]);
        assert_eq!(
            rig.hook.calls()[0].args,
            Some(json!({"player": 3, "slot": "Main Tank A-1", "side": 0})),
            "the arguments pass through untouched"
        );
        let dir = temp_dir("scenario-force-slot-null-side");
        let rig = Rig::new(fixture(&dir.0), vec![]);
        rig.hook.always(json!({}));
        let report = run_ok(
            &rig.control,
            json!([
                {"profile": "server", "operation": "force_slot",
                 "args": {"player": 3, "slot": "A-1", "side": null}},
            ]),
            &dir.0,
        );
        assert_eq!(
            last_step_error(&report),
            "side must be 0..2 and slot must be a string ID"
        );
    }

    /// The keys of a JSON object, in order, for key-order assertions.
    fn key_list(value: &Value) -> Vec<&str> {
        value
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect()
    }

    /// Report and row key order, including `report_error` after a failed save.
    #[test]
    fn test_report_and_row_key_order() {
        let dir = temp_dir("scenario-key-order");
        let config = fixture(&dir.0);
        let server = config.profile(Some("server")).expect("server profile");
        write_settings(&server, &["one.miz"], 1, 1);
        let rig = Rig::new(config, vec![]);
        let steps = json!([
            {"profile": "server", "operation": "status"},
            {"profile": "server", "operation": "mission", "args": {"command": "nope"}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(
            key_list(&report),
            vec!["success", "steps", "cleanup", "path"],
            "the report keeps Python's key order, with no report_error"
        );
        let rows = report["steps"].as_array().expect("step rows");
        assert_eq!(
            key_list(&rows[0]),
            vec!["profile", "operation", "result", "success", "seconds"],
            "a successful row puts its result before its flag"
        );
        assert_eq!(
            key_list(&rows[1]),
            vec!["profile", "operation", "success", "error", "seconds"],
            "a failed row carries no result"
        );
        assert_eq!(
            key_list(&report["cleanup"][0]),
            vec!["profile", "operation", "result"],
            "a cleanup row has neither success nor seconds"
        );

        // A save that fails appends `report_error` as the last key.
        let dir = temp_dir("scenario-key-order-report-error");
        let config = fixture(&dir.0);
        fs::create_dir_all(dir.0.join("summary.json.tmp")).expect("block the atomic write");
        let rig = Rig::new(config, vec![]);
        let report = run_ok(
            &rig.control,
            json!([{"profile": "server", "operation": "status"}]),
            &dir.0,
        );
        assert_eq!(
            key_list(&report),
            vec!["success", "steps", "cleanup", "path", "report_error"],
            "report_error comes after the reserved keys"
        );
    }

    /// `pyfmt::dumps_indent` against Python's `json.dumps(value, indent=2)`,
    /// taken from `.venv\Scripts\python.exe` on 2026-11-02.
    #[test]
    fn test_dumps_indent_matches_python() {
        let value = json!({
            "success": true,
            "steps": [],
            "cleanup": [{}],
            "path": "C:\\tmp\\summary.json",
            "empty_list": [],
            "empty_obj": {},
            "uni": "caf\u{e9} \u{2603}",
            "f": 1.5,
            "nested": {"a": [1, 2, {"b": null}], "c": true, "d": []},
            "neg": -0.0,
            "big": 1e16,
        });
        let golden = r#"{
  "success": true,
  "steps": [],
  "cleanup": [
    {}
  ],
  "path": "C:\\tmp\\summary.json",
  "empty_list": [],
  "empty_obj": {},
  "uni": "caf\u00e9 \u2603",
  "f": 1.5,
  "nested": {
    "a": [
      1,
      2,
      {
        "b": null
      }
    ],
    "c": true,
    "d": []
  },
  "neg": -0.0,
  "big": 1e+16
}"#;
        assert_eq!(pyfmt::dumps_indent(&value), golden);
    }

    /// A settings snapshot that cannot be taken still runs the whole cleanup,
    /// and its error reaches the caller with no report returned.
    #[test]
    fn test_snapshot_failure_runs_cleanup_and_returns_the_error() {
        let dir = temp_dir("scenario-snapshot-failure");
        let config = fixture(&dir.0);
        let server = config.profile(Some("server")).expect("server profile");
        let server2 = config.profile(Some("server2")).expect("server2 profile");
        write_settings(&server, &["one.miz"], 1, 1);
        write_settings(&server2, &["other.miz"], 1, 1);
        let original = settings_bytes(&server);
        // A file where `server2`'s snapshot root belongs: `create_dir_all` fails
        // there, after `server` has been snapshotted.
        fs::write(
            dir.0.join("Server2").join(".dcsctl-harness"),
            b"not a directory",
        )
        .expect("block the second snapshot");
        let rig = Rig::new(config, vec![]);
        let steps = json!([
            {"profile": "server", "operation": "mission", "args": {"command": "add", "path": "two.miz"}},
            {"profile": "server2", "operation": "mission", "args": {"command": "add", "path": "three.miz"}},
        ]);
        let error = run(
            &rig.control,
            &steps,
            summary_path(&dir.0).to_str().expect("a utf-8 summary path"),
        )
        .expect_err("a snapshot failure is fatal")
        .to_string();
        assert!(error.contains("cannot create"), "{error}");
        assert!(error.contains("Server2"), "{error}");
        assert!(
            summary_path(&dir.0).is_file(),
            "the reserved report survives a fatal snapshot"
        );
        let on_disk = summary(&dir.0);
        assert_eq!(
            step_rows(&on_disk),
            Vec::<String>::new(),
            "no step runs once the snapshot has failed"
        );
        assert_eq!(
            cleanup_rows(&on_disk),
            vec!["server:missions_restore"],
            "the cleanup undoes the one snapshot the run took"
        );
        assert_eq!(on_disk["success"], json!(false));
        assert!(
            on_disk.get("report_error").is_none(),
            "the report itself wrote fine"
        );
        assert_eq!(
            settings_bytes(&server),
            original,
            "the settings taken before the failure are restored"
        );
        assert!(
            !dir.0
                .join("Server")
                .join(".dcsctl-harness/missions")
                .exists(),
            "the restore consumes the snapshot"
        );
        assert_eq!(
            rig.host.spawns(),
            Vec::new(),
            "a snapshot failure never reaches the steps"
        );
    }

    /// Both snapshot kinds on one profile, and a second profile whose marked
    /// snapshot was never created: its restore is skipped.
    #[test]
    fn test_cleanup_order_with_two_kinds_and_a_restore_that_is_skipped() {
        let dir = temp_dir("scenario-cleanup-order");
        let config = fixture(&dir.0);
        let server = config.profile(Some("server")).expect("server profile");
        let server2 = config.profile(Some("server2")).expect("server2 profile");
        write_settings(&server, &["one.miz"], 1, 1);
        write_settings(&server2, &["other.miz"], 1, 1);
        let original = settings_bytes(&server);
        let hook_source = dir.0.join("test-hook.lua");
        fs::write(&hook_source, "-- test hook\r\n").expect("write the hook source");
        let rig = Rig::new(config, vec![]);
        let steps = json!([
            {"profile": "server", "operation": "hooks_install",
             "args": {"files": {"Scripts/Hooks/dcsctl_test_hook.lua": slashes(&hook_source)}}},
            {"profile": "server", "operation": "mission", "args": {"command": "add", "path": "two.miz"}},
            {"profile": "server2", "operation": "hooks_install",
             "args": {"files": {"Config/autoexec.cfg": 5}}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(
            step_rows(&report),
            vec![
                "server:hooks_install",
                "server:mission",
                "server2:hooks_install"
            ],
            "the steps run in file order"
        );
        assert_eq!(
            last_step(&report)["error"].as_str(),
            Some("expected str, bytes or os.PathLike object, not int"),
            "the bad source type stops the run"
        );
        assert_eq!(report["success"], json!(false));
        assert_eq!(
            cleanup_rows(&report),
            vec!["server:missions_restore", "server:hooks_restore"],
            "missions restore before hooks, and a profile with no snapshot directory is skipped"
        );
        assert_eq!(
            settings_bytes(&server),
            original,
            "the mission edit is undone"
        );
        assert!(
            !dir.0.join("Server/.dcsctl-harness/missions").exists()
                && !dir.0.join("Server/.dcsctl-harness/hooks").exists(),
            "both snapshot directories are consumed"
        );
        assert!(
            !dir.0
                .join("Server/Scripts/Hooks/dcsctl_test_hook.lua")
                .exists(),
            "the installed hook is removed by the restore"
        );
        assert!(
            !dir.0.join("Server2/.dcsctl-harness").exists(),
            "the failed install left no snapshot"
        );
    }

    /// A password inside another: the longer one is redacted whole, in the row,
    /// the returned report, and the file.
    #[test]
    fn test_two_passwords_where_one_contains_the_other() {
        let dir = temp_dir("scenario-nested-passwords");
        let config = fixture(&dir.0);
        let rig = Rig::new(config, vec![]);
        rig.hook.reply(Ok(json!({"requested": true, "join_id": 1})));
        rig.hook.reply(Ok(json!({
            "multiplayer": true, "mission": "flight", "my_player_id": 2,
            "mission_loaded": true, "state": "in_mission", "join_id": 1,
        })));
        rig.hook.reply(Err(HookError::Hook {
            message: "rejected top-secret".to_owned(),
        }));
        let steps = json!([
            {"profile": "client", "operation": "client_join",
             "args": {"host": "localhost", "password": "secret"}},
            {"profile": "client", "operation": "client_join",
             "args": {"host": "localhost", "password": "top-secret"}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(report["success"], json!(false), "{report}");
        assert_eq!(
            last_step(&report)["error"].as_str(),
            Some("rejected [redacted]"),
            "the longer password is removed before its prefix"
        );
        let text = serde_json::to_string(&report).expect("the report is JSON");
        assert!(
            !text.contains("secret"),
            "nothing of either password: {text}"
        );
        let on_disk = serde_json::to_string(&summary(&dir.0)).expect("the summary is JSON");
        assert!(
            !on_disk.contains("secret"),
            "the file is redacted like the return value"
        );
        assert!(
            on_disk.contains("[redacted]"),
            "the row keeps a redacted error: {on_disk}"
        );
    }

    /// `seconds` is Python's `round(x, 3)`, and the time comes from the
    /// control's clock, so the fake clock gives fixed numbers.
    #[test]
    fn test_seconds_rounding_with_the_fake_clock() {
        let dir = temp_dir("scenario-seconds");
        let config = fixture(&dir.0);
        let rig = Rig::new(config, vec![]);
        rig.hook.always(json!({}));
        let steps = json!([
            {"profile": "client", "operation": "client_join",
             "args": {"host": "localhost", "timeout": 1.2345}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        let sleeps = rig.clock.sleeps();
        assert_eq!(
            sleeps.len(),
            5,
            "one poll per 0.25 s, then the short last one"
        );
        assert_eq!(&sleeps[..4], &[0.25, 0.25, 0.25, 0.25][..]);
        assert!(
            (sleeps[4] - 0.2345).abs() < 1e-12,
            "the poll clamps to the deadline: {sleeps:?}"
        );
        assert_eq!(rig.clock.now(), 1.2345, "the fake clock is the only clock");
        assert_eq!(
            last_step(&report)["seconds"],
            json!(1.234),
            "seconds is round(elapsed, 3), not the raw elapsed"
        );
        assert_eq!(
            summary(&dir.0)["steps"][0]["seconds"],
            json!(1.234),
            "the file carries the same rounded number"
        );
        assert_eq!(
            last_step(&report)["error"].as_str(),
            Some("join timed out; request may still be loading or rejected; check client logs")
        );
    }

    #[test]
    fn test_scenario_events_and_wait_ops() {
        let dir = temp_dir("scenario-events-wait");
        let config = fixture(&dir.0);
        let rig = Rig::new(config, vec![]);
        rig.hook
            .reply(Ok(json!({ "seq": 2, "boot_id": "b1", "events": [] })));
        rig.hook.reply(Ok(json!({
            "matched": { "seq": 3, "name": "sim_pause" },
            "seq": 3,
            "boot_id": "b1"
        })));
        let steps = json!([
            {"profile": "server", "operation": "events", "args": {"after_seq": 1}},
            {"profile": "server", "operation": "wait", "args": {"until": ["sim_pause"], "after_seq": 2, "timeout": 10}},
        ]);
        let report = run_ok(&rig.control, steps, &dir.0);
        assert_eq!(report["steps"][0]["result"]["seq"], json!(2));
        assert_eq!(
            report["steps"][1]["result"]["matched"]["name"],
            json!("sim_pause")
        );
    }
}
