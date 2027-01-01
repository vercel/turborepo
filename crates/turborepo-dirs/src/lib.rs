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
    fn test_config_dir_from_parts() {
        let abs_override = if cfg!(windows) {
            "C:\\test\\config"
        } else {
            "/test/config"
        };
        let default_path = if cfg!(windows) {
            PathBuf::from("C:\\Users\\test\\config")
        } else {
            PathBuf::from("/Users/test/config")
        };
        let expected_relative = if cfg!(windows) {
            "C:\\repo\\relative\\path"
        } else {
            "/repo/relative/path"
        };

        assert_eq!(
            config_dir_from_parts(Some(abs_override), Some(default_path.clone()), current_dir)
                .unwrap()
                .unwrap()
                .as_str(),
            abs_override
        );
        assert_eq!(
            config_dir_from_parts(Some("relative/path"), None, current_dir)
                .unwrap()
                .unwrap()
                .as_str(),
            expected_relative
        );
        assert_eq!(
            config_dir_from_parts(None, Some(default_path.clone()), current_dir)
                .unwrap()
                .unwrap()
                .as_std_path(),
            default_path.as_path()
        );
        assert_eq!(
            config_dir_from_parts(None, None, current_dir).unwrap(),
            None
        );
        assert!(matches!(
            config_dir_from_parts(Some(""), None, current_dir),
            Err(PathError::InvalidUnicode(_))
        ));
        assert!(matches!(
            config_dir_from_parts(Some("relative/path"), None, || Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "cwd removed"
            ))),
            Err(PathError::IO { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_config_dir_anchors_relative_override_against_symlink_cwd() {
        use std::{
            sync::atomic::{AtomicU64, Ordering},
            time::{SystemTime, UNIX_EPOCH},
        };

        struct OwnedTempDir(PathBuf);
        impl OwnedTempDir {
            fn create(prefix: &str) -> Self {
                static NEXT_ID: AtomicU64 = AtomicU64::new(0);
                let root = std::env::temp_dir();
                let pid = std::process::id();
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                for _ in 0..64 {
                    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                    let candidate = root.join(format!("{prefix}-{pid}-{nanos}-{seq}"));
                    match std::fs::create_dir(&candidate) {
                        Ok(()) => return Self(candidate),
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(err) => panic!("failed to create temp dir {candidate:?}: {err}"),
                    }
                }
                panic!("failed to allocate unique temp dir under {root:?}");
            }
        }
        impl Drop for OwnedTempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let base = OwnedTempDir::create("turborepo-dirs-symlink");
        let target = base.0.join("real");
        std::fs::create_dir(&target).unwrap();
        let link = base.0.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let resolved = config_dir_from_parts(Some("sub/config"), None, || Ok(link.clone()))
            .unwrap()
            .unwrap();
        assert_eq!(resolved.as_std_path(), link.join("sub/config").as_path());
    }

    #[test]
    fn test_vercel_config_dir_from_parts() {
        let abs_override = if cfg!(windows) {
            "C:\\vercel\\config"
        } else {
            "/vercel/config"
        };
        let default_path = if cfg!(windows) {
            PathBuf::from("C:\\Users\\test\\config")
        } else {
            PathBuf::from("/Users/test/config")
        };

        assert_eq!(
            vercel_config_dir_from_parts(Some(abs_override), Some(default_path.clone()))
                .unwrap()
                .unwrap()
                .as_str(),
            abs_override
        );
        assert_eq!(
            vercel_config_dir_from_parts(None, Some(default_path.clone()))
                .unwrap()
                .unwrap()
                .as_std_path(),
            default_path.as_path()
        );
        assert_eq!(vercel_config_dir_from_parts(None, None).unwrap(), None);
        assert!(matches!(
            vercel_config_dir_from_parts(Some("relative/path"), None),
            Err(PathError::NotAbsolute(_))
        ));
        assert!(matches!(
            vercel_config_dir_from_parts(Some(""), None),
            Err(PathError::InvalidUnicode(_))
        ));
    }

    #[test]
    fn test_normalize_override_value() {
        let base = if cfg!(windows) {
            PathBuf::from("C:\\repo")
        } else {
            PathBuf::from("/repo")
        };
        let absolute = base.join("config").to_string_lossy().into_owned();
        assert_eq!(
            normalize_override_value(Some(absolute.clone())),
            Some(absolute)
        );

        let cwd = AbsoluteSystemPathBuf::cwd().unwrap();
        assert_eq!(
            normalize_override_value(Some("relative".to_owned())),
            Some(cwd.join_component("relative").as_str().to_owned())
        );
        assert_eq!(
            normalize_override_value(Some(String::new())),
            Some(cwd.as_str().to_owned())
        );
        assert_eq!(normalize_override_value(None), None);
    }

    #[test]
    fn test_config_dirs_overrides_and_command_export() {
        let empty = ConfigDirs::default();
        assert!(empty.turbo().is_none());
        assert!(empty.vercel().is_none());
        assert_eq!(empty.env_pairs().count(), 0);

        let turbo = if cfg!(windows) {
            "C:\\turbo\\config"
        } else {
            "/turbo/config"
        };
        let vercel = if cfg!(windows) {
            "C:\\vercel\\config"
        } else {
            "/vercel/config"
        };

        let turbo_only = ConfigDirs::from_overrides(Some(turbo.to_owned()), None);
        assert_eq!(turbo_only.turbo(), Some(turbo));
        assert!(turbo_only.vercel().is_none());
        assert_eq!(
            turbo_only.env_pairs().collect::<Vec<_>>(),
            vec![("TURBO_CONFIG_DIR_PATH", turbo)]
        );

        let both = ConfigDirs::from_overrides(Some(turbo.to_owned()), Some(vercel.to_owned()));
        assert_eq!(both.turbo(), Some(turbo));
        assert_eq!(both.vercel(), Some(vercel));
        assert_eq!(
            both.env_pairs().collect::<Vec<_>>(),
            vec![
                ("TURBO_CONFIG_DIR_PATH", turbo),
                ("VERCEL_CONFIG_DIR_PATH", vercel),
            ]
        );

        let mut command = std::process::Command::new("turbo");
        both.apply_to_command(&mut command);
        let envs: Vec<_> = command
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.and_then(|val| val.to_str())))
            .collect();
        assert_eq!(
            envs,
            vec![
                ("TURBO_CONFIG_DIR_PATH", Some(turbo)),
                ("VERCEL_CONFIG_DIR_PATH", Some(vercel)),
            ]
        );
    }

    #[test]
    fn test_error_display() {
        assert_eq!(
            Error::ConfigDirNotFound.to_string(),
            "Config directory not found."
        );
    }
}
