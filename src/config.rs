//! Configuration loading for dcsctl (Rust port of `dcsctl/config.py`).
//!
//! Resolves `config.toml` (via `$DCSCTL_CONFIG`, the current directory, or
//! beside the executable), then exposes a typed view: global launch settings plus a
//! resolved `Profile` that merges the `[hook]` defaults with any per-profile
//! overrides. Read-only: the only side effect is reading the config file.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;
use toml::Value;

use crate::pyfmt;

/// Missing files, unknown profiles, or malformed config.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// An explicitly selected config path (argument or `$DCSCTL_CONFIG`) is not a file.
    #[error("config file not found: {path}")]
    ConfigNotFound { path: String },
    /// No `config.toml` existed in either fallback location.
    #[error("no config.toml found (looked in {candidates})")]
    NoConfigFile { candidates: String },
    /// The file could not be read or parsed as TOML.
    #[error("cannot load configuration: {message}")]
    Load { message: String },
    /// A requested profile has no `[profiles.<name>]` section.
    #[error("unknown profile {name}; known profiles: {known}")]
    UnknownProfile { name: String, known: String },
    /// A profile section lacks a usable `writedir`.
    #[error("profile {name} is missing 'writedir'")]
    MissingWritedir { name: String },
    /// `kind` is neither `server` nor `client`.
    #[error("invalid kind for {name}: {kind}")]
    InvalidKind { name: String, kind: String },
    /// A `kind = "client"` profile has no own `exe`.
    #[error("client profile {name} requires an absolute exe path")]
    ClientRequiresExe { name: String },
    /// The resolved exe path is not absolute.
    #[error("profile {name} requires an absolute exe path")]
    RequiresAbsoluteExe { name: String },
}

/// A fully resolved profile: the `[hook]` defaults merged with the profile's
/// own overrides, ready to launch against or install the hook into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    /// Folder name under `saved_games`.
    pub writedir: String,
    /// Absolute path to the writedir.
    pub writedir_path: PathBuf,
    pub host: String,
    pub port: u16,
    pub token: String,
    /// `"server"` or `"client"`.
    pub kind: String,
    pub exe: PathBuf,
    pub launch_args: Vec<String>,
}

/// Parsed `config.toml`: global DCS settings plus the raw table used to
/// resolve profiles.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub install: PathBuf,
    /// Absolute path to the server executable (`install` joined with `[dcs].exe`).
    pub exe: PathBuf,
    pub launch_args: Vec<String>,
    pub saved_games: PathBuf,
    pub high_priority: bool,
    pub default_profile: String,
    /// Raw TOML tree (`profiles`, `hook`, ...).
    pub raw: Value,
}

/// Truthiness like Python's `bool(...)` for TOML values.
fn truthy(v: &Value) -> bool {
    match v {
        Value::String(s) => !s.is_empty(),
        Value::Integer(i) => *i != 0,
        Value::Float(f) => *f != 0.0,
        Value::Boolean(b) => *b,
        Value::Array(a) => !a.is_empty(),
        Value::Table(t) => !t.is_empty(),
        Value::Datetime(_) => true,
    }
}

/// Non-empty string view of a TOML value (Python treats falsy values as absent).
fn as_str(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

/// Integer view of a TOML value, mirroring Python's `int(...)` cast.
fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Integer(i) => Some(*i),
        Value::Float(f) => Some(*f as i64),
        Value::Boolean(b) => Some(i64::from(*b)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn string_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Rebuild a path from its components, as Python's `Path` does: `/` becomes
/// `\`, and `.` segments and trailing separators go. The text reaches error
/// messages and `--json` output.
pub(crate) fn py_path(path: impl AsRef<Path>) -> PathBuf {
    path.as_ref().components().collect()
}

/// Runtime config locations in priority order, with duplicate directories removed.
/// `cwd` is the caller's working directory; `executable` is the running binary.
fn config_candidates(cwd: &Path, executable: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = vec![cwd.join("config.toml")];
    if let Some(directory) = executable.and_then(Path::parent) {
        let candidate = directory.join("config.toml");
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Select the config file. A supplied path (argument, then `$DCSCTL_CONFIG`)
/// is authoritative: never silently control profiles from a different file
/// when a caller mistypes `--config` or `DCSCTL_CONFIG`.
pub fn find_config_file(explicit: Option<&str>) -> Result<PathBuf, ConfigError> {
    let selected = explicit
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| env::var("DCSCTL_CONFIG").ok().filter(|s| !s.is_empty()));
    if let Some(selected) = selected {
        let path = PathBuf::from(&selected);
        if !path.is_file() {
            return Err(ConfigError::ConfigNotFound {
                path: path.display().to_string(),
            });
        }
        return Ok(path);
    }
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("<current directory>"));
    let executable = env::current_exe().ok();
    let candidates = config_candidates(&cwd, executable.as_deref());
    for path in &candidates {
        if path.is_file() {
            return Ok(path.clone());
        }
    }
    let joined = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(ConfigError::NoConfigFile { candidates: joined })
}

impl Config {
    /// Load and parse the config file selected from `path`, the environment,
    /// the current directory, or beside the executable.
    pub fn load(path: Option<&str>) -> Result<Config, ConfigError> {
        let cfg_path = find_config_file(path)?;
        let bytes = fs::read(&cfg_path).map_err(|e| ConfigError::Load {
            message: e.to_string(),
        })?;
        let text = String::from_utf8(bytes).map_err(|e| ConfigError::Load {
            message: e.to_string(),
        })?;
        let raw: Value = toml::from_str(&text).map_err(|e: toml::de::Error| ConfigError::Load {
            message: e.to_string(),
        })?;
        Ok(Self::from_value(&raw))
    }

    /// Build a `Config` from an already-parsed TOML tree (the tail of `load`;
    /// tests construct configs directly like the Python tests do).
    pub fn from_value(raw: &Value) -> Config {
        let dcs = raw.get("dcs").and_then(Value::as_table);
        let get = |key: &str, default: &str| -> String {
            dcs.and_then(|t| t.get(key))
                .and_then(Value::as_str)
                .unwrap_or(default)
                .to_owned()
        };
        let install = py_path(get("install", ""));
        let exe_rel = get("exe", "bin/DCS_server.exe");
        Config {
            exe: py_path(install.join(&exe_rel)),
            install,
            launch_args: string_list(dcs.and_then(|t| t.get("launch_args"))),
            saved_games: py_path(get("saved_games", "")),
            high_priority: dcs.and_then(|t| t.get("high_priority")).is_some_and(truthy),
            default_profile: raw
                .get("default_profile")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            raw: raw.clone(),
        }
    }

    /// Defined profile names, sorted.
    pub fn profile_names(&self) -> Vec<String> {
        self.raw
            .get("profiles")
            .and_then(Value::as_table)
            .map(|t| t.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Resolve a profile by name (`None` uses `default_profile`), merging the
    /// `[hook]` defaults.
    pub fn profile(&self, name: Option<&str>) -> Result<Profile, ConfigError> {
        let name = name.unwrap_or(self.default_profile.as_str());
        let profiles = self.raw.get("profiles").and_then(Value::as_table);
        let p = profiles
            .and_then(|t| t.get(name))
            .and_then(Value::as_table)
            .ok_or_else(|| {
                let known = profiles
                    .map(|t| {
                        let mut names: Vec<&str> = t.keys().map(String::as_str).collect();
                        names.sort_unstable();
                        names.join(", ")
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "(none)".to_owned());
                ConfigError::UnknownProfile {
                    name: pyfmt::repr_str(name),
                    known,
                }
            })?;
        let get = |key: &str| p.get(key).and_then(as_str);
        let writedir = get("writedir").ok_or_else(|| ConfigError::MissingWritedir {
            name: pyfmt::repr_str(name),
        })?;
        let hook = self.raw.get("hook").and_then(Value::as_table);
        let kind = get("kind").unwrap_or("server");
        if kind != "server" && kind != "client" {
            return Err(ConfigError::InvalidKind {
                name: pyfmt::repr_str(name),
                kind: pyfmt::repr_str(kind),
            });
        }
        let own_exe = get("exe");
        if kind == "client" && own_exe.is_none() {
            return Err(ConfigError::ClientRequiresExe {
                name: pyfmt::repr_str(name),
            });
        }
        let exe = own_exe.map(py_path).unwrap_or_else(|| self.exe.clone());
        if !exe.is_absolute() {
            return Err(ConfigError::RequiresAbsoluteExe {
                name: pyfmt::repr_str(name),
            });
        }
        let port = p
            .get("port")
            .and_then(as_int)
            .or_else(|| hook.and_then(|h| h.get("port")).and_then(as_int))
            .unwrap_or(7790);
        let port = u16::try_from(port).map_err(|_| ConfigError::Load {
            message: format!("profile {name} port out of range: {port}"),
        })?;
        Ok(Profile {
            name: name.to_owned(),
            writedir: writedir.to_owned(),
            writedir_path: py_path(self.saved_games.join(writedir)),
            host: get("host")
                .or_else(|| hook.and_then(|h| h.get("host")).and_then(as_str))
                .unwrap_or("127.0.0.1")
                .to_owned(),
            port,
            token: get("token")
                .or_else(|| hook.and_then(|h| h.get("token")).and_then(as_str))
                .unwrap_or("")
                .to_owned(),
            kind: kind.to_owned(),
            exe,
            launch_args: match p.get("launch_args") {
                Some(v) => string_list(Some(v)),
                None if kind == "client" => Vec::new(),
                None => self.launch_args.clone(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;
    use std::sync::{Mutex, MutexGuard};

    /// Serializes the tests that mutate `$DCSCTL_CONFIG` (process-wide state).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_guard() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fixture(toml_src: &str) -> Config {
        Config::from_value(&toml::from_str(toml_src).expect("fixture TOML parses"))
    }

    const BASE: &str = r#"
default_profile = "server"

[dcs]
install = "C:/server"
exe = "bin/DCS_server.exe"
launch_args = ["--norender", "--webgui"]
saved_games = "C:/saved"

[hook]
host = "127.0.0.1"
port = 7790
token = "shared-token"

[profiles.server]
writedir = "DCS.Test"

[profiles.client]
kind = "client"
writedir = "DCS"
exe = "C:/client/bin-mt/DCS.exe"
"#;

    #[test]
    fn test_explicit_missing_config_never_falls_back() {
        let dir = temp_dir("cfg-explicit-missing");
        let missing = dir.0.join("missing.toml");
        let err =
            find_config_file(Some(&missing.display().to_string())).expect_err("must not fall back");
        let message = err.to_string();
        assert!(message.starts_with("config file not found"), "{message}");
        assert!(message.contains("missing.toml"), "{message}");
    }

    #[test]
    fn test_missing_environment_config_never_falls_back() {
        let _guard = env_guard();
        let dir = temp_dir("cfg-env-missing");
        let missing = dir.0.join("missing.toml");
        env::set_var("DCSCTL_CONFIG", &missing);
        let result = find_config_file(None);
        env::remove_var("DCSCTL_CONFIG");
        let message = result.expect_err("must not fall back").to_string();
        assert!(message.starts_with("config file not found"), "{message}");
    }

    #[test]
    fn test_explicit_config_takes_precedence_over_environment() {
        let _guard = env_guard();
        let dir = temp_dir("cfg-env-precedence");
        let explicit = dir.0.join("selected.toml");
        fs::write(&explicit, "").expect("touch selected.toml");
        env::set_var("DCSCTL_CONFIG", "missing-env.toml");
        let found = find_config_file(Some(&explicit.display().to_string()));
        env::remove_var("DCSCTL_CONFIG");
        assert_eq!(found.expect("explicit wins"), explicit);
    }

    #[test]
    fn test_server_defaults_and_client_separation() {
        let cfg = fixture(BASE);
        assert_eq!(
            cfg.profile(Some("server")).unwrap().launch_args,
            vec!["--norender", "--webgui"]
        );
        assert_eq!(
            cfg.profile(Some("client")).unwrap().launch_args,
            Vec::<String>::new()
        );
        assert_eq!(cfg.profile(Some("server")).unwrap().kind, "server");
    }

    #[test]
    fn test_client_requires_explicit_executable() {
        let cfg = fixture(
            r#"
[profiles.client]
kind = "client"
writedir = "DCS"
"#,
        );
        let message = cfg
            .profile(Some("client"))
            .expect_err("must reject")
            .to_string();
        assert_eq!(
            message,
            "client profile 'client' requires an absolute exe path"
        );
    }

    #[test]
    fn test_unknown_profile_lists_known_sorted() {
        let cfg = fixture(BASE);
        let message = cfg
            .profile(Some("missing"))
            .expect_err("must reject")
            .to_string();
        assert_eq!(
            message,
            "unknown profile 'missing'; known profiles: client, server"
        );
        assert_eq!(cfg.profile_names(), vec!["client", "server"]);
    }

    #[test]
    fn test_hook_defaults_merge_and_profile_overrides() {
        let cfg = fixture(BASE);
        let server = cfg.profile(Some("server")).unwrap();
        assert_eq!(
            (server.host.as_str(), server.port, server.token.as_str()),
            ("127.0.0.1", 7790, "shared-token")
        );
        assert_eq!(
            server.writedir_path,
            PathBuf::from("C:/saved").join("DCS.Test")
        );
        assert_eq!(server.exe, PathBuf::from("C:/server/bin/DCS_server.exe"));
        assert_eq!(
            server.exe.display().to_string(),
            r"C:\server\bin\DCS_server.exe",
            "path text uses backslashes, as Python's Path does"
        );

        let cfg = fixture(
            r#"
[dcs]
install = "C:/server"

[hook]
host = "0.0.0.0"
port = 6000
token = "hook-token"

[profiles.a]
writedir = "A"
port = 6001
token = "own"
"#,
        );
        let a = cfg.profile(Some("a")).unwrap();
        assert_eq!(
            (a.host.as_str(), a.port, a.token.as_str()),
            ("0.0.0.0", 6001, "own")
        );
    }

    #[test]
    fn test_missing_writedir_and_invalid_kind() {
        let cfg = fixture(
            r#"
[profiles.a]
host = "x"
"#,
        );
        assert_eq!(
            cfg.profile(Some("a")).expect_err("must reject").to_string(),
            "profile 'a' is missing 'writedir'"
        );

        let cfg = fixture(
            r#"
[profiles.a]
writedir = "A"
kind = "proxy"
"#,
        );
        assert_eq!(
            cfg.profile(Some("a")).expect_err("must reject").to_string(),
            "invalid kind for 'a': 'proxy'"
        );
    }

    #[test]
    fn test_relative_exe_is_rejected() {
        let cfg = fixture(
            r#"
[profiles.server]
writedir = "A"
exe = "bin/DCS_server.exe"
"#,
        );
        assert_eq!(
            cfg.profile(Some("server"))
                .expect_err("must reject")
                .to_string(),
            "profile 'server' requires an absolute exe path"
        );
    }

    #[test]
    fn test_default_profile_used_when_none_given() {
        let cfg = fixture(BASE);
        assert_eq!(cfg.profile(None).unwrap().name, "server");
    }

    #[test]
    fn test_example_configuration_is_complete() {
        let cfg = fixture(include_str!("../config.example.toml"));
        assert_eq!(cfg.default_profile, "server");
        assert_eq!(cfg.profile_names(), vec!["client", "server"]);
        assert_eq!(cfg.profile(Some("server")).unwrap().port, 7790);
        assert_eq!(cfg.launch_args, vec!["--norender", "--webgui"]);
        assert!(cfg.high_priority);
        let client = cfg.profile(Some("client")).unwrap();
        assert_eq!(client.kind, "client");
        assert!(client.exe.is_absolute());
        assert_eq!(client.port, 7791);
        assert!(!client.token.is_empty(), "example placeholder configured");
    }

    #[test]
    fn test_runtime_candidates_prefer_cwd_then_executable_directory() {
        assert_eq!(
            config_candidates(Path::new("C:/work"), Some(Path::new("C:/tools/dcsctl.exe"))),
            vec![
                PathBuf::from("C:/work/config.toml"),
                PathBuf::from("C:/tools/config.toml")
            ]
        );
        assert_eq!(
            config_candidates(
                Path::new("C:/tools"),
                Some(Path::new("C:/tools/dcsctl.exe"))
            ),
            vec![PathBuf::from("C:/tools/config.toml")]
        );
        assert_eq!(
            config_candidates(Path::new("C:/work"), None),
            vec![PathBuf::from("C:/work/config.toml")]
        );
    }
}
