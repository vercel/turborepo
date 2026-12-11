//! Cache only the response body. Names come from the expected digest, never the
//! URL.
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use super::{Limits, Verification, VerifiedArtifact};

pub(super) struct Entry(PathBuf);

impl Entry {
    pub(super) fn new(dir: &Path, verification: &Verification) -> Self {
        let name = match verification {
            Verification::Sha256(pin, _) => format!("sha256-{}", hex::encode(pin.0)),
            Verification::Sha512(pin, _, _) => format!("sha512-{}", hex::encode(pin.0)),
        };
        Self(dir.join(name))
    }

    pub(super) async fn read(
        &self,
        limits: Limits,
        mut verification: Verification,
    ) -> Option<VerifiedArtifact> {
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            if !real_directory(path.parent()?) {
                return None;
            }
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;

                use rustix::fs::OFlags;
                // A restored FIFO must not block the reader waiting for a writer.
                options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
            }
            let file = options.open(path).ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file() || reparse_point(&meta) || meta.len() > limits.max_bytes as u64 {
                return None;
            }
            let mut bytes = Vec::new();
            file.take((limits.max_bytes as u64).saturating_add(1))
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() > limits.max_bytes {
                return None;
            }
            verification.update(&bytes);
            verification.finish(&bytes).ok()?;
            Some(VerifiedArtifact {
                bytes,
                downloaded: false,
            })
        })
        .await
        .ok()
        .flatten()
    }

    pub(super) fn write(self, bytes: &[u8]) -> std::io::Result<()> {
        let Some(dir) = self.0.parent() else {
            return Ok(());
        };
        fs::create_dir_all(dir)?;
        if real_directory(dir) {
            // Replace rather than truncate: readers see a complete file, and an
            // existing link cannot redirect the write to its target.
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(bytes)?;
            tmp.persist(self.0)?;
        }
        Ok(())
    }
}

fn real_directory(dir: &Path) -> bool {
    dir.symlink_metadata()
        .is_ok_and(|meta| meta.is_dir() && !reparse_point(&meta))
}

#[cfg(windows)]
fn reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn reparse_point(_: &fs::Metadata) -> bool {
    false
}
