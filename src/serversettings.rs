//! Read/modify a profile's `Config/serverSettings.lua` without a Lua runtime
//! (Rust port of `dcsctl/serversettings.py`).
//!
//! `serverSettings.lua` is a `cfg = { ... }` table DCS rewrites on every run.
//! Only three fields are ever touched — missionList, listStartIndex, current —
//! so instead of parsing arbitrary Lua this does targeted edits: a
//! brace-matched replacement of the missionList block and first-match updates
//! of the index fields (regex semantics preserved, including matching a
//! same-named key inside a nested table first). Every write makes a
//! `.lua.dcsctl.bak` and, if `luac` is on PATH, syntax-validates the result
//! before keeping it, restoring the backup on failure.
//!
//! Side effects: writes `serverSettings.lua` and its backup under the
//! profile's writedir; runs `luac -p` when available.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;

use crate::config::Profile;
use crate::pyfmt;

/// Missing settings file, failed reads, or a luac-rejected write.
#[derive(Debug, Error)]
pub enum SettingsError {
    /// The profile has no `Config/serverSettings.lua`.
    #[error("serverSettings.lua not found: {path}")]
    NotFound { path: String },
    /// The rewritten file failed `luac -p`; the backup was restored.
    #[error("refused to write serverSettings.lua — result failed luac syntax check (restored backup): {stderr}")]
    LuacFailed { stderr: String },
    /// Filesystem/UTF-8 failure (Python lets these escape uncaught).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The three fields dcsctl reads from `serverSettings.lua`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSettings {
    pub mission_list: Vec<String>,
    pub list_start_index: i64,
    pub current: i64,
}

/// Path to the profile's settings file.
fn settings_path(profile: &Profile) -> PathBuf {
    profile
        .writedir_path
        .join("Config")
        .join("serverSettings.lua")
}

/// Lua string unescape for the paths only (`\\` and possibly `\"`).
fn unescape(s: &str) -> String {
    s.replace("\\\\", "\\").replace("\\\"", "\"")
}

/// Lua string escape (inverse of `unescape`).
fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Advance past ASCII and Unicode whitespace, like the regex `\s*`.
fn skip_ws(text: &str, mut i: usize) -> usize {
    while let Some(c) = text[i..].chars().next() {
        if c.is_whitespace() {
            i += c.len_utf8();
        } else {
            break;
        }
    }
    i
}

/// Locate `[ "key" ] =` (whitespace-flexible, like `\[\s*"key"\s*\]\s*=`).
/// Returns the byte index of the `[` and of the position just after `=`.
fn find_assign(text: &str, key: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(rel) = text[from..].find('[') {
        let start = from + rel;
        let bytes = text.as_bytes();
        let mut j = skip_ws(text, start + 1);
        if bytes.get(j) == Some(&b'"') && text[j + 1..].starts_with(key) {
            j += 1 + key.len();
            if bytes.get(j) == Some(&b'"') {
                j = skip_ws(text, j + 1);
                if bytes.get(j) == Some(&b']') {
                    j = skip_ws(text, j + 1);
                    if bytes.get(j) == Some(&b'=') {
                        return Some((start, j + 1));
                    }
                }
            }
        }
        from = start + 1;
    }
    None
}

/// Locate `["key"] = { ... }` (first match). Returns
/// `(key_start, brace_open, brace_close)` with `brace_close` the byte index of
/// the matching `}`. Skips braces inside strings, like Python's scanner.
fn find_block(text: &str, key: &str) -> Option<(usize, usize, usize)> {
    let (start, after_eq) = find_assign(text, key)?;
    let open = text[after_eq..].find('{').map(|rel| after_eq + rel)?;
    let mut depth = 0usize;
    let mut j = open;
    let mut in_str = false;
    while j < text.len() {
        let c = text[j..].chars().next().expect("char at byte boundary");
        let n = c.len_utf8();
        if in_str {
            if c == '\\' {
                j += n;
                if let Some(next) = text[j..].chars().next() {
                    j += next.len_utf8();
                }
            } else {
                if c == '"' {
                    in_str = false;
                }
                j += n;
            }
        } else if c == '"' {
            in_str = true;
            j += n;
        } else if c == '{' {
            depth += 1;
            j += n;
        } else if c == '}' {
            depth -= 1;
            if depth == 0 {
                return Some((start, open, j));
            }
            j += n;
        } else {
            j += n;
        }
    }
    None
}

/// Find all Lua string literals in a slice, like the regex
/// `"((?:\\.|[^"\\])*)"` used by Python (DOTALL off: a backslash before a
/// newline leaves that opening quote unmatched). Returns raw (still escaped)
/// contents in scan order.
fn lua_strings(inner: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(rel) = inner[from..].find('"') {
        let start = from + rel;
        let mut j = start + 1;
        let mut close = None;
        while j < inner.len() {
            let c = inner[j..].chars().next().expect("char at byte boundary");
            let n = c.len_utf8();
            if c == '\\' {
                if j + n >= inner.len() || inner[j + n..].starts_with('\n') {
                    break;
                }
                j += n + inner[j + n..]
                    .chars()
                    .next()
                    .expect("char at byte boundary")
                    .len_utf8();
            } else if c == '"' {
                close = Some(j);
                break;
            } else {
                j += n;
            }
        }
        match close {
            Some(end) => {
                out.push(inner[start + 1..end].to_owned());
                from = end + 1;
            }
            None => from = start + 1,
        }
    }
    out
}

/// Read the first integer assigned to `["key"]` (first match wins, even from
/// a nested table — same as Python's regex `search`), or `default`.
fn find_int(text: &str, key: &str, default: i64) -> i64 {
    let mut from = 0;
    while let Some(rel) = text[from..].find('[') {
        let start = from + rel;
        let bytes = text.as_bytes();
        let mut j = skip_ws(text, start + 1);
        if bytes.get(j) == Some(&b'"') && text[j + 1..].starts_with(key) {
            j += 1 + key.len();
            if bytes.get(j) == Some(&b'"') {
                j = skip_ws(text, j + 1);
                if bytes.get(j) == Some(&b']') {
                    j = skip_ws(text, j + 1);
                    if bytes.get(j) == Some(&b'=') {
                        let p = skip_ws(text, j + 1);
                        let mut q = p;
                        if bytes.get(q) == Some(&b'-') {
                            q += 1;
                        }
                        let digits = q;
                        while bytes.get(q).is_some_and(u8::is_ascii_digit) {
                            q += 1;
                        }
                        if q > digits {
                            if let Ok(v) = text[p..q].parse() {
                                return v;
                            }
                        }
                    }
                }
            }
        }
        from = start + 1;
    }
    default
}

/// Render a missionList block with Python's exact layout (tab-indented).
fn render_mission_list(paths: &[String]) -> String {
    let mut lines = vec![String::from("\t[\"missionList\"] = "), String::from("\t{")];
    for (i, p) in paths.iter().enumerate() {
        lines.push(format!("\t\t[{}] = \"{}\",", i + 1, escape(p)));
    }
    lines.push(String::from("\t},"));
    lines.join("\n")
}

/// Replace the first integer assigned to `key`, or inject the field right
/// after the opening `cfg = {` when the pattern is absent.
fn set_int_field(text: &mut String, key: &str, value: i64) {
    let mut from = 0;
    while let Some(rel) = text[from..].find('[') {
        let start = from + rel;
        let bytes = text.as_bytes();
        let mut j = skip_ws(text, start + 1);
        if bytes.get(j) == Some(&b'"') && text[j + 1..].starts_with(key) {
            j += 1 + key.len();
            if bytes.get(j) == Some(&b'"') {
                j = skip_ws(text, j + 1);
                if bytes.get(j) == Some(&b']') {
                    j = skip_ws(text, j + 1);
                    if bytes.get(j) == Some(&b'=') {
                        let p = skip_ws(text, j + 1);
                        let mut q = p;
                        if bytes.get(q) == Some(&b'-') {
                            q += 1;
                        }
                        let digits = q;
                        while bytes.get(q).is_some_and(u8::is_ascii_digit) {
                            q += 1;
                        }
                        if q > digits {
                            text.replace_range(p..q, &value.to_string());
                            return;
                        }
                    }
                }
            }
        }
        from = start + 1;
    }
    // No integer found: inject right after the first `{` (re.sub count=1).
    if let Some(rel) = text.find('{') {
        text.insert_str(rel + 1, &format!("\n\t[\"{key}\"] = {value},"));
    }
}

/// Path of the `.lua.dcsctl.bak` backup (Python `with_suffix` semantics).
fn backup_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.ends_with(".lua") {
        path.with_file_name(format!("{name}.dcsctl.bak"))
    } else {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        path.with_file_name(format!("{stem}.lua.dcsctl.bak"))
    }
}

/// Read the profile's mission list and index fields.
pub fn read(profile: &Profile) -> Result<ServerSettings, SettingsError> {
    let path = settings_path(profile);
    if !path.is_file() {
        return Err(SettingsError::NotFound {
            path: path.display().to_string(),
        });
    }
    let text = pyfmt::read_text_py(&path)?;

    let mut mission_list = Vec::new();
    if let Some((_start, open, close)) = find_block(&text, "missionList") {
        mission_list = lua_strings(&text[open + 1..close])
            .iter()
            .map(|s| unescape(s))
            .collect();
    }
    Ok(ServerSettings {
        mission_list,
        list_start_index: find_int(&text, "listStartIndex", 1),
        current: find_int(&text, "current", 1),
    })
}

/// Targeted write of the three fields: replace the missionList block (or
/// inject it after `cfg = {`), set the index fields, back up, write, and
/// validate with `luac -p` when available (restoring the backup on failure).
pub fn write(
    profile: &Profile,
    mission_list: Option<&[String]>,
    list_start_index: Option<i64>,
    current: Option<i64>,
) -> Result<(), SettingsError> {
    let path = settings_path(profile);
    if !path.is_file() {
        return Err(SettingsError::NotFound {
            path: path.display().to_string(),
        });
    }
    let mut text = pyfmt::read_text_py(&path)?;

    if let Some(paths) = mission_list {
        let new_block = render_mission_list(paths);
        if let Some((key_start, _open, close)) = find_block(&text, "missionList") {
            let mut end = close + 1;
            if text.as_bytes().get(end) == Some(&b',') {
                end += 1;
            }
            text = format!(
                "{}{}{}",
                &text[..key_start],
                new_block.trim_start_matches('\t'),
                &text[end..]
            );
        } else if let Some(rel) = text.find('{') {
            text = format!("{}\n{}{}", &text[..rel + 1], new_block, &text[rel + 1..]);
        }
    }
    if let Some(v) = list_start_index {
        set_int_field(&mut text, "listStartIndex", v);
    }
    if let Some(v) = current {
        set_int_field(&mut text, "current", v);
    }

    // Backup, write, validate; restore on failure.
    let backup = backup_path(&path);
    fs::copy(&path, &backup)?;
    pyfmt::write_text_py(&path, &text)?;

    if let Some(luac) = find_program("luac") {
        let output = Command::new(luac)
            .args(["-p", &path.display().to_string()])
            .output()?;
        if !output.status.success() {
            fs::copy(&backup, &path)?;
            return Err(SettingsError::LuacFailed {
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
    }
    Ok(())
}

/// Ensure `mission_path` is in the list (case-insensitively, on POSIX-style
/// paths); return its 1-based index, appending and writing when new.
pub fn ensure_mission(profile: &Profile, mission_path: &str) -> Result<i64, SettingsError> {
    let s = read(profile)?;
    let norm: Vec<String> = s.mission_list.iter().map(|p| posix_lower(p)).collect();
    let target = posix_lower(mission_path);
    if let Some(i) = norm.iter().position(|p| *p == target) {
        return Ok(i as i64 + 1);
    }
    let new_list: Vec<String> = s
        .mission_list
        .into_iter()
        .chain(std::iter::once(mission_path.to_owned()))
        .collect();
    write(profile, Some(&new_list), None, None)?;
    Ok(new_list.len() as i64)
}

/// Python's `Path(p).as_posix().lower()`.
fn posix_lower(p: &str) -> String {
    p.replace('\\', "/").to_lowercase()
}

/// Locate an executable on PATH, like `shutil.which` (bare name first, then PATHEXT).
fn find_program(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    for dir in env::split_paths(&path) {
        let bare = dir.join(name);
        if bare.is_file() {
            return Some(bare);
        }
        for ext in pathext.split(';') {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pyfmt;
    use crate::testutil::{goldens, temp_dir};

    fn f1() -> String {
        [
            "cfg = {",
            "\t[\"plugins\"] = {",
            "\t\t[\"current\"] = 9,",
            "\t},",
            "\t[\"missionList\"] = {",
            "\t\t[1] = \"C:\\\\Saved Games\\\\DCS.Test\\\\Missions\\\\one.miz\",",
            "\t\t[2] = \"Missions\\\\we\\\"ird.miz\",",
            "\t\t[3] = \"C:\\\\Missions\\\\weird {folder}\\\\x.miz\",",
            "\t},",
            "\t[\"listStartIndex\"] = 1,",
            "\t[\"current\"] = 2,",
            "\t[\"autoStart\"] = false,",
            "}",
        ]
        .join("\r\n")
            + "\r\n"
    }

    fn f2() -> String {
        String::from("cfg = {\r\n\t[\"autoStart\"] = true,\r\n\t[\"current\"] = 5,\r\n}\r\n")
    }

    fn f3() -> String {
        String::from("cfg = { [\"missionList\"] = {[1] = \"one.miz\", [2] = \"two {brace}.miz\",}, [\"current\"] = 1, [\"listStartIndex\"] = 1, }\r\n")
    }

    fn profile_with(label: &str, content: &str) -> (crate::testutil::TempDir, Profile) {
        let dir = temp_dir(label);
        let config_dir = dir.0.join("Config");
        fs::create_dir_all(&config_dir).expect("create Config dir");
        fs::write(config_dir.join("serverSettings.lua"), content.as_bytes())
            .expect("write fixture");
        let profile = Profile {
            name: "test".to_owned(),
            writedir: "td".to_owned(),
            writedir_path: dir.0.clone(),
            host: "h".to_owned(),
            port: 1,
            token: String::new(),
            kind: "server".to_owned(),
            exe: PathBuf::from("C:/x/DCS_server.exe"),
            launch_args: Vec::new(),
        };
        (dir, profile)
    }

    fn settings_bytes(profile: &Profile) -> Vec<u8> {
        fs::read(settings_path(profile)).expect("read settings bytes")
    }

    fn golden_bytes(key: &str) -> Vec<u8> {
        pyfmt::to_write_bytes_py(goldens()[key].as_str().expect("golden text"))
    }

    #[test]
    fn test_read_fixture1_matches_python() {
        let (_dir, profile) = profile_with("settings-read1", &f1());
        let s = read(&profile).expect("read");
        let g = goldens();
        let want: Vec<String> = g["read1"]["mission_list"]
            .as_array()
            .expect("array")
            .iter()
            .map(|v| v.as_str().expect("str").to_owned())
            .collect();
        assert_eq!(s.mission_list, want);
        assert_eq!(s.list_start_index, 1);
        // Python's regex finds the nested plugins block's ["current"] = 9 first.
        assert_eq!(s.current, g["read1"]["current"].as_i64().unwrap());
    }

    #[test]
    fn test_read_defaults_when_fields_missing() {
        let (_dir, profile) = profile_with("settings-defaults", &f2());
        let s = read(&profile).expect("read");
        assert_eq!(s.mission_list, Vec::<String>::new());
        assert_eq!(s.list_start_index, 1);
        assert_eq!(s.current, 5);
    }

    #[test]
    fn test_write_mission_list_replaces_block() {
        let (_dir, profile) = profile_with("settings-w1", &f1());
        write(
            &profile,
            Some(&[
                "A/one.miz".into(),
                "C:\\tw\"o.miz".into(),
                "brace{}\"q.miz".into(),
            ]),
            None,
            None,
        )
        .expect("write");
        assert_eq!(settings_bytes(&profile), golden_bytes("w1"));
    }

    #[test]
    fn test_write_int_fields_uses_first_match() {
        let (_dir, profile) = profile_with("settings-w2", &f1());
        write(&profile, None, Some(3), Some(0)).expect("write");
        assert_eq!(settings_bytes(&profile), golden_bytes("w2"));
    }

    #[test]
    fn test_write_injects_mission_list_when_absent() {
        let (_dir, profile) = profile_with("settings-w3", &f2());
        write(&profile, Some(&["n.miz".to_owned()]), None, None).expect("write");
        assert_eq!(settings_bytes(&profile), golden_bytes("w3"));
    }

    #[test]
    fn test_set_int_field_injects_and_replaces() {
        let (_dir, profile) = profile_with("settings-w4", &f2());
        write(&profile, None, Some(2), Some(7)).expect("write");
        assert_eq!(settings_bytes(&profile), golden_bytes("w4"));
    }

    #[test]
    fn test_write_replaces_compact_block() {
        let (_dir, profile) = profile_with("settings-w5", &f3());
        write(
            &profile,
            Some(&[
                "one.miz".into(),
                "two {brace}.miz".into(),
                "three.miz".into(),
            ]),
            None,
            None,
        )
        .expect("write");
        assert_eq!(settings_bytes(&profile), golden_bytes("w5"));
    }

    #[test]
    fn test_backup_created_with_original_bytes() {
        let (_dir, profile) = profile_with("settings-backup", &f1());
        write(&profile, None, Some(1), None).expect("write");
        let backup = settings_path(&profile).with_file_name("serverSettings.lua.dcsctl.bak");
        assert_eq!(fs::read(&backup).expect("backup exists"), f1().as_bytes());
    }

    #[test]
    fn test_ensure_mission_existing_returns_index_without_writing() {
        let (_dir, profile) = profile_with("settings-ensure-f1", &f1());
        let index = ensure_mission(&profile, "c:\\saved games\\dcs.test\\missions\\one.miz")
            .expect("ensure");
        assert_eq!(index, goldens()["ensure_f1_index"].as_i64().unwrap());
        assert_eq!(settings_bytes(&profile), f1().as_bytes());
    }

    #[test]
    fn test_ensure_mission_appends_and_writes() {
        let (_dir, profile) = profile_with("settings-ensure-f3", &f3());
        let index = ensure_mission(&profile, "Missions/new.miz").expect("ensure");
        assert_eq!(index, goldens()["ensure_f3_index"].as_i64().unwrap());
        assert_eq!(settings_bytes(&profile), golden_bytes("ensure_f3"));
    }

    #[test]
    fn test_ensure_mission_matches_case_insensitively() {
        let (_dir, profile) = profile_with("settings-ensure-case", &f3());
        assert_eq!(
            ensure_mission(&profile, "Two {BRACE}.MIZ").expect("ensure"),
            2
        );
    }

    #[test]
    fn test_roundtrip_read_after_write() {
        let (_dir, profile) = profile_with("settings-roundtrip", &f3());
        write(
            &profile,
            Some(&[
                "one.miz".into(),
                "two {brace}.miz".into(),
                "three.miz".into(),
            ]),
            None,
            None,
        )
        .expect("write");
        let s = read(&profile).expect("read");
        assert_eq!(s.mission_list, ["one.miz", "two {brace}.miz", "three.miz"]);
        assert_eq!(s.list_start_index, 1);
        assert_eq!(s.current, 1);
    }

    #[test]
    fn test_missing_file_reports_python_message() {
        let dir = temp_dir("settings-missing");
        let profile = Profile {
            name: "test".to_owned(),
            writedir: "td".to_owned(),
            writedir_path: dir.0.clone(),
            host: "h".to_owned(),
            port: 1,
            token: String::new(),
            kind: "server".to_owned(),
            exe: PathBuf::from("C:/x/DCS_server.exe"),
            launch_args: Vec::new(),
        };
        let message = read(&profile).expect_err("must fail").to_string();
        assert!(
            message.starts_with("serverSettings.lua not found: "),
            "{message}"
        );
        assert!(message.ends_with("serverSettings.lua"), "{message}");
    }

    // The luac-restore branch mirrors Python's; it is exercised end-to-end on
    // machines that have `luac` on PATH (all write tests above validate via
    // luac there). Python's suite has no direct test for it, so none is ported.
}
