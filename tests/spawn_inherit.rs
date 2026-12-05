//! A process `SystemHost::spawn` starts must not inherit dcsctl's stdout.
//!
//! Found live on 2026-11-03: `dcsctl start | Out-Null` blocked until DCS
//! exited, because std's `CreateProcess` inherits every inheritable handle and
//! DCS kept PowerShell's pipe open. Python's `close_fds=True` returns at once.
//!
//! The test re-runs this test binary as a child with stdout piped. The child
//! spawns a grandchild that lives about 3 s and exits at once. The parent's
//! read of the pipe must reach end of file well before the grandchild ends.

#![cfg(windows)]

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use dcsctl::process::{Host, SystemHost, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};

/// Environment variable that switches this test into its child role.
const CHILD_ROLE: &str = "DCSCTL_SPAWN_INHERIT_CHILD";

/// A grandchild that lives about 3 s: four pings one second apart.
fn spawn_grandchild() {
    let args = ["/c".to_owned(), "ping -n 4 127.0.0.1 >nul".to_owned()];
    SystemHost
        .spawn(
            Path::new(r"C:\Windows\System32\cmd.exe"),
            &args,
            Path::new(r"C:\Windows\System32"),
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
        )
        .expect("spawn cmd.exe");
}

#[test]
fn spawned_process_does_not_hold_stdout_pipe() {
    if std::env::var_os(CHILD_ROLE).is_some() {
        spawn_grandchild();
        println!("spawned");
        return;
    }
    let started = Instant::now();
    let mut child = Command::new(std::env::current_exe().expect("test binary path"))
        .args([
            "--exact",
            "spawned_process_does_not_hold_stdout_pipe",
            "--nocapture",
        ])
        .env(CHILD_ROLE, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("run child role");
    let mut out = String::new();
    child
        .stdout
        .take()
        .expect("piped stdout")
        .read_to_string(&mut out)
        .expect("read child stdout");
    let elapsed = started.elapsed();
    assert!(
        child.wait().expect("child exit").success(),
        "child role failed: {out}"
    );
    assert!(out.contains("spawned"), "child role did not spawn: {out}");
    assert!(
        elapsed < Duration::from_millis(2000),
        "stdout reached EOF only after {elapsed:?}: the grandchild inherited the pipe"
    );
}
