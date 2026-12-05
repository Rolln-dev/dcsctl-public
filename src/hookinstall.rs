//! Install / remove the in-DCS hook and its per-profile config
//! (Rust port of `dcsctl/hookinstall.py`).
//!
//! The hook Lua is embedded at build time (`include_str!`) so the binary is
//! self-contained and needs no repo at run time, which drops Python's
//! "hook source missing" error. Writes land under the profile's
//! writedir: `Scripts/Hooks/dcsctl_hook.lua` and `Config/dcsctl.lua` (which
//! contains the profile token — never log that file's contents).

use std::fs;
use std::path::PathBuf;

use thiserror::Error;

use crate::config::{Config, Profile};
use crate::pyfmt;

/// The hook source, embedded from `hook/dcsctl_hook.lua`.
pub const HOOK_SRC: &str = include_str!("../hook/dcsctl_hook.lua");

/// Missing writedir, or a filesystem failure.
#[derive(Debug, Error)]
pub enum HookInstallError {
    /// The profile's writedir does not exist.
    #[error("writedir not found: {path}")]
    WritedirMissing { path: String },
    /// Filesystem failure during install/uninstall (Python lets these escape).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Where the installed files landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallResult {
    pub hook_path: PathBuf,
    pub config_path: PathBuf,
}

/// Quote a string as a Lua single-quoted literal.
fn lua_str(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Destination of the hook script for a profile.
pub fn hook_dest(profile: &Profile) -> PathBuf {
    profile
        .writedir_path
        .join("Scripts")
        .join("Hooks")
        .join("dcsctl_hook.lua")
}

/// Destination of the hook's config file (contains the token).
pub fn config_dest(profile: &Profile) -> PathBuf {
    profile.writedir_path.join("Config").join("dcsctl.lua")
}

/// Copy the hook into the profile's `Scripts/Hooks` and write its config.
pub fn install(_config: &Config, profile: &Profile) -> Result<InstallResult, HookInstallError> {
    if !profile.writedir_path.is_dir() {
        return Err(HookInstallError::WritedirMissing {
            path: profile.writedir_path.display().to_string(),
        });
    }

    let hook_path = hook_dest(profile);
    fs::create_dir_all(hook_path.parent().expect("hook dir has a parent"))?;
    pyfmt::write_text_py(&hook_path, HOOK_SRC)?;

    let cfg_path = config_dest(profile);
    fs::create_dir_all(cfg_path.parent().expect("config dir has a parent"))?;
    pyfmt::write_text_py(
        &cfg_path,
        &format!(
            "-- written by `dcsctl hook install` for profile {}\n\
             return {{\n\
             \x20 host = {},\n\
             \x20 port = {},\n\
             \x20 token = {},\n\
             }}\n",
            profile.name,
            lua_str(&profile.host),
            profile.port,
            lua_str(&profile.token),
        ),
    )?;
    Ok(InstallResult {
        hook_path,
        config_path: cfg_path,
    })
}

/// Remove the installed hook and config; returns the paths that existed.
pub fn uninstall(profile: &Profile) -> Result<Vec<PathBuf>, HookInstallError> {
    let mut removed = Vec::new();
    for p in [hook_dest(profile), config_dest(profile)] {
        if p.is_file() {
            fs::remove_file(&p)?;
            removed.push(p);
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{goldens, temp_dir};

    fn profile_in(dir: &std::path::Path) -> Profile {
        Profile {
            name: "server".to_owned(),
            writedir: "DCS.Test".to_owned(),
            writedir_path: dir.to_path_buf(),
            host: "127.0.0.1".to_owned(),
            port: 7794,
            token: "a'b\\c\u{2014}h\u{e9}llo".to_owned(),
            kind: "server".to_owned(),
            exe: PathBuf::from("C:/server/bin/DCS_server.exe"),
            launch_args: Vec::new(),
        }
    }

    fn config() -> Config {
        Config::from_value(&toml::Value::Table(Default::default()))
    }

    #[test]
    fn test_install_writes_bytes_identical_to_python() {
        let dir = temp_dir("hookinstall");
        let profile = profile_in(&dir.0);
        let result = install(&config(), &profile).expect("install");
        assert_eq!(
            result.hook_path,
            dir.0.join("Scripts").join("Hooks").join("dcsctl_hook.lua")
        );
        assert_eq!(result.config_path, dir.0.join("Config").join("dcsctl.lua"));
        let g = goldens();
        assert_eq!(
            fs::read(&result.hook_path).expect("hook"),
            pyfmt::to_write_bytes_py(HOOK_SRC)
        );
        assert_eq!(
            fs::read(&result.config_path).expect("config"),
            g["hi_config"].as_str().unwrap().as_bytes()
        );
    }

    #[test]
    fn test_install_creates_directories() {
        let dir = temp_dir("hookinstall-dirs");
        let profile = profile_in(&dir.0.join("nested").join("wd"));
        fs::create_dir_all(profile.writedir_path.join("Config")).expect("seed Config dir");
        let result = install(&config(), &profile).expect("install");
        assert!(result.hook_path.is_file());
        assert!(result.config_path.is_file());
    }

    #[test]
    fn test_install_missing_writedir_reports_python_message() {
        let dir = temp_dir("hookinstall-missing");
        let profile = profile_in(&dir.0.join("absent"));
        let message = install(&config(), &profile)
            .expect_err("must fail")
            .to_string();
        assert!(message.starts_with("writedir not found: "), "{message}");
        assert!(message.contains("absent"), "{message}");
    }

    #[test]
    fn test_uninstall_removes_both_in_order() {
        let dir = temp_dir("hookinstall-uninstall");
        let profile = profile_in(&dir.0);
        let result = install(&config(), &profile).expect("install");
        let removed = uninstall(&profile).expect("uninstall");
        assert_eq!(
            removed,
            vec![result.hook_path.clone(), result.config_path.clone()]
        );
        assert!(!result.hook_path.exists());
        assert!(!result.config_path.exists());
    }

    #[test]
    fn test_uninstall_reports_only_files_that_existed() {
        let dir = temp_dir("hookinstall-partial");
        let profile = profile_in(&dir.0);
        fs::create_dir_all(config_dest(&profile).parent().expect("parent")).expect("mkdir");
        fs::write(config_dest(&profile), "return {}\n").expect("seed config");
        let removed = uninstall(&profile).expect("uninstall");
        assert_eq!(removed, vec![config_dest(&profile)]);
    }

    #[test]
    fn test_lua_str_escapes_quote_backslash() {
        assert_eq!(lua_str("plain"), "'plain'");
        assert_eq!(
            lua_str("a'b\\c\u{2014}h\u{e9}llo"),
            "'a\\'b\\\\c\u{2014}h\u{e9}llo'"
        );
    }
}
