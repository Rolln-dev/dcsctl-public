//! TCP/JSON client for the in-DCS dcsctl hook (Rust port of `dcsctl/client.py`).
//!
//! Sends one newline-delimited JSON request per connection and reads one
//! newline-delimited JSON reply, matching `hook/dcsctl_hook.lua`. The request
//! bytes are serialized exactly like Python `json.dumps` (key order
//! `token`/`cmd`/`args`, `", "`/`": "` separators, non-ASCII escaped) so the
//! wire format is byte-identical. Opens short-lived TCP connections only.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde_json::{json, Value};
use thiserror::Error;

use crate::pyfmt;

/// The hook returned `{ok: false}` or answered something unusable
/// (Rust analogue of Python's `HookError`).
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HookError {
    /// A hook-level failure: `ok: false`, an empty reply, or a malformed reply.
    #[error("{message}")]
    Hook { message: String },
    /// No listener answered (server down, hook not installed, or not pumping);
    /// analogue of Python's `HookUnreachable` subclass.
    #[error("no response from hook at {host}:{port} ({reason}). Is this DCS profile running with the hook installed?")]
    Unreachable {
        host: String,
        port: u16,
        reason: String,
    },
}

/// Default request timeout, matching Python's `timeout: float = 5.0`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default `probe` timeout, matching Python's `timeout: float = 2.0`.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Build the exact request line: `json.dumps({"token", "cmd", "args"}, ...)`
/// plus the trailing newline. `None` args serialize as `{}`.
pub fn payload(token: &str, cmd: &str, args: Option<&Value>) -> String {
    let args = args
        .filter(|a| !a.is_null())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let request = pyfmt::object(vec![
        ("token".to_owned(), json!(token)),
        ("cmd".to_owned(), json!(cmd)),
        ("args".to_owned(), args),
    ]);
    pyfmt::dumps(&request) + "\n"
}

/// Invoke a hook verb and return its `result`, or raise a `HookError`.
pub fn call(
    host: &str,
    port: u16,
    token: &str,
    cmd: &str,
    args: Option<&Value>,
    timeout: Duration,
) -> Result<Value, HookError> {
    let request = payload(token, cmd, args);
    let mut stream = connect(host, port, timeout).map_err(|reason| HookError::Unreachable {
        host: host.to_owned(),
        port,
        reason,
    })?;
    stream
        .set_write_timeout(Some(timeout))
        .and_then(|()| stream.set_read_timeout(Some(timeout)))
        .and_then(|()| stream.write_all(request.as_bytes()))
        .map_err(|e| HookError::Unreachable {
            host: host.to_owned(),
            port,
            reason: e.to_string(),
        })?;

    // Read until the first newline, like Python's 4096-byte recv loop.
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.contains(&b'\n') {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => {
                return Err(HookError::Unreachable {
                    host: host.to_owned(),
                    port,
                    reason: e.to_string(),
                })
            }
        }
    }

    let line = first_stripped_line(&buf);
    if line.is_empty() {
        return Err(HookError::Hook {
            message: format!("empty reply from hook at {host}:{port}"),
        });
    }
    let reply: Value = serde_json::from_slice(line).map_err(|e| HookError::Hook {
        message: format!("malformed reply: {} ({})", pyfmt::repr_bytes(line), e),
    })?;
    if !truthy(reply.get("ok")) {
        let message = match reply.get("error") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => pyfmt::dumps(v),
            None => "unknown hook error".to_owned(),
        };
        return Err(HookError::Hook { message });
    }
    Ok(reply.get("result").cloned().unwrap_or(Value::Null))
}

/// Return `true` if the hook answers `ping` with `"pong"`.
pub fn probe(host: &str, port: u16, token: &str, timeout: Duration) -> bool {
    matches!(call(host, port, token, "ping", None, timeout), Ok(value) if value == json!("pong"))
}

/// Python truthiness for a hook value: missing, `null`, `false`, `0`, `""`,
/// `[]` and `{}` are falsy. `control` uses it for every `live.get(...)` that
/// Python reads in a boolean context, not only the `ok` field.
pub(crate) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `bytes(buf).split(b"\n", 1)[0].strip()`: the first line, ASCII whitespace trimmed.
fn first_stripped_line(buf: &[u8]) -> &[u8] {
    let line = buf.split(|b| *b == b'\n').next().unwrap_or(&[]);
    let start = line
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(line.len());
    let end = line
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(start);
    &line[start..end]
}

/// Resolve `host` and connect with a timeout, trying every resolved address
/// like Python's `socket.create_connection`.
fn connect(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let addrs: Vec<SocketAddr> = match (host, port).to_socket_addrs() {
        Ok(addrs) => addrs.collect(),
        Err(e) => return Err(e.to_string()),
    };
    let mut last = String::from("no address resolved");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::goldens;
    use std::net::TcpListener;
    use std::thread;

    /// Accept one connection; return the request bytes received and reply with `response`.
    fn serve_once(listener: &TcpListener, response: &[u8]) -> Vec<u8> {
        let response = response.to_vec();
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        while !buf.contains(&b'\n') {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
        let _ = stream.write_all(&response);
        drop(stream);
        buf
    }

    fn bound() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        (listener, port)
    }

    #[test]
    fn test_payload_matches_python_golden_bytes() {
        let g = goldens();
        assert_eq!(payload("tok", "ping", None), g["p1"].as_str().unwrap());
    }

    #[test]
    fn test_payload_unicode_and_floats_match_python_golden_bytes() {
        // Same key insertion order as the Python fixture; values exercise
        // ensure_ascii escaping (surrogate pairs) and float repr formatting.
        let args = json!({
            "pose": {
                "position": {"x": 10.0, "y": 0.1, "z": -0.0},
                "forward": {"x": 1, "y": 0, "z": 0},
                "big": 1e16,
                "edge15": 1e15,
                "e17": 1e17,
                "small": 3.5e-7,
                "tiny": 1e-5,
                "exp4": 1e-4,
                "neg": -2.5e-8,
                "bignum": 12345678901234567890u64,
                "on": true,
                "off": false,
                "none": null,
                "list": [1, 2.0, "x"],
                "s": "li\nne\t\rc\u{e9} \u{4e2d} \u{1F600}\ndel\u{7f}end",
            },
        });
        let token = "a\"b\\c\u{2014}h\u{e9}llo";
        assert_eq!(
            payload(token, "camera.set", Some(&args)),
            goldens()["p2"].as_str().unwrap()
        );
    }

    #[test]
    fn test_call_sends_golden_payload_and_returns_result() {
        let (listener, port) = bound();
        let golden = goldens()["p1"].as_str().unwrap().to_owned();
        let server =
            thread::spawn(move || serve_once(&listener, b"{\"ok\": true, \"result\": \"pong\"}\n"));
        let result = call("127.0.0.1", port, "tok", "ping", None, DEFAULT_TIMEOUT).expect("call");
        assert_eq!(result, json!("pong"));
        assert_eq!(
            String::from_utf8(server.join().expect("server")).expect("utf8"),
            golden
        );
    }

    #[test]
    fn test_result_object_preserves_key_order() {
        let (listener, port) = bound();
        let server = thread::spawn(move || {
            serve_once(
                &listener,
                b"{\"ok\": true, \"result\": {\"z\": 1, \"a\": 2, \"m\": 3}}\n",
            )
        });
        let result = call("127.0.0.1", port, "", "x", None, DEFAULT_TIMEOUT).expect("call");
        let keys: Vec<&str> = result
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["z", "a", "m"]);
        server.join().expect("server");
    }

    #[test]
    fn test_ok_false_reports_hook_error_and_default() {
        let (listener, port) = bound();
        let server = thread::spawn(move || {
            serve_once(&listener, b"{\"ok\": false, \"error\": \"bad verb\"}\n")
        });
        let err = call("127.0.0.1", port, "", "x", None, DEFAULT_TIMEOUT).expect_err("must fail");
        assert_eq!(err.to_string(), "bad verb");
        server.join().expect("server");

        let (listener, port) = bound();
        let server = thread::spawn(move || serve_once(&listener, b"{\"ok\": false}\n"));
        let err = call("127.0.0.1", port, "", "x", None, DEFAULT_TIMEOUT).expect_err("must fail");
        assert_eq!(err.to_string(), "unknown hook error");
        server.join().expect("server");
    }

    #[test]
    fn test_empty_reply_is_hook_error() {
        let (listener, port) = bound();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf); // consume the request, then close without writing
        });
        let err = call("127.0.0.1", port, "", "x", None, DEFAULT_TIMEOUT).expect_err("must fail");
        assert_eq!(
            err.to_string(),
            format!("empty reply from hook at 127.0.0.1:{port}")
        );
        server.join().expect("server");
    }

    #[test]
    fn test_malformed_reply_matches_python_message_shape() {
        let (listener, port) = bound();
        let server = thread::spawn(move || serve_once(&listener, b"-not json\n"));
        let err = call("127.0.0.1", port, "", "x", None, DEFAULT_TIMEOUT).expect_err("must fail");
        // Python: f"malformed reply: {line!r} ({exc})" with a bytes repr for the line.
        let prefix = format!(
            "malformed reply: {} (",
            goldens()["bytes_repr"].as_str().unwrap()
        );
        let message = err.to_string();
        assert!(message.starts_with(&prefix), "{message}");
        assert!(message.ends_with(')'), "{message}");
        server.join().expect("server");
    }

    #[test]
    fn test_first_line_wins_and_surrounding_whitespace_is_stripped() {
        let (listener, port) = bound();
        let server = thread::spawn(move || {
            serve_once(&listener, b"  {\"ok\": true, \"result\": 7}  \nsecond\n")
        });
        assert_eq!(
            call("127.0.0.1", port, "", "x", None, DEFAULT_TIMEOUT).expect("call"),
            json!(7)
        );
        server.join().expect("server");
    }

    #[test]
    fn test_closed_port_is_unreachable_with_python_text() {
        let (_, port) = bound(); // bind then drop, so the port is closed
        let err =
            call("127.0.0.1", port, "", "ping", None, DEFAULT_TIMEOUT).expect_err("must fail");
        let message = err.to_string();
        assert!(
            message.starts_with(&format!("no response from hook at 127.0.0.1:{port} (")),
            "{message}"
        );
        assert!(
            message.ends_with("). Is this DCS profile running with the hook installed?"),
            "{message}"
        );
        assert!(matches!(err, HookError::Unreachable { .. }));
    }

    #[test]
    fn test_probe_answers() {
        let (listener, port) = bound();
        let server =
            thread::spawn(move || serve_once(&listener, b"{\"ok\": true, \"result\": \"pong\"}\n"));
        assert!(probe("127.0.0.1", port, "", PROBE_TIMEOUT));
        server.join().expect("server");

        let (listener, port) = bound();
        let server =
            thread::spawn(move || serve_once(&listener, b"{\"ok\": true, \"result\": \"PONG\"}\n"));
        assert!(!probe("127.0.0.1", port, "", PROBE_TIMEOUT));
        server.join().expect("server");

        let (_, port) = bound();
        assert!(!probe("127.0.0.1", port, "", PROBE_TIMEOUT));
    }

    #[test]
    fn test_args_default_to_empty_object() {
        let request = pyfmt::object(vec![
            ("token".to_owned(), json!("")),
            ("cmd".to_owned(), json!("c")),
            ("args".to_owned(), json!({})),
        ]);
        assert_eq!(payload("", "c", None), pyfmt::dumps(&request) + "\n");
        assert_eq!(
            payload("", "c", Some(&json!({}))),
            pyfmt::dumps(&request) + "\n"
        );
    }
}
