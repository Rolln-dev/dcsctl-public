//! OS-level lifecycle for DCS client and server processes (Rust port of
//! `dcsctl/process.py`).
//!
//! Runs on the Windows host: discovery shells out to `powershell` (a CIM query
//! over the running `DCS_server.exe` / `DCS.exe` processes), termination
//! shells out to `taskkill`, and launching goes through
//! `std::process::Command` with Windows creation flags. Cold start / stop /
//! status live here because no in-DCS hook can boot the server. Discovery
//! extracts each process's `-w <writedir>` from its command line to tell
//! which profile a running instance belongs to.
//!
//! Side effects: this module starts and terminates host processes; `start`
//! launches DCS. Production code goes through [`SystemHost`]; tests script
//! host interaction through the [`Host`] trait. Documented deviations from
//! Python: [`parse_processes`] returns a [`ProcessError`] for JSON `json.loads`
//! would have raised on; subprocess output is decoded with
//! `String::from_utf8_lossy` (Python uses the locale codec); a second
//! `start` spawn failure becomes a [`ProcessError`] (Python lets the
//! `OSError` escape); writedir comparison uses `to_lowercase` where Python
//! uses `casefold`/`lower`.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use thiserror::Error;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::config::{Config, Profile};

/// The new process is attached to no console (`winbase.h`).
pub const DETACHED_PROCESS: u32 = 0x0000_0008;
/// The new process starts a new process group, so Ctrl+C is not inherited.
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// Escape the parent's job object so the server outlives this CLI; the
/// launcher's job may forbid it, which is why [`start`] retries without it.
pub const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
/// Launch at high priority (applied when `config.high_priority` is set).
pub const HIGH_PRIORITY_CLASS: u32 = 0x0000_0080;

/// The first `-w <writedir>` on a command line, quoted or bare
/// (Python's `_WRITEDIR_RE`).
static WRITEDIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)-w\s+"([^"]+)"|-w\s+(\S+)"#).expect("writedir regex compiles")
});

/// A running DCS process discovered on the host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerProcess {
    /// OS process id.
    pub pid: u32,
    /// Writedir parsed from the command line's `-w`; a client with no `-w`
    /// defaults to `"DCS"`, and `None` means no writedir was identifiable.
    pub writedir: Option<String>,
    /// Full command line as reported by the OS.
    pub cmdline: String,
    /// `"server"` (`DCS_server.exe`) or `"client"` (`DCS.exe`).
    pub kind: String,
    /// Executable path as reported by the OS; empty when the OS did not
    /// report one (e.g. access denied).
    pub exe: String,
}

/// Process discovery, launch, or termination cannot complete.
///
/// Python raises this one type with many free-text messages (ambiguous
/// targets, unreadable executable paths, `powershell`/`taskkill` failures),
/// so it stays a single string-carrying type: the message text is the
/// contract the CLI and MCP layers report.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct ProcessError(pub String);

/// Boundary to the host OS: process listing, spawning, and termination.
///
/// Production code uses [`SystemHost`]; tests script this trait in place of
/// Python's `unittest.mock.patch` of `_powershell`, `list_processes`, and
/// `subprocess.Popen`.
pub trait Host {
    /// Raw JSON text from the PowerShell CIM query, already stripped.
    fn list_processes(&self) -> Result<String, ProcessError>;

    /// Launch `program` with `args` (the args exclude the program itself) in
    /// `cwd` and these Windows creation flags; return the new pid.
    ///
    /// Fails with an [`std::io::Error`] when the spawn fails, mirroring the
    /// `OSError` Python's `Popen` raises.
    fn spawn(
        &self,
        program: &Path,
        args: &[String],
        cwd: &Path,
        creation_flags: u32,
    ) -> std::io::Result<u32>;

    /// Terminate `pid` (with its children) via `taskkill /T`, adding `/F`
    /// when `force`.
    fn kill(&self, pid: u32, force: bool) -> Result<(), ProcessError>;

    /// Whether `pid` names a process that is still running.
    ///
    /// `trial` uses this to reclaim a lock whose owner died. The default is
    /// the real [`pid_alive`], so a test host that never sees the caller's own
    /// pid reports every lock owner as gone.
    fn pid_alive(&self, pid: u32) -> bool {
        pid_alive(pid)
    }
}

/// Whether a process id names a running process on this host.
///
/// Opens the process for limited queries only: a live pid answers, an exited
/// pid is refused, and a pid owned by another user answers as alive (its query
/// is refused with `ERROR_ACCESS_DENIED`, which means the process exists).
/// Non-Windows hosts report `true`, so a lock is never reclaimed there.
#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    /// `STILL_ACTIVE`, the exit code a running process reports: not re-exported
    /// by `windows-sys` 0.61, so named here.
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: the handle is opened read-only for one pid and closed on every
    // path; a null handle is the documented failure return.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code = 0u32;
        let live = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE;
        CloseHandle(handle);
        live
    }
}

/// [`pid_alive`] off Windows: no way to tell, so a lock owner is assumed live.
#[cfg(not(windows))]
pub fn pid_alive(_pid: u32) -> bool {
    true
}

/// The real [`Host`]: lists processes by shelling out to `powershell`,
/// spawns with [`std::process::Command`] plus Windows creation flags, and
/// kills via `taskkill`. Output is decoded with `String::from_utf8_lossy`
/// (Python decodes with the locale codec; documented deviation).
pub struct SystemHost;

/// The PowerShell CIM query enumerating DCS servers and clients as
/// compressed JSON rows (Python `list_processes`' script, verbatim).
const CIM_QUERY: &str = "Get-CimInstance Win32_Process -Filter \"Name='DCS_server.exe' OR Name='DCS.exe'\" | Select-Object ProcessId,Name,ExecutablePath,CommandLine | ConvertTo-Json -Compress";

/// Run `program` with `args`, capturing stdout and stderr with a null
/// stdin and no creation flags. A spawn failure surfaces as a
/// [`ProcessError`] (Python lets the `FileNotFoundError` escape; deviation).
fn run(program: &str, args: &[&str]) -> Result<std::process::Output, ProcessError> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| ProcessError(format!("{program} failed: {e}")))
}

/// Run a PowerShell script with `-NoProfile -NonInteractive -Command` and
/// return the trimmed stdout (Python's `_powershell`). A non-zero exit
/// becomes the trimmed stderr, or `"powershell failed"` when it is empty.
fn powershell(script: &str) -> Result<String, ProcessError> {
    let out = run(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", script],
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let message = stderr.trim();
        return Err(ProcessError(if message.is_empty() {
            "powershell failed".to_owned()
        } else {
            message.to_owned()
        }));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Terminate `pid` and its children via `taskkill /PID <pid> /T`, adding
/// `/F` when `force`. A non-zero exit becomes the trimmed stderr, else the
/// trimmed stdout, else `"taskkill failed"` (Python's `kill`).
fn taskkill(pid: u32, force: bool) -> Result<(), ProcessError> {
    let pid_text = pid.to_string();
    let mut args: Vec<&str> = vec!["/PID", pid_text.as_str(), "/T"];
    if force {
        args.push("/F");
    }
    let out = run("taskkill", &args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let message = stderr.trim();
        let message = if message.is_empty() {
            stdout.trim()
        } else {
            message
        };
        return Err(ProcessError(if message.is_empty() {
            "taskkill failed".to_owned()
        } else {
            message.to_owned()
        }));
    }
    Ok(())
}

/// Clears `HANDLE_FLAG_INHERIT` on this process's stdin, stdout and stderr
/// while alive and restores each handle's previous flag on drop.
///
/// The flag is process-wide: the CLI spawns from one thread and the MCP server
/// runs each call under a mutex, so no other spawn sees the cleared flag.
#[cfg(windows)]
pub(crate) struct StdHandlesNotInherited {
    /// Each standard handle that was inheritable before, to restore on drop.
    cleared: Vec<windows_sys::Win32::Foundation::HANDLE>,
}

#[cfg(windows)]
impl StdHandlesNotInherited {
    /// Clear the inherit flag on every valid, inheritable standard handle.
    pub(crate) fn new() -> Self {
        use windows_sys::Win32::Foundation::{
            GetHandleInformation, SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        let mut cleared = Vec::new();
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain Win32 calls on this process's own standard
            // handles; null and invalid handles are skipped.
            unsafe {
                let handle = GetStdHandle(which);
                if handle.is_null() || handle == INVALID_HANDLE_VALUE || cleared.contains(&handle) {
                    continue;
                }
                let mut flags = 0u32;
                if GetHandleInformation(handle, &mut flags) != 0
                    && flags & HANDLE_FLAG_INHERIT != 0
                    && SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) != 0
                {
                    cleared.push(handle);
                }
            }
        }
        Self { cleared }
    }
}

#[cfg(windows)]
impl Drop for StdHandlesNotInherited {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
        for &handle in &self.cleared {
            // SAFETY: restores the flag this guard cleared on the same handle.
            unsafe {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            }
        }
    }
}

impl Host for SystemHost {
    fn list_processes(&self) -> Result<String, ProcessError> {
        powershell(CIM_QUERY)
    }

    fn spawn(
        &self,
        program: &Path,
        args: &[String],
        cwd: &Path,
        creation_flags: u32,
    ) -> std::io::Result<u32> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(creation_flags);
        #[cfg(not(windows))]
        let _ = creation_flags;
        // std's CreateProcess always inherits every inheritable handle, so
        // DCS would hold this process's stdout pipe open and a caller reading
        // it (`$x = & dcsctl start`, the MCP client) would wait for DCS to
        // exit. Python's `close_fds=True` inherits nothing.
        #[cfg(windows)]
        let _guard = StdHandlesNotInherited::new();
        // Dropping the Child closes our handles and leaves the process
        // running, matching Python's Popen-without-wait.
        let child = cmd.spawn()?;
        Ok(child.id())
    }

    fn kill(&self, pid: u32, force: bool) -> Result<(), ProcessError> {
        taskkill(pid, force)
    }
}

/// Parse the CIM query's JSON text into rows (Python `list_processes`'
/// parsing). Empty text means no DCS processes. A single JSON object is one
/// row; an array is many. JSON that cannot be parsed yields a
/// [`ProcessError`] (Python lets `json.loads` raise; documented deviation).
pub fn parse_processes(text: &str) -> Result<Vec<ServerProcess>, ProcessError> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|e| ProcessError(format!("invalid process list JSON: {e}")))?;
    let rows: Vec<&Value> = match &value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![&value],
        other => {
            return Err(ProcessError(format!(
                "unexpected process list JSON: {other}"
            )))
        }
    };
    rows.into_iter().map(process_row).collect()
}

/// Convert one CIM JSON row (a `Select-Object` object) into a
/// [`ServerProcess`]: missing `CommandLine`/`ExecutablePath` (including JSON
/// null) count as empty, `Name` `dcs.exe` (case-insensitive) means a client,
/// and an unqualified client gets the default `"DCS"` writedir. A row without
/// a usable `ProcessId` or `Name` is an error, as in Python: a defaulted pid
/// could reach `taskkill`.
fn process_row(row: &Value) -> Result<ServerProcess, ProcessError> {
    let cmdline = row
        .get("CommandLine")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let name = row
        .get("Name")
        .and_then(Value::as_str)
        .ok_or_else(|| ProcessError(format!("process row has no Name: {row}")))?;
    let kind = if name.to_lowercase() == "dcs.exe" {
        "client"
    } else {
        "server"
    }
    .to_owned();
    let pid = row
        .get("ProcessId")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| ProcessError(format!("process row has no ProcessId: {row}")))?;
    let writedir = writedir_from_cmdline(&cmdline)
        .or_else(|| (kind == "client" && !cmdline.is_empty()).then(|| "DCS".to_owned()));
    let exe = row
        .get("ExecutablePath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok(ServerProcess {
        pid,
        writedir,
        cmdline,
        kind,
        exe,
    })
}

/// The writedir a command line launches with: the first `-w` match, quoted
/// value preferred over the bare token (Python's `_writedir_from_cmdline`).
/// `None` when the command line has no `-w`.
pub fn writedir_from_cmdline(cmdline: &str) -> Option<String> {
    let caps = WRITEDIR_RE.captures(cmdline)?;
    let m = caps.get(1).or_else(|| caps.get(2))?;
    Some(m.as_str().to_owned())
}

/// Split off a Windows drive (`C:`) or UNC prefix (`\\server\share`),
/// like `ntpath.splitdrive` on separator-normalized input.
fn split_drive(path: &str) -> (&str, &str) {
    let b = path.as_bytes();
    if b.len() >= 2 && b[0] == b'\\' && b[1] == b'\\' {
        let tail = &path[2..];
        let server_end = match tail.find('\\') {
            Some(i) => 2 + i,
            None => return (path, ""),
        };
        let share_end = match path[server_end + 1..].find('\\') {
            Some(i) => server_end + 1 + i,
            None => path.len(),
        };
        return (&path[..share_end], &path[share_end..]);
    }
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return (&path[..2], &path[2..]);
    }
    ("", path)
}

/// `ntpath.normpath` with Windows semantics: treat `/` as `\`, collapse
/// repeated separators, drop `.` segments, resolve `..` lexically without
/// popping past a rooted prefix, keep a drive (`C:`) or UNC
/// (`\\server\share`) prefix, and drop trailing separators except on a root.
fn normpath(path: &str) -> String {
    let unified = path.replace('/', "\\");
    let (drive, rest) = split_drive(&unified);
    let rooted = rest.starts_with('\\');
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.last().is_some_and(|p| *p != "..") {
                parts.pop();
            } else if !rooted {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }
    let joined = parts.join("\\");
    if !drive.is_empty() {
        if rooted {
            format!("{drive}\\{joined}")
        } else {
            format!("{drive}{joined}")
        }
    } else if rooted {
        format!("\\{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

/// `ntpath.normcase`: lowercase and `/` -> `\`.
fn normcase(path: &str) -> String {
    path.replace('/', "\\").to_lowercase()
}

/// `ntpath.split`: split at the last separator; the head drops trailing
/// separators, keeping a bare root separator when the head is all separators.
fn split(path: &str) -> (String, String) {
    let unified = path.replace('/', "\\");
    match unified.rfind('\\') {
        None => (String::new(), unified),
        Some(i) => {
            let head = unified[..i].trim_end_matches('\\');
            let head = if head.is_empty() {
                "\\".to_owned()
            } else {
                head.to_owned()
            };
            (head, unified[i + 1..].to_owned())
        }
    }
}

/// `ntpath.basename`: the part after the last separator.
fn basename(path: &str) -> String {
    split(path).1
}

/// `ntpath.dirname`: the part before the last separator.
fn dirname(path: &str) -> String {
    split(path).0
}

/// Running clients and servers (Python `list_processes`): the [`Host`]'s CIM
/// JSON text, parsed by [`parse_processes`].
pub fn all_processes(host: &dyn Host) -> Result<Vec<ServerProcess>, ProcessError> {
    parse_processes(&host.list_processes()?)
}

/// Servers only: [`all_processes`] filtered to `kind == "server"`.
pub fn list_servers(host: &dyn Host) -> Result<Vec<ServerProcess>, ProcessError> {
    Ok(all_processes(host)?
        .into_iter()
        .filter(|p| p.kind == "server")
        .collect())
}

/// Whether a running process's `executable` path is the one `profile`
/// configures.
///
/// Both paths go through `normcase(normpath(...))` (Python's `ntpath`).
/// Equality passes for any kind; a `"client"` profile additionally accepts
/// `bin`/`bin-mt` sibling exes within one install (same parent directory,
/// both names `dcs.exe`). Servers stay exact.
pub fn exe_matches(profile: &Profile, executable: &str) -> bool {
    let configured = normcase(&normpath(&profile.exe.to_string_lossy()));
    let actual = normcase(&normpath(executable));
    if actual == configured {
        return true;
    }
    if profile.kind != "client" {
        return false;
    }
    let (actual_dir, actual_name) = split(&actual);
    let (configured_dir, configured_name) = split(&configured);
    actual_name == "dcs.exe"
        && configured_name == "dcs.exe"
        && matches!(basename(&actual_dir).as_str(), "bin" | "bin-mt")
        && matches!(basename(&configured_dir).as_str(), "bin" | "bin-mt")
        && dirname(&actual_dir) == dirname(&configured_dir)
}

/// The running process belonging to `profile`, or `None` when it is not up.
///
/// Candidates are processes with the profile's `kind` and a writedir equal
/// to the profile's case-insensitively (Python uses `casefold`; `to_lowercase`
/// is the accepted Rust equivalent for ASCII writedirs). Refuses with a
/// [`ProcessError`] when a candidate has no reported exe path (uncertain
/// target) or when several match (ambiguous target); `host` supplies the
/// listing.
pub fn find_profile(
    host: &dyn Host,
    profile: &Profile,
) -> Result<Option<ServerProcess>, ProcessError> {
    let want = profile.writedir.to_lowercase();
    let candidates: Vec<ServerProcess> = all_processes(host)?
        .into_iter()
        .filter(|p| {
            p.kind == profile.kind
                && p.writedir
                    .as_deref()
                    .is_some_and(|w| !w.is_empty() && w.to_lowercase() == want)
        })
        .collect();
    // Rust's Profile always carries an exe (config requires one), so the
    // exe check Python guards with `profile.exe is not None` always runs.
    if candidates.iter().any(|p| p.exe.is_empty()) {
        return Err(ProcessError(format!(
            "cannot verify executable path for profile {}; refusing an uncertain target",
            profile.name
        )));
    }
    let matches: Vec<ServerProcess> = candidates
        .into_iter()
        .filter(|p| exe_matches(profile, &p.exe))
        .collect();
    if matches.len() > 1 {
        return Err(ProcessError(format!(
            "multiple processes match profile {}; refusing ambiguous target",
            profile.name
        )));
    }
    Ok(matches.into_iter().next())
}

/// The first running server (via [`list_servers`]) whose writedir equals
/// `writedir` case-insensitively (Python's `.lower()`; `to_lowercase`
/// accepted), or `None`.
pub fn find_by_writedir(
    host: &dyn Host,
    writedir: &str,
) -> Result<Option<ServerProcess>, ProcessError> {
    let want = writedir.to_lowercase();
    Ok(list_servers(host)?.into_iter().find(|p| {
        p.writedir
            .as_deref()
            .is_some_and(|w| !w.is_empty() && w.to_lowercase() == want)
    }))
}

/// Launch `profile` on `host` and return the new pid.
///
/// Refuses when [`find_profile`] already matches (the message names the
/// running pid) and when the profile exe is not a file. The command line is
/// the exe, then `profile.launch_args`, then `-w <writedir>`, run with the
/// exe's parent directory as cwd. `config.high_priority` adds
/// [`HIGH_PRIORITY_CLASS`]. The spawn first requests [`CREATE_BREAKAWAY_FROM_JOB`]
/// so the server outlives this CLI's job; on any spawn failure it retries
/// without that flag, and that retry's failure becomes a [`ProcessError`]
/// carrying the io error text (Python lets the `OSError` escape; deviation).
pub fn start(host: &dyn Host, config: &Config, profile: &Profile) -> Result<u32, ProcessError> {
    if let Some(existing) = find_profile(host, profile)? {
        return Err(ProcessError(format!(
            "server for {} ({}) already running as PID {}",
            profile.name, profile.writedir, existing.pid
        )));
    }
    let exe = &profile.exe;
    if !exe.is_file() {
        return Err(ProcessError(format!(
            "DCS exe not found: {}",
            exe.display()
        )));
    }
    let mut args: Vec<String> = profile.launch_args.clone();
    args.push("-w".to_owned());
    args.push(profile.writedir.clone());
    let cwd = exe.parent().unwrap_or(Path::new("."));
    let mut base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    if config.high_priority {
        base |= HIGH_PRIORITY_CLASS;
    }
    match host.spawn(exe, &args, cwd, base | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(pid) => Ok(pid),
        // Prefer breaking away from any job object so the server outlives
        // this CLI; if the launcher's job forbids breakaway, retry without.
        Err(_) => host
            .spawn(exe, &args, cwd, base)
            .map_err(|e| ProcessError(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    /// One recorded `Host::spawn` call.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct SpawnCall {
        program: PathBuf,
        args: Vec<String>,
        cwd: PathBuf,
        flags: u32,
    }

    /// Scripted host standing in for Python's `unittest.mock.patch`: canned
    /// process-listing JSON, recorded spawns, and scripted spawn results.
    struct FakeHost {
        list_json: String,
        spawns: RefCell<Vec<SpawnCall>>,
        spawn_results: RefCell<VecDeque<Result<u32, std::io::Error>>>,
    }

    impl FakeHost {
        fn new(list_json: impl Into<String>) -> FakeHost {
            FakeHost {
                list_json: list_json.into(),
                spawns: RefCell::new(Vec::new()),
                spawn_results: RefCell::new(VecDeque::new()),
            }
        }

        fn queue_spawn(&self, result: Result<u32, std::io::Error>) {
            self.spawn_results.borrow_mut().push_back(result);
        }

        fn spawn_calls(&self) -> Vec<SpawnCall> {
            self.spawns.borrow().clone()
        }
    }

    impl Host for FakeHost {
        fn list_processes(&self) -> Result<String, ProcessError> {
            Ok(self.list_json.clone())
        }

        fn spawn(
            &self,
            program: &Path,
            args: &[String],
            cwd: &Path,
            creation_flags: u32,
        ) -> std::io::Result<u32> {
            self.spawns.borrow_mut().push(SpawnCall {
                program: program.to_path_buf(),
                args: args.to_vec(),
                cwd: cwd.to_path_buf(),
                flags: creation_flags,
            });
            self.spawn_results
                .borrow_mut()
                .pop_front()
                .expect("scripted spawn result")
        }

        fn kill(&self, _pid: u32, _force: bool) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    /// One CIM-style JSON row with escaped backslashes/quotes; `None` exe
    /// becomes JSON null.
    fn json_row(pid: u32, name: &str, exe: Option<&str>, cmdline: &str) -> String {
        let exe = match exe {
            Some(exe) => format!("\"{}\"", exe.replace('\\', "\\\\")),
            None => "null".to_owned(),
        };
        let cmdline = cmdline.replace('\\', "\\\\").replace('"', "\\\"");
        format!("{{\"ProcessId\":{pid},\"Name\":\"{name}\",\"ExecutablePath\":{exe},\"CommandLine\":\"{cmdline}\"}}")
    }

    /// A `Config` from fixture TOML (the `src/config.rs` test pattern).
    fn fixture(toml_src: &str) -> Config {
        Config::from_value(&toml::from_str(toml_src).expect("fixture TOML parses"))
    }

    const SERVER_TOML: &str = r#"
[dcs]
install = "C:/server"
saved_games = "C:/saved"

[profiles.server]
writedir = "DCS.Test"
"#;

    /// A client-profile `Config`; `exe` is the profile's absolute exe path
    /// (TOML-escaped as needed).
    fn client_fixture(exe: &str, launch_args: &[&str]) -> Config {
        let exe = exe.replace('\\', "\\\\");
        let args = launch_args
            .iter()
            .map(|a| format!("\"{a}\""))
            .collect::<Vec<String>>()
            .join(", ");
        fixture(&format!(
            r#"
[dcs]
install = "C:/server"
saved_games = "C:/saved"

[profiles.client]
kind = "client"
writedir = "DCS"
exe = "{exe}"
launch_args = [{args}]
"#
        ))
    }

    #[test]
    fn test_launch_uses_client_arguments_not_server_arguments() {
        let tmp = temp_dir("launch-client-args");
        let exe = tmp.0.join("DCS.exe");
        std::fs::write(&exe, "").expect("fixture exe file");
        let cfg = client_fixture(&exe.display().to_string(), &["--restarted"]);
        let profile = cfg
            .profile(Some("client"))
            .expect("client profile resolves");
        let host = FakeHost::new("");
        host.queue_spawn(Ok(4242));
        let pid = start(&host, &cfg, &profile).expect("start succeeds");
        assert_eq!(pid, 4242);
        let calls = host.spawn_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, exe);
        assert_eq!(
            calls[0].args,
            vec!["--restarted".to_owned(), "-w".to_owned(), "DCS".to_owned()]
        );
        assert_eq!(
            calls[0].cwd,
            exe.parent().expect("fixture exe has a parent")
        );
        assert_eq!(
            calls[0].flags,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB
        );
    }

    #[test]
    fn test_discovery_isolates_kind_path_and_default_client_writedir() {
        let cfg = client_fixture("C:/client/bin-mt/DCS.exe", &[]);
        let profile = cfg
            .profile(Some("client"))
            .expect("client profile resolves");
        let rows = format!(
            "[{},{},{}]",
            json_row(
                1,
                "DCS.exe",
                Some("C:/client/bin-mt/DCS.exe"),
                "DCS.exe --restarted"
            ),
            json_row(
                2,
                "DCS_server.exe",
                Some("C:/server/bin/DCS_server.exe"),
                "DCS_server.exe -w DCS"
            ),
            json_row(3, "DCS.exe", Some("C:/other/DCS.exe"), "DCS.exe")
        );
        let host = FakeHost::new(rows);
        let found = find_profile(&host, &profile)
            .expect("no error")
            .expect("client pid 1 found");
        assert_eq!(found.pid, 1);
        assert_eq!(found.kind, "client");
        assert_eq!(found.writedir.as_deref(), Some("DCS"));
        assert_eq!(found.exe, "C:/client/bin-mt/DCS.exe");
    }

    #[test]
    fn test_ambiguous_process_target_is_rejected() {
        let cfg = fixture(SERVER_TOML);
        let profile = cfg
            .profile(Some("server"))
            .expect("server profile resolves");
        let row = json_row(
            1,
            "DCS_server.exe",
            Some(&profile.exe.display().to_string()),
            "DCS_server.exe -w DCS.Test",
        );
        let host = FakeHost::new(format!("[{row},{row}]"));
        let err = find_profile(&host, &profile).expect_err("duplicate matches are ambiguous");
        assert_eq!(
            err.to_string(),
            "multiple processes match profile server; refusing ambiguous target"
        );
    }

    #[test]
    fn test_client_bin_siblings_match_both_directions_only_within_install() {
        for (configured, actual) in [("bin-mt", "bin"), ("bin", "bin-mt")] {
            let cfg = client_fixture(&format!("C:/client/{configured}/DCS.exe"), &[]);
            let profile = cfg
                .profile(Some("client"))
                .expect("client profile resolves");
            let sibling_exe = format!(r"C:\CLIENT\{actual}\DCS.EXE");
            let host = FakeHost::new(json_row(
                42,
                "DCS.exe",
                Some(&sibling_exe),
                "DCS.exe -w dcs",
            ));
            let found = find_profile(&host, &profile)
                .expect("no error")
                .expect("bin sibling matches");
            assert_eq!(
                found,
                ServerProcess {
                    pid: 42,
                    writedir: Some("dcs".to_owned()),
                    cmdline: "DCS.exe -w dcs".to_owned(),
                    kind: "client".to_owned(),
                    exe: sibling_exe.clone(),
                }
            );
            for path in [
                "C:/other/bin/DCS.exe",
                "C:/client/custom/DCS.exe",
                "C:/client/bin/other.exe",
            ] {
                let host = FakeHost::new(json_row(42, "DCS.exe", Some(path), "DCS.exe -w DCS"));
                assert!(
                    find_profile(&host, &profile).expect("no error").is_none(),
                    "{path} must not match the {configured} client profile"
                );
            }
            let siblings = json_row(42, "DCS.exe", Some(&sibling_exe), "DCS.exe -w dcs");
            let exact = json_row(
                43,
                "DCS.exe",
                Some(&profile.exe.display().to_string()),
                "DCS.exe -w DCS",
            );
            let host = FakeHost::new(format!("[{siblings},{exact}]"));
            let err =
                find_profile(&host, &profile).expect_err("exact exe plus sibling is ambiguous");
            assert_eq!(
                err.to_string(),
                "multiple processes match profile client; refusing ambiguous target"
            );
        }
    }

    #[test]
    fn test_server_executable_match_stays_exact() {
        let cfg = fixture(SERVER_TOML);
        let profile = cfg
            .profile(Some("server"))
            .expect("server profile resolves");
        let host = FakeHost::new(json_row(
            42,
            "DCS_server.exe",
            Some("C:/server/bin-mt/DCS_server.exe"),
            "DCS_server.exe -w DCS.Test",
        ));
        assert!(find_profile(&host, &profile).expect("no error").is_none());
    }

    #[test]
    fn test_unreadable_executable_path_is_rejected() {
        let cfg = fixture(SERVER_TOML);
        let profile = cfg
            .profile(Some("server"))
            .expect("server profile resolves");
        let host = FakeHost::new(json_row(
            1,
            "DCS_server.exe",
            None,
            "DCS_server.exe -w DCS.Test",
        ));
        let err = find_profile(&host, &profile).expect_err("empty exe is uncertain");
        assert_eq!(
            err.to_string(),
            "cannot verify executable path for profile server; refusing an uncertain target"
        );
    }

    #[test]
    fn test_parse_processes_handles_object_array_and_empty() {
        let single = parse_processes(&json_row(7, "DCS.exe", None, "DCS.exe -w \"Two Words\""))
            .expect("single object parses");
        assert_eq!(
            single,
            vec![ServerProcess {
                pid: 7,
                writedir: Some("Two Words".to_owned()),
                cmdline: "DCS.exe -w \"Two Words\"".to_owned(),
                kind: "client".to_owned(),
                exe: String::new(),
            }]
        );
        let rows = parse_processes(&format!(
            "[{},{}]",
            json_row(
                2,
                "DCS_server.exe",
                Some("C:/server/bin/DCS_server.exe"),
                "DCS_server.exe -w DCS"
            ),
            json_row(1, "DCS.exe", Some("C:/client/bin/DCS.exe"), "DCS.exe")
        ))
        .expect("array parses");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, "server");
        assert_eq!(rows[0].writedir.as_deref(), Some("DCS"));
        assert_eq!(rows[1].kind, "client");
        assert_eq!(
            rows[1].writedir.as_deref(),
            Some("DCS"),
            "a client with no -w defaults to DCS"
        );
        assert_eq!(
            parse_processes("").expect("empty text parses"),
            Vec::<ServerProcess>::new()
        );
    }

    #[test]
    fn test_parse_processes_rejects_rows_without_pid_or_name() {
        for row in [
            r#"{"Name":"DCS.exe","CommandLine":"DCS.exe"}"#,
            r#"{"ProcessId":7,"CommandLine":"DCS.exe"}"#,
        ] {
            assert!(parse_processes(row).is_err(), "{row} must be refused");
        }
    }

    #[test]
    fn test_writedir_from_cmdline() {
        assert_eq!(
            writedir_from_cmdline(r#"DCS.exe -w "Two Words""#).as_deref(),
            Some("Two Words")
        );
        assert_eq!(
            writedir_from_cmdline("DCS_server.exe -w DCS.Test --webgui").as_deref(),
            Some("DCS.Test")
        );
        assert_eq!(
            writedir_from_cmdline("DCS_server.exe -W DCS").as_deref(),
            Some("DCS"),
            "the -w flag is case-insensitive"
        );
        assert_eq!(writedir_from_cmdline("DCS_server.exe --norender"), None);
    }

    #[test]
    fn test_normpath_normcase_match_and_nonmatches() {
        assert_eq!(
            normpath("C:/client/bin-mt/DCS.exe"),
            r"C:\client\bin-mt\DCS.exe"
        );
        assert_eq!(
            normcase(&normpath(r"C:\CLIENT\bin\DCS.EXE")),
            r"c:\client\bin\dcs.exe"
        );
        assert_eq!(normpath(r"C:\a\..\b\.\c\"), r"C:\b\c");
        assert_eq!(normpath(r"C:\a\..\.."), "C:\\");
        assert_eq!(normpath("a/b/.."), "a");
        let cfg = client_fixture("C:/client/bin-mt/DCS.exe", &[]);
        let profile = cfg
            .profile(Some("client"))
            .expect("client profile resolves");
        assert!(exe_matches(&profile, r"C:\CLIENT\bin\DCS.EXE"));
        for path in [
            "C:/other/bin/DCS.exe",
            "C:/client/custom/DCS.exe",
            "C:/client/bin/other.exe",
        ] {
            assert!(
                !exe_matches(&profile, path),
                "{path} must not match the bin-mt client profile"
            );
        }
    }

    #[test]
    fn test_start_retries_without_breakaway_when_spawn_fails() {
        let tmp = temp_dir("start-fallback");
        let exe = tmp.0.join("DCS.exe");
        std::fs::write(&exe, "").expect("fixture exe file");
        let cfg = client_fixture(&exe.display().to_string(), &["--restarted"]);
        let profile = cfg
            .profile(Some("client"))
            .expect("client profile resolves");
        let host = FakeHost::new("");
        host.queue_spawn(Err(std::io::Error::other("job forbids breakaway")));
        host.queue_spawn(Ok(7));
        let pid = start(&host, &cfg, &profile).expect("the second spawn succeeds");
        assert_eq!(pid, 7);
        let calls = host.spawn_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].flags & CREATE_BREAKAWAY_FROM_JOB,
            CREATE_BREAKAWAY_FROM_JOB
        );
        assert_eq!(calls[1].flags & CREATE_BREAKAWAY_FROM_JOB, 0);
        assert_eq!(calls[1].flags, DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    #[test]
    fn test_start_refuses_when_profile_is_already_running() {
        let cfg = fixture(SERVER_TOML);
        let profile = cfg
            .profile(Some("server"))
            .expect("server profile resolves");
        let host = FakeHost::new(json_row(
            42,
            "DCS_server.exe",
            Some(&profile.exe.display().to_string()),
            "DCS_server.exe -w DCS.Test",
        ));
        let err = start(&host, &cfg, &profile).expect_err("refuses a running server");
        assert_eq!(
            err.to_string(),
            "server for server (DCS.Test) already running as PID 42"
        );
    }

    /// Live-host smoke: the CIM query runs and returns parsable JSON (the
    /// text may legitimately be empty when no DCS process runs).
    #[cfg(windows)]
    #[test]
    fn smoke_system_host_lists_processes() {
        let text = SystemHost
            .list_processes()
            .expect("powershell CIM query succeeds");
        let parsed = parse_processes(&text).expect("CIM output parses");
        assert!(parsed
            .iter()
            .all(|p| p.kind == "server" || p.kind == "client"));
    }

    /// Poll `kill(pid, false)` every 200 ms (up to 10 s) and return the
    /// first error message taskkill produces for the gone pid.
    #[cfg(windows)]
    fn poll_kill_error(host: &SystemHost, pid: u32) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match host.kill(pid, false) {
                Err(e) => return e.0,
                Ok(()) => {
                    assert!(
                        Instant::now() < deadline,
                        "pid {pid} still running after 10 s"
                    );
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }

    /// Live-host smoke: spawn a throwaway long-running `cmd.exe`, force-kill
    /// it (with its children), and then see taskkill report the pid as gone.
    /// Touches only the process this test spawned.
    #[cfg(windows)]
    #[test]
    fn smoke_system_host_spawn_and_kill() {
        let host = SystemHost;
        let args = ["/c", "ping", "127.0.0.1", "-n", "30"]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<String>>();
        let pid = host
            .spawn(Path::new("cmd.exe"), &args, &std::env::temp_dir(), 0)
            .expect("spawn cmd.exe");
        assert!(pid > 0);
        host.kill(pid, true).expect("force-kill the test process");
        let message = poll_kill_error(&host, pid);
        assert!(
            !message.trim().is_empty(),
            "taskkill explains why the killed pid is gone"
        );
    }

    /// Live-host smoke: a spawned `cmd.exe /c exit` that ends on its own
    /// must produce a non-empty taskkill error message once it is gone.
    #[cfg(windows)]
    #[test]
    fn smoke_system_host_taskkill_reports_exited_process() {
        let host = SystemHost;
        let args = ["/c", "exit"]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<String>>();
        let pid = host
            .spawn(Path::new("cmd.exe"), &args, &std::env::temp_dir(), 0)
            .expect("spawn cmd.exe");
        let message = poll_kill_error(&host, pid);
        assert!(
            !message.trim().is_empty(),
            "taskkill message for a dead pid is non-empty"
        );
    }
}
