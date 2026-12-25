//! Locked uv workspace sync with the managed uv launcher: `uv sync --locked
//! --all-packages` only, never a build/test/lint or Turborepo task. The
//! committed `uv.lock` is required and read-only: uv rejects a stale lock, and
//! if anything still changes it, it is restored and reported. The launcher
//! pins the repo-managed interpreter. Repeating a sync is safe; it is not a
//! promised no-op.
//!
//! `turbo setup` runs this only when Python dependency setup is enabled
//! (never with `--tools-only`), with the managed activation environment.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs, io,
    path::Path,
    process::{Command, ExitStatus, Stdio},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("uv.lock is missing; run `uv lock` locally, commit uv.lock, and retry")]
    MissingLock,
    #[error("uv sync changed the committed uv.lock; it was restored. Run `uv lock` and commit it")]
    LockChanged,
    #[error(
        "`uv sync --locked` exited with status {0}; if uv.lock is stale, run `uv lock` locally \
         and commit it"
    )]
    Failed(i32),
    #[error("uv sync I/O failed")]
    Io {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
}

pub struct UvSync<'a> {
    /// The managed `uv` launcher from the setup environment, not a PATH lookup.
    pub uv: &'a Path,
    pub root: &'a Path,
    /// Use only uv's cache; never contact package indexes.
    pub offline: bool,
    /// Set over the inherited environment, such as the managed activation's
    /// `PATH` and uv variables.
    pub env: &'a BTreeMap<String, OsString>,
}

impl UvSync<'_> {
    pub fn args(&self) -> Vec<&'static str> {
        let mut args = vec!["sync", "--locked", "--all-packages"];
        if self.offline {
            args.push("--offline");
        }
        args
    }

    /// Runs uv with the caller's stdout and stderr.
    pub fn run(&self) -> Result<(), Error> {
        self.run_with(Command::status)
    }

    /// Runs uv through `status`, which spawns the configured command and
    /// waits, so the caller can route its output.
    pub fn run_with(
        &self,
        status: impl FnOnce(&mut Command) -> io::Result<ExitStatus>,
    ) -> Result<(), Error> {
        let root = self
            .root
            .canonicalize()
            .map_err(|source| crate::uv_sync::Error::Io {
                operation: "run_with",
                source,
            })?;
        let lock = root.join("uv.lock");
        let before = match fs::read(&lock) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(Error::MissingLock);
            }
            Err(error) => {
                return Err(crate::uv_sync::Error::Io {
                    operation: "run_with",
                    source: error,
                });
            }
        };
        // Inherit the caller's environment so native index credentials and
        // settings keep applying; the launcher owns interpreter selection.
        let status = status(
            Command::new(self.uv)
                .current_dir(&root)
                .args(self.args())
                .envs(self.env)
                .stdin(Stdio::null()),
        );
        let changed = fs::read(&lock).ok().as_deref() != Some(&before[..]);
        if changed {
            fs::write(&lock, &before).map_err(|source| crate::uv_sync::Error::Io {
                operation: "run_with",
                source,
            })?;
        }
        let status = status.map_err(|source| crate::uv_sync::Error::Io {
            operation: "run_with",
            source,
        })?;
        if changed {
            return Err(Error::LockChanged);
        }
        if !status.success() {
            return Err(Error::Failed(status.code().unwrap_or(-1)));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
