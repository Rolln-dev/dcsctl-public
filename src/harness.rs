//! Host-side test helpers shared by CLI and MCP (Rust port of `dcsctl/harness.py`).
//!
//! Execution context: runs on the host inside `dcsctl`, driven by the CLI and
//! MCP layers while a test drives a live DCS profile. `wait_log` polls a profile
//! log with a bounded deadline; `snapshot`/`restore` keep byte-for-byte backups
//! of `Scripts/Hooks/`, `Config/serverSettings.lua` and `Config/autoexec.cfg`
//! under `<writedir>/.dcsctl-harness/<kind>/`, so an interrupted agent leaves a
//! restorable profile; `hooks_install` writes new files through that snapshot.
//!
//! Side effects: reads `Logs/<file>` until a match or the deadline, and creates,
//! writes and deletes files under the profile writedir - including the whole
//! `.dcsctl-harness/` tree. Nothing here starts, stops or signals a process.
//!
//! `snapshot.json` is interchangeable with Python's: same `json.dumps` writer,
//! same key order, no trailing newline, so a snapshot taken by one
//! implementation restores in the other.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::DecodePaddingMode;
use base64::Engine as _;
use fancy_regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindFirstFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    FILE_ATTRIBUTE_REPARSE_POINT, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_SYMLINK;

use crate::capture::resolve_py;
use crate::config::py_path;
use crate::config::Profile;
use crate::pyfmt;

/// A test helper cannot safely complete its operation.
///
/// Python raises this one type with many free-text messages (bad timeouts, log
/// paths outside `Logs/`, symlinked managed paths, corrupt snapshots, capture
/// failures), so it stays a single string-carrying type: the message text is the
/// contract the CLI and MCP layers report. Failures Python leaves unhandled -
/// `OSError` from a read, write, seek, stat or delete, and an unreadable
/// `snapshot.json` - arrive here too, naming the action and path.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct HarnessError(pub String);

/// Python's `wait_log(..., timeout=45.0)`.
pub const DEFAULT_TIMEOUT: f64 = 45.0;

/// Python's `wait_log(..., file="dcs.log")`.
pub const DEFAULT_FILE: &str = "dcs.log";

/// Python's `wait_log(..., context=2)`.
pub const DEFAULT_CONTEXT: i64 = 2;

/// Python's `wait_log(..., from_end=False)`.
pub const DEFAULT_FROM_END: bool = false;

/// Largest `context` Python accepts (`0 <= context <= 50`).
pub const MAX_CONTEXT: i64 = 50;

/// Bytes read from the log per poll (Python's `stream.read(65536)`).
const READ_BYTES: usize = 65536;

/// Bytes of a partial line kept while waiting for a newline (`pending[-65536:]`).
const PENDING_MAX: usize = 65536;

/// Characters kept per log line (Python's `[:8192]`, which counts characters).
const LINE_MAX_CHARS: usize = 8192;

/// Longest idle sleep between polls (`min(0.1, deadline - now)`).
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Python's `ValueError` text for a path holding a NUL. Win32 calls cut such a
/// path at the NUL, so it must be refused before any of them runs.
const NUL_IN_PATH: &str = "stat: embedded null character in path";

/// The base64 rules of CPython's `binascii.a2b_base64(..., strict_validation=True)`.
///
/// Every character outside the alphabet is rejected and canonical padding is
/// required, while the unused bits of the final quantum are ignored - so
/// trailing bits are allowed here and padding is required.
static B64: LazyLock<GeneralPurpose> = LazyLock::new(|| {
    GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
    )
});

/// Require a finite, positive monotonic wait budget in seconds.
///
/// `timeout` is Python's `timeout` argument; `Err` carries Python's exact text.
pub fn positive_timeout(timeout: f64) -> Result<(), HarnessError> {
    if !timeout.is_finite() || timeout <= 0.0 {
        return Err(HarnessError(
            "timeout must be a finite positive number of seconds".to_owned(),
        ));
    }
    Ok(())
}

/// `ntpath.normcase`: `/` becomes `\`, letters lowercase, trailing separators
/// dropped so a path and its `.`-decorated form compare equal.
fn normcase(path: &Path) -> String {
    let text = path.display().to_string().replace('/', "\\");
    let trimmed = text.trim_end_matches('\\');
    if trimmed.is_empty() {
        text.to_lowercase()
    } else {
        trimmed.to_lowercase()
    }
}

/// `PurePath.__eq__` on Windows: equality that ignores case and `/` vs `\`.
fn same_path(a: &Path, b: &Path) -> bool {
    normcase(a) == normcase(b)
}

/// `Path.is_relative_to` on Windows: the same components ignoring case, with a
/// component boundary so `C:\Logs2` does not fall under `C:\Logs`.
fn is_relative_to(path: &Path, root: &Path) -> bool {
    let path = normcase(path);
    let root = normcase(root);
    path == root || path.starts_with(&format!("{}\\", root.trim_end_matches('\\')))
}

/// Wrap an I/O failure Python leaves unhandled (an `OSError` reaching the CLI)
/// as a `HarnessError` naming the action and path.
fn io_error(action: &str, path: &Path, source: &io::Error) -> HarnessError {
    HarnessError(format!("{action} {}: {source}", path.display()))
}

/// Resolve a relative log name while rejecting escapes from `Logs/`.
///
/// `file` is the name under the profile's `Logs/` directory; the result is the
/// resolved path (Python's `resolve()` semantics: real case, no verbatim
/// prefix), and containment is checked ignoring case.
pub fn log_path(profile: &Profile, file: &str) -> Result<PathBuf, HarnessError> {
    let root = resolve_py(&py_path(profile.writedir_path.join("Logs")));
    let path = resolve_py(&py_path(root.join(file)));
    if same_path(&path, &root) || !is_relative_to(&path, &root) {
        return Err(HarnessError(
            "log file must be inside the profile's Logs directory".to_owned(),
        ));
    }
    Ok(path)
}

/// `(st_dev, st_ino)` and `st_size` of an open file.
///
/// On Windows `st_dev` is the volume serial number and `st_ino` the file index,
/// which is what makes a replaced log detectable; `std` exposes neither, so
/// `GetFileInformationByHandle` is asked directly.
struct LogStat {
    /// `st_dev`: the volume serial number.
    volume_serial: u32,
    /// `st_ino`: `(nFileIndexHigh, nFileIndexLow)`.
    file_index: (u32, u32),
    /// `st_size`.
    size: u64,
}

/// Stat the open log handle, as `os.fstat(stream.fileno())` does.
fn log_stat(file: &File, path: &Path) -> Result<LogStat, HarnessError> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
        return Err(io_error("cannot stat", path, &io::Error::last_os_error()));
    }
    Ok(LogStat {
        volume_serial: info.dwVolumeSerialNumber,
        file_index: (info.nFileIndexHigh, info.nFileIndexLow),
        size: ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64,
    })
}

/// The reparse tag `FindFirstFileW` reports (`dwReserved0`), if the path is a
/// reparse point at all.
fn reparse_tag(path: &Path) -> Option<u32> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    if wide.len() < 2 {
        return None;
    }
    let mut data: WIN32_FIND_DATAW = unsafe { mem::zeroed() };
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    unsafe { FindClose(handle) };
    if data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Some(data.dwReserved0)
    } else {
        None
    }
}

/// `Path.is_symlink()` as Python implements it: true only for
/// `IO_REPARSE_TAG_SYMLINK`. Rust's own check is also true for junctions and
/// other reparse points, which would refuse a profile reached through one.
fn is_symlink_py(path: &Path) -> bool {
    reparse_tag(path).is_some_and(|tag| tag == IO_REPARSE_TAG_SYMLINK)
}

/// Decode one raw log line: UTF-8 with replacement, every trailing `\r`
/// stripped, then the first [`LINE_MAX_CHARS`] characters.
fn decode_line(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.trim_end_matches('\r')
        .chars()
        .take(LINE_MAX_CHARS)
        .collect()
}

/// The `wait_log` result: ordered Python keys, `timed_out` only on the deadline
/// path, `match` null when nothing matched.
fn log_result(
    matched: &Option<String>,
    lines: &[String],
    path: &Path,
    offset: u64,
    deadline_path: bool,
) -> Value {
    let mut object = Map::new();
    object.insert("matched".to_owned(), Value::Bool(matched.is_some()));
    object.insert(
        "match".to_owned(),
        matched.clone().map(Value::String).unwrap_or(Value::Null),
    );
    object.insert(
        "lines".to_owned(),
        Value::Array(lines.iter().cloned().map(Value::String).collect()),
    );
    object.insert("file".to_owned(), Value::String(path.display().to_string()));
    object.insert("offset".to_owned(), Value::from(offset));
    if deadline_path {
        object.insert("timed_out".to_owned(), Value::Bool(matched.is_none()));
    }
    Value::Object(object)
}

/// Wait for a regex match, returning bounded context and the bytes scanned.
///
/// `pattern` is a Python `re` pattern - lookaround and backreferences included,
/// which is why `fancy-regex` is used; `timeout` seconds must be finite and
/// positive; `file` is a name under `Logs/`; `context` is the number of
/// surrounding lines (0..=50); `from_end` ignores the bytes already in the log.
/// Existing lines are searched by default. Partial lines are kept until a
/// newline arrives, and a truncated or replaced log resets the cursor.
/// After-context is collected only while the original timeout remains, so the
/// result returns as soon as it is complete.
///
/// The result is an ordered object: `matched`, `match`, `lines`, `file`,
/// `offset` (every byte read, including bytes past the match), plus `timed_out`
/// when the deadline was reached.
pub fn wait_log(
    profile: &Profile,
    pattern: &str,
    timeout: f64,
    file: &str,
    context: i64,
    from_end: bool,
) -> Result<Value, HarnessError> {
    positive_timeout(timeout)?;
    if !(0..=MAX_CONTEXT).contains(&context) {
        return Err(HarnessError(
            "context must be between 0 and 50 lines".to_owned(),
        ));
    }
    // The detail after `invalid log pattern: ` is fancy-regex's, not `re`'s.
    let regex =
        Regex::new(pattern).map_err(|e| HarnessError(format!("invalid log pattern: {e}")))?;
    let path = log_path(profile, file)?;
    // A huge finite timeout has no `Instant` for it: treat the overflow as no
    // deadline, which is what Python's `time.monotonic() + timeout` effectively is.
    let deadline = Duration::try_from_secs_f64(timeout)
        .ok()
        .and_then(|budget| Instant::now().checked_add(budget));
    let mut offset = if from_end && path.exists() {
        fs::metadata(&path)
            .map_err(|e| io_error("cannot read", &path, &e))?
            .len()
    } else {
        0
    };
    let mut identity: Option<(u32, (u32, u32))> = None;
    let mut pending: Vec<u8> = Vec::new();
    let mut before: VecDeque<String> = VecDeque::new();
    let mut lines: Vec<String> = Vec::new();
    let mut matched: Option<String> = None;
    let mut after: i64 = 0;
    loop {
        let mut chunk: Vec<u8> = Vec::new();
        match File::open(&path) {
            // Only a missing file is an empty read; every other failure surfaces.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error("cannot read", &path, &error)),
            Ok(mut file) => {
                let stat = log_stat(&file, &path)?;
                let current = (stat.volume_serial, stat.file_index);
                if identity.is_some_and(|id| id != current) || stat.size < offset {
                    offset = 0;
                    pending.clear();
                    before.clear();
                }
                identity = Some(current);
                file.seek(SeekFrom::Start(offset))
                    .map_err(|e| io_error("cannot seek", &path, &e))?;
                let mut buffer = vec![0u8; READ_BYTES];
                let read = file
                    .read(&mut buffer)
                    .map_err(|e| io_error("cannot read", &path, &e))?;
                buffer.truncate(read);
                offset += read as u64;
                chunk = buffer;
            }
        }
        if !chunk.is_empty() {
            pending.extend_from_slice(&chunk);
            let mut complete: Vec<Vec<u8>> = pending
                .split(|byte| *byte == b'\n')
                .map(<[u8]>::to_vec)
                .collect();
            pending = complete.pop().unwrap_or_default();
            if pending.len() > PENDING_MAX {
                pending = pending[pending.len() - PENDING_MAX..].to_vec();
            }
            for raw in complete {
                let line = decode_line(&raw);
                if matched.is_none() {
                    let hits = regex
                        .is_match(&line)
                        .map_err(|e| HarnessError(format!("log pattern match failed: {e}")))?;
                    if hits {
                        matched = Some(line.clone());
                        lines = before.iter().cloned().chain(Some(line)).collect();
                    } else if context > 0 {
                        // `deque(maxlen=context)`: a full deque drops the oldest.
                        if before.len() as i64 >= context {
                            before.pop_front();
                        }
                        before.push_back(line);
                    }
                } else {
                    lines.push(line);
                    after += 1;
                }
                if matched.is_some() && after >= context {
                    return Ok(log_result(&matched, &lines, &path, offset, false));
                }
            }
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Ok(log_result(&matched, &lines, &path, offset, true));
        }
        if chunk.is_empty() {
            let remaining = deadline
                .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
                .unwrap_or(POLL_INTERVAL)
                .min(POLL_INTERVAL);
            std::thread::sleep(remaining);
        }
    }
}

/// Reject traversals and symlinks before changing a managed profile file.
///
/// `root` is the profile writedir and `relative` a `/`-separated path inside it.
/// The result keeps Python's `Path` text (`.` segments dropped, `\` separators).
/// Containment and equality ignore case, as Python's do; `path` and every parent
/// are checked for symlinks, skipping only `root`'s own parent, so ancestors
/// above the profile are still checked.
fn safe_path(root: &Path, relative: &str) -> Result<PathBuf, HarnessError> {
    if relative.contains('\0') {
        return Err(HarnessError(NUL_IN_PATH.to_owned()));
    }
    let relative_path = Path::new(relative);
    if relative_path.is_absolute()
        || relative_path
            .components()
            .any(|part| part == Component::ParentDir)
        || relative.contains(':')
    {
        return Err(HarnessError(format!("invalid relative path: {relative}")));
    }
    let path = py_path(root.join(relative));
    if !is_relative_to(&resolve_py(&path), &resolve_py(root)) || same_path(&path, root) {
        return Err(HarnessError(format!("path escapes profile: {relative}")));
    }
    let skipped = root.parent().unwrap_or(root);
    for ancestor in path.ancestors() {
        if same_path(ancestor, skipped) {
            continue;
        }
        if is_symlink_py(ancestor) {
            return Err(HarnessError(format!("symlink in managed path: {relative}")));
        }
    }
    Ok(path)
}

/// Enumerate the snapshot scope, including absent configuration files.
///
/// `kind` is `"missions"` (the two `serverSettings.lua` names) or `"hooks"`
/// (every file under `Scripts/Hooks/` in `rglob` order, then `autoexec.cfg`).
fn managed_files(profile: &Profile, kind: &str) -> Vec<String> {
    if kind == "missions" {
        return vec![
            "Config/serverSettings.lua".to_owned(),
            "Config/serverSettings.lua.dcsctl.bak".to_owned(),
        ];
    }
    let root = &profile.writedir_path;
    let mut paths = rglob(&root.join("Scripts/Hooks"))
        .iter()
        .filter(|path| path.is_file() || is_symlink_py(path))
        .map(|path| relative_posix(root, path))
        .collect::<Vec<_>>();
    paths.push("Config/autoexec.cfg".to_owned());
    paths
}

/// `Path.rglob("*")`: for each directory of a pre-order depth-first walk (the
/// root, then its non-symlink subdirectories), that directory's entries in the
/// order the OS reports them - the same `os.scandir` order Python walks in.
fn rglob(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    rglob_into(root, &mut found);
    found
}

/// Append `dir`'s entries, then recurse into its non-symlink subdirectories.
fn rglob_into(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirectories = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        found.push(path.clone());
        if !is_symlink_py(&path) && path.is_dir() {
            subdirectories.push(path);
        }
    }
    for subdirectory in subdirectories {
        rglob_into(&subdirectory, found);
    }
}

/// `Path.relative_to(root).as_posix()`, ignoring case as Python's Windows
/// comparison does, and keeping the whole path when the prefix does not match.
/// The entry's own case survives, as it does in Python's result.
fn relative_posix(root: &Path, path: &Path) -> String {
    let parts = |path: &Path| -> Vec<String> {
        path.components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    let lowered = |parts: &[String]| -> Vec<String> {
        parts.iter().map(|part| part.to_lowercase()).collect()
    };
    let root_parts = lowered(&parts(root));
    let path_parts = parts(path);
    let start = if lowered(&path_parts).starts_with(&root_parts) {
        root_parts.len()
    } else {
        0
    };
    path_parts[start..].join("/").replace('\\', "/")
}

/// The persistent recovery directory for one transaction scope.
fn snapshot_dir(profile: &Profile, kind: &str) -> Result<PathBuf, HarnessError> {
    safe_path(&profile.writedir_path, &format!(".dcsctl-harness/{kind}"))
}

/// Python's `kind not in {"hooks", "missions"}` guard.
fn check_kind(kind: &str) -> Result<(), HarnessError> {
    if kind != "hooks" && kind != "missions" {
        return Err(HarnessError("unknown snapshot scope".to_owned()));
    }
    Ok(())
}

/// The lower-case hex SHA-256 of `data`, as `hashlib.sha256(...).hexdigest()` gives.
fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Python's type name for a JSON value, for messages shaped like a `TypeError`.
fn py_type_name(value: &Value) -> &'static str {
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

/// Read a file's bytes when it exists (Python's `read_bytes() if exists()`).
fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>, HarnessError> {
    if !path.exists() {
        return Ok(None);
    }
    fs::read(path)
        .map(Some)
        .map_err(|e| io_error("cannot read", path, &e))
}

/// Save original bytes once; never overwrite an active recovery snapshot.
///
/// `kind` is `"hooks"` or `"missions"`. The result is an ordered object:
/// `snapshot` (the recovery directory) and `hashes` (each managed path mapped to
/// its SHA-256, null when the file is absent). `snapshot.json` is written with
/// Python's `json.dumps` formatting so either implementation can read it.
pub fn snapshot(profile: &Profile, kind: &str) -> Result<Value, HarnessError> {
    check_kind(kind)?;
    let directory = snapshot_dir(profile, kind)?;
    if directory.exists() {
        return Err(HarnessError(format!(
            "active {kind} snapshot exists; restore it first"
        )));
    }
    let mut files = Map::new();
    for relative in managed_files(profile, kind) {
        let path = safe_path(&profile.writedir_path, &relative)?;
        let entry = match read_if_exists(&path)? {
            None => Value::Null,
            Some(data) => {
                let mut object = Map::new();
                object.insert("data".to_owned(), Value::String(B64.encode(&data)));
                object.insert("sha256".to_owned(), Value::String(sha256_hex(&data)));
                Value::Object(object)
            }
        };
        files.insert(relative, entry);
    }
    fs::create_dir_all(&directory).map_err(|e| io_error("cannot create", &directory, &e))?;
    let manifest = py_path(directory.join("snapshot.json"));
    if let Err(error) = fs::write(&manifest, pyfmt::dumps(&Value::Object(files.clone()))) {
        // Python's `except BaseException: shutil.rmtree(directory); raise`.
        let _ = fs::remove_dir_all(&directory);
        return Err(io_error("cannot write", &manifest, &error));
    }
    let hashes = files.iter().map(|(name, entry)| {
        (
            name.clone(),
            entry.get("sha256").cloned().unwrap_or(Value::Null),
        )
    });
    Ok(pyfmt::object(vec![
        (
            "snapshot".to_owned(),
            Value::String(directory.display().to_string()),
        ),
        ("hashes".to_owned(), Value::Object(hashes.collect())),
    ]))
}

/// Restore and verify original bytes; retain recovery data on any failure.
///
/// `kind` is `"hooks"` or `"missions"`. Every entry is decoded, path-checked and
/// hash-checked before the first write, so a bad snapshot leaves both the
/// current files and the snapshot alone. Files the snapshot does not mention are
/// deleted, entries stored as null are removed, and each target is read back to
/// verify the bytes. The result is an ordered object: `restored`, `verified`,
/// `files` (the snapshot's keys in snapshot order).
pub fn restore(profile: &Profile, kind: &str) -> Result<Value, HarnessError> {
    check_kind(kind)?;
    let root = profile.writedir_path.clone();
    let directory = snapshot_dir(profile, kind)?;
    let manifest = py_path(directory.join("snapshot.json"));
    if !manifest.is_file() {
        return Err(HarnessError(format!("no {kind} snapshot to restore")));
    }
    // Bad UTF-8 is `invalid snapshot`; a failed read is an `OSError` in Python.
    let text = pyfmt::read_text_py(&manifest).map_err(|e| {
        if e.kind() == io::ErrorKind::InvalidData {
            HarnessError(format!("invalid snapshot: {e}"))
        } else {
            io_error("cannot read", &manifest, &e)
        }
    })?;
    let parsed: Value =
        serde_json::from_str(&text).map_err(|e| HarnessError(format!("invalid snapshot: {e}")))?;
    let missing = || HarnessError("snapshot is missing required configuration entries".to_owned());
    let files = match parsed {
        Value::Object(files) => files,
        _ => return Err(missing()),
    };
    let required: Vec<String> = if kind == "hooks" {
        vec!["Config/autoexec.cfg".to_owned()]
    } else {
        managed_files(profile, "missions")
    };
    if !required
        .iter()
        .all(|name| files.contains_key(name.as_str()))
    {
        return Err(missing());
    }
    let mut decoded: Vec<(String, PathBuf, Option<Vec<u8>>)> = Vec::new();
    for (name, entry) in &files {
        // Python's `resolve()` raises `ValueError` here, before anything is written.
        if name.contains('\0') {
            return Err(HarnessError(format!("invalid snapshot: {NUL_IN_PATH}")));
        }
        let path = safe_path(&root, name)?;
        let allowed = if kind == "missions" {
            managed_files(profile, "missions").contains(name)
        } else {
            name == "Config/autoexec.cfg" || name.starts_with("Scripts/Hooks/")
        };
        if !allowed {
            return Err(HarnessError(format!("unexpected snapshot path: {name}")));
        }
        // A null entry means "the file did not exist"; every other entry needs
        // a base64 `data` string, and its `sha256` is read only when `data` is.
        let data = if entry.is_null() {
            None
        } else {
            let encoded = match entry {
                Value::Object(_) => match entry.get("data") {
                    Some(Value::String(encoded)) => Ok(encoded.as_str()),
                    Some(value) => Err(HarnessError(format!(
                        "invalid snapshot: argument should be a bytes-like object or ASCII string, not '{}'",
                        py_type_name(value)
                    ))),
                    None => Err(HarnessError("invalid snapshot: 'data'".to_owned())),
                },
                Value::String(_) => Err(HarnessError(
                    "invalid snapshot: string indices must be integers, not 'str'".to_owned(),
                )),
                Value::Array(_) => Err(HarnessError(
                    "invalid snapshot: list indices must be integers or slices, not str".to_owned(),
                )),
                other => Err(HarnessError(format!(
                    "invalid snapshot: '{}' object is not subscriptable",
                    py_type_name(other)
                ))),
            }?;
            Some(
                B64.decode(encoded)
                    .map_err(|e| HarnessError(format!("invalid snapshot: {e}")))?,
            )
        };
        if let Some(data) = &data {
            let expected = entry
                .get("sha256")
                .ok_or_else(|| HarnessError("invalid snapshot: 'sha256'".to_owned()))?;
            if expected.as_str() != Some(sha256_hex(data).as_str()) {
                return Err(HarnessError(format!("corrupt snapshot: {name}")));
            }
        }
        decoded.push((name.clone(), path, data));
    }
    // Validate every target before the first write/delete.
    let names: HashSet<&str> = decoded.iter().map(|(name, _, _)| name.as_str()).collect();
    let extras = managed_files(profile, kind)
        .into_iter()
        .filter(|name| !names.contains(name.as_str()))
        .map(|name| safe_path(&root, &name))
        .collect::<Result<Vec<_>, _>>()?;
    for path in extras {
        if path.is_file() {
            fs::remove_file(&path).map_err(|e| io_error("cannot delete", &path, &e))?;
        }
    }
    for (_, path, data) in &decoded {
        match data {
            None => match fs::remove_file(path) {
                Ok(()) => {}
                // Python's `unlink(missing_ok=True)`.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error("cannot delete", path, &error)),
            },
            Some(data) => {
                let parent = path.parent().unwrap_or(path);
                fs::create_dir_all(parent).map_err(|e| io_error("cannot create", parent, &e))?;
                fs::write(path, data).map_err(|e| io_error("cannot write", path, &e))?;
            }
        }
        let written = read_if_exists(path)?;
        if written.as_deref() != data.as_deref() {
            return Err(HarnessError(format!(
                "restore verification failed: {}",
                path.display()
            )));
        }
    }
    fs::remove_dir_all(&directory).map_err(|e| io_error("cannot delete", &directory, &e))?;
    Ok(pyfmt::object(vec![
        ("restored".to_owned(), Value::Bool(true)),
        ("verified".to_owned(), Value::Bool(true)),
        (
            "files".to_owned(),
            Value::Array(
                decoded
                    .iter()
                    .map(|(name, _, _)| Value::String(name.clone()))
                    .collect(),
            ),
        ),
    ]))
}

/// Install source paths into `Hooks/` or `autoexec.cfg` with recovery on failure.
///
/// `files` is the caller's `(destination, source)` order; each destination must
/// be `Config/autoexec.cfg` or under `Scripts/Hooks/`. Two destinations that
/// differ only by case collapse into one entry, as Python's `Path`-keyed dict
/// does: first position, last data. Nothing is snapshotted or written until
/// every destination is accepted and every source reads. The result is the
/// snapshot result plus `installed` (the target paths, in order).
pub fn hooks_install(profile: &Profile, files: &[(String, String)]) -> Result<Value, HarnessError> {
    if files.is_empty() {
        return Err(HarnessError(
            "at least one destination/source pair is required".to_owned(),
        ));
    }
    let mut prepared: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for (destination, source) in files {
        if destination != "Config/autoexec.cfg" && !destination.starts_with("Scripts/Hooks/") {
            return Err(HarnessError(
                "destinations must be under Scripts/Hooks/ or Config/autoexec.cfg".to_owned(),
            ));
        }
        let target = safe_path(&profile.writedir_path, destination)?;
        if target.exists() && !target.is_file() {
            return Err(HarnessError(format!(
                "destination is not a file: {destination}"
            )));
        }
        let source = Path::new(source);
        let data = fs::read(source).map_err(|e| io_error("cannot read", source, &e))?;
        match positions.get(&normcase(&target)).copied() {
            // Same destination twice: first position, last data.
            Some(index) => prepared[index].1 = data,
            None => {
                positions.insert(normcase(&target), prepared.len());
                prepared.push((target, data));
            }
        }
    }
    let mut result = snapshot(profile, "hooks")?;
    for (target, data) in &prepared {
        let parent = target.parent().unwrap_or(target);
        if let Err(error) = fs::create_dir_all(parent) {
            return Err(rollback(
                profile,
                "hooks",
                io_error("cannot create", parent, &error),
            ));
        }
        if let Err(error) = fs::write(target, data) {
            return Err(rollback(
                profile,
                "hooks",
                io_error("cannot write", target, &error),
            ));
        }
    }
    let installed = Value::Array(
        prepared
            .iter()
            .map(|(target, _)| Value::String(target.display().to_string()))
            .collect(),
    );
    if let Some(object) = result.as_object_mut() {
        object.insert("installed".to_owned(), installed);
    }
    Ok(result)
}

/// Undo a partial install. Python calls `restore` inside its
/// `except BaseException` handler, so a failure there replaces the original
/// error; the same happens here.
fn rollback(profile: &Profile, kind: &str, cause: HarnessError) -> HarnessError {
    match restore(profile, kind) {
        Ok(_) => cause,
        Err(error) => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;
    use serde_json::json;
    use std::io::Write;
    use std::process::Command;

    /// A profile whose writedir is `dir`, as `tests/test_harness.py` builds one.
    fn profile_in(dir: &Path) -> Profile {
        Profile {
            name: "test".to_owned(),
            writedir: "test".to_owned(),
            writedir_path: dir.to_path_buf(),
            host: "localhost".to_owned(),
            port: 7790,
            token: String::new(),
            kind: "server".to_owned(),
            exe: PathBuf::from("C:/server/bin/DCS_server.exe"),
            launch_args: Vec::new(),
        }
    }

    /// Write `bytes` at `/`-separated `relative` under `root`, creating parents.
    fn write_at(root: &Path, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("a parent")).expect("create parent");
        fs::write(&path, bytes).expect("write");
        path
    }

    /// The keys of a result object, in order.
    fn keys(result: &Value) -> Vec<&str> {
        result
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect()
    }

    /// `mklink /J`: a directory junction, which is not a symlink. `false` when
    /// the host refused to create it. `cmd` reads a `/` as a switch, so the two
    /// paths are handed over with backslashes only.
    fn junction(from: &Path, to: &Path) -> bool {
        let backslash = |path: &Path| -> String { path.display().to_string().replace('/', "\\") };
        Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(backslash(from))
            .arg(backslash(to))
            .status()
            .is_ok_and(|status| status.success())
    }

    /// A fresh profile root with the `Logs/` layout Python's `setUp` creates,
    /// plus its log path.
    fn fixture() -> (crate::testutil::TempDir, Profile, PathBuf) {
        let tmp = temp_dir("harness");
        let profile = profile_in(&tmp.0);
        fs::create_dir_all(tmp.0.join("Logs")).expect("create Logs");
        let log = tmp.0.join("Logs/dcs.log");
        (tmp, profile, log)
    }

    #[test]
    fn test_existing_match_and_context() {
        let (_tmp, profile, log) = fixture();
        fs::write(&log, b"before\r\nready 42\r\nafter\r\n").expect("write log");
        let result = wait_log(
            &profile,
            r"ready \d+",
            DEFAULT_TIMEOUT,
            DEFAULT_FILE,
            1,
            DEFAULT_FROM_END,
        )
        .expect("match");
        assert_eq!(
            keys(&result),
            ["matched", "match", "lines", "file", "offset"]
        );
        assert_eq!(result["matched"], json!(true));
        assert_eq!(result["match"], json!("ready 42"));
        assert_eq!(result["lines"], json!(["before", "ready 42", "after"]));
        assert_eq!(
            result["file"],
            json!(log_path(&profile, DEFAULT_FILE)
                .expect("log path")
                .display()
                .to_string()),
            "the resolved path, with backslashes"
        );
        assert_eq!(
            result["offset"],
            json!(25),
            "every byte of the log was read"
        );
        assert!(
            result.get("timed_out").is_none(),
            "the match path has no timed_out key"
        );
    }

    #[test]
    fn test_future_partial_line_and_from_end() {
        let (_tmp, profile, log) = fixture();
        fs::write(&log, b"ready old\n").expect("write log");
        let writer = {
            let log = log.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                let mut stream = fs::OpenOptions::new()
                    .append(true)
                    .open(&log)
                    .expect("open for append");
                stream.write_all(b"ready new").expect("write partial");
                stream.flush().expect("flush partial");
                std::thread::sleep(Duration::from_millis(100));
                stream.write_all(b"\n").expect("write newline");
            })
        };
        let result = wait_log(&profile, "ready", 2.0, DEFAULT_FILE, 0, true).expect("match");
        assert_eq!(result["match"], json!("ready new"));
        assert_eq!(result["lines"], json!(["ready new"]), "context 0");
        writer.join().expect("writer thread");
    }

    #[test]
    fn test_timeout_and_validation() {
        let (_tmp, profile, _log) = fixture();
        let result = wait_log(
            &profile,
            "ready",
            0.01,
            DEFAULT_FILE,
            DEFAULT_CONTEXT,
            DEFAULT_FROM_END,
        )
        .expect("no match is a result, not an error");
        assert_eq!(
            keys(&result),
            ["matched", "match", "lines", "file", "offset", "timed_out"]
        );
        assert_eq!(result["matched"], json!(false));
        assert_eq!(result["match"], json!(null), "no match is a null value");
        assert_eq!(result["lines"], json!([]));
        assert_eq!(result["timed_out"], json!(true));

        // Validation order: timeout, context, pattern, path.
        let cases = [
            (
                "ready".to_owned(),
                f64::NAN,
                DEFAULT_FILE.to_owned(),
                DEFAULT_CONTEXT,
                "timeout must be a finite positive number of seconds",
            ),
            (
                "ready".to_owned(),
                0.0,
                DEFAULT_FILE.to_owned(),
                DEFAULT_CONTEXT,
                "timeout must be a finite positive number of seconds",
            ),
            (
                "ready".to_owned(),
                1.0,
                DEFAULT_FILE.to_owned(),
                -1,
                "context must be between 0 and 50 lines",
            ),
            (
                "ready".to_owned(),
                1.0,
                DEFAULT_FILE.to_owned(),
                51,
                "context must be between 0 and 50 lines",
            ),
            (
                "ready".to_owned(),
                1.0,
                "../outside".to_owned(),
                DEFAULT_CONTEXT,
                "log file must be inside the profile's Logs directory",
            ),
            (
                "ready".to_owned(),
                1.0,
                "C:/Windows/x.log".to_owned(),
                DEFAULT_CONTEXT,
                "log file must be inside the profile's Logs directory",
            ),
        ];
        for (pattern, timeout, file, context, expected) in cases {
            let message = wait_log(
                &profile,
                &pattern,
                timeout,
                &file,
                context,
                DEFAULT_FROM_END,
            )
            .expect_err("must reject");
            assert_eq!(message.to_string(), expected, "case {pattern} {file}");
        }
        // A pattern Python's `re` rejects: the prefix is Python's, the detail is
        // fancy-regex's (Python: "unterminated character set at position 0").
        let message = wait_log(
            &profile,
            "[",
            1.0,
            DEFAULT_FILE,
            DEFAULT_CONTEXT,
            DEFAULT_FROM_END,
        )
        .expect_err("must reject");
        assert!(
            message.to_string().starts_with("invalid log pattern: "),
            "{message}"
        );
    }

    #[test]
    fn test_truncated_log_resets_tail() {
        let (_tmp, profile, log) = fixture();
        fs::write(&log, b"old line\n".repeat(100)).expect("write log");
        let writer = {
            let log = log.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                fs::write(&log, b"ready new run\n").expect("replace log");
            })
        };
        let result = wait_log(&profile, "ready", 2.0, DEFAULT_FILE, 0, true).expect("match");
        assert_eq!(result["match"], json!("ready new run"));
        writer.join().expect("writer thread");
    }

    #[test]
    fn test_replaced_same_size_log_resets_tail_by_identity() {
        // The size check alone misses this: the replacement is exactly as large,
        // so only the `(st_dev, st_ino)` pair reports that it is a new file.
        let (_tmp, profile, log) = fixture();
        fs::write(&log, b"old line\n".repeat(100)).expect("write log");
        let writer = {
            let log = log.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                fs::remove_file(&log).expect("delete log");
                let mut replacement = b"ready new run\n".to_vec();
                replacement.extend(std::iter::repeat_n(b'y', 900 - replacement.len()));
                fs::write(&log, replacement).expect("write replacement");
            })
        };
        let result = wait_log(&profile, "ready", 2.0, DEFAULT_FILE, 0, true).expect("match");
        assert_eq!(result["match"], json!("ready new run"));
        assert_eq!(result["lines"], json!(["ready new run"]));
        writer.join().expect("writer thread");
    }

    #[test]
    fn test_wait_log_reads_crlf_lines_and_truncates_at_8192_characters() {
        let (_tmp, profile, log) = fixture();
        // "ready " + padding + "tail" is exactly 8192 characters: the last
        // character kept. One character longer and `tail` is truncated away.
        let long_line = format!("ready {}tail", "x".repeat(8192 - 6 - 4));
        fs::write(
            &log,
            format!("first\r\nsecond\r\n{long_line}\n").into_bytes(),
        )
        .expect("write log");
        let result =
            wait_log(&profile, "tail", 1.0, DEFAULT_FILE, 2, DEFAULT_FROM_END).expect("match");
        let lines = result["lines"].as_array().expect("lines");
        assert_eq!(lines[0], json!("first"), "a trailing \\r is stripped");
        assert_eq!(lines[1], json!("second"));
        let line = lines[2].as_str().expect("a string line");
        assert_eq!(line.chars().count(), 8192, "characters, not bytes");
        assert!(line.starts_with("ready xxx"), "the line keeps its start");
    }

    #[test]
    fn test_wait_log_drops_the_head_of_a_partial_line_beyond_64_kib() {
        // `pending[-65536:]` counts bytes: a partial line longer than the cap
        // loses its head, so a match at the head is never seen. Python
        // truncates the same way.
        let (_tmp, profile, log) = fixture();
        let mut body = b"ready".to_vec();
        body.extend(std::iter::repeat_n(b'x', 100_000 - body.len()));
        fs::write(&log, &body).expect("write partial line");
        let writer = {
            let log = log.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                let mut stream = fs::OpenOptions::new()
                    .append(true)
                    .open(&log)
                    .expect("open for append");
                stream.write_all(b"\n").expect("terminate the line");
            })
        };
        let result = wait_log(&profile, "ready", 0.5, DEFAULT_FILE, 0, DEFAULT_FROM_END)
            .expect("a miss is a result, not an error");
        assert_eq!(result["matched"], json!(false), "the head was dropped");
        assert_eq!(result["timed_out"], json!(true));
        assert_eq!(result["offset"], json!(100_001), "every byte was counted");
        writer.join().expect("writer thread");
    }

    #[test]
    fn test_wait_log_huge_timeout_does_not_panic() {
        // Python accepts any finite timeout; a `Duration` conversion of this one
        // overflows, so it is treated as no deadline at all.
        let (_tmp, profile, log) = fixture();
        fs::write(&log, b"ready now\n").expect("write log");
        let result =
            wait_log(&profile, "ready", 1e300, DEFAULT_FILE, 0, DEFAULT_FROM_END).expect("match");
        assert_eq!(result["match"], json!("ready now"));
    }

    /// `snapshot.json` written by Python's `harness.snapshot` on the fixture
    /// tree in `build_fixture`, captured on this machine (`$env:TEMP`), byte for
    /// byte. It is the interchangeability fixture: Rust must write the same
    /// bytes, and must be able to restore what Python wrote.
    const PY_MANIFEST: &str = r#"{"Scripts/Hooks/A-first.lua": {"data": "Zmlyc3QNCg==", "sha256": "cdbe2f91977a7ed7200542a41072651f70af2673cea4e9a9f68692284c073ed7"}, "Scripts/Hooks/b-second.lua": {"data": "Yg0K", "sha256": "679e273f78fc8f8ba114db23c2dce80cc77c91083939825ca830152f2f080d08"}, "Scripts/Hooks/dcsctl_hook.lua": {"data": "77u/LS0gY2Fmw6kg8J+YgA0K", "sha256": "7ffef81f012989e7a09bb7c62c282886925c816bc4d5804250f6bcd964082715"}, "Scripts/Hooks/zero.lua": {"data": "", "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}, "Scripts/Hooks/junction/j.lua": {"data": "anVuY3Rpb24gZmlsZQ==", "sha256": "ed2e352f594e895677d904656752bbb92a0d175cccc2525328da6a58c9abab54"}, "Scripts/Hooks/nested/leaf2.lua": {"data": "bGVhZjINCg==", "sha256": "e927401ad1ce12f62746bc703d31d68c80688de5bf0bc9c1f9d3a99f95488332"}, "Scripts/Hooks/nested/deep/leaf.lua": {"data": "ZGVlcA==", "sha256": "74611c1d6455b534323a21f8133a6f43dc3a8188e7b946f96dcc28dde932fcb2"}, "Config/autoexec.cfg": {"data": "U2VydmVyDQo=", "sha256": "8877e71ca0704eff1a46776d4d5aac070e79796e289dffada5889450663772ff"}}"#;

    /// The same `snapshot` result from Python, for the same fixture.
    const PY_SNAPSHOT: &str = r#"{"snapshot": "C:\\tests\\dcsctl-fixture\\.dcsctl-harness\\hooks", "hashes": {"Scripts/Hooks/A-first.lua": "cdbe2f91977a7ed7200542a41072651f70af2673cea4e9a9f68692284c073ed7", "Scripts/Hooks/b-second.lua": "679e273f78fc8f8ba114db23c2dce80cc77c91083939825ca830152f2f080d08", "Scripts/Hooks/dcsctl_hook.lua": "7ffef81f012989e7a09bb7c62c282886925c816bc4d5804250f6bcd964082715", "Scripts/Hooks/zero.lua": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", "Scripts/Hooks/junction/j.lua": "ed2e352f594e895677d904656752bbb92a0d175cccc2525328da6a58c9abab54", "Scripts/Hooks/nested/leaf2.lua": "e927401ad1ce12f62746bc703d31d68c80688de5bf0bc9c1f9d3a99f95488332", "Scripts/Hooks/nested/deep/leaf.lua": "74611c1d6455b534323a21f8133a6f43dc3a8188e7b946f96dcc28dde932fcb2", "Config/autoexec.cfg": "8877e71ca0704eff1a46776d4d5aac070e79796e289dffada5889450663772ff"}}"#;

    /// `harness._managed_files(profile, "hooks")` on the same fixture, in Python's
    /// order: the files of `Scripts/Hooks` in OS order, then its subdirectories
    /// depth-first (the junction before `nested`), then `autoexec.cfg`.
    const PY_MANAGED: [&str; 8] = [
        "Scripts/Hooks/A-first.lua",
        "Scripts/Hooks/b-second.lua",
        "Scripts/Hooks/dcsctl_hook.lua",
        "Scripts/Hooks/zero.lua",
        "Scripts/Hooks/junction/j.lua",
        "Scripts/Hooks/nested/leaf2.lua",
        "Scripts/Hooks/nested/deep/leaf.lua",
        "Config/autoexec.cfg",
    ];

    /// The fixture tree Python's snapshot fixture was taken from. False when the
    /// host refused the junction, which changes the enumeration.
    fn build_fixture(root: &Path) -> bool {
        write_at(root, "Config/serverSettings.lua", b"webgui = true\r\n");
        write_at(root, "Config/autoexec.cfg", b"Server\r\n");
        write_at(
            root,
            "Scripts/Hooks/dcsctl_hook.lua",
            "\u{feff}-- caf\u{e9} \u{1F600}\r\n".as_bytes(),
        );
        write_at(root, "Scripts/Hooks/b-second.lua", b"b\r\n");
        write_at(root, "Scripts/Hooks/A-first.lua", b"first\r\n");
        write_at(root, "Scripts/Hooks/zero.lua", b"");
        write_at(root, "Scripts/Hooks/nested/deep/leaf.lua", b"deep");
        write_at(root, "Scripts/Hooks/nested/leaf2.lua", b"leaf2\r\n");
        write_at(root, "Scripts/other.lua", b"not a hook");
        write_at(root, "outside/j.lua", b"junction file");
        fs::create_dir_all(root.join("Scripts/Hooks/emptydir")).expect("create emptydir");
        fs::create_dir_all(root.join("Logs")).expect("create Logs");
        junction(&root.join("Scripts/Hooks/junction"), &root.join("outside"))
    }

    #[test]
    fn test_snapshot_manifest_is_byte_identical_to_pythons() {
        let tmp = temp_dir("harness-manifest");
        let profile = profile_in(&tmp.0);
        if !build_fixture(&tmp.0) {
            eprintln!("skip: the host refused mklink /J");
            return;
        }
        let result = snapshot(&profile, "hooks").expect("snapshot");
        let manifest = tmp.0.join(".dcsctl-harness/hooks/snapshot.json");
        let written = fs::read(&manifest).expect("read manifest");
        assert_eq!(written, PY_MANIFEST.as_bytes(), "manifest bytes");
        assert!(
            !written.ends_with(b"\n"),
            "Python's write_text adds no trailing newline"
        );
        // The result text is Python's with the fixture root swapped for this one.
        let root_json = tmp.0.display().to_string().replace('\\', "\\\\");
        let py_root_json = r"C:\tests\dcsctl-fixture".replace('\\', "\\\\");
        assert_eq!(
            pyfmt::dumps(&result),
            PY_SNAPSHOT.replace(&py_root_json, &root_json),
            "snapshot result text"
        );
        assert_eq!(
            fs::read(tmp.0.join("Scripts/Hooks/dcsctl_hook.lua")).expect("read hook"),
            "\u{feff}-- caf\u{e9} \u{1F600}\r\n".as_bytes(),
            "a BOM and non-ASCII survive as bytes"
        );
    }

    #[test]
    fn test_python_snapshot_restores_in_rust() {
        let tmp = temp_dir("harness-xrestore");
        let profile = profile_in(&tmp.0);
        build_fixture(&tmp.0);
        // The manifest Python wrote, with the current files moved off the record.
        let directory = tmp.0.join(".dcsctl-harness/hooks");
        fs::create_dir_all(&directory).expect("create snapshot dir");
        fs::write(directory.join("snapshot.json"), PY_MANIFEST).expect("write manifest");
        fs::write(tmp.0.join("Scripts/Hooks/dcsctl_hook.lua"), b"changed").expect("clobber");
        fs::remove_file(tmp.0.join("Config/autoexec.cfg")).expect("delete autoexec");
        write_at(
            &tmp.0,
            "Scripts/Hooks/extra.lua",
            b"unmanaged by the snapshot",
        );

        let result = restore(&profile, "hooks").expect("restore");
        assert_eq!(keys(&result), ["restored", "verified", "files"]);
        assert_eq!(result["restored"], json!(true));
        assert_eq!(result["verified"], json!(true));
        assert_eq!(result["files"], json!(PY_MANAGED), "snapshot key order");
        assert_eq!(
            fs::read(tmp.0.join("Scripts/Hooks/dcsctl_hook.lua")).expect("read hook"),
            "\u{feff}-- caf\u{e9} \u{1F600}\r\n".as_bytes()
        );
        assert_eq!(
            fs::read(tmp.0.join("Scripts/Hooks/zero.lua")).expect("read zero"),
            b"",
            "an empty file is restored as an empty file"
        );
        assert_eq!(
            fs::read(tmp.0.join("Scripts/Hooks/nested/deep/leaf.lua")).expect("read leaf"),
            b"deep",
            "a deep path is created"
        );
        assert_eq!(
            fs::read(tmp.0.join("Config/autoexec.cfg")).expect("read autoexec"),
            b"Server\r\n",
            "an absent file is written back"
        );
        assert_eq!(
            fs::read(tmp.0.join("Scripts/Hooks/junction/j.lua")).expect("read junction file"),
            b"junction file"
        );
        assert!(
            !tmp.0.join("Scripts/Hooks/extra.lua").exists(),
            "a managed file the snapshot does not mention is deleted"
        );
        assert!(!directory.exists(), "the recovery directory is consumed");
        assert!(
            tmp.0.join("Scripts/other.lua").exists(),
            "nothing outside the scope is touched"
        );
    }

    #[test]
    fn test_managed_files_matches_python_enumeration() {
        let tmp = temp_dir("harness-managed");
        let profile = profile_in(&tmp.0);
        if !build_fixture(&tmp.0) {
            eprintln!("skip: the host refused mklink /J");
            return;
        }
        assert_eq!(managed_files(&profile, "hooks"), PY_MANAGED);
        assert_eq!(
            managed_files(&profile, "missions"),
            [
                "Config/serverSettings.lua",
                "Config/serverSettings.lua.dcsctl.bak"
            ]
        );
        // An absent Hooks directory enumerates as only autoexec.cfg, as Python's
        // empty `rglob` does.
        let empty = temp_dir("harness-managed-empty");
        assert_eq!(
            managed_files(&profile_in(&empty.0), "hooks"),
            ["Config/autoexec.cfg"]
        );
    }

    #[test]
    fn test_hook_restore_original_bytes_and_absence() {
        let tmp = temp_dir("harness-install");
        let profile = profile_in(&tmp.0);
        let original = b"\xef\xbb\xbf-- original\r\n".to_vec();
        write_at(&tmp.0, "Scripts/Hooks/original.lua", &original);
        let source = tmp.0.join("source.lua");
        fs::write(&source, b"replacement").expect("write source");
        let source = source.display().to_string();
        let installed = hooks_install(
            &profile,
            &[
                ("Scripts/Hooks/original.lua".to_owned(), source.clone()),
                ("Scripts/Hooks/new.lua".to_owned(), source.clone()),
                ("Config/autoexec.cfg".to_owned(), source),
            ],
        )
        .expect("install");
        assert_eq!(keys(&installed), ["snapshot", "hashes", "installed"]);
        assert_eq!(
            installed["installed"].as_array().expect("installed").len(),
            3
        );
        assert_eq!(
            fs::read(tmp.0.join("Scripts/Hooks/original.lua")).expect("read installed"),
            b"replacement"
        );
        assert_eq!(
            fs::read(tmp.0.join("Config/autoexec.cfg")).expect("read autoexec"),
            b"replacement"
        );

        let message = hooks_install(
            &profile,
            &[(
                "Scripts/Hooks/new.lua".to_owned(),
                tmp.0.join("source.lua").display().to_string(),
            )],
        )
        .expect_err("a second install must refuse the active snapshot");
        assert_eq!(
            message.to_string(),
            "active hooks snapshot exists; restore it first"
        );

        let result = restore(&profile, "hooks").expect("restore");
        assert_eq!(result["verified"], json!(true));
        assert_eq!(
            fs::read(tmp.0.join("Scripts/Hooks/original.lua")).expect("read restored"),
            original
        );
        assert!(
            !tmp.0.join("Scripts/Hooks/new.lua").exists(),
            "absent before"
        );
        assert!(!tmp.0.join("Config/autoexec.cfg").exists(), "absent before");
    }

    #[test]
    fn test_decode_line_replaces_bad_utf8_like_python() {
        // Expected text from `bytes.decode("utf-8", errors="replace")`.
        let cases: [(&[u8], &str); 7] = [
            (b"\xe2\x82", "\u{fffd}"),
            (b"\xe2\x82x", "\u{fffd}x"),
            (b"\xf0\x9f\x98", "\u{fffd}"),
            (b"\xed\xa0\x80", "\u{fffd}\u{fffd}\u{fffd}"),
            (b"\xc0\xaf", "\u{fffd}\u{fffd}"),
            (b"\xff\xfe", "\u{fffd}\u{fffd}"),
            (b"a\xf4\x90\x80\x80b", "a\u{fffd}\u{fffd}\u{fffd}\u{fffd}b"),
        ];
        for (raw, expected) in cases {
            assert_eq!(decode_line(raw), expected, "{raw:02x?}");
        }
    }

    #[test]
    fn test_nul_in_snapshot_name_fails_before_any_write() {
        let tmp = temp_dir("harness-nul");
        let profile = profile_in(&tmp.0);
        let config = tmp.0.join("Config");
        fs::create_dir_all(&config).expect("config dir");
        let current = config.join("autoexec.cfg");
        fs::write(&current, b"current").expect("current file");
        let directory = tmp.0.join(".dcsctl-harness/hooks");
        fs::create_dir_all(&directory).expect("snapshot dir");
        let manifest = directory.join("snapshot.json");
        let text = r#"{"Config/autoexec.cfg": null, "Scripts/Hooks/a\u0000b.lua": null}"#;
        fs::write(&manifest, text).expect("manifest");

        let error = restore(&profile, "hooks").expect_err("a NUL name is refused");

        assert_eq!(
            error.0,
            "invalid snapshot: stat: embedded null character in path"
        );
        assert_eq!(fs::read(&current).expect("current"), b"current");
        assert!(manifest.is_file(), "the snapshot stays for recovery");
        let error = hooks_install(&profile, &[("Scripts/Hooks/a\0b.lua".into(), "x".into())])
            .expect_err("a NUL destination is refused");
        assert_eq!(error.0, "stat: embedded null character in path");
    }

    #[test]
    fn test_invalid_destination_never_snapshots_or_writes() {
        let tmp = temp_dir("harness-badinstall");
        let profile = profile_in(&tmp.0);
        let source = tmp.0.join("source");
        fs::write(&source, b"test").expect("write source");
        let source = source.display().to_string();
        for destination in ["Config/other.cfg", "Scripts/Hooks/../../outside.lua"] {
            let message = hooks_install(&profile, &[(destination.to_owned(), source.clone())])
                .expect_err("must reject");
            assert!(
                message
                    .to_string()
                    .starts_with("destinations must be under")
                    || message.to_string().starts_with("invalid relative path: "),
                "{message}"
            );
        }
        assert!(!tmp.0.join(".dcsctl-harness").exists(), "no snapshot taken");
        assert!(!tmp.0.join("outside.lua").exists(), "nothing was written");
        // The other ways into `hooks_install`'s front door.
        assert_eq!(
            hooks_install(&profile, &[])
                .expect_err("no pairs")
                .to_string(),
            "at least one destination/source pair is required"
        );
        let message = hooks_install(
            &profile,
            &[(
                "Scripts/Hooks/missing.lua".to_owned(),
                tmp.0.join("absent-source.lua").display().to_string(),
            )],
        )
        .expect_err("a missing source is an error");
        let text = message.to_string();
        assert!(
            text.starts_with("cannot read ") && text.contains("absent-source.lua"),
            "{message}"
        );
        fs::create_dir_all(tmp.0.join("Scripts/Hooks/adir")).expect("create dir");
        assert_eq!(
            hooks_install(
                &profile,
                &[(
                    "Scripts/Hooks/adir".to_owned(),
                    tmp.0.join("source").display().to_string(),
                )],
            )
            .expect_err("a directory is not a destination")
            .to_string(),
            "destination is not a file: Scripts/Hooks/adir"
        );
        assert!(!tmp.0.join(".dcsctl-harness").exists(), "still no snapshot");
    }

    #[test]
    fn test_corrupt_snapshot_keeps_recovery_and_current_files() {
        let tmp = temp_dir("harness-corrupt");
        let profile = profile_in(&tmp.0);
        let autoexec = write_at(&tmp.0, "Config/autoexec.cfg", b"original");
        snapshot(&profile, "hooks").expect("snapshot");
        let manifest = tmp.0.join(".dcsctl-harness/hooks/snapshot.json");
        let text = fs::read_to_string(&manifest).expect("read manifest");
        fs::write(&manifest, text.replace("b3JpZ2luYWw=", "Y2hhbmdlZA=="))
            .expect("clobber manifest");
        fs::write(&autoexec, b"current").expect("clobber autoexec");

        let message = restore(&profile, "hooks").expect_err("must reject");
        assert_eq!(message.to_string(), "corrupt snapshot: Config/autoexec.cfg");
        assert_eq!(fs::read(&autoexec).expect("read autoexec"), b"current");
        assert!(manifest.is_file(), "the snapshot is kept for recovery");
    }

    #[test]
    fn test_restore_rejects_invalid_entries_and_leaves_everything_alone() {
        let tmp = temp_dir("harness-invalid");
        let profile = profile_in(&tmp.0);
        let autoexec = write_at(&tmp.0, "Config/autoexec.cfg", b"original");
        snapshot(&profile, "hooks").expect("snapshot");
        let manifest = tmp.0.join(".dcsctl-harness/hooks/snapshot.json");
        fs::write(&autoexec, b"current").expect("clobber autoexec");

        // Python's wording, from the `except (ValueError, KeyError, TypeError,
        // AttributeError)` handler and the guards inside the `try`.
        let cases = [
            ("[]", "snapshot is missing required configuration entries"),
            (
                r#"{"Scripts/Hooks/a.lua": null}"#,
                "snapshot is missing required configuration entries",
            ),
            (r#"{"Config/autoexec.cfg": {}}"#, "invalid snapshot: 'data'"),
            (
                r#"{"Config/autoexec.cfg": 5}"#,
                "invalid snapshot: 'int' object is not subscriptable",
            ),
            (
                r#"{"Config/autoexec.cfg": 5.5}"#,
                "invalid snapshot: 'float' object is not subscriptable",
            ),
            (
                r#"{"Config/autoexec.cfg": []}"#,
                "invalid snapshot: list indices must be integers or slices, not str",
            ),
            (
                r#"{"Config/autoexec.cfg": "text"}"#,
                "invalid snapshot: string indices must be integers, not 'str'",
            ),
            (
                r#"{"Config/autoexec.cfg": {"data": null, "sha256": "x"}}"#,
                "invalid snapshot: argument should be a bytes-like object or ASCII string, not 'NoneType'",
            ),
            (
                r#"{"Config/autoexec.cfg": {"data": ""}}"#,
                "invalid snapshot: 'sha256'",
            ),
            (
                r#"{"Config/autoexec.cfg": {"data": "not base64!", "sha256": "x"}}"#,
                "invalid snapshot: ",
            ),
            (
                r#"{"Config/autoexec.cfg": {"data": "noQ=", "sha256": "deadbeef"}}"#,
                "corrupt snapshot: Config/autoexec.cfg",
            ),
            (
                r#"{"Config/other.cfg": null, "Config/autoexec.cfg": null}"#,
                "unexpected snapshot path: Config/other.cfg",
            ),
            (
                r#"{"../evil": null, "Config/autoexec.cfg": null}"#,
                "invalid relative path: ../evil",
            ),
            ("{", "invalid snapshot:"),
        ];
        for (manifest_text, expected) in cases {
            fs::write(&manifest, manifest_text).expect("write manifest");
            let message = restore(&profile, "hooks").expect_err("must reject");
            assert!(
                message.to_string().starts_with(expected),
                "{manifest_text} -> {message}"
            );
            assert_eq!(
                fs::read(&autoexec).expect("read autoexec"),
                b"current",
                "{manifest_text} left the current file alone"
            );
            assert!(manifest.is_file(), "{manifest_text} kept the snapshot");
        }
    }

    #[test]
    fn test_snapshot_and_restore_argument_errors() {
        let tmp = temp_dir("harness-args");
        let profile = profile_in(&tmp.0);
        assert_eq!(
            snapshot(&profile, "other")
                .expect_err("unknown scope")
                .to_string(),
            "unknown snapshot scope"
        );
        assert_eq!(
            restore(&profile, "other")
                .expect_err("unknown scope")
                .to_string(),
            "unknown snapshot scope"
        );
        assert_eq!(
            restore(&profile, "hooks")
                .expect_err("nothing to restore")
                .to_string(),
            "no hooks snapshot to restore"
        );
        snapshot(&profile, "missions").expect("missions snapshot");
        assert_eq!(
            snapshot(&profile, "missions")
                .expect_err("already active")
                .to_string(),
            "active missions snapshot exists; restore it first"
        );
        let restored = restore(&profile, "missions").expect("restore missions");
        assert_eq!(
            restored["files"],
            json!([
                "Config/serverSettings.lua",
                "Config/serverSettings.lua.dcsctl.bak"
            ])
        );
        assert_eq!(
            restore(&profile, "missions")
                .expect_err("consumed")
                .to_string(),
            "no missions snapshot to restore"
        );
    }

    #[test]
    fn test_hooks_install_collapses_destinations_that_differ_only_by_case() {
        let tmp = temp_dir("harness-case");
        let profile = profile_in(&tmp.0);
        let first = write_at(&tmp.0, "first.lua", b"first");
        let last = write_at(&tmp.0, "last.lua", b"last");
        let result = hooks_install(
            &profile,
            &[
                (
                    "Scripts/Hooks/One.lua".to_owned(),
                    first.display().to_string(),
                ),
                (
                    "Scripts/Hooks/ONE.LUA".to_owned(),
                    last.display().to_string(),
                ),
            ],
        )
        .expect("install");
        let installed = result["installed"].as_array().expect("installed");
        assert_eq!(installed.len(), 1, "one destination, as Python's dict");
        let expected = tmp.0.join("Scripts").join("Hooks").join("One.lua");
        assert_eq!(
            installed[0].as_str().expect("a path"),
            expected.display().to_string(),
            "the first destination's text, with backslashes"
        );
        assert_eq!(
            fs::read(tmp.0.join("Scripts/Hooks/One.lua")).expect("read installed"),
            b"last",
            "the last data wins"
        );
        restore(&profile, "hooks").expect("restore");
        assert!(!tmp.0.join("Scripts/Hooks/One.lua").exists());
    }

    #[test]
    fn test_path_helpers_ignore_case_like_python() {
        assert!(same_path(
            Path::new(r"C:\W\DCS.Test"),
            Path::new("c:/w/dcs.test")
        ));
        assert!(is_relative_to(
            Path::new(r"C:\W\Logs\Dcs.LOG"),
            Path::new(r"c:\w\logs")
        ));
        assert!(is_relative_to(
            Path::new(r"C:\W\Logs"),
            Path::new(r"C:\W\Logs\")
        ));
        assert!(is_relative_to(
            Path::new(r"C:\W\Logs\a.log"),
            Path::new(r"C:\")
        ));
        assert!(
            !is_relative_to(Path::new(r"C:\W\Logs2\dcs.log"), Path::new(r"C:\W\Logs")),
            "a component boundary is required"
        );

        let tmp = temp_dir("harness-logcase");
        let profile = profile_in(&tmp.0);
        write_at(&tmp.0, "Logs/dcs.log", b"ready here\n");
        // The name arrives in a different case than the file on disk, and
        // `resolve()` reports the real case of a file that exists, as Python's
        // `Path.resolve()` does.
        assert!(log_path(&profile, "DCS.LOG")
            .expect("accepted")
            .display()
            .to_string()
            .ends_with(r"Logs\dcs.log"));
        // A name with no file behind it keeps the case it arrived with.
        assert!(log_path(&profile, "GHOST.LOG")
            .expect("accepted")
            .display()
            .to_string()
            .ends_with(r"Logs\GHOST.LOG"));
        let result =
            wait_log(&profile, "ready", 1.0, "DCS.LOG", 0, DEFAULT_FROM_END).expect("match");
        assert_eq!(result["match"], json!("ready here"), "the OS opens it");
        assert!(result["file"]
            .as_str()
            .expect("a path")
            .ends_with(r"Logs\dcs.log"));
        assert_eq!(
            log_path(&profile, ".")
                .expect_err("the Logs directory is not a file")
                .to_string(),
            "log file must be inside the profile's Logs directory"
        );
    }

    #[test]
    fn test_symlink_rule_ignores_junctions_and_refuses_symlinks() {
        let tmp = temp_dir("harness-links");
        let target = tmp.0.join("target");
        write_at(&tmp.0, "target/inside.txt", b"inside");
        let made = junction(&tmp.0.join("junction"), &target);
        assert!(made, "mklink /J must work for this check");
        assert!(
            !is_symlink_py(&tmp.0.join("junction")),
            "a junction is not a symlink"
        );
        assert!(!is_symlink_py(&target), "an ordinary directory is not");
        assert!(!is_symlink_py(&tmp.0.join("target/inside.txt")));
        assert!(!is_symlink_py(&tmp.0.join("absent")));

        let link = tmp.0.join("link");
        let symlinked =
            std::os::windows::fs::symlink_file(target.join("inside.txt"), &link).is_ok();
        if symlinked {
            assert!(is_symlink_py(&link), "a real symlink is a symlink");
        } else {
            eprintln!("skip: the host refused to create a symlink");
        }

        // A junction anywhere in the profile path is accepted, as Python accepts it.
        let root = tmp.0.join("junction/profile");
        fs::create_dir_all(&root).expect("create profile");
        let profile = profile_in(&root);
        snapshot(&profile, "hooks").expect("snapshot through a junction");
        restore(&profile, "hooks").expect("restore through a junction");

        if symlinked {
            fs::create_dir_all(tmp.0.join("link-parent")).expect("create under");
            assert!(
                safe_path(&tmp.0.join("link-parent"), "Config/autoexec.cfg").is_ok(),
                "the profile's own parent is skipped"
            );
            let ancestor_link = tmp.0.join("ancestor-link");
            std::os::windows::fs::symlink_dir(&target, &ancestor_link)
                .expect("create directory symlink above the profile");
            let above_parent = ancestor_link.join("profile/sub");
            fs::create_dir_all(&above_parent).expect("create above parent");
            assert_eq!(
                safe_path(&above_parent, "Config/autoexec.cfg")
                    .expect_err("an ancestor above the parent is checked")
                    .to_string(),
                "symlink in managed path: Config/autoexec.cfg"
            );
        }
    }

    #[test]
    fn test_base64_matches_python_validate_true() {
        // Outcomes recorded from Python's `base64.b64decode(text, validate=True)`:
        // `Some(hex)` is the decoded bytes, `None` is a rejection.
        const CASES: [(&str, Option<&str>); 20] = [
            ("U2VydmVyDQo=", Some("5365727665720d0a")),
            ("Y2hhbmdlZA", None),
            ("Y2hhbmdlZ", None),
            ("ab==", Some("69")),
            ("aGVsbG8=", Some("68656c6c6f")),
            ("aGVsbG8", None),
            ("aGVs bG8=", None),
            ("aGVsbG8=\n", None),
            ("a+/=", Some("6bef")),
            ("aGVsbG8=!", None),
            ("AA==AA==", None),
            ("///", None),
            ("", Some("")),
            ("=", None),
            ("A", None),
            ("AB", None),
            ("A==", None),
            ("ABCD", Some("001083")),
            ("AAAAAA==", Some("00000000")),
            ("+/+/+/+/", Some("fbffbffbffbf")),
        ];
        let hex =
            |bytes: &[u8]| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
        for (text, expected) in CASES {
            let decoded = B64.decode(text).map(|bytes| hex(&bytes));
            match expected {
                Some(want) => assert_eq!(decoded.ok().as_deref(), Some(want), "{text}"),
                None => assert!(decoded.is_err(), "{text} must be rejected"),
            }
        }
        // The one form CPython's `binascii` accepts and the crate does not: a lone
        // `=` after a complete quantum. Python decodes "ABCD=" as "ABCD" does.
        assert!(
            B64.decode("ABCD=").is_err(),
            "Rust is stricter on trailing padding"
        );
    }
}
