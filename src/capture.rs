//! Capture a selected DCS process window on the Windows host (Rust port of
//! `dcsctl/capture.py`).
//!
//! Runs the embedded PowerShell helper (`SCRIPT`) in a child process: the helper
//! reads visible desktop pixels rather than PrintWindow, refuses minimized,
//! background and off-screen windows, and writes a PNG with Windows' bundled
//! drawing library. With `focus` it restores and raises the selected window
//! first and retries a lost foreground up to three times. Side effects: one
//! `powershell.exe` child per call, one new PNG file, and - only when `focus`
//! is set - a foreground change and a window restore. Windows-only (the crate
//! is not built elsewhere), so Python's `window capture requires Windows`
//! branch is dropped along with the platform check.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use thiserror::Error;

use crate::harness::HarnessError;

/// `CREATE_NO_WINDOW` (winbase.h): the capture helper runs without a console.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// How long the helper may run before its child is killed (Python's `timeout=30`).
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(30);

/// The PowerShell capture helper, byte-identical to Python's `_SCRIPT`.
///
/// Reads `$env:DCSCTL_CAPTURE_PID`, `$env:DCSCTL_CAPTURE_PATH` and
/// `$env:DCSCTL_CAPTURE_FOCUS`; on success it prints one compressed JSON object
/// (`width`, `height`, `attempts`) and saves the PNG with `FileMode.CreateNew`,
/// so an existing file is never overwritten.
const SCRIPT: &str = r##"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
Add-Type @'
using System;
using System.Runtime.InteropServices;
public class DcsctlCapture {
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr hwnd, int command);
    [DllImport("user32.dll")] public static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr hwnd, int attr, out RECT rect, int size);
}
'@
[DcsctlCapture]::SetProcessDPIAware() | Out-Null
$taskProcess = Get-Process -Id ([int]$env:DCSCTL_CAPTURE_PID)
$taskWindow = $taskProcess.MainWindowHandle
if ($taskWindow -eq [IntPtr]::Zero) { throw 'Selected process has no main window' }
$taskFocus = $env:DCSCTL_CAPTURE_FOCUS -eq '1'
$taskLimit = if ($taskFocus) { 3 } else { 1 }
for ($taskAttempt = 1; $taskAttempt -le $taskLimit; $taskAttempt++) {
    try {
        if ($taskFocus) {
            if ([DcsctlCapture]::IsIconic($taskWindow)) {
                [DcsctlCapture]::ShowWindowAsync($taskWindow, 9) | Out-Null
                Start-Sleep -Milliseconds 200
            }
            if ([DcsctlCapture]::GetForegroundWindow() -ne $taskWindow) {
                # An Alt event allows a background caller to pass Windows' foreground lock.
                try {
                    [DcsctlCapture]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
                    [DcsctlCapture]::SetForegroundWindow($taskWindow) | Out-Null
                }
                finally { [DcsctlCapture]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero) }
            }
            Start-Sleep -Milliseconds 300
        }
        if ([DcsctlCapture]::IsIconic($taskWindow) -or -not [DcsctlCapture]::IsWindowVisible($taskWindow)) {
            throw 'DCS window must be visible and restored before capture'
        }
        if ([DcsctlCapture]::GetForegroundWindow() -ne $taskWindow) {
            throw [System.InvalidOperationException]::new('Bring the selected DCS window to the foreground before capture')
        }
        $taskRect = New-Object DcsctlCapture+RECT
        $taskCode = [DcsctlCapture]::DwmGetWindowAttribute($taskWindow, 9, [ref]$taskRect, 16)
        if ($taskCode -ne 0 -and -not [DcsctlCapture]::GetWindowRect($taskWindow, [ref]$taskRect)) {
            throw 'Cannot obtain DCS window bounds'
        }
        $taskBounds = New-Object System.Drawing.Rectangle($taskRect.Left, $taskRect.Top, ($taskRect.Right-$taskRect.Left), ($taskRect.Bottom-$taskRect.Top))
        if ($taskBounds.Width -le 0 -or $taskBounds.Height -le 0 -or
            -not [System.Windows.Forms.SystemInformation]::VirtualScreen.Contains($taskBounds)) {
            throw 'DCS window must be fully on screen before capture'
        }
        $taskBitmap = New-Object System.Drawing.Bitmap($taskBounds.Width, $taskBounds.Height)
        try {
            $taskGraphics = [System.Drawing.Graphics]::FromImage($taskBitmap)
            try {
                if ([DcsctlCapture]::GetForegroundWindow() -ne $taskWindow) { throw [System.InvalidOperationException]::new('Foreground window changed before capture') }
                $taskGraphics.CopyFromScreen($taskBounds.Location, [System.Drawing.Point]::Empty, $taskBounds.Size)
                if ([DcsctlCapture]::GetForegroundWindow() -ne $taskWindow) { throw [System.InvalidOperationException]::new('Foreground window changed during capture') }
                $taskStream = [IO.File]::Open($env:DCSCTL_CAPTURE_PATH, [IO.FileMode]::CreateNew)
                try { $taskBitmap.Save($taskStream, [System.Drawing.Imaging.ImageFormat]::Png) }
                finally { $taskStream.Dispose() }
            } finally { $taskGraphics.Dispose() }
        } finally { $taskBitmap.Dispose() }
        @{width=$taskBounds.Width; height=$taskBounds.Height; attempts=$taskAttempt} | ConvertTo-Json -Compress
        return
    } catch [System.InvalidOperationException] {
        if (-not $taskFocus -or $taskAttempt -eq $taskLimit) {
            throw "Capture failed after $taskAttempt attempt(s): $($_.Exception.Message)"
        }
        # Disposed pixels from this attempt were never saved. Raise and retry.
    }
}
"##;

/// What one helper run produced: decoded stdout, decoded stderr, exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptOutput {
    /// Helper stdout: the compressed JSON object on success.
    pub stdout: String,
    /// Helper stderr: the PowerShell error-record text on failure.
    pub stderr: String,
    /// The helper's exit code; non-zero means it threw.
    pub code: i32,
}

/// Why a helper run produced no output.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RunError {
    /// The child was still running when the timeout expired; it was killed.
    #[error("timed out")]
    TimedOut,
    /// The child could not be started, waited for, drained, or reaped.
    #[error("{0}")]
    Io(String),
}

/// Seam for running the embedded helper, so a test can substitute a simulated
/// desktop (Python patches `capture.subprocess.run`).
pub trait ScriptRunner {
    /// Run `script` with exactly `env` as the child environment, waiting at most
    /// `timeout`. Returns the captured output, or `RunError::TimedOut` after
    /// killing a child that overran `timeout`.
    fn run(
        &self,
        script: &str,
        env: &BTreeMap<OsString, OsString>,
        timeout: Duration,
    ) -> Result<ScriptOutput, RunError>;
}

/// The real runner: `powershell.exe -NoProfile -NonInteractive -Command <script>`
/// with `CREATE_NO_WINDOW`. stdout and stderr are read on their own threads so a
/// full pipe cannot deadlock the poll that enforces the timeout.
pub struct SystemRunner;

impl ScriptRunner for SystemRunner {
    fn run(
        &self,
        script: &str,
        env: &BTreeMap<OsString, OsString>,
        timeout: Duration,
    ) -> Result<ScriptOutput, RunError> {
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(script)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        let mut child = command
            .spawn()
            .map_err(|e| RunError::Io(format!("cannot start powershell.exe: {e}")))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| RunError::Io("no stdout pipe".to_owned()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| RunError::Io("no stderr pipe".to_owned()))?;
        let out_reader = std::thread::spawn(move || read_to_end(&mut stdout));
        let err_reader = std::thread::spawn(move || read_to_end(&mut stderr));
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(e) => return Err(RunError::Io(format!("cannot wait for powershell.exe: {e}"))),
            }
            if Instant::now() >= deadline {
                timed_out = true;
                let _ = child.kill();
                break child
                    .wait()
                    .map_err(|e| RunError::Io(format!("cannot reap powershell.exe: {e}")))?;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let stdout = out_reader
            .join()
            .map_err(|_| RunError::Io("cannot read powershell.exe stdout".to_owned()))
            .and_then(|bytes| bytes.map_err(|e| RunError::Io(format!("read stdout: {e}"))))?;
        let stderr = err_reader
            .join()
            .map_err(|_| RunError::Io("cannot read powershell.exe stderr".to_owned()))
            .and_then(|bytes| bytes.map_err(|e| RunError::Io(format!("read stderr: {e}"))))?;
        if timed_out {
            return Err(RunError::TimedOut);
        }
        Ok(ScriptOutput {
            // Python decodes with `text=True`, i.e. the locale codepage; lossy
            // UTF-8 is equivalent for this helper's ASCII output.
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            code: status.code().unwrap_or(1),
        })
    }
}

/// Read a child pipe to EOF.
fn read_to_end(pipe: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    pipe.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Validate `path` for a PNG screenshot: resolve it, check `.png` suffix,
/// refuse an existing file, and ensure the parent directory exists.
pub(crate) fn prepare_screenshot_path(path: &Path) -> Result<PathBuf, HarnessError> {
    let path = resolve_py(path);
    if !path
        .extension()
        .is_some_and(|ext| ext.to_string_lossy().to_lowercase() == "png")
    {
        return Err(HarnessError("screenshot path must end in .png".to_owned()));
    }
    if path.exists() {
        return Err(HarnessError(
            "screenshot destination already exists".to_owned(),
        ));
    }
    let parent = path.parent().unwrap_or(&path);
    fs::create_dir_all(parent)
        .map_err(|e| HarnessError(format!("cannot create {}: {e}", parent.display())))?;
    Ok(path)
}

/// Capture `pid` to a new PNG at `path` using WGC, optionally focusing or
/// restoring a minimized window first.
pub fn screenshot_wgc(
    pid: u32,
    path: &Path,
    focus: bool,
    restore: bool,
) -> Result<(Value, bool), HarnessError> {
    let path = prepare_screenshot_path(path)?;
    let res = crate::wgc::capture_screenshot(pid, &path, focus, restore).map_err(HarnessError)?;
    if !path.is_file() || fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) == 0 {
        return Err(HarnessError(
            "window capture did not produce a PNG".to_owned(),
        ));
    }
    let mut object = Map::new();
    object.insert("path".to_owned(), Value::String(path.display().to_string()));
    object.insert("pid".to_owned(), Value::from(pid));
    object.insert("width".to_owned(), Value::from(res.width));
    object.insert("height".to_owned(), Value::from(res.height));
    object.insert("method".to_owned(), Value::String("wgc".to_owned()));
    Ok((Value::Object(object), res.foreground))
}

/// Capture `pid` to a new PNG at `path`, optionally restoring and raising the
/// window first (then retrying a lost foreground up to three times).
///
/// The result is an ordered JSON object: `path` (the resolved plain path
/// written), `pid`, then the helper's own keys (`width`, `height`, `attempts`)
/// in the order they arrived on its stdout. Fails with Python's wording for a
/// non-`.png` suffix, an existing destination, a timeout, a helper error,
/// unparsable helper JSON, a non-object helper reply, or a PNG that is missing
/// or empty.
pub fn screenshot(
    runner: &dyn ScriptRunner,
    pid: u32,
    path: &Path,
    focus: bool,
) -> Result<Value, HarnessError> {
    let path = prepare_screenshot_path(path)?;
    let mut env = BTreeMap::from_iter(std::env::vars_os());
    env.insert(
        OsString::from("DCSCTL_CAPTURE_PID"),
        OsString::from(pid.to_string()),
    );
    env.insert(
        OsString::from("DCSCTL_CAPTURE_PATH"),
        path.as_os_str().to_os_string(),
    );
    env.insert(
        OsString::from("DCSCTL_CAPTURE_FOCUS"),
        OsString::from(if focus { "1" } else { "0" }),
    );
    let result = match runner.run(SCRIPT, &env, CAPTURE_TIMEOUT) {
        Ok(result) => result,
        Err(RunError::TimedOut) => {
            return Err(HarnessError("window capture timed out".to_owned()));
        }
        Err(RunError::Io(message)) => return Err(HarnessError(message)),
    };
    if result.code != 0 {
        return Err(HarnessError(format!(
            "window capture failed: {}",
            result.stderr.trim()
        )));
    }
    let dimensions: Value = serde_json::from_str(&result.stdout)
        .map_err(|e| HarnessError(format!("window capture returned invalid JSON: {e}")))?;
    if !path.is_file() || fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) == 0 {
        return Err(HarnessError(
            "window capture did not produce a PNG".to_owned(),
        ));
    }
    let mut object = Map::new();
    object.insert("path".to_owned(), Value::String(path.display().to_string()));
    object.insert("pid".to_owned(), Value::from(pid));
    match dimensions {
        // Python spreads with `**dimensions`; a non-object reply raises there.
        Value::Object(dims) => object.extend(dims),
        _ => {
            return Err(HarnessError(
                "window capture returned unexpected JSON".to_owned(),
            ))
        }
    }
    Ok(Value::Object(object))
}

/// Drop a Windows verbatim (`\\?\`) prefix, mapping `\\?\UNC\server\share` back
/// to `\\server\share`. `fs::canonicalize` and `std::path::absolute` both add a
/// prefix; Python's `Path.resolve` never returns one.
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

/// Resolve `path` the way Python's `Path.resolve()` resolves a file that does
/// not exist yet: make it absolute, resolve symlinks and real case on the
/// deepest existing ancestor, then append the missing components. The result is
/// a plain path (no `\\?\` prefix), which is what the helper's file open needs.
/// Shared with `harness`, which resolves managed profile paths the same way.
pub(crate) fn resolve_py(path: &Path) -> PathBuf {
    let absolute =
        strip_verbatim(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    let mut ancestor = absolute.clone();
    let mut missing: Vec<OsString> = Vec::new();
    loop {
        if ancestor.symlink_metadata().is_ok() {
            break;
        }
        match (ancestor.file_name(), ancestor.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name.to_os_string());
                ancestor = parent.to_path_buf();
            }
            // A root that does not exist (a missing drive): keep it as given.
            _ => break,
        }
    }
    let mut resolved = match ancestor.canonicalize() {
        Ok(real) => strip_verbatim(&real),
        Err(_) => ancestor,
    };
    for name in missing.into_iter().rev() {
        resolved.push(name);
    }
    resolved
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;
    use regex::Regex;
    use serde_json::json;
    use std::cell::Cell;
    use std::ffi::OsStr;

    /// The simulated desktop from `tests/test_capture.py`: a `DcsctlCapture`
    /// with no P/Invoke, a foreground that starts foreign (`IntPtr 2`), a
    /// `SetForegroundWindow` that raises and logs, a `keybd_event` that logs,
    /// bounds `(0,0,16,16)`, and hard failures for the paths production must
    /// never take (a restore, the bounds fallback).
    const NATIVE: &str = r#"
using System;
using System.IO;
public class DcsctlCapture {
    public struct RECT { public int Left, Top, Right, Bottom; }
    public static IntPtr Foreground = (IntPtr)2;
    public static bool SetProcessDPIAware() { return true; }
    public static IntPtr GetForegroundWindow() { return Foreground; }
    public static bool IsIconic(IntPtr hwnd) { return false; }
    public static bool IsWindowVisible(IntPtr hwnd) { return true; }
    public static bool SetForegroundWindow(IntPtr hwnd) {
        File.AppendAllText(Environment.GetEnvironmentVariable("TRACE"), "raise\n");
        Foreground = hwnd;
        return true;
    }
    public static bool ShowWindowAsync(IntPtr hwnd, int command) {
        throw new Exception("unexpected restore");
    }
    public static void keybd_event(byte key, byte scan, uint flags, UIntPtr extra) {
        File.AppendAllText(Environment.GetEnvironmentVariable("TRACE"), "key:" + flags + "\n");
    }
    public static int DwmGetWindowAttribute(IntPtr hwnd, int attr, out RECT rect, int size) {
        rect = new RECT { Right=16, Bottom=16 };
        return 0;
    }
    public static bool GetWindowRect(IntPtr hwnd, out RECT rect) {
        rect = new RECT();
        throw new Exception("unexpected bounds fallback");
    }
}
"#;

    /// Rewrite the production helper exactly as Python's `CaptureTests.helper`
    /// does: swap in the fake native type, fake the window handle, drop the
    /// render delay and the screen-bounds check, and give up the foreground on
    /// the first `failures` attempts, before bounds (`phase = "before"`) or
    /// around the screen copy (`phase = "during"`).
    fn simulate(script: &str, failures: u32, phase: &str) -> String {
        let native = Regex::new(r"(?s)Add-Type @'.*?'@").expect("native block pattern");
        let mut script = native
            .replace_all(script, |_: &regex::Captures| {
                format!("Add-Type @'\n{NATIVE}'@")
            })
            .into_owned();
        script = script.replace(
            "$taskProcess = Get-Process -Id ([int]$env:DCSCTL_CAPTURE_PID)",
            "$taskProcess = @{ MainWindowHandle = [IntPtr]1 }",
        );
        script = script.replace(
            "Start-Sleep -Milliseconds 300",
            "# no render delay in simulation",
        );
        script = script.replace(
            "[System.Windows.Forms.SystemInformation]::VirtualScreen.Contains($taskBounds)",
            "$true",
        );
        let lose_focus = format!(
            "if ($taskAttempt -le {failures}) {{ [DcsctlCapture]::Foreground = [IntPtr]2 }}"
        );
        if phase == "before" {
            script = script.replace(
                "$taskRect = New-Object",
                &format!("{lose_focus}\n$taskRect = New-Object"),
            );
        }
        let mut copy = "[IO.File]::AppendAllText($env:TRACE, \"copy:$(Test-Path -LiteralPath $env:DCSCTL_CAPTURE_PATH)`n\")\n$taskGraphics.Clear([System.Drawing.Color]::Red)\n"
            .to_string();
        if phase == "during" {
            copy.push_str(&lose_focus);
        }
        script.replace(
            "$taskGraphics.CopyFromScreen($taskBounds.Location, [System.Drawing.Point]::Empty, $taskBounds.Size)",
            &copy,
        )
    }

    /// Runs the rewritten helper with the real `SystemRunner`, so production
    /// PowerShell control flow, retries and PNG saving all execute with
    /// `TRACE` set: no desktop read, no window raised, no key sent.
    struct SimRunner {
        failures: u32,
        phase: &'static str,
        trace: PathBuf,
        calls: Cell<usize>,
    }

    impl ScriptRunner for SimRunner {
        fn run(
            &self,
            script: &str,
            env: &BTreeMap<OsString, OsString>,
            timeout: Duration,
        ) -> Result<ScriptOutput, RunError> {
            self.calls.set(self.calls.get() + 1);
            let script = simulate(script, self.failures, self.phase);
            let mut env = env.clone();
            env.insert(
                OsString::from("TRACE"),
                self.trace.as_os_str().to_os_string(),
            );
            SystemRunner.run(&script, &env, timeout)
        }
    }

    /// A canned runner for the checks that must not reach the helper, and for
    /// replies production would have to reject.
    #[derive(Clone)]
    struct CannedRunner {
        outcome: Result<ScriptOutput, RunError>,
        calls: Cell<usize>,
    }

    impl CannedRunner {
        /// Success with this stdout and no stderr.
        fn ok(stdout: &str) -> Self {
            Self {
                outcome: Ok(ScriptOutput {
                    stdout: stdout.to_owned(),
                    stderr: String::new(),
                    code: 0,
                }),
                calls: Cell::new(0),
            }
        }

        /// The run times out.
        fn timed_out() -> Self {
            Self {
                outcome: Err(RunError::TimedOut),
                calls: Cell::new(0),
            }
        }
    }

    impl ScriptRunner for CannedRunner {
        fn run(
            &self,
            _script: &str,
            _env: &BTreeMap<OsString, OsString>,
            _timeout: Duration,
        ) -> Result<ScriptOutput, RunError> {
            self.calls.set(self.calls.get() + 1);
            self.outcome.clone()
        }
    }

    /// Runs a canned reply after saving `bytes` at the capture path, so the
    /// PNG-present and PNG-empty checks can be driven without a desktop.
    struct SavingRunner {
        path: PathBuf,
        bytes: &'static [u8],
        stdout: &'static str,
        calls: Cell<usize>,
    }

    impl ScriptRunner for SavingRunner {
        fn run(
            &self,
            _script: &str,
            _env: &BTreeMap<OsString, OsString>,
            _timeout: Duration,
        ) -> Result<ScriptOutput, RunError> {
            self.calls.set(self.calls.get() + 1);
            fs::write(&self.path, self.bytes).expect("write simulated PNG");
            Ok(ScriptOutput {
                stdout: self.stdout.to_owned(),
                stderr: String::new(),
                code: 0,
            })
        }
    }

    /// Trace lines written by the simulated helper.
    fn events(trace: &Path) -> Vec<String> {
        fs::read_to_string(trace)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// How many trace lines equal `event`.
    fn counted(events: &[String], event: &str) -> usize {
        events.iter().filter(|line| line.as_str() == event).count()
    }

    #[test]
    fn test_retries_report_count_and_never_save_failed_pixels() {
        let tmp = temp_dir("capture-retries");
        for phase in ["before", "during"] {
            for failures in 0..=2u32 {
                let path = tmp.0.join("capture.png");
                let trace = tmp.0.join("capture.txt");
                fs::remove_file(&path).ok();
                fs::remove_file(&trace).ok();
                let runner = SimRunner {
                    failures,
                    phase,
                    trace: trace.clone(),
                    calls: Cell::new(0),
                };
                let result = screenshot(&runner, 42, &path, true)
                    .unwrap_or_else(|e| panic!("{phase}/{failures}: {e}"));
                assert_eq!(runner.calls.get(), 1, "one helper process per capture");
                assert_eq!(
                    result["attempts"],
                    Value::from(failures + 1),
                    "{phase} with {failures} failures"
                );
                assert_eq!(result["pid"], Value::from(42));
                assert_eq!(
                    fs::read(&path).expect("PNG saved")[..8],
                    b"\x89PNG\r\n\x1a\n"[..],
                    "{phase}/{failures}: PNG magic"
                );
                let logged = events(&trace);
                assert_eq!(
                    counted(&logged, "raise"),
                    failures as usize + 1,
                    "{phase}/{failures}: one raise per attempt"
                );
                assert_eq!(
                    counted(&logged, "key:0"),
                    counted(&logged, "key:2"),
                    "{phase}/{failures}: Alt press matched release"
                );
                assert!(
                    !logged.contains(&"copy:True".to_string()),
                    "{phase}/{failures}: never copy over a saved PNG"
                );
                let expected = if phase == "during" {
                    failures as usize + 1
                } else {
                    1
                };
                assert_eq!(
                    counted(&logged, "copy:False"),
                    expected,
                    "{phase}/{failures}: copies attempted"
                );
            }
        }
    }

    #[test]
    fn test_three_failed_attempts_raise_and_leave_no_png() {
        let tmp = temp_dir("capture-three-failures");
        let path = tmp.0.join("capture.png");
        let trace = tmp.0.join("capture.txt");
        let runner = SimRunner {
            failures: 3,
            phase: "during",
            trace: trace.clone(),
            calls: Cell::new(0),
        };
        let message = screenshot(&runner, 42, &path, true)
            .expect_err("three lost foregrounds fail")
            .to_string();
        assert!(
            message.contains("Capture failed after 3 attempt(s)"),
            "{message}"
        );
        assert!(
            message.contains("Foreground window changed during capture"),
            "{message}"
        );
        assert_eq!(runner.calls.get(), 1, "one helper process per capture");
        assert!(!path.exists(), "no PNG after three failures");
        let logged = events(&trace);
        assert_eq!(counted(&logged, "raise"), 3);
        assert_eq!(counted(&logged, "copy:False"), 3);
    }

    #[test]
    fn test_focus_off_refuses_background_without_raising_or_copying() {
        let tmp = temp_dir("capture-focus-off");
        let path = tmp.0.join("capture.png");
        let trace = tmp.0.join("capture.txt");
        let runner = SimRunner {
            failures: 0,
            phase: "during",
            trace: trace.clone(),
            calls: Cell::new(0),
        };
        let message = screenshot(&runner, 42, &path, false)
            .expect_err("a background window is refused")
            .to_string();
        assert!(
            message.contains("Capture failed after 1 attempt(s)"),
            "{message}"
        );
        assert!(message.contains("foreground before capture"), "{message}");
        assert!(!path.exists(), "nothing saved");
        assert!(
            !trace.exists(),
            "no raise, no keys and no copy when focus is off"
        );
    }

    #[test]
    fn test_path_validation_runs_before_the_helper() {
        let tmp = temp_dir("capture-validation");
        let path = tmp.0.join("capture.png");
        let runner = CannedRunner::ok("{}");
        let message = screenshot(&runner, 42, &path.with_extension("jpg"), true)
            .expect_err("a .jpg destination is refused")
            .to_string();
        assert_eq!(message, "screenshot path must end in .png");
        fs::write(&path, b"original").expect("existing destination");
        let message = screenshot(&runner, 42, &path, true)
            .expect_err("an existing destination is refused")
            .to_string();
        assert_eq!(message, "screenshot destination already exists");
        assert_eq!(runner.calls.get(), 0, "the helper is never started");
        assert_eq!(fs::read(&path).expect("read destination"), b"original");
    }

    #[test]
    fn test_runner_timeout_reports_window_capture_timed_out() {
        let tmp = temp_dir("capture-timeout");
        let path = tmp.0.join("capture.png");
        let runner = CannedRunner::timed_out();
        let message = screenshot(&runner, 42, &path, true)
            .expect_err("a timed-out run surfaces")
            .to_string();
        assert_eq!(message, "window capture timed out");
        assert_eq!(runner.calls.get(), 1);
        assert!(!path.exists(), "a timed-out capture leaves no PNG");
    }

    #[test]
    fn test_system_runner_reports_the_raw_exit_code() {
        let output = SystemRunner
            .run(
                "exit 7",
                &BTreeMap::from_iter(std::env::vars_os()),
                Duration::from_secs(30),
            )
            .expect("powershell runs");
        assert_eq!(output.code, 7);
    }

    #[test]
    fn test_system_runner_kills_a_script_that_overruns_the_timeout() {
        let started = Instant::now();
        let outcome = SystemRunner.run(
            "Start-Sleep -Seconds 30; 1",
            &BTreeMap::from_iter(std::env::vars_os()),
            Duration::from_millis(400),
        );
        assert_eq!(outcome, Err(RunError::TimedOut));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the child was killed at the timeout, not awaited"
        );
    }

    #[test]
    fn test_result_keys_are_path_pid_then_the_helpers_order() {
        let tmp = temp_dir("capture-key-order");
        let path = tmp.0.join("shot.png");
        let runner = SavingRunner {
            path: path.clone(),
            bytes: b"\x89PNG\r\n\x1a\nfake",
            stdout: r#"{"height":16,"attempts":2,"width":16}"#,
            calls: Cell::new(0),
        };
        let result = screenshot(&runner, 7, &path, true).expect("capture succeeds");
        let keys: Vec<&str> = result
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["path", "pid", "height", "attempts", "width"],
            "helper keys keep their own order"
        );
        let written = result["path"].as_str().expect("path string").to_owned();
        assert_eq!(PathBuf::from(&written), resolve_py(&path));
        assert!(!written.starts_with(r"\\?\"), "plain path: {written}");
        // An empty file counts as no PNG at all.
        let empty = tmp.0.join("empty.png");
        let saver = SavingRunner {
            path: empty.clone(),
            bytes: b"",
            stdout: r#"{"width":16,"height":16,"attempts":1}"#,
            calls: Cell::new(0),
        };
        let message = screenshot(&saver, 7, &empty, false)
            .expect_err("an empty file is not a PNG")
            .to_string();
        assert_eq!(message, "window capture did not produce a PNG");
    }

    #[test]
    fn test_png_suffix_is_case_insensitive_and_needs_a_name() {
        let tmp = temp_dir("capture-suffix");
        let runner = CannedRunner::ok("{}");
        let message = screenshot(&runner, 7, &tmp.0.join(".png"), false)
            .expect_err("a file named exactly .png has no suffix")
            .to_string();
        assert_eq!(message, "screenshot path must end in .png");
        assert_eq!(runner.calls.get(), 0, "refused before the helper runs");
        // `.PNG` is accepted: the helper runs, and its missing file is reported.
        let upper = tmp.0.join("shot.PNG");
        let saver = SavingRunner {
            path: upper.clone(),
            bytes: b"",
            stdout: r#"{"width":16,"height":16,"attempts":1}"#,
            calls: Cell::new(0),
        };
        let message = screenshot(&saver, 7, &upper, false)
            .expect_err("the runner saved nothing")
            .to_string();
        assert_eq!(message, "window capture did not produce a PNG");
        assert_eq!(saver.calls.get(), 1, "a .PNG destination is accepted");
    }

    #[test]
    fn test_resolve_py_gives_a_plain_absolute_path_for_a_missing_file() {
        let tmp = temp_dir("capture-resolve");
        let base = strip_verbatim(&fs::canonicalize(&tmp.0).expect("canonical temp dir"));
        let missing = tmp.0.join("nested").join("deeper").join("shot.png");
        let resolved = resolve_py(&missing);
        assert!(resolved.is_absolute(), "absolute: {}", resolved.display());
        assert_eq!(
            resolved,
            base.join("nested").join("deeper").join("shot.png")
        );
        assert!(
            !resolved.display().to_string().starts_with(r"\\?\"),
            "no verbatim prefix: {}",
            resolved.display()
        );
        let relative = resolve_py(Path::new("relative-shot.png"));
        assert!(relative.is_absolute(), "a relative path is resolved");
        assert_eq!(
            relative.file_name().unwrap(),
            OsStr::new("relative-shot.png")
        );
        assert_eq!(
            resolve_py(&tmp.0.join("a/../b.png")),
            base.join("b.png"),
            "`..` is collapsed lexically"
        );
    }

    /// The simulated desktop of Python's
    /// `test_capture_passes_paths_as_data_and_checks_output`: it saves a PNG at
    /// the path it finds in the child environment, and fails the test if the
    /// destination reached the helper's command line instead.
    struct DataRunner {
        calls: Cell<usize>,
    }

    impl ScriptRunner for DataRunner {
        fn run(
            &self,
            script: &str,
            env: &BTreeMap<OsString, OsString>,
            _timeout: Duration,
        ) -> Result<ScriptOutput, RunError> {
            self.calls.set(self.calls.get() + 1);
            let path = env
                .get(OsStr::new("DCSCTL_CAPTURE_PATH"))
                .expect("the destination travels as data");
            let text = path.to_string_lossy().into_owned();
            assert!(
                !script.contains(&text),
                "the destination must not reach the command line: {text}"
            );
            assert_eq!(
                env.get(OsStr::new("DCSCTL_CAPTURE_PID"))
                    .map(|value| value.to_string_lossy().into_owned()),
                Some("42".to_owned()),
                "the pid travels as data too"
            );
            fs::write(path, b"PNG").expect("write the simulated PNG");
            Ok(ScriptOutput {
                stdout: r#"{"width":640,"height":480}"#.to_owned(),
                stderr: String::new(),
                code: 0,
            })
        }
    }

    #[test]
    fn test_capture_passes_paths_as_data_and_checks_output() {
        let tmp = temp_dir("capture-data");
        let output = tmp.0.join("capture $(special).png");
        let runner = DataRunner {
            calls: Cell::new(0),
        };
        let result = screenshot(&runner, 42, &output, false).expect("capture");
        assert_eq!(
            result["width"],
            json!(640),
            "the helper's keys come through"
        );
        assert_eq!(result["height"], json!(480));
        assert_eq!(result["pid"], json!(42));
        assert_eq!(
            result["path"].as_str().expect("a path"),
            resolve_py(&output).display().to_string(),
            "the resolved destination is reported"
        );
        assert_eq!(
            fs::read(&output).expect("read the PNG"),
            b"PNG",
            "the helper wrote the file the path named"
        );
        // Python's second call raises: the destination exists, so production
        // refuses before the helper runs.
        let message = screenshot(&runner, 42, &output, false)
            .expect_err("an existing destination is refused");
        assert_eq!(message.to_string(), "screenshot destination already exists");
        assert_eq!(runner.calls.get(), 1, "no second helper run");
    }
}
