//! Screen recording via Windows Graphics Capture (WGC) and Media Foundation
//! H.264/MP4 (`IMFSinkWriter`).
//!
//! `record start` spawns a detached `dcsctl record-worker` process with
//! `CREATE_NO_WINDOW`, waits up to 10 s for its first frame, and persists state
//! under `<writedir>/.dcsctl-recordings/<id>.json`. `record stop` signals the
//! named event `Local\dcsctl-record-<id>`, waits up to 15 s for the worker to
//! finalize the MP4 and exit, and kills it if it overruns.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use windows::core::{GUID, HSTRING};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL, MFMediaType_Video, MFShutdown,
    MFStartup, MFVideoFormat_H264, MFVideoFormat_RGB32, MFVideoInterlace_Progressive,
    MFSTARTUP_NOSOCKET, MF_E_END_OF_STREAM, MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_PD_DURATION,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MF_VERSION,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, OpenEventW, OpenProcess, SetEvent, TerminateProcess,
    WaitForSingleObject, EVENT_MODIFY_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

use crate::capture::{self, resolve_py};
use crate::config::Profile;
use crate::process::{
    StdHandlesNotInherited, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
};
use crate::wgc::{
    find_main_window_for_pid, is_window_foreground, prepare_window, ComGuard, WgcSession,
};

/// `CREATE_NO_WINDOW` (winbase.h): detached recording worker runs without a console.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `STILL_ACTIVE` (259) returned by `GetExitCodeProcess` while a process is alive.
const STILL_ACTIVE: u32 = 259;

/// Default recording frame rate (fps).
pub const DEFAULT_FPS: u32 = 30;
/// Minimum allowed frame rate (fps).
pub const MIN_FPS: u32 = 1;
/// Maximum allowed frame rate (fps).
pub const MAX_FPS: u32 = 60;
/// Default maximum recording duration in seconds.
pub const DEFAULT_MAX_SECONDS: u32 = 600;
/// Hard cap on recording duration in seconds.
pub const HARD_CAP_SECONDS: u32 = 3600;
/// Maximum time `record start` waits for the worker's first frame.
pub const START_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time `record stop` waits for the worker to finalize and exit.
pub const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

/// `eAVEncH264VProfile_Main` (77) from `codecapi.h`.
const H264_PROFILE_MAIN: u32 = 77;
/// `MF_SOURCE_READER_D3D_MANAGER` attribute GUID.
const MF_SINK_WRITER_D3D_MANAGER: GUID = GUID::from_u128(0x30c6_0d42_1534_4a92_b486_e3c2_4b32_e6c1);

/// Directory holding active recording state files for `writedir`.
pub fn state_dir(writedir: &Path) -> PathBuf {
    writedir.join(".dcsctl-recordings")
}

/// Named Win32 event used to signal `record-worker` to finalize and exit.
pub fn stop_event_name(id: &str) -> String {
    format!(r"Local\dcsctl-record-{id}")
}

/// Persisted state for one active recording under `<writedir>/.dcsctl-recordings/<id>.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingState {
    pub id: String,
    pub pid: u32,
    pub output: String,
    pub started: u64,
    pub profile: String,
    pub fps: u32,
}

impl RecordingState {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "pid": self.pid,
            "output": self.output,
            "started": self.started,
            "profile": self.profile,
            "fps": self.fps,
        })
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing id".to_owned())?
            .to_owned();
        let pid = value
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "missing pid".to_owned())?;
        let output = value
            .get("output")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing output".to_owned())?
            .to_owned();
        let started = value.get("started").and_then(Value::as_u64).unwrap_or(0);
        let profile = value
            .get("profile")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let fps = value
            .get("fps")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(DEFAULT_FPS);
        Ok(Self {
            id,
            pid,
            output,
            started,
            profile,
            fps,
        })
    }
}

/// Ready payload written by `record-worker` once its first frame is encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerReady {
    pub id: String,
    pub pid: u32,
    pub output: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoder: String,
    pub foreground: bool,
}

impl WorkerReady {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "pid": self.pid,
            "output": self.output,
            "width": self.width,
            "height": self.height,
            "fps": self.fps,
            "encoder": self.encoder,
            "foreground": self.foreground,
        })
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        Ok(Self {
            id: value
                .get("id")
                .and_then(Value::as_str)
                .ok_or("missing id")?
                .to_owned(),
            pid: value
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("missing pid")?,
            output: value
                .get("output")
                .and_then(Value::as_str)
                .ok_or("missing output")?
                .to_owned(),
            width: value
                .get("width")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("missing width")?,
            height: value
                .get("height")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("missing height")?,
            fps: value
                .get("fps")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("missing fps")?,
            encoder: value
                .get("encoder")
                .and_then(Value::as_str)
                .ok_or("missing encoder")?
                .to_owned(),
            foreground: value
                .get("foreground")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }
}

/// Final summary written by `record-worker` after `IMFSinkWriter::Finalize`.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerResult {
    pub id: String,
    pub output: String,
    pub size: u64,
    pub duration: f64,
    pub frames_written: u64,
    pub frames_repeated: u64,
    pub frames_dropped: u64,
    pub encoder: String,
    pub note: Option<String>,
}

impl WorkerResult {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".to_owned(), json!(self.id));
        map.insert("output".to_owned(), json!(self.output));
        map.insert("size".to_owned(), json!(self.size));
        map.insert("duration".to_owned(), json!(self.duration));
        map.insert("frames_written".to_owned(), json!(self.frames_written));
        map.insert("frames_repeated".to_owned(), json!(self.frames_repeated));
        map.insert("frames_dropped".to_owned(), json!(self.frames_dropped));
        map.insert("encoder".to_owned(), json!(self.encoder));
        if let Some(note) = &self.note {
            map.insert("note".to_owned(), json!(note));
        }
        Value::Object(map)
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        Ok(Self {
            id: value
                .get("id")
                .and_then(Value::as_str)
                .ok_or("missing id")?
                .to_owned(),
            output: value
                .get("output")
                .and_then(Value::as_str)
                .ok_or("missing output")?
                .to_owned(),
            size: value.get("size").and_then(Value::as_u64).unwrap_or(0),
            duration: value.get("duration").and_then(Value::as_f64).unwrap_or(0.0),
            frames_written: value
                .get("frames_written")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            frames_repeated: value
                .get("frames_repeated")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            frames_dropped: value
                .get("frames_dropped")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            encoder: value
                .get("encoder")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            note: value
                .get("note")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        })
    }
}

/// Pure summary of constant-FPS frame pacing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacingSummary {
    pub frames_written: u64,
    pub frames_repeated: u64,
    pub frames_dropped: u64,
}

/// Crop odd width/height down by 1 pixel so H.264 YUV420 encoding has even dimensions.
pub fn even_dimensions(width: u32, height: u32) -> (u32, u32) {
    (width & !1, height & !1)
}

/// Crop a tightly packed 32bpp BGRA buffer to even dimensions `(width & !1, height & !1)`.
pub fn crop_bgra_even(bgra: &[u8], width: u32, height: u32) -> (u32, u32, Vec<u8>) {
    let (ew, eh) = even_dimensions(width, height);
    if ew == width && eh == height {
        return (ew, eh, bgra.to_vec());
    }
    let src_stride = (width * 4) as usize;
    let dst_stride = (ew * 4) as usize;
    let mut out = Vec::with_capacity(dst_stride * eh as usize);
    for y in 0..eh as usize {
        let row_start = y * src_stride;
        out.extend_from_slice(&bgra[row_start..row_start + dst_stride]);
    }
    (ew, eh, out)
}

/// Validate recording arguments (`output` `.mp4` and non-existing, `fps` 1..=60,
/// `max_seconds` 1..=3600) and return the resolved output path.
pub fn validate_record_options(
    output: &Path,
    fps: u32,
    max_seconds: u32,
) -> Result<PathBuf, String> {
    let resolved = resolve_py(output);
    if !resolved
        .extension()
        .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("mp4"))
    {
        return Err("recording output must end in .mp4".to_owned());
    }
    if resolved.exists() {
        return Err("recording destination already exists".to_owned());
    }
    if !(MIN_FPS..=MAX_FPS).contains(&fps) {
        return Err(format!(
            "fps must be between {MIN_FPS} and {MAX_FPS}, got {fps}"
        ));
    }
    if max_seconds == 0 || max_seconds > HARD_CAP_SECONDS {
        return Err(format!(
            "max_seconds must be between 1 and {HARD_CAP_SECONDS}, got {max_seconds}"
        ));
    }
    Ok(resolved)
}

/// Simulate constant-FPS pacing over `duration_ms` given sorted frame arrival
/// timestamps in milliseconds (0-based).
///
/// Each output tick emits one frame: if one or more new frames arrived since the
/// previous tick, the latest is written and any earlier arrivals in that tick
/// are counted as dropped; if none arrived, the previous frame is repeated.
pub fn pace_frame_times(fps: u32, duration_ms: u64, arrivals_ms: &[u64]) -> PacingSummary {
    if fps == 0 || duration_ms == 0 {
        return PacingSummary {
            frames_written: 0,
            frames_repeated: 0,
            frames_dropped: 0,
        };
    }
    let step_ms = 1000.0 / f64::from(fps);
    let total_ticks = ((duration_ms as f64) / step_ms).ceil() as u64;
    let mut written = 0u64;
    let mut repeated = 0u64;
    let mut dropped = 0u64;
    let mut idx = 0usize;
    let mut has_frame = false;

    for tick in 0..total_ticks {
        let tick_end_ms = ((tick + 1) as f64) * step_ms;
        let mut arrived_this_tick = 0u64;
        while idx < arrivals_ms.len() && (arrivals_ms[idx] as f64) <= tick_end_ms {
            arrived_this_tick += 1;
            idx += 1;
        }
        if arrived_this_tick > 0 {
            has_frame = true;
            written += 1;
            if arrived_this_tick > 1 {
                dropped += arrived_this_tick - 1;
            }
        } else if has_frame {
            written += 1;
            repeated += 1;
        }
    }

    PacingSummary {
        frames_written: written,
        frames_repeated: repeated,
        frames_dropped: dropped,
    }
}

/// Generate a unique recording id using unix timestamp + pid.
pub fn new_recording_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("rec-{millis}-{}", std::process::id())
}

/// Unix epoch seconds now.
pub fn epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_state_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.ends_with(".json") && !name.ends_with(".result.json") && !name.ends_with(".ready.json")
}

/// Ensure at most one active recording exists in `writedir`.
///
/// Reclaims any stale state file whose worker `pid` is no longer alive and
/// returns a descriptive note when cleanup occurred.
pub fn acquire_recording_slot(
    writedir: &Path,
    is_pid_alive: &dyn Fn(u32) -> bool,
) -> Result<Option<String>, String> {
    let dir = state_dir(writedir);
    if !dir.exists() {
        return Ok(None);
    }
    let entries = fs::read_dir(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut notes = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir entry failed: {e}"))?;
        let path = entry.path();
        if !is_state_file(&path) {
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => {
                let _ = fs::remove_file(&path);
                continue;
            }
        };
        let state: RecordingState = match serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| RecordingState::from_json(&v).ok())
        {
            Some(s) => s,
            None => {
                let _ = fs::remove_file(&path);
                continue;
            }
        };
        if is_pid_alive(state.pid) {
            return Err(format!(
                "a recording is already active for this profile (id={}, pid={})",
                state.id, state.pid
            ));
        }
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(dir.join(format!("{}.result.json", state.id)));
        let _ = fs::remove_file(dir.join(format!("{}.ready.json", state.id)));
        notes.push(format!(
            "cleaned up stale recording {} (pid {} gone)",
            state.id, state.pid
        ));
    }
    if notes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(notes.join("; ")))
    }
}

/// Persist `state` to `<writedir>/.dcsctl-recordings/<id>.json`.
pub fn write_state(writedir: &Path, state: &RecordingState) -> Result<PathBuf, String> {
    let dir = state_dir(writedir);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = dir.join(format!("{}.json", state.id));
    let body = serde_json::to_string_pretty(&state.to_json())
        .map_err(|e| format!("serialize recording state: {e}"))?;
    fs::write(&path, body).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// Find the active recording state in `writedir`, optionally matching `id`.
pub fn find_active_state(
    writedir: &Path,
    id: Option<&str>,
) -> Result<(PathBuf, RecordingState), String> {
    let dir = state_dir(writedir);
    if let Some(id) = id {
        let path = dir.join(format!("{id}.json"));
        if !path.is_file() {
            return Err(format!("no active recording with id '{id}'"));
        }
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let val: Value = serde_json::from_str(&text)
            .map_err(|e| format!("invalid recording state {}: {e}", path.display()))?;
        let state = RecordingState::from_json(&val)
            .map_err(|e| format!("invalid recording state {}: {e}", path.display()))?;
        return Ok((path, state));
    }
    if !dir.exists() {
        return Err("no active recording for this profile".to_owned());
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("read_dir entry failed: {e}"))?;
        let path = entry.path();
        if !is_state_file(&path) {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&path) {
            if let Some(state) = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| RecordingState::from_json(&v).ok())
            {
                found.push((path, state));
            }
        }
    }
    match found.len() {
        0 => Err("no active recording for this profile".to_owned()),
        1 => Ok(found.remove(0)),
        _ => Err("multiple active recordings found; pass --id".to_owned()),
    }
}

/// Remove the state, ready, and result files for `id` under `writedir`.
pub fn cleanup_recording_files(writedir: &Path, id: &str) {
    let dir = state_dir(writedir);
    let _ = fs::remove_file(dir.join(format!("{id}.json")));
    let _ = fs::remove_file(dir.join(format!("{id}.ready.json")));
    let _ = fs::remove_file(dir.join(format!("{id}.result.json")));
}

/// Create a manual-reset Win32 event `Local\dcsctl-record-<id>` for stopping the worker.
pub fn create_stop_event(id: &str) -> Result<HANDLE, String> {
    let name = HSTRING::from(stop_event_name(id));
    let handle = unsafe { CreateEventW(None, true, false, &name) }
        .map_err(|e| format!("CreateEventW failed: {e}"))?;
    Ok(handle)
}

/// Signal the named stop event `Local\dcsctl-record-<id>`.
pub fn signal_stop_event(id: &str) -> Result<(), String> {
    let name = HSTRING::from(stop_event_name(id));
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &name) }
        .map_err(|e| format!("OpenEventW failed: {e}"))?;
    let res = unsafe { SetEvent(handle) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| format!("SetEvent failed: {e}"))
}

/// Return true if OS process `pid` is currently alive.
pub fn is_pid_alive(pid: u32) -> bool {
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let mut code = 0u32;
    let ok = unsafe { GetExitCodeProcess(handle, &mut code) }.is_ok();
    unsafe {
        let _ = CloseHandle(handle);
    }
    ok && code == STILL_ACTIVE
}

/// Force-terminate OS process `pid`.
pub fn terminate_pid(pid: u32) -> Result<(), String> {
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) }
        .map_err(|e| format!("OpenProcess({pid}) failed: {e}"))?;
    let res = unsafe { TerminateProcess(handle, 1) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| format!("TerminateProcess({pid}) failed: {e}"))
}

/// State of a client's main window.
#[derive(Debug, Clone, Copy)]
pub struct WindowState {
    /// The window is minimized (iconic), so DCS renders no frames.
    pub minimized: bool,
    /// The window owns the foreground.
    pub foreground: bool,
}

/// Seam for WGC screenshots, window state and background recording worker
/// lifecycle so `DcsControl` tests run without a real window or Media Foundation.
pub trait RecordBackend {
    /// Query without activating or restoring the window.
    fn window_state(&self, _pid: u32) -> Option<WindowState> {
        None
    }
    /// Restore without activation.
    fn restore_window(&self, _pid: u32) -> Result<(), String> {
        Ok(())
    }

    /// Capture one WGC PNG screenshot for `pid`, returning `(json_result, foreground)`.
    fn screenshot_wgc(
        &self,
        pid: u32,
        path: &Path,
        focus: bool,
        restore: bool,
    ) -> Result<(Value, bool), String>;

    /// Spawn a detached `record-worker`, wait up to 10 s for its first frame,
    /// and persist the recording state file.
    fn start_recording(
        &self,
        profile: &Profile,
        pid: u32,
        output: &Path,
        fps: u32,
        max_seconds: u32,
        restore: bool,
    ) -> Result<Value, String>;

    /// Signal the active recording worker to stop, wait up to 15 s (or kill),
    /// and return the final recording summary.
    fn stop_recording(&self, profile: &Profile, id: Option<&str>) -> Result<Value, String>;
}

/// Production [`RecordBackend`] using WGC and `dcsctl record-worker`.
pub struct SystemRecordBackend;

/// Base creation flags for `record-worker` (without `CREATE_BREAKAWAY_FROM_JOB`).
const WORKER_BASE_FLAGS: u32 = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;

/// Null stdio configuration for a detached `record-worker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerStdio {
    Null,
}

/// Command specification for spawning `dcsctl record-worker`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkerSpawnSpec {
    exe: PathBuf,
    args: Vec<OsString>,
    stdio: WorkerStdio,
    creation_flags: u32,
}

impl WorkerSpawnSpec {
    fn to_command(&self) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.args(&self.args);
        match self.stdio {
            WorkerStdio::Null => {
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
            }
        }
        cmd.creation_flags(self.creation_flags);
        cmd
    }
}

fn is_access_denied(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(5)
}

/// Spawn `record-worker` with `Stdio::null()` and `CREATE_BREAKAWAY_FROM_JOB`,
/// retrying once without breakaway if the caller's job forbids it.
fn spawn_worker_with<T>(
    exe: &Path,
    args: Vec<OsString>,
    mut spawn_fn: impl FnMut(&WorkerSpawnSpec) -> std::io::Result<T>,
) -> Result<(T, Option<String>), String> {
    let mut spec = WorkerSpawnSpec {
        exe: exe.to_path_buf(),
        args,
        stdio: WorkerStdio::Null,
        creation_flags: WORKER_BASE_FLAGS | CREATE_BREAKAWAY_FROM_JOB,
    };
    match spawn_fn(&spec) {
        Ok(child) => Ok((child, None)),
        Err(err) if is_access_denied(&err) => {
            spec.creation_flags = WORKER_BASE_FLAGS;
            let child = spawn_fn(&spec).map_err(|e| format!("cannot start record-worker: {e}"))?;
            Ok((
                child,
                Some(
                    "caller job forbade CREATE_BREAKAWAY_FROM_JOB; worker remains in caller job"
                        .to_owned(),
                ),
            ))
        }
        Err(err) => Err(format!("cannot start record-worker: {err}")),
    }
}

fn start_recording_with_exe(
    profile: &Profile,
    pid: u32,
    output: &Path,
    fps: u32,
    max_seconds: u32,
    restore: bool,
    exe: &Path,
) -> Result<Value, String> {
    let resolved_out = validate_record_options(output, fps, max_seconds)?;
    let writedir = &profile.writedir_path;
    let stale_note = acquire_recording_slot(writedir, &is_pid_alive)?;

    let id = new_recording_id();
    let dir = state_dir(writedir);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let ready_file = dir.join(format!("{id}.ready.json"));
    let _ = fs::remove_file(&ready_file);

    let mut args: Vec<OsString> = vec![
        "record-worker".into(),
        "--id".into(),
        id.clone().into(),
        "--pid".into(),
        pid.to_string().into(),
        "--output".into(),
        resolved_out.as_os_str().to_owned(),
        "--fps".into(),
        fps.to_string().into(),
        "--max-seconds".into(),
        max_seconds.to_string().into(),
        "--state-dir".into(),
        dir.as_os_str().to_owned(),
        "--ready-file".into(),
        ready_file.as_os_str().to_owned(),
    ];
    if restore {
        args.push("--restore".into());
    }

    let (mut child, breakaway_note) = spawn_worker_with(exe, args, |spec| {
        // std's CreateProcess passes bInheritHandles = TRUE when Stdio::null()
        // is set, which would inherit the caller's stdout/stderr pipe handles.
        let _guard = StdHandlesNotInherited::new();
        spec.to_command().spawn()
    })?;

    let deadline = Instant::now() + START_READY_TIMEOUT;
    let ready: WorkerReady = loop {
        if ready_file.is_file() {
            if let Ok(text) = fs::read_to_string(&ready_file) {
                if let Some(parsed) = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| WorkerReady::from_json(&v).ok())
                {
                    let _ = fs::remove_file(&ready_file);
                    break parsed;
                }
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            let _ = fs::remove_file(&ready_file);
            return Err(format!(
                "record-worker exited before first frame (status {status})"
            ));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&ready_file);
            return Err("record-worker timed out waiting for first frame".to_owned());
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let state = RecordingState {
        id: id.clone(),
        pid: ready.pid,
        output: ready.output.clone(),
        started: epoch_seconds(),
        profile: profile.name.clone(),
        fps: ready.fps,
    };
    write_state(writedir, &state)?;

    let mut map = Map::new();
    map.insert("id".to_owned(), json!(ready.id));
    map.insert("pid".to_owned(), json!(ready.pid));
    map.insert("output".to_owned(), json!(ready.output));
    map.insert("width".to_owned(), json!(ready.width));
    map.insert("height".to_owned(), json!(ready.height));
    map.insert("fps".to_owned(), json!(ready.fps));
    map.insert("encoder".to_owned(), json!(ready.encoder));
    if profile.kind == "client" {
        map.insert("foreground".to_owned(), json!(ready.foreground));
    }
    let mut notes = Vec::new();
    if let Some(note) = stale_note {
        notes.push(note);
    }
    if let Some(note) = breakaway_note {
        notes.push(note);
    }
    if !notes.is_empty() {
        map.insert("note".to_owned(), json!(notes.join("; ")));
    }
    Ok(Value::Object(map))
}

impl RecordBackend for SystemRecordBackend {
    fn window_state(&self, pid: u32) -> Option<WindowState> {
        let hwnd = find_main_window_for_pid(pid).ok()?;
        Some(WindowState {
            minimized: unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(hwnd).as_bool() },
            foreground: is_window_foreground(hwnd),
        })
    }
    fn restore_window(&self, pid: u32) -> Result<(), String> {
        prepare_window(find_main_window_for_pid(pid)?, false, true)
    }

    fn screenshot_wgc(
        &self,
        pid: u32,
        path: &Path,
        focus: bool,
        restore: bool,
    ) -> Result<(Value, bool), String> {
        capture::screenshot_wgc(pid, path, focus, restore).map_err(|e| e.to_string())
    }

    fn start_recording(
        &self,
        profile: &Profile,
        pid: u32,
        output: &Path,
        fps: u32,
        max_seconds: u32,
        restore: bool,
    ) -> Result<Value, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot locate current executable: {e}"))?;
        start_recording_with_exe(profile, pid, output, fps, max_seconds, restore, &exe)
    }

    fn stop_recording(&self, profile: &Profile, id: Option<&str>) -> Result<Value, String> {
        stop_recording_with(
            &profile.writedir_path,
            id,
            &signal_stop_event,
            &is_pid_alive,
            &terminate_pid,
            STOP_WAIT_TIMEOUT,
        )
    }
}

/// Core stop flow separated for unit testing event signaling vs timeout kill.
pub fn stop_recording_with(
    writedir: &Path,
    id: Option<&str>,
    signal_fn: &dyn Fn(&str) -> Result<(), String>,
    is_alive_fn: &dyn Fn(u32) -> bool,
    kill_fn: &dyn Fn(u32) -> Result<(), String>,
    wait_timeout: Duration,
) -> Result<Value, String> {
    let (_state_path, state) = find_active_state(writedir, id)?;
    let _ = signal_fn(&state.id);

    let deadline = Instant::now() + wait_timeout;
    while is_alive_fn(state.pid) {
        if Instant::now() >= deadline {
            let _ = kill_fn(state.pid);
            let size = fs::metadata(&state.output).map(|m| m.len()).unwrap_or(0);
            cleanup_recording_files(writedir, &state.id);
            return Ok(json!({
                "id": state.id,
                "output": state.output,
                "size": size,
                "killed": true,
                "note": format!(
                    "worker (pid {}) did not exit within {}s and was killed; the file is likely broken",
                    state.pid,
                    wait_timeout.as_secs()
                ),
            }));
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let result_path = state_dir(writedir).join(format!("{}.result.json", state.id));
    let out = if let Ok(text) = fs::read_to_string(&result_path) {
        if let Some(parsed) = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| WorkerResult::from_json(&v).ok())
        {
            result_to_value(&parsed, vec![])
        } else {
            let size = fs::metadata(&state.output).map(|m| m.len()).unwrap_or(0);
            json!({
                "id": state.id,
                "output": state.output,
                "size": size,
                "note": "worker exited without a valid result summary",
            })
        }
    } else {
        let size = fs::metadata(&state.output).map(|m| m.len()).unwrap_or(0);
        json!({
            "id": state.id,
            "output": state.output,
            "size": size,
            "note": "worker exited without a result summary",
        })
    };

    cleanup_recording_files(writedir, &state.id);
    Ok(out)
}

/// Media Foundation H.264/MP4 sink writer.
struct MfMp4Writer {
    writer: IMFSinkWriter,
    stream_index: u32,
    width: u32,
    height: u32,
    encoder: String,
    mf_started: bool,
}

impl MfMp4Writer {
    fn open(
        output: &Path,
        width: u32,
        height: u32,
        fps: u32,
        d3d11: Option<&ID3D11Device>,
    ) -> Result<Self, String> {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("MFStartup failed: {e}"))?;
        }
        // Try hardware encoder first, fall back to software.
        if let Some(dev) = d3d11 {
            if let Ok((writer, stream_index)) =
                Self::try_open_writer(output, width, height, fps, Some(dev))
            {
                return Ok(Self {
                    writer,
                    stream_index,
                    width,
                    height,
                    encoder: "hardware".to_owned(),
                    mf_started: true,
                });
            }
        }
        match Self::try_open_writer(output, width, height, fps, None) {
            Ok((writer, stream_index)) => Ok(Self {
                writer,
                stream_index,
                width,
                height,
                encoder: "software".to_owned(),
                mf_started: true,
            }),
            Err(e) => {
                unsafe {
                    let _ = MFShutdown();
                }
                Err(e)
            }
        }
    }

    fn try_open_writer(
        output: &Path,
        width: u32,
        height: u32,
        fps: u32,
        d3d11: Option<&ID3D11Device>,
    ) -> Result<(IMFSinkWriter, u32), String> {
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, if d3d11.is_some() { 2 } else { 1 })
                .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
            let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned None".to_owned())?;
            attrs
                .SetUINT32(
                    &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                    u32::from(d3d11.is_some()),
                )
                .map_err(|e| format!("SetUINT32 hardware transforms failed: {e}"))?;

            if let Some(dev) = d3d11 {
                let mut token = 0u32;
                let mut mgr = None;
                MFCreateDXGIDeviceManager(&mut token, &mut mgr)
                    .map_err(|e| format!("MFCreateDXGIDeviceManager failed: {e}"))?;
                if let Some(mgr) = mgr {
                    mgr.ResetDevice(dev, token)
                        .map_err(|e| format!("DXGIDeviceManager::ResetDevice failed: {e}"))?;
                    attrs
                        .SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &mgr)
                        .map_err(|e| format!("SetUnknown D3D manager failed: {e}"))?;
                }
            }

            let url = HSTRING::from(output.as_os_str());
            let writer = MFCreateSinkWriterFromURL(&url, None, &attrs)
                .map_err(|e| format!("MFCreateSinkWriterFromURL failed: {e}"))?;

            let out_type: IMFMediaType =
                MFCreateMediaType().map_err(|e| format!("MFCreateMediaType out failed: {e}"))?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID major out failed: {e}"))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| format!("SetGUID subtype out failed: {e}"))?;
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, 8_000_000)
                .map_err(|e| format!("SetUINT32 bitrate failed: {e}"))?;
            out_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("SetUINT32 interlace failed: {e}"))?;
            out_type
                .SetUINT32(&MF_MT_MPEG2_PROFILE, H264_PROFILE_MAIN)
                .map_err(|e| format!("SetUINT32 H264 profile failed: {e}"))?;
            let frame_size = ((width as u64) << 32) | (height as u64);
            out_type
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(|e| format!("SetUINT64 frame size out failed: {e}"))?;
            let frame_rate = ((fps as u64) << 32) | 1u64;
            out_type
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(|e| format!("SetUINT64 frame rate out failed: {e}"))?;

            let stream_index = writer
                .AddStream(&out_type)
                .map_err(|e| format!("SinkWriter::AddStream failed: {e}"))?;

            let in_type: IMFMediaType =
                MFCreateMediaType().map_err(|e| format!("MFCreateMediaType in failed: {e}"))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID major in failed: {e}"))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                .map_err(|e| format!("SetGUID subtype in failed: {e}"))?;
            in_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("SetUINT32 interlace in failed: {e}"))?;
            in_type
                .SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)
                .map_err(|e| format!("SetUINT32 independent failed: {e}"))?;
            // Positive stride tells Media Foundation the RGB32 buffer is top-down.
            in_type
                .SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)
                .map_err(|e| format!("SetUINT32 default stride failed: {e}"))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(|e| format!("SetUINT64 frame size in failed: {e}"))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(|e| format!("SetUINT64 frame rate in failed: {e}"))?;

            writer
                .SetInputMediaType(stream_index, &in_type, None)
                .map_err(|e| format!("SetInputMediaType failed: {e}"))?;
            writer
                .BeginWriting()
                .map_err(|e| format!("BeginWriting failed: {e}"))?;

            Ok((writer, stream_index))
        }
    }

    fn write_frame(
        &self,
        bgra: &[u8],
        sample_time_100ns: i64,
        sample_duration_100ns: i64,
    ) -> Result<(), String> {
        let expected = (self.width * self.height * 4) as usize;
        if bgra.len() < expected {
            return Err(format!(
                "frame buffer too small: {} < {}",
                bgra.len(),
                expected
            ));
        }
        unsafe {
            let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(expected as u32)
                .map_err(|e| format!("MFCreateMemoryBuffer failed: {e}"))?;
            let mut dst_ptr = std::ptr::null_mut();
            buffer
                .Lock(&mut dst_ptr, None, None)
                .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), dst_ptr, expected);
            let _ = buffer.Unlock();
            buffer
                .SetCurrentLength(expected as u32)
                .map_err(|e| format!("SetCurrentLength failed: {e}"))?;

            let sample: IMFSample =
                MFCreateSample().map_err(|e| format!("MFCreateSample failed: {e}"))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("IMFSample::AddBuffer failed: {e}"))?;
            sample
                .SetSampleTime(sample_time_100ns)
                .map_err(|e| format!("SetSampleTime failed: {e}"))?;
            sample
                .SetSampleDuration(sample_duration_100ns)
                .map_err(|e| format!("SetSampleDuration failed: {e}"))?;

            self.writer
                .WriteSample(self.stream_index, &sample)
                .map_err(|e| format!("WriteSample failed: {e}"))?;
        }
        Ok(())
    }

    fn finalize(self) -> Result<(), String> {
        unsafe {
            self.writer
                .Finalize()
                .map_err(|e| format!("SinkWriter::Finalize failed: {e}"))?;
        }
        Ok(())
    }
}

impl Drop for MfMp4Writer {
    fn drop(&mut self) {
        if self.mf_started {
            unsafe {
                let _ = MFShutdown();
            }
            self.mf_started = false;
        }
    }
}

/// Arguments for the hidden `dcsctl record-worker` subcommand.
#[derive(Debug, Clone)]
pub struct WorkerArgs {
    pub id: String,
    pub pid: u32,
    pub output: PathBuf,
    pub fps: u32,
    pub max_seconds: u32,
    pub state_dir: PathBuf,
    pub ready_file: PathBuf,
    pub restore: bool,
}

/// Run the recording worker loop until signaled via `Local\dcsctl-record-<id>`,
/// `max_seconds` expires, or the window closes/resizes.
pub fn run_worker(args: &WorkerArgs) -> Result<(), String> {
    let _com = ComGuard::new()?;
    let stop_event = create_stop_event(&args.id)?;
    let result = run_worker_inner(args, stop_event);
    unsafe {
        let _ = CloseHandle(stop_event);
    }
    result
}

fn run_worker_inner(args: &WorkerArgs, stop_event: HANDLE) -> Result<(), String> {
    let hwnd = find_main_window_for_pid(args.pid)?;
    prepare_window(hwnd, false, args.restore)?;
    let foreground = is_window_foreground(hwnd);

    let mut session = WgcSession::start(hwnd)?;
    let first = session.grab_next_frame(None, Duration::from_secs(5))?;
    let orig_w = first.width;
    let orig_h = first.height;
    let (even_w, even_h, mut current_bgra) = crop_bgra_even(&first.bgra, orig_w, orig_h);
    if even_w == 0 || even_h == 0 {
        return Err(format!(
            "window size {orig_w}x{orig_h} is too small to encode"
        ));
    }

    if let Some(parent) = args.output.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }

    let writer = MfMp4Writer::open(
        &args.output,
        even_w,
        even_h,
        args.fps,
        Some(session.d3d11_device()),
    )?;
    let encoder = writer.encoder.clone();

    let step_100ns = 10_000_000i64 / i64::from(args.fps);
    let step_duration = Duration::from_nanos((step_100ns as u64) * 100);
    writer.write_frame(&current_bgra, 0, step_100ns)?;

    let ready = WorkerReady {
        id: args.id.clone(),
        pid: std::process::id(),
        output: args.output.display().to_string(),
        width: even_w,
        height: even_h,
        fps: args.fps,
        encoder: encoder.clone(),
        foreground,
    };
    let ready_json =
        serde_json::to_string(&ready.to_json()).map_err(|e| format!("serialize ready: {e}"))?;
    fs::write(&args.ready_file, ready_json).map_err(|e| format!("cannot write ready file: {e}"))?;

    let mut frames_written: u64 = 1;
    let mut frames_repeated: u64 = 0;
    let mut frames_dropped: u64 = 0;
    let mut note: Option<String> = None;

    let start = Instant::now();
    let max_dur = Duration::from_secs(u64::from(args.max_seconds));
    let mut next_tick = start + step_duration;

    loop {
        if unsafe { WaitForSingleObject(stop_event, 0) } == WAIT_OBJECT_0 {
            break;
        }
        if start.elapsed() >= max_dur {
            note = Some(format!("reached max_seconds ({})", args.max_seconds));
            break;
        }
        if session.is_closed() {
            note = Some("captured window closed".to_owned());
            break;
        }

        let now = Instant::now();
        if now < next_tick {
            let wait_ms = next_tick.saturating_duration_since(now).as_millis().min(50) as u32;
            if unsafe { WaitForSingleObject(stop_event, wait_ms) } == WAIT_OBJECT_0 {
                break;
            }
            continue;
        }

        // Drain queued WGC frames up to this tick.
        let mut got_new = false;
        let mut resized = false;
        match session.try_grab_latest_frame() {
            Ok(Some(frame)) => {
                if frame.resized || frame.width != orig_w || frame.height != orig_h {
                    resized = true;
                } else {
                    let (_, _, cropped) = crop_bgra_even(&frame.bgra, frame.width, frame.height);
                    current_bgra = cropped;
                    got_new = true;
                }
            }
            Ok(None) => {}
            Err(e) => {
                note = Some(e);
                break;
            }
        }
        if resized {
            note = Some("window resized during recording".to_owned());
            break;
        }

        let sample_time = (frames_written as i64) * step_100ns;
        writer.write_frame(&current_bgra, sample_time, step_100ns)?;
        frames_written += 1;
        if !got_new {
            frames_repeated += 1;
        }

        next_tick += step_duration;
        // If we fell behind by more than one frame, catch up the tick clock.
        let after = Instant::now();
        if after > next_tick + step_duration {
            let skipped = (after - next_tick).as_nanos() / step_duration.as_nanos().max(1);
            frames_dropped += skipped as u64;
            next_tick = after;
        }
    }

    session.close();
    writer.finalize()?;

    let size = fs::metadata(&args.output).map(|m| m.len()).unwrap_or(0);
    let duration = (frames_written as f64) / f64::from(args.fps);
    let result = WorkerResult {
        id: args.id.clone(),
        output: args.output.display().to_string(),
        size,
        duration,
        frames_written,
        frames_repeated,
        frames_dropped,
        encoder,
        note,
    };
    fs::create_dir_all(&args.state_dir)
        .map_err(|e| format!("cannot create {}: {e}", args.state_dir.display()))?;
    let result_path = args.state_dir.join(format!("{}.result.json", args.id));
    let body = serde_json::to_string_pretty(&result.to_json())
        .map_err(|e| format!("serialize worker result: {e}"))?;
    fs::write(&result_path, body)
        .map_err(|e| format!("cannot write {}: {e}", result_path.display()))?;
    Ok(())
}

/// Format a `WorkerResult` (or fallback when killed) into the public JSON object.
pub fn result_to_value(res: &WorkerResult, extra: Vec<(String, Value)>) -> Value {
    let mut map = Map::new();
    map.insert("id".to_owned(), json!(res.id));
    map.insert("output".to_owned(), json!(res.output));
    map.insert("size".to_owned(), json!(res.size));
    map.insert(
        "duration".to_owned(),
        json!((res.duration * 1000.0).round() / 1000.0),
    );
    map.insert("frames_written".to_owned(), json!(res.frames_written));
    map.insert("frames_repeated".to_owned(), json!(res.frames_repeated));
    map.insert("encoder".to_owned(), json!(res.encoder));
    if let Some(note) = &res.note {
        map.insert("note".to_owned(), json!(note));
    }
    for (k, v) in extra {
        map.insert(k, v);
    }
    Value::Object(map)
}

/// Inspect an MP4 file with Media Foundation's `IMFSourceReader`, returning
/// `(duration_seconds, video_sample_count)` for verification tests.
pub fn inspect_mp4_with_mf(path: &Path) -> Result<(f64, u64), String> {
    let _com = ComGuard::new()?;
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| format!("MFStartup failed: {e}"))?;
    }
    let res = (|| -> Result<(f64, u64), String> {
        let url = HSTRING::from(path.as_os_str());
        let reader: IMFSourceReader = unsafe { MFCreateSourceReaderFromURL(&url, None) }
            .map_err(|e| format!("MFCreateSourceReaderFromURL failed: {e}"))?;

        let prop = unsafe {
            reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
        }
        .map_err(|e| format!("GetPresentationAttribute(MF_PD_DURATION) failed: {e}"))?;
        let duration_100ns: u64 = u64::try_from(&prop).unwrap_or(0);
        let duration_secs = (duration_100ns as f64) / 10_000_000.0;

        let mut count = 0u64;
        loop {
            let mut flags = 0u32;
            let mut sample: Option<IMFSample> = None;
            unsafe {
                reader.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample),
                )
            }
            .map_err(|e| format!("ReadSample failed: {e}"))?;
            if (flags & (MF_E_END_OF_STREAM.0 as u32)) != 0 || sample.is_none() {
                // Check MF_SOURCE_READERF_ENDOFSTREAM (0x00000002)
                if sample.is_none() {
                    break;
                }
            }
            if sample.is_some() {
                count += 1;
            }
            if (flags & 0x0000_0002) != 0 {
                break;
            }
        }
        Ok((duration_secs, count))
    })();
    unsafe {
        let _ = MFShutdown();
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_even_dimensions_and_crop_bgra() {
        assert_eq!(even_dimensions(1920, 1200), (1920, 1200));
        assert_eq!(even_dimensions(1921, 1201), (1920, 1200));
        assert_eq!(even_dimensions(481, 360), (480, 360));

        // 3x3 BGRA image -> 2x2
        let src: Vec<u8> = (0..(3 * 3 * 4)).map(|i| i as u8).collect();
        let (w, h, cropped) = crop_bgra_even(&src, 3, 3);
        assert_eq!((w, h), (2, 2));
        assert_eq!(cropped.len(), 2 * 2 * 4);
        // Row 0: bytes 0..8; Row 1: bytes 12..20
        assert_eq!(&cropped[0..8], &src[0..8]);
        assert_eq!(&cropped[8..16], &src[12..20]);
    }

    #[test]
    fn test_validate_record_options() {
        let tmp = std::env::temp_dir().join(format!("dcsctl-rec-val-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let bad_ext = tmp.join("clip.avi");
        assert!(validate_record_options(&bad_ext, 30, 60).is_err());

        let existing = tmp.join("exists.mp4");
        fs::write(&existing, b"mp4").unwrap();
        assert_eq!(
            validate_record_options(&existing, 30, 60).unwrap_err(),
            "recording destination already exists"
        );

        let good = tmp.join("ok.MP4");
        assert!(validate_record_options(&good, 0, 60).is_err());
        assert!(validate_record_options(&good, 61, 60).is_err());
        assert!(validate_record_options(&good, 30, 0).is_err());
        assert!(validate_record_options(&good, 30, 3601).is_err());
        assert!(validate_record_options(&good, 30, 3600).is_ok());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_pace_frame_times_repeat_and_drop() {
        // 10 fps => 100 ms per tick; 500 ms => 5 ticks:
        // tick 0 (<=100): 2 arrivals (0, 50) -> 1 written, 1 dropped
        // tick 1 (<=200): 0 arrivals -> 1 written, 1 repeated
        // tick 2 (<=300): 1 arrival (250) -> 1 written
        // tick 3 (<=400): 0 arrivals -> 1 written, 1 repeated
        // tick 4 (<=500): 3 arrivals (410, 450, 490) -> 1 written, 2 dropped
        let summary = pace_frame_times(10, 500, &[0, 50, 250, 410, 450, 490]);
        assert_eq!(summary.frames_written, 5);
        assert_eq!(summary.frames_repeated, 2);
        assert_eq!(summary.frames_dropped, 3);
    }

    #[test]
    fn test_recording_state_create_refuse_and_reclaim() {
        let tmp = std::env::temp_dir().join(format!("dcsctl-rec-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let state = RecordingState {
            id: "rec-1".to_owned(),
            pid: 9999,
            output: "out.mp4".to_owned(),
            started: 100,
            profile: "client".to_owned(),
            fps: 30,
        };
        write_state(&tmp, &state).unwrap();

        // Active PID -> refuses second start.
        let err = acquire_recording_slot(&tmp, &|pid| pid == 9999).unwrap_err();
        assert!(err.contains("already active"), "unexpected err: {err}");

        // Dead PID -> reclaims stale state and returns note.
        let note = acquire_recording_slot(&tmp, &|_| false)
            .unwrap()
            .expect("cleanup note");
        assert!(note.contains("rec-1"), "note: {note}");
        assert!(find_active_state(&tmp, None).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_stop_by_event_vs_timeout_kill() {
        use std::cell::Cell;

        let tmp = std::env::temp_dir().join(format!("dcsctl-rec-stop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Case 1: worker exits cleanly after signal_stop_event
        let state = RecordingState {
            id: "rec-clean".to_owned(),
            pid: 4242,
            output: tmp.join("clean.mp4").display().to_string(),
            started: 100,
            profile: "client".to_owned(),
            fps: 30,
        };
        write_state(&tmp, &state).unwrap();
        let wres = WorkerResult {
            id: "rec-clean".to_owned(),
            output: state.output.clone(),
            size: 1234,
            duration: 2.0,
            frames_written: 60,
            frames_repeated: 10,
            frames_dropped: 0,
            encoder: "software".to_owned(),
            note: None,
        };
        fs::write(
            state_dir(&tmp).join("rec-clean.result.json"),
            serde_json::to_string(&wres.to_json()).unwrap(),
        )
        .unwrap();

        let signaled = Cell::new(false);
        let killed = Cell::new(false);
        let out = stop_recording_with(
            &tmp,
            None,
            &|id| {
                assert_eq!(id, "rec-clean");
                signaled.set(true);
                Ok(())
            },
            &|_| false,
            &|_| {
                killed.set(true);
                Ok(())
            },
            Duration::from_millis(50),
        )
        .unwrap();
        assert!(signaled.get());
        assert!(!killed.get());
        assert_eq!(out["frames_written"], json!(60));
        assert_eq!(out["frames_repeated"], json!(10));
        assert!(find_active_state(&tmp, None).is_err());

        // Case 2: worker stays alive past timeout -> killed with note
        let state2 = RecordingState {
            id: "rec-hung".to_owned(),
            pid: 5252,
            output: tmp.join("hung.mp4").display().to_string(),
            started: 200,
            profile: "client".to_owned(),
            fps: 30,
        };
        write_state(&tmp, &state2).unwrap();
        let killed2 = Cell::new(false);
        let out2 = stop_recording_with(
            &tmp,
            Some("rec-hung"),
            &|_| Ok(()),
            &|_| true,
            &|pid| {
                assert_eq!(pid, 5252);
                killed2.set(true);
                Ok(())
            },
            Duration::from_millis(30),
        )
        .unwrap();
        assert!(killed2.get());
        assert_eq!(out2["killed"], json!(true));
        assert!(out2["note"].as_str().unwrap().contains("likely broken"));

        let _ = fs::remove_dir_all(&tmp);
    }

    /// Spawn a plain Win32 window on its own UI thread painting a changing colour.
    fn spawn_test_window() -> (
        u32,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicU32, Ordering};
        use windows::core::w;
        use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::Graphics::Gdi::{
            BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect,
            UpdateWindow, PAINTSTRUCT,
        };
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
            PostQuitMessage, RegisterClassW, SetTimer, ShowWindow, TranslateMessage, MSG,
            PM_REMOVE, SW_SHOWNOACTIVATE, WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSW,
            WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };

        static COLOR: AtomicU32 = AtomicU32::new(0x0000_00FF);
        const PALETTE: [u32; 4] = [0x0000_00FF, 0x0000_FF00, 0x00FF_0000, 0x0000_FFFF];

        unsafe extern "system" fn wndproc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            match msg {
                WM_TIMER => {
                    static IDX: AtomicU32 = AtomicU32::new(1);
                    let next = IDX.fetch_add(1, Ordering::Relaxed) as usize % PALETTE.len();
                    COLOR.store(PALETTE[next], Ordering::Relaxed);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    LRESULT(0)
                }
                WM_PAINT => {
                    let mut ps = PAINTSTRUCT::default();
                    let hdc = BeginPaint(hwnd, &mut ps);
                    let brush = CreateSolidBrush(COLORREF(COLOR.load(Ordering::Relaxed)));
                    FillRect(hdc, &ps.rcPaint, brush);
                    let _ = DeleteObject(brush.into());
                    let _ = EndPaint(hwnd, &ps);
                    LRESULT(0)
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (quit_tx, quit_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let hinst = unsafe { GetModuleHandleW(None).unwrap() };
            let cls = w!("DcsctlTestWindowClass");
            unsafe {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wndproc),
                    hInstance: hinst.into(),
                    lpszClassName: cls,
                    ..Default::default()
                };
                RegisterClassW(&wc);
            }
            let hwnd = unsafe {
                CreateWindowExW(
                    Default::default(),
                    cls,
                    w!("Dcsctl Test Window"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    120,
                    120,
                    480,
                    360,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap()
            };
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = UpdateWindow(hwnd);
                SetTimer(Some(hwnd), 1, 250, None);
            }
            let _ = ready_tx.send(std::process::id());
            let mut msg = MSG::default();
            loop {
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                if quit_rx.try_recv().is_ok() {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let pid = ready_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(250));
        (pid, quit_tx, handle)
    }

    #[test]
    #[ignore = "requires an active WinSta0\\Default desktop"]
    fn test_wgc_capture_png_on_test_window() {
        let tmp = std::env::temp_dir().join(format!("dcsctl-wgc-png-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let out_png = tmp.join("shot.png");

        let (pid, quit_tx, handle) = spawn_test_window();
        let res = crate::capture::screenshot_wgc(pid, &out_png, false, false);
        let _ = quit_tx.send(());
        let _ = handle.join();

        let (val, _fg) = res.expect("screenshot_wgc");
        assert_eq!(val["method"], json!("wgc"));
        assert!(out_png.is_file());
        assert!(fs::metadata(&out_png).unwrap().len() > 100);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    #[ignore = "requires an active WinSta0\\Default desktop"]
    fn test_wgc_record_2s_mp4_verified_by_mf_source_reader() {
        let tmp = std::env::temp_dir().join(format!("dcsctl-wgc-mp4-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let out_mp4 = tmp.join("clip.mp4");
        let ready_file = tmp.join("ready.json");

        let (pid, quit_tx, win_handle) = spawn_test_window();
        let worker_args = WorkerArgs {
            id: "test-2s".to_owned(),
            pid,
            output: out_mp4.clone(),
            fps: 15,
            max_seconds: 10,
            state_dir: tmp.clone(),
            ready_file: ready_file.clone(),
            restore: false,
        };
        let worker = std::thread::spawn(move || run_worker(&worker_args));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready_file.is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(ready_file.is_file(), "worker did not report ready");
        std::thread::sleep(Duration::from_secs(2));
        signal_stop_event("test-2s").expect("signal stop");
        worker.join().unwrap().expect("worker run");
        let _ = quit_tx.send(());
        let _ = win_handle.join();

        let (duration, frames) = inspect_mp4_with_mf(&out_mp4).expect("inspect_mp4_with_mf");
        assert!(duration >= 1.5, "expected ~2s duration, got {duration}");
        assert!(frames >= 20, "expected >=20 frames at 15fps, got {frames}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_spawn_worker_uses_null_stdio_and_breakaway_with_fallback() {
        let exe = Path::new("dcsctl.exe");
        let args = vec![OsString::from("record-worker"), OsString::from("--id")];

        // 1. Happy path: null stdio and breakaway flag set, no fallback note.
        let mut seen = Vec::new();
        let (res, note) = spawn_worker_with(exe, args.clone(), |spec| {
            seen.push(spec.clone());
            Ok(123u32)
        })
        .unwrap();
        assert_eq!(res, 123);
        assert_eq!(note, None);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].stdio, WorkerStdio::Null);
        assert_eq!(
            seen[0].creation_flags,
            WORKER_BASE_FLAGS | CREATE_BREAKAWAY_FROM_JOB
        );

        // 2. Access denied on breakaway -> retries once without it and adds note.
        let mut seen2 = Vec::new();
        let (res2, note2) = spawn_worker_with(exe, args.clone(), |spec| {
            seen2.push(spec.clone());
            if seen2.len() == 1 {
                Err(std::io::Error::from_raw_os_error(5))
            } else {
                Ok(456u32)
            }
        })
        .unwrap();
        assert_eq!(res2, 456);
        assert!(note2
            .as_deref()
            .is_some_and(|n| n.contains("CREATE_BREAKAWAY_FROM_JOB")));
        assert_eq!(seen2.len(), 2);
        assert_eq!(seen2[0].stdio, WorkerStdio::Null);
        assert_eq!(
            seen2[0].creation_flags,
            WORKER_BASE_FLAGS | CREATE_BREAKAWAY_FROM_JOB
        );
        assert_eq!(seen2[1].stdio, WorkerStdio::Null);
        assert_eq!(seen2[1].creation_flags, WORKER_BASE_FLAGS);

        // 3. Non-access-denied error is not retried.
        let mut calls = 0;
        let err = spawn_worker_with(exe, args, |_| -> std::io::Result<u32> {
            calls += 1;
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing exe",
            ))
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert!(err.contains("cannot start record-worker"));
    }

    #[test]
    #[ignore = "requires an active WinSta0\\Default desktop"]
    fn test_record_start_stdout_reaches_eof_while_worker_runs() {
        use std::io::Read;

        if let Ok(pid_str) = std::env::var("DCSCTL_TEST_RECORD_START_PID") {
            let pid: u32 = pid_str.parse().expect("valid pid");
            let writedir = PathBuf::from(std::env::var_os("DCSCTL_TEST_WRITEDIR").unwrap());
            let output = PathBuf::from(std::env::var_os("DCSCTL_TEST_OUTPUT").unwrap());
            let worker_exe = PathBuf::from(std::env::var_os("DCSCTL_TEST_WORKER_EXE").unwrap());
            let profile = Profile {
                name: "test-eof".to_owned(),
                kind: "client".to_owned(),
                exe: worker_exe.clone(),
                writedir: writedir.display().to_string(),
                writedir_path: writedir,
                host: "127.0.0.1".to_owned(),
                port: 0,
                token: String::new(),
                launch_args: vec![],
            };
            let val = start_recording_with_exe(&profile, pid, &output, 15, 30, false, &worker_exe)
                .expect("start_recording_with_exe");
            println!("{}", serde_json::to_string(&val).unwrap());
            return;
        }

        let current = std::env::current_exe().expect("current_exe");
        let dcsctl_exe = current
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("dcsctl.exe"))
            .filter(|p| p.is_file())
            .expect("dcsctl.exe not found next to test binary; run `cargo test -- --ignored`");

        let tmp = std::env::temp_dir().join(format!("dcsctl-record-eof-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let out_mp4 = tmp.join("clip.mp4");

        let (win_pid, quit_tx, win_handle) = spawn_test_window();

        let mut child = Command::new(&current)
            .args([
                "--exact",
                "record::tests::test_record_start_stdout_reaches_eof_while_worker_runs",
                "--ignored",
                "--nocapture",
            ])
            .env("DCSCTL_TEST_RECORD_START_PID", win_pid.to_string())
            .env("DCSCTL_TEST_WRITEDIR", &tmp)
            .env("DCSCTL_TEST_OUTPUT", &out_mp4)
            .env("DCSCTL_TEST_WORKER_EXE", &dcsctl_exe)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child test");

        let mut stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut buf = String::new();
            let res = stdout.read_to_string(&mut buf);
            let _ = tx.send(res.map(|_| buf));
        });

        let stdout_text = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("parent stdout did not reach EOF within 15s (worker inherited stdout?)")
            .expect("read stdout");
        let _ = reader.join();
        let status = child.wait().expect("wait child");
        assert!(status.success(), "child failed with {status}");

        let json_line = stdout_text
            .lines()
            .find(|l| l.trim_start().starts_with('{'))
            .expect("expected JSON line in child stdout");
        let started: Value = serde_json::from_str(json_line).expect("parse start JSON");
        let worker_pid = started["pid"].as_u64().expect("worker pid") as u32;
        let rec_id = started["id"].as_str().expect("recording id").to_owned();
        assert!(
            is_pid_alive(worker_pid),
            "worker {worker_pid} should still be running after parent stdout EOF"
        );

        let profile = Profile {
            name: "test-eof".to_owned(),
            kind: "client".to_owned(),
            exe: dcsctl_exe,
            writedir: tmp.display().to_string(),
            writedir_path: tmp.clone(),
            host: "127.0.0.1".to_owned(),
            port: 0,
            token: String::new(),
            launch_args: vec![],
        };
        let stopped = SystemRecordBackend
            .stop_recording(&profile, Some(&rec_id))
            .expect("stop_recording");
        assert_eq!(stopped["id"], json!(rec_id));
        assert!(
            !is_pid_alive(worker_pid),
            "worker should have exited after stop"
        );

        let _ = quit_tx.send(());
        let _ = win_handle.join();
        let _ = fs::remove_dir_all(&tmp);
    }
}
