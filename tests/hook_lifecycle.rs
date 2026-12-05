//! The real GameGUI hook, driven by `tests/hook_lifecycle.lua`.
//!
//! That Lua file runs the shipped `hook/dcsctl_hook.lua` under standalone Lua
//! 5.1 with mocked `DCS`, `GUI` and socket boundaries, and asserts the
//! lifecycle ticks, join/slot/FLY flow and camera behaviour. It launches no
//! DCS and opens no network socket, so this test only needs a `lua` on PATH.
//!
//! Runs `lua tests/hook_lifecycle.lua` from the repository root, so its
//! relative `require`/path assumptions hold, with a 10 s limit. When no Lua
//! interpreter is on PATH the test prints a skip line to stderr and returns,
//! the way the removed `tests/test_hook.py` did.

#![cfg(windows)]

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// How long the Lua script may run before the test kills it.
const LIMIT: Duration = Duration::from_secs(10);

/// Text the Lua script prints when its camera assertions pass.
const PASSED: &str = "hook camera checks passed";

/// Drain a child pipe on its own thread, so a chatty Lua script never blocks
/// on a full pipe buffer while the parent waits for the exit status.
fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

/// Read a drained pipe as text.
fn text(handle: thread::JoinHandle<Vec<u8>>) -> String {
    String::from_utf8_lossy(&handle.join().expect("read the drained pipe")).into_owned()
}

#[test]
fn hook_lifecycle_passes_under_standalone_lua() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut child = match Command::new("lua")
        .arg("tests/hook_lifecycle.lua")
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            eprintln!("skip: `lua` is not on PATH (standalone Lua 5.1 is required)");
            return;
        }
    };
    let stdout = drain(child.stdout.take().expect("piped stdout"));
    let stderr = drain(child.stderr.take().expect("piped stderr"));
    let deadline = Instant::now() + LIMIT;
    let status = loop {
        match child.try_wait().expect("wait for lua") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "`lua tests/hook_lifecycle.lua` exceeded {LIMIT:?}\n  stdout {}\n  stderr {}",
                    text(stdout),
                    text(stderr)
                );
            }
            None => thread::sleep(Duration::from_millis(25)),
        }
    };
    let (stdout, stderr) = (text(stdout), text(stderr));
    assert!(
        status.success(),
        "`lua tests/hook_lifecycle.lua` exited {status}\n  stdout {stdout}\n  stderr {stderr}"
    );
    assert!(
        stdout.contains(PASSED),
        "`lua tests/hook_lifecycle.lua` printed no {PASSED:?}\n  stdout {stdout}\n  stderr {stderr}"
    );
}
