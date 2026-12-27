//! Best-effort compiler state. Never restore over an existing build tree,
//! never include this state in task outputs, and never report it as a hit.
use std::{fs, io, path::Path, process::Command, time::SystemTime};

use sha2::{Digest, Sha256};
use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_blocking::block_in_place;
use turborepo_repository::task_contracts::{BuildState, BuildStateSource};

use super::TaskCache;

const SEAL: &str = "state.sha256";

pub(super) enum PendingState {
    Capture(BuildState),
    Ready {
        key: String,
        stage: tempfile::TempDir,
        files: Vec<AnchoredSystemPathBuf>,
    },
}

impl TaskCache {
    pub async fn restore_build_state(&mut self, command: impl FnOnce() -> Command) {
        let Some(contract) = self.build_contract.take() else {
            return;
        };
        if self.run_cache.reads_disabled && self.run_cache.writes_disabled {
            return;
        }
        let Some(state) = block_in_place(|| contract.build_state(self.task_id.task(), &command()))
        else {
            return;
        };
        if !self.run_cache.reads_disabled {
            match self.install_state(&state).await {
                Ok(true) => {
                    tracing::debug!(task=%self.task_id, "restored build state");
                    return;
                }
                Ok(false) => (),
                Err(e) => tracing::debug!(%e, "ignoring unusable build state"),
            }
        }
        if !self.run_cache.writes_disabled {
            self.pending_state = Some(PendingState::Capture(state));
        }
    }

    pub(super) async fn install_state(
        &self,
        state: &BuildState,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let destination = state.directory.as_std_path();
        let Some(parent) = destination.parent() else {
            return Ok(false);
        };
        fs::create_dir_all(parent)?;
        let stage = tempfile::tempdir_in(parent)?;
        let anchor = AbsoluteSystemPathBuf::try_from(stage.path())?;
        if self
            .run_cache
            .cache
            .fetch(&anchor, &state.key)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        block_in_place(|| {
            let seal = stage.path().join(SEAL);
            if !seal.symlink_metadata()?.is_file()
                || seal.metadata()?.len() != 32
                || fs::read(&seal)? != digest(stage.path(), state, BuildStateSource::CacheArchive)?
            {
                return Ok(false);
            }
            fs::remove_file(seal)?;
            if destination.symlink_metadata().is_ok() {
                return Ok(false);
            }
            fs::rename(stage.path(), destination)?;
            Ok(true)
        })
    }

    /// Capture a consistent view before the next command in this serial group
    /// runs.
    pub fn capture_build_state(&mut self) {
        let Some(PendingState::Capture(state)) = self.pending_state.take() else {
            return;
        };
        match block_in_place(|| snapshot(&state)) {
            Ok(Some((stage, files))) => {
                self.pending_state = Some(PendingState::Ready {
                    key: state.key,
                    stage,
                    files,
                })
            }
            Ok(None) => (),
            Err(e) => tracing::debug!(%e,"skipping build state snapshot"),
        }
    }

    pub async fn save_build_state(&mut self) {
        let Some(PendingState::Ready { key, stage, files }) = self.pending_state.take() else {
            return;
        };
        tracing::debug!(task=%self.task_id, files=files.len(), "saving build state");
        if let Err(e) = self.run_cache.cache.put_snapshot(stage, key, files).await {
            tracing::debug!(%e, "could not cache build state");
        }
    }
}

fn snapshot(
    state: &BuildState,
) -> io::Result<Option<(tempfile::TempDir, Vec<AnchoredSystemPathBuf>)>> {
    let root = state.directory.as_std_path();
    if !root.symlink_metadata()?.is_dir()
        || !root
            .parent()
            .is_some_and(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
    {
        return Ok(None);
    }
    let paths = (state.files)(root, BuildStateSource::BuildDirectory)?;
    if paths.is_empty() {
        return Ok(None);
    }
    let stage = tempfile::tempdir()?;
    let mut files = Vec::with_capacity(paths.len() + 1);
    for path in paths {
        let relative = AnchoredSystemPathBuf::from_system_path(&path).map_err(io::Error::other)?;
        let dest = stage.path().join(&path);
        fs::create_dir_all(dest.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        fs::copy(root.join(path), dest)?;
        files.push(relative);
    }
    fs::write(
        stage.path().join(SEAL),
        digest(stage.path(), state, BuildStateSource::BuildDirectory)?,
    )?;
    files.push(AnchoredSystemPathBuf::from_system_path(Path::new(SEAL)).map_err(io::Error::other)?);
    Ok(Some((stage, files)))
}

// Check the entire snapshot before publishing it. An interrupted restore must
// not leave Cargo with a valid fingerprint and a truncated library. Restore
// with a single timestamp so archive order never makes a dependency newer
// than its dependent. Workspace sources are deliberately not in this set.
fn digest(root: &Path, state: &BuildState, source: BuildStateSource) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    hash.update(state.key.as_bytes());
    let mut allowed = (state.files)(root, BuildStateSource::CacheArchive)?
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    if allowed.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let mut entries = fs::read_dir(&dir)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push(path);
                continue;
            }
            if !entry.file_type()?.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if dir == root && entry.file_name() == SEAL {
                continue;
            }
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            if !allowed.remove(relative) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let name = relative.as_os_str().as_encoded_bytes();
            hash.update((name.len() as u64).to_le_bytes());
            hash.update(name);
            // Windows requires a writable handle to set the modification time.
            let mut file = fs::File::options()
                .read(true)
                .write(cfg!(windows) && source == BuildStateSource::CacheArchive)
                .open(path)?;
            hash.update(file.metadata()?.len().to_le_bytes());
            io::copy(&mut file, &mut hash)?;
            if source == BuildStateSource::CacheArchive {
                file.set_modified(SystemTime::UNIX_EPOCH)?;
            }
        }
    }
    if !allowed.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(hash.finalize().into())
}
