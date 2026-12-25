//! The files on disk that can hold a login token.

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, PathError};
use turborepo_dirs::{config_dir, vercel_config_dir};

const TURBO_TOKEN_DIR: &str = "turborepo";
const TURBO_AUTH_FILE: &str = "auth.json";
const TURBO_TOKEN_FILE: &str = "config.json";
const VERCEL_TOKEN_DIR: &str = "com.vercel.cli";
const VERCEL_TOKEN_FILE: &str = "auth.json";

/// The three places a login token can be stored: Turbo's own `auth.json` for
/// OAuth sessions, the older token slot inside Turbo's global `config.json`,
/// and the Vercel CLI's `auth.json`, which Turbo still reads and clears.
///
/// A path is absent when the platform reports no configuration directory to
/// put it in.
#[derive(Debug, Clone)]
pub struct AuthPaths {
    turbo_auth_path: Option<AbsoluteSystemPathBuf>,
    turbo_config_path: Option<AbsoluteSystemPathBuf>,
    legacy_auth_path: Option<AbsoluteSystemPathBuf>,
}

/// The configuration directories a login token can live in.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuthDirs<'a> {
    /// Where Turbo keeps its own token files.
    pub turbo: Option<&'a AbsoluteSystemPath>,
    /// Where the Vercel CLI keeps its token file.
    pub vercel: Option<&'a AbsoluteSystemPath>,
}

impl AuthPaths {
    pub fn from_dirs(dirs: AuthDirs<'_>) -> Self {
        Self {
            turbo_auth_path: dirs
                .turbo
                .map(|dir| dir.join_components(&[TURBO_TOKEN_DIR, TURBO_AUTH_FILE])),
            turbo_config_path: dirs
                .turbo
                .map(|dir| dir.join_components(&[TURBO_TOKEN_DIR, TURBO_TOKEN_FILE])),
            legacy_auth_path: dirs
                .vercel
                .map(|dir| dir.join_components(&[VERCEL_TOKEN_DIR, VERCEL_TOKEN_FILE])),
        }
    }

    pub fn from_environment() -> Result<Self, PathError> {
        let turbo_config_dir = config_dir()?;
        let vercel_config_dir = vercel_config_dir()?;
        Ok(Self::from_dirs(AuthDirs {
            turbo: turbo_config_dir.as_deref(),
            vercel: vercel_config_dir.as_deref(),
        }))
    }

    /// The same, for a caller that reads only Turbo's own token files, so a
    /// malformed `VERCEL_CONFIG_DIR_PATH` cannot fail it.
    pub fn turbo_from_environment() -> Result<Self, PathError> {
        let turbo_config_dir = config_dir()?;
        Ok(Self::from_dirs(AuthDirs {
            turbo: turbo_config_dir.as_deref(),
            ..AuthDirs::default()
        }))
    }

    /// Where a Turbo OAuth session is read from and written to.
    pub fn turbo_auth_path(&self) -> Option<&AbsoluteSystemPath> {
        self.turbo_auth_path.as_deref()
    }

    /// The older token slot inside Turbo's global `config.json`.
    pub fn turbo_config_path(&self) -> Option<&AbsoluteSystemPath> {
        self.turbo_config_path.as_deref()
    }

    /// The Vercel CLI's token file, which predates Turbo's own.
    pub fn legacy_auth_path(&self) -> Option<&AbsoluteSystemPath> {
        self.legacy_auth_path.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn config_dir() -> AbsoluteSystemPathBuf {
        let dir = tempdir().expect("temp dir");
        AbsoluteSystemPathBuf::try_from(dir.keep()).expect("absolute config dir")
    }

    fn assert_named_under(
        path: Option<&AbsoluteSystemPath>,
        dir: &AbsoluteSystemPath,
        holder: &str,
        file: &str,
    ) {
        let path = path.expect("path is known");
        let holder_path = path.parent().expect("file has a directory");
        assert_eq!(holder_path.parent(), Some(dir));
        assert_eq!(holder_path.file_name(), Some(holder));
        assert_eq!(path.file_name(), Some(file));
    }

    #[test]
    fn joins_the_three_files_under_their_directories() {
        let turbo_config_dir = config_dir();
        let vercel_config_dir = config_dir();
        let paths = AuthPaths::from_dirs(AuthDirs {
            turbo: Some(&turbo_config_dir),
            vercel: Some(&vercel_config_dir),
        });

        assert_named_under(
            paths.turbo_auth_path(),
            &turbo_config_dir,
            "turborepo",
            "auth.json",
        );
        assert_named_under(
            paths.turbo_config_path(),
            &turbo_config_dir,
            "turborepo",
            "config.json",
        );
        assert_named_under(
            paths.legacy_auth_path(),
            &vercel_config_dir,
            "com.vercel.cli",
            "auth.json",
        );
    }

    #[test]
    fn omits_the_files_of_an_unknown_directory() {
        let turbo_config_dir = config_dir();
        let vercel_config_dir = config_dir();

        let none = AuthPaths::from_dirs(AuthDirs::default());
        assert!(none.turbo_auth_path().is_none());
        assert!(none.turbo_config_path().is_none());
        assert!(none.legacy_auth_path().is_none());

        let turbo_only = AuthPaths::from_dirs(AuthDirs {
            turbo: Some(&turbo_config_dir),
            ..AuthDirs::default()
        });
        assert!(turbo_only.turbo_auth_path().is_some());
        assert!(turbo_only.legacy_auth_path().is_none());

        let vercel_only = AuthPaths::from_dirs(AuthDirs {
            vercel: Some(&vercel_config_dir),
            ..AuthDirs::default()
        });
        assert!(vercel_only.turbo_auth_path().is_none());
        assert!(vercel_only.turbo_config_path().is_none());
        assert!(vercel_only.legacy_auth_path().is_some());
    }
}
