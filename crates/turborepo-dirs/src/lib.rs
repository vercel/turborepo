//! Platform-specific directory utilities
//! A small patch on top of `dirs_next` that makes use of turbopath and respects
//! `VERCEL_CONFIG_DIR_PATH` as an override.
#![allow(clippy::disallowed_methods)]

use std::{path::PathBuf, sync::OnceLock};

use camino::Utf8PathBuf;
use dirs_next::{cache_dir as dirs_cache_dir, config_dir as dirs_config_dir};
use thiserror::Error;
use turbopath::{AbsoluteSystemPathBuf, PathError};

/// The config-directory overrides this process should use, resolved once at
/// startup.
///
/// Resolving them up front replaces the two copies of the shim's
/// `normalize_config_dir_env_vars` function. Relative overrides are anchored to
/// the startup directory, so a later `chdir` (or a spawned local CLI that runs
/// from the repository root) can no longer change what they mean.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigDirs {
    turbo: Option<String>,
    vercel: Option<String>,
}

/// The config-directory overrides resolved once at startup, if the current
/// process installed them.
static RESOLVED_CONFIG_DIRS: OnceLock<ConfigDirs> = OnceLock::new();

impl ConfigDirs {
    /// Reads `TURBO_CONFIG_DIR_PATH` and `VERCEL_CONFIG_DIR_PATH` and makes any
    /// relative value absolute against the current directory.
    ///
    /// Unset variables stay `None`. An empty value is treated as a relative
    /// path and resolved to the current directory, matching prior startup
    /// normalization. Unnormalizable values are preserved verbatim so
    /// downstream error handling reports them as before.
    pub fn resolve() -> Self {
        Self {
            turbo: normalize_override("TURBO_CONFIG_DIR_PATH"),
            vercel: normalize_override("VERCEL_CONFIG_DIR_PATH"),
        }
    }

    /// Builds a value directly from already-resolved overrides.
    ///
    /// The shim uses [`ConfigDirs::resolve`]; this exists for callers and tests
    /// that already hold the resolved paths.
    pub fn from_overrides(turbo: Option<String>, vercel: Option<String>) -> Self {
        Self { turbo, vercel }
    }

    /// Installs these directories as the process's resolved config dirs.
    ///
    /// Called once by the shim at startup. Later calls are ignored, so the
    /// first resolution wins for the life of the process.
    pub fn install(self) {
        let _ = RESOLVED_CONFIG_DIRS.set(self);
    }

    /// Returns the config-directory overrides installed at startup, if any.
    pub fn installed() -> Option<&'static Self> {
        RESOLVED_CONFIG_DIRS.get()
    }

    /// The resolved `TURBO_CONFIG_DIR_PATH` override, if it was set.
    pub fn turbo(&self) -> Option<&str> {
        self.turbo.as_deref()
    }

    /// The resolved `VERCEL_CONFIG_DIR_PATH` override, if it was set.
    pub fn vercel(&self) -> Option<&str> {
        self.vercel.as_deref()
    }

    /// Iterates over the resolved environment variable overrides that were set.
    pub fn env_pairs(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            self.turbo.as_deref().map(|v| ("TURBO_CONFIG_DIR_PATH", v)),
            self.vercel
                .as_deref()
                .map(|v| ("VERCEL_CONFIG_DIR_PATH", v)),
        ]
        .into_iter()
        .flatten()
    }

    /// Exports the resolved config-directory overrides to a child command's
    /// environment so subprocesses inherit the same absolute paths without
    /// mutating this process's environment.
    pub fn apply_to_command(&self, command: &mut std::process::Command) {
        for (key, value) in self.env_pairs() {
            command.env(key, value);
        }
    }
}

fn normalize_override(var: &str) -> Option<String> {
    normalize_override_value(std::env::var(var).ok())
}

fn normalize_override_value(value: Option<String>) -> Option<String> {
    let value = value?;
    match AbsoluteSystemPathBuf::new(value.as_str()) {
        Ok(_) => Some(value),
        Err(PathError::NotAbsolute(_)) => {
            AbsoluteSystemPathBuf::from_cwd(Utf8PathBuf::from(&value))
                .ok()
                .map(|absolute| absolute.as_str().to_owned())
                .or(Some(value))
        }
        Err(_) => Some(value),
    }
}

/// Returns the path to the user's configuration directory.
///
/// This is a wrapper around `dirs_next::config_dir` that also checks the
/// `TURBO_CONFIG_DIR_PATH` environment variable. If the environment variable
/// is set, it will return that path instead of `dirs_next::config_dir`.
pub fn config_dir() -> Result<Option<AbsoluteSystemPathBuf>, PathError> {
    let override_dir = turbo_override();
    config_dir_from_parts(
        override_dir.as_deref(),
        dirs_config_dir(),
        std::env::current_dir,
    )
}

/// The effective `TURBO_CONFIG_DIR_PATH`: the value resolved at startup when
/// the process installed [`ConfigDirs`], otherwise the live environment.
fn turbo_override() -> Option<String> {
    match RESOLVED_CONFIG_DIRS.get() {
        Some(dirs) => dirs.turbo().map(str::to_owned),
        None => std::env::var("TURBO_CONFIG_DIR_PATH").ok(),
    }
}

/// The effective `VERCEL_CONFIG_DIR_PATH`: the value resolved at startup when
/// the process installed [`ConfigDirs`], otherwise the live environment.
fn vercel_override() -> Option<String> {
    match RESOLVED_CONFIG_DIRS.get() {
        Some(dirs) => dirs.vercel().map(str::to_owned),
        None => std::env::var("VERCEL_CONFIG_DIR_PATH").ok(),
    }
}

/// Returns the path to the user's configuration directory.
///
/// This is a wrapper around `dirs_next::config_dir` that also checks the
///  `VERCEL_CONFIG_DIR_PATH` environment variable. If the environment variable
/// is set, it will return that path instead of `dirs_next::config_dir`.
pub fn vercel_config_dir() -> Result<Option<AbsoluteSystemPathBuf>, PathError> {
    let override_dir = vercel_override();
    vercel_config_dir_from_parts(override_dir.as_deref(), dirs_config_dir())
}

/// Returns the path to the user's cache directory (`dirs_next::cache_dir`:
/// `$XDG_CACHE_HOME` or `~/.cache` on Linux, `~/Library/Caches` on macOS), for
/// state that belongs to this machine and must not travel with a repository.
pub fn cache_dir() -> Result<Option<AbsoluteSystemPathBuf>, PathError> {
    dirs_cache_dir()
        .map(AbsoluteSystemPathBuf::try_from)
        .transpose()
}

fn config_dir_from_parts(
    override_dir: Option<&str>,
    default_config_dir: Option<PathBuf>,
    current_dir: impl FnOnce() -> Result<PathBuf, std::io::Error>,
) -> Result<Option<AbsoluteSystemPathBuf>, PathError> {
    if let Some(dir) = override_dir {
        // Reject empty strings per Unix convention
        if dir.is_empty() {
            return Err(PathError::InvalidUnicode(dir.to_string()));
        }

        let raw = PathBuf::from(dir);

        // Resolve to absolute path if necessary
        let abs = if raw.is_absolute() {
            raw
        } else {
            current_dir()
                .map_err(|source| crate::PathError::IO {
                    operation: "config_dir_from_parts",
                    source,
                })?
                .join(raw)
        };

        let abs_str = abs
            .to_str()
            .ok_or_else(|| PathError::InvalidUnicode(dir.to_string()))?;

        return AbsoluteSystemPathBuf::new(abs_str).map(Some);
    }

    default_config_dir
        .map(AbsoluteSystemPathBuf::try_from)
        .transpose()
}

fn vercel_config_dir_from_parts(
    override_dir: Option<&str>,
    default_config_dir: Option<PathBuf>,
) -> Result<Option<AbsoluteSystemPathBuf>, PathError> {
    if let Some(dir) = override_dir {
        // Reject empty strings per Unix convention.
        if dir.is_empty() {
            return Err(PathError::InvalidUnicode(dir.to_string()));
        }

        return AbsoluteSystemPathBuf::new(dir).map(Some);
    }

    default_config_dir
        .map(AbsoluteSystemPathBuf::try_from)
        .transpose()
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("Config directory not found.")]
    ConfigDirNotFound,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn current_dir() -> Result<PathBuf, std::io::Error> {
        Ok(if cfg!(windows) {
            PathBuf::from("C:\\repo")
        } else {
            PathBuf::from("/repo")
        })
    }

    #[test]
    fn test_config_dir_with_env_var() {
        let test_path = if cfg!(windows) {
            "C:\\test\\config"
        } else {
            "/test/config"
        };

        let result = config_dir_from_parts(Some(test_path), None, current_dir);
        assert!(result.is_ok());
        let path = result.unwrap();
        assert!(path.is_some());
        assert_eq!(path.unwrap().as_str(), test_path);
    }

    #[test]
    fn test_config_dir_with_relative_path() {
        let result = config_dir_from_parts(Some("relative/path"), None, current_dir);
        assert!(result.is_ok());
        let path = result.unwrap();
        assert!(path.is_some());
        // Verify it was resolved to an absolute path
        assert!(path.unwrap().as_path().is_absolute());
    }

    #[test]
    fn test_config_dir_without_env_var() {
        let default_path = if cfg!(windows) {
            PathBuf::from("C:\\Users\\test\\config")
        } else {
            PathBuf::from("/Users/test/config")
        };
        let result = config_dir_from_parts(None, Some(default_path), current_dir);
        assert!(result.is_ok());
        let path = result.unwrap();
        assert!(path.is_some());
        assert!(path.unwrap().as_path().is_absolute());
    }

    #[test]
    fn test_vercel_config_dir_with_env_var() {
        let test_path = if cfg!(windows) {
            "C:\\vercel\\config"
        } else {
            "/vercel/config"
        };

        let result = vercel_config_dir_from_parts(Some(test_path), None);
        assert!(result.is_ok());
        let path = result.unwrap();
        assert!(path.is_some());
        assert_eq!(path.unwrap().as_str(), test_path);
    }

    #[test]
    fn test_vercel_config_dir_with_invalid_env_var() {
        let result = vercel_config_dir_from_parts(Some("relative/path"), None);
        assert!(result.is_err());
    }

    #[test]
    fn test_vercel_config_dir_without_env_var() {
        let default_path = if cfg!(windows) {
            PathBuf::from("C:\\Users\\test\\config")
        } else {
            PathBuf::from("/Users/test/config")
        };
        let result = vercel_config_dir_from_parts(None, Some(default_path));
        assert!(result.is_ok());
        let path = result.unwrap();
        assert!(path.is_some());
        assert!(path.unwrap().as_path().is_absolute());
    }

    #[test]
    fn test_config_dir_empty_env_var() {
        let result = config_dir_from_parts(Some(""), None, current_dir);
        assert!(result.is_err());
    }

    #[test]
    fn test_vercel_config_dir_empty_env_var() {
        let result = vercel_config_dir_from_parts(Some(""), None);
        assert!(result.is_err());
    }

    #[test]
    fn test_config_dir_and_vercel_config_dir_independence() {
        let turbo_path = if cfg!(windows) {
            "C:\\Users\\test\\config"
        } else {
            "/Users/test/config"
        };
        let default_vercel_path = if cfg!(windows) {
            PathBuf::from("C:\\Users\\test\\vercel")
        } else {
            PathBuf::from("/Users/test/vercel")
        };

        let turbo_result = config_dir_from_parts(Some(turbo_path), None, current_dir);
        let vercel_result = vercel_config_dir_from_parts(None, Some(default_vercel_path));

        assert!(turbo_result.is_ok(), "turbo_result should be ok");
        let turbo_path_result = turbo_result.unwrap();
        assert!(turbo_path_result.is_some(), "turbo path should be some");
        assert_eq!(turbo_path_result.unwrap().as_str(), turbo_path);

        assert!(vercel_result.is_ok(), "vercel_result should be ok");
        let vercel_path = vercel_result.unwrap().expect("vercel path should be some");
        assert_ne!(vercel_path.as_str(), turbo_path);
    }

    #[test]
    fn test_vercel_config_dir_and_config_dir_independence() {
        let vercel_path = if cfg!(windows) {
            "C:\\Users\\test\\vercel"
        } else {
            "/Users/test/vercel"
        };
        let default_turbo_path = if cfg!(windows) {
            PathBuf::from("C:\\Users\\test\\config")
        } else {
            PathBuf::from("/Users/test/config")
        };

        let vercel_result = vercel_config_dir_from_parts(Some(vercel_path), None);
        let turbo_result = config_dir_from_parts(None, Some(default_turbo_path), current_dir);

        assert!(vercel_result.is_ok(), "vercel_result should be ok");
        let vercel_path_result = vercel_result.unwrap();
        assert!(vercel_path_result.is_some(), "vercel path should be some");
        assert_eq!(vercel_path_result.unwrap().as_str(), vercel_path);

        assert!(turbo_result.is_ok(), "turbo_result should be ok");
        let turbo_path = turbo_result.unwrap().expect("turbo path should be some");
        assert_ne!(turbo_path.as_str(), vercel_path);
    }

    #[test]
    fn test_normalize_override_value_absolute() {
        // Build the absolute path from components so the test does not depend
        // on a literal separator, on either platform.
        let base = if cfg!(windows) {
            PathBuf::from("C:\\repo")
        } else {
            PathBuf::from("/repo")
        };
        let absolute = base.join("config");
        let value = absolute.to_string_lossy().into_owned();
        assert_eq!(normalize_override_value(Some(value.clone())), Some(value));
    }

    #[test]
    fn test_normalize_override_value_relative_is_anchored() {
        let resolved = normalize_override_value(Some("relative".to_owned())).unwrap();
        assert!(PathBuf::from(&resolved).is_absolute());
        assert!(resolved.ends_with("relative"));
    }

    #[test]
    fn test_normalize_override_value_unset_or_empty() {
        assert!(normalize_override_value(None).is_none());
        // Empty resolves against cwd, matching the previous startup normalizer.
        let expected_cwd = AbsoluteSystemPathBuf::cwd().unwrap().as_str().to_owned();
        assert_eq!(
            normalize_override_value(Some(String::new())),
            Some(expected_cwd)
        );
    }

    #[test]
    fn test_config_dirs_default_is_empty() {
        let dirs = ConfigDirs::default();
        assert!(dirs.turbo().is_none());
        assert!(dirs.vercel().is_none());
    }

    #[test]
    fn test_error_display() {
        // Test that the Error enum formats correctly
        let error = Error::ConfigDirNotFound;
        assert_eq!(error.to_string(), "Config directory not found.");
    }

    #[test]
    fn test_error_debug() {
        // Test that the Error enum can be debug formatted
        let error = Error::ConfigDirNotFound;
        let debug_str = format!("{:?}", error);
        assert!(debug_str.contains("ConfigDirNotFound"));
    }
}
