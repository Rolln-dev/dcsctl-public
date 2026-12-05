//! dcsctl — Rust port of the DCS World control tool.
//!
//! Library crate shared by the `dcsctl` and `dcsctl-mcp` binaries. The modules
//! map one-to-one onto the frozen Python package (`dcsctl/`), which is the
//! specification: same config file, same hook wire format, same text edits to
//! `serverSettings.lua`, same error text. Nothing in this crate starts DCS;
//! `client` opens a short-lived TCP request to the in-DCS hook, and
//! `serversettings`/`hookinstall` read and write files under a profile writedir.
//! `harness` polls a profile log and keeps byte-for-byte recovery snapshots of
//! the managed hook and config files under `<writedir>/.dcsctl-harness/`.
//! `process` launches and terminates DCS processes on the host and `capture`
//! reads the desktop through a PowerShell helper: both shell out, are
//! Windows-only, and have host side effects (new processes, PNG files).
//! `control` composes all of them into the profile-routing operations the
//! CLI and MCP layers expose: lifecycle, hook calls, camera, capture, and
//! harness installs. It reaches the host only through the seams
//! `control::HookClient`, `control::Clock`, `process::Host` and
//! `capture::ScriptRunner`, so `control` tests with no network, no process,
//! and no real time.
//! `scenario` runs a bounded list of declared profile/operation/args steps
//! against initially stopped profiles, writing a redacted JSON report to disk
//! after every step and always stopping and restoring what the run touched.
//! `trial` runs Lua against an unchanged mission on a server profile: it loads
//! the mission, injects each step through the hook's `lua.exec` while paused,
//! runs the sim to a model-time, script-error, event or wall deadline, and
//! reports the steps, the script errors and event lines found in the new log
//! bytes, and that window's byte offsets for `harness` and moose-mcp to reread.

//! `cli` is the `dcsctl` front end: a hand-written port of the Python `argparse` parser that routes each
//! subcommand to `control` and prints Python's output text and exit codes.
//! `mcp` is the `dcsctl-mcp` front end: an `rmcp` stdio server whose tool data,
//! argument validation and result text are the frozen Python MCP server's.
pub mod capture;
pub mod cli;
pub mod client;
pub mod config;
pub mod control;
pub mod harness;
pub mod hookinstall;
pub mod mcp;
pub mod process;
pub mod record;
pub mod scenario;
pub mod serversettings;

pub mod trial;
pub mod wgc;

/// Crate version, matching the Python package `__version__`.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Python-compatible text and JSON formatting shared by the ported modules.
///
/// The wire format and file bytes must match Python byte for byte, so the
/// serialization rules of `json.dumps` (ensure_ascii, `", "`/`": "` separators,
/// float `repr`) and of `Path.read_text`/`write_text` (universal newlines plus
/// the Windows `\n` → `\r\n` translation on write) are reproduced here.
pub(crate) mod pyfmt {
    use std::io::Read;
    use std::path::Path;

    use serde_json::{Map, Value};

    /// Serialize like Python `json.dumps` with default settings: insertion
    /// order, `", "` item and `": "` key separators, `ensure_ascii=True`
    /// (non-ASCII as `\uXXXX`, astral chars as surrogate pairs), floats via
    /// Python `repr` (shortest round-trip, exponent form outside 1e-4..1e16).
    pub(crate) fn dumps(value: &Value) -> String {
        let mut out = String::new();
        write_value(value, &mut out);
        out
    }

    fn write_value(value: &Value, out: &mut String) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(true) => out.push_str("true"),
            Value::Bool(false) => out.push_str("false"),
            Value::Number(n) => write_number(n, out),
            Value::String(s) => write_str(s, out),
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_value(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                for (i, (key, item)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_str(key, out);
                    out.push_str(": ");
                    write_value(item, out);
                }
                out.push('}');
            }
        }
    }

    fn write_str(s: &str, out: &mut String) {
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c if (c as u32) >= 0x7f => {
                    let cp = c as u32;
                    if cp < 0x10000 {
                        out.push_str(&format!("\\u{cp:04x}"));
                    } else {
                        let v = cp - 0x10000;
                        out.push_str(&format!(
                            "\\u{:04x}\\u{:04x}",
                            0xd800 + (v >> 10),
                            0xdc00 + (v & 0x3ff)
                        ));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }

    /// Serialize like Python `json.dumps(value, indent=2)`: two spaces per
    /// nesting level, one item per line, `": "` key separator, `,` (with no
    /// trailing space) at the end of every item but the last, `{}` and `[]`
    /// for empty containers, and no trailing newline. Strings and numbers use
    /// the same code [`dumps`] does, so the bytes match Python's report files.
    pub(crate) fn dumps_indent(value: &Value) -> String {
        let mut out = String::new();
        write_indented(value, 0, &mut out);
        out
    }

    /// Write `value` at nesting depth `depth` in the `indent=2` layout,
    /// delegating scalars and empty containers to [`write_value`].
    fn write_indented(value: &Value, depth: usize, out: &mut String) {
        let newline = |out: &mut String, depth: usize| {
            out.push('\n');
            for _ in 0..depth {
                out.push_str("  ");
            }
        };
        let (open, closing) = match value {
            Value::Array(items) if !items.is_empty() => ('[', ']'),
            Value::Object(map) if !map.is_empty() => ('{', '}'),
            // Scalars and empty containers are written inline, as Python does.
            _ => {
                write_value(value, out);
                return;
            }
        };
        out.push(open);
        if let Value::Array(items) = value {
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_indented(item, depth + 1, out);
            }
        } else if let Value::Object(map) = value {
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_str(key, out);
                out.push_str(": ");
                write_indented(item, depth + 1, out);
            }
        }
        newline(out, depth);
        out.push(closing);
    }

    /// Write a JSON number the way `json.dumps` does: integers exactly, floats
    /// through [`py_float`].
    fn write_number(number: &serde_json::Number, out: &mut String) {
        if let Some(i) = number.as_i64() {
            out.push_str(&i.to_string());
        } else if let Some(u) = number.as_u64() {
            out.push_str(&u.to_string());
        } else if let Some(f) = number.as_f64() {
            out.push_str(&py_float(f));
        }
    }

    /// Format an `f64` exactly like Python `repr(float)` / `json.dumps`.
    pub(crate) fn py_float(v: f64) -> String {
        if v.is_nan() {
            return "NaN".into();
        }
        if v.is_infinite() {
            return if v > 0.0 {
                "Infinity".into()
            } else {
                "-Infinity".into()
            };
        }
        if v == 0.0 {
            return if v.is_sign_negative() {
                "-0.0".into()
            } else {
                "0.0".into()
            };
        }
        let neg = v < 0.0;
        let a = v.abs();
        // Rust's `{:e}` produces the same shortest round-trip digits Python's
        // repr uses; re-flow them into Python's fixed/exponent thresholds.
        let sci = format!("{a:e}");
        let (mant, exps) = sci.split_once('e').expect("rust float exponent format");
        let exp: i32 = exps.parse().expect("rust float exponent digits");
        let sign = if neg { "-" } else { "" };
        if a >= 1e16 || a < 1e-4 {
            let eabs = exp.unsigned_abs();
            let pad = if eabs < 10 { "0" } else { "" };
            format!(
                "{sign}{mant}e{}{pad}{eabs}",
                if exp < 0 { "-" } else { "+" }
            )
        } else {
            let digits: String = mant.chars().filter(|c| *c != '.').collect();
            let point = exp + 1; // digit index just past the decimal point
            if point <= 0 {
                format!("{sign}0.{}{}", "0".repeat((-point) as usize), digits)
            } else if (point as usize) >= digits.len() {
                format!(
                    "{sign}{}{}.0",
                    digits,
                    "0".repeat(point as usize - digits.len())
                )
            } else {
                let p = point as usize;
                format!("{sign}{}.{}", &digits[..p], &digits[p..])
            }
        }
    }

    /// Quote a string the way Python `repr(str)` does (single quotes unless the
    /// text contains `'` but no `"`; escapes for backslash, quote, `\n\r\t`,
    /// and control characters as `\xNN`).
    pub(crate) fn repr_str(s: &str) -> String {
        let quote = if s.contains('\'') && !s.contains('"') {
            '"'
        } else {
            '\''
        };
        let mut out = String::new();
        out.push(quote);
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                c if c == quote => {
                    out.push('\\');
                    out.push(c);
                }
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 || c == '\u{7f}' => {
                    out.push_str(&format!("\\x{:02x}", c as u32))
                }
                c => out.push(c),
            }
        }
        out.push(quote);
        out
    }

    /// Format bytes the way Python `repr(bytes)` does, e.g. `b'-not json'`.
    pub(crate) fn repr_bytes(b: &[u8]) -> String {
        let quote = if b.contains(&b'\'') && !b.contains(&b'"') {
            b'"'
        } else {
            b'\''
        };
        let mut out = String::from("b");
        out.push(char::from(quote));
        for &byte in b {
            match byte {
                b'\\' => out.push_str("\\\\"),
                b if b == quote => {
                    out.push('\\');
                    out.push(char::from(byte));
                }
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                0x20..=0x7e => out.push(char::from(byte)),
                _ => out.push_str(&format!("\\x{byte:02x}")),
            }
        }
        out.push(char::from(quote));
        out
    }

    /// Read a UTF-8 file the way Python `Path.read_text` does: strict UTF-8
    /// with universal newlines (`\r\n` and lone `\r` become `\n`).
    pub(crate) fn read_text_py(path: &Path) -> std::io::Result<String> {
        let mut buf = Vec::new();
        std::fs::File::open(path)?.read_to_end(&mut buf)?;
        let text = String::from_utf8(buf)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        Ok(normalize_newlines(&text))
    }

    /// Convert decoded text to the bytes Python `Path.write_text` would place
    /// on disk on Windows (universal-newline normalize, then `\n` → `\r\n`).
    pub(crate) fn to_write_bytes_py(text: &str) -> Vec<u8> {
        normalize_newlines(text).replace('\n', "\r\n").into_bytes()
    }

    /// Write a file the way Python `Path.write_text` does on Windows.
    pub(crate) fn write_text_py(path: &Path, text: &str) -> std::io::Result<()> {
        std::fs::write(path, to_write_bytes_py(text))
    }

    fn normalize_newlines(text: &str) -> String {
        text.replace("\r\n", "\n").replace('\r', "\n")
    }

    /// Build a JSON object from ordered `(key, value)` pairs (insertion order
    /// is significant: dict order reaches the wire and the tests).
    pub(crate) fn object(pairs: impl IntoIterator<Item = (String, Value)>) -> Value {
        let mut map = Map::new();
        for (k, v) in pairs {
            map.insert(k, v);
        }
        Value::Object(map)
    }
}

/// Shared test helpers: uniquely named temp directories and the byte-exact
/// golden outputs captured from the Python implementation (`src/goldens.json`).
#[cfg(test)]
pub(crate) mod testutil {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    pub(crate) struct TempDir(pub(crate) PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Create a temp dir with a normalized long path; removed when the guard drops.
    /// Windows runners may provide an 8.3 alias in TEMP, while production reports
    /// resolved paths, so fixtures must use the same path spelling.
    pub(crate) fn temp_dir(label: &str) -> TempDir {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("dcsctl-test-{label}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDir(crate::capture::resolve_py(&path))
    }

    /// Golden strings produced by the Python modules on the same inputs.
    pub(crate) fn goldens() -> serde_json::Value {
        serde_json::from_str(include_str!("goldens.json")).expect("valid goldens.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_matches_public_release() {
        assert_eq!(version(), "0.3.2");
    }

    #[test]
    fn py_float_matches_python_repr() {
        for (v, want) in [
            (10.0, "10.0"),
            (0.1, "0.1"),
            (-0.0, "-0.0"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1e17, "1e+17"),
            (1e-4, "0.0001"),
            (1e-5, "1e-05"),
            (3.5e-7, "3.5e-07"),
            (-2.5e-8, "-2.5e-08"),
            (1234.5, "1234.5"),
            (2.0, "2.0"),
        ] {
            assert_eq!(pyfmt::py_float(v), want, "float {v}");
        }
    }
}
