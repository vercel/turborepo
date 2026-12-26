#[cfg(not(any(unix, windows)))]
use std::{
    fs::{File, OpenOptions},
    path::Path,
};
use std::{io, io::Read};

use tar::Entry;
use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf};

use super::Error;
use crate::cache_archive::restore_directory::CachedDirTree;

/// The outcome of restoring one regular file.
pub(crate) enum RegularRestore {
    /// The file on disk matched the manifest and was not rewritten.
    Skipped,
    /// The file was written to disk. Carries its metadata when the writer
    /// already had it, so callers need not stat the path again.
    Written(Option<std::fs::Metadata>),
}

pub(crate) fn restore_regular(
    dir_cache: &mut CachedDirTree,
    anchor: &AbsoluteSystemPath,
    entry: &mut Entry<impl Read>,
    dest_path: &AnchoredSystemPath,
    manifest: Option<&super::restore_manifest::RestoreManifest>,
) -> Result<(AnchoredSystemPathBuf, RegularRestore), Error> {
    let resolved_path = anchor.resolve(dest_path);

    // Check if the file on disk already matches the manifest entry.
    // If so, skip the write and just advance the tar stream. Only a regular
    // file entry can vouch for a regular file in the archive.
    let key = dest_path.to_unix();
    if let Some(manifest) = manifest
        && manifest
            .files
            .get(key.as_str())
            .is_some_and(|expected| !expected.is_dir && !expected.is_symlink)
        && manifest.file_matches(key.as_str(), &resolved_path)
    {
        io::copy(entry, &mut io::sink()).map_err(|source| crate::cache_archive::Error::IO {
            operation: "restore_regular",
            source,
            backtrace: std::backtrace::Backtrace::capture(),
        })?;
        return Ok((dest_path.to_owned(), RegularRestore::Skipped));
    }

    #[cfg(any(unix, windows))]
    let metadata = {
        let mode = sanitized_mode(entry.header().mode().map_err(|source| {
            crate::cache_archive::Error::IO {
                operation: "restore_regular",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            }
        })?);
        let destination = dir_cache.destination(dest_path)?;
        let metadata = destination.write_regular(entry, mode)?;
        dir_cache.forget_symlink(dest_path)?;
        metadata
    };

    #[cfg(not(any(unix, windows)))]
    {
        dir_cache.safe_mkdir_file(anchor, dest_path)?;
        if let Ok(metadata) = resolved_path.symlink_metadata()
            && metadata.is_symlink()
        {
            remove_symlink(&resolved_path)?;
        }

        let mut file = open_for_restore(&resolved_path, sanitized_mode(0))?;
        io::copy(entry, &mut file)?;
    }
    #[cfg(not(any(unix, windows)))]
    let metadata = None;

    Ok((dest_path.to_owned(), RegularRestore::Written(metadata)))
}

#[cfg(unix)]
fn sanitized_mode(mode: u32) -> u32 {
    mode & 0o777
}

#[cfg(not(unix))]
fn sanitized_mode(mode: u32) -> u32 {
    mode
}

#[cfg(not(any(unix, windows)))]
fn open_for_restore(
    path: &AbsoluteSystemPath,
    #[cfg_attr(not(unix), allow(unused_variables))] mode: u32,
) -> Result<File, Error> {
    let mut open_options = OpenOptions::new();
    open_options.write(true).truncate(true).create(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        open_options.mode(mode);
        // If a symlink appears after the pre-open check/removal, refuse to
        // follow it instead of writing restored bytes through it.
        open_options.custom_flags(libc::O_NOFOLLOW);
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        open_options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let file = path.open_with_options(open_options)?;
    if file.metadata()?.file_type().is_symlink() {
        return Err(io::Error::other("refusing to restore regular file through symlink").into());
    }

    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn remove_symlink(path: &AbsoluteSystemPath) -> Result<(), Error> {
    #[cfg(not(windows))]
    {
        path.remove_file()?;
    }
    #[cfg(windows)]
    {
        path.remove_file().or_else(|_| path.remove_dir())?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use anyhow::Result;
    use tempfile::tempdir;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

    use crate::cache_archive::restore_directory::CachedDirTree;

    #[test]
    fn restore_root_does_not_follow_symlink() -> Result<()> {
        let container = tempdir()?;
        let container = AbsoluteSystemPathBuf::try_from(container.path())?;
        let real_root = container.join_component("real");
        real_root.create_dir_all()?;
        let linked_root = container.join_component("linked");
        linked_root.symlink_to_dir(real_root.as_str())?;

        assert!(CachedDirTree::new(linked_root).is_err());

        Ok(())
    }

    #[test]
    fn restore_destination_does_not_follow_final_symlink() -> Result<()> {
        let outside_dir = tempdir()?;
        let outside_target = outside_dir.path().join("target.js");
        std::fs::write(&outside_target, b"do not overwrite")?;
        let outside_target = AbsoluteSystemPathBuf::try_from(outside_target.as_path())?;

        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        let path = AnchoredSystemPathBuf::try_from("index.js")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;
        let destination = dir_cache.destination(&path)?;
        anchor
            .join_component("index.js")
            .symlink_to_file(outside_target.as_str())?;

        destination.write_regular(&mut &b"restored"[..], 0o644)?;

        assert_eq!(
            std::fs::read(outside_target.as_path())?,
            b"do not overwrite"
        );
        assert_eq!(
            std::fs::read(anchor.join_component("index.js").as_path())?,
            b"restored"
        );
        assert!(
            !anchor
                .join_component("index.js")
                .symlink_metadata()?
                .is_symlink()
        );

        Ok(())
    }

    #[test]
    fn restore_destination_does_not_write_through_hardlink() -> Result<()> {
        let outside_dir = tempdir()?;
        let outside_target = outside_dir.path().join("target.js");
        std::fs::write(&outside_target, b"do not overwrite")?;

        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        std::fs::hard_link(&outside_target, anchor.join_component("index.js").as_path())?;
        let path = AnchoredSystemPathBuf::try_from("index.js")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;

        dir_cache
            .destination(&path)?
            .write_regular(&mut &b"restored"[..], 0o644)?;

        assert_eq!(std::fs::read(&outside_target)?, b"do not overwrite");
        assert_eq!(
            std::fs::read(anchor.join_component("index.js").as_path())?,
            b"restored"
        );

        Ok(())
    }

    // Any entry besides the destination would be archived as an output by the
    // next cache save if a restore were killed before removing it.
    #[test]
    fn restore_destination_creates_no_other_entries() -> Result<()> {
        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        std::fs::write(anchor.join_component("index.js").as_path(), b"stale")?;
        let path = AnchoredSystemPathBuf::try_from("index.js")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;

        dir_cache
            .destination(&path)?
            .write_regular(&mut &b"restored"[..], 0o644)?;

        let entries: Vec<_> = std::fs::read_dir(output_dir.path())?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<_, _>>()?;
        assert_eq!(entries, ["index.js"]);
        assert_eq!(
            std::fs::read(anchor.join_component("index.js").as_path())?,
            b"restored"
        );

        Ok(())
    }

    #[test]
    fn restore_destination_refuses_to_replace_non_empty_directory() -> Result<()> {
        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        let directory = anchor.join_component("folder");
        directory.create_dir_all()?;
        std::fs::write(directory.join_component("child").as_path(), b"keep")?;
        let path = AnchoredSystemPathBuf::try_from("folder")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;

        let error = dir_cache
            .destination(&path)?
            .write_regular(&mut &b"restored"[..], 0o644)
            .expect_err("a directory is not replaced by a file");
        assert_eq!(error.to_string(), "IO error: Is a directory (os error 21)");
        assert_eq!(
            std::fs::read(directory.join_component("child").as_path())?,
            b"keep"
        );

        Ok(())
    }

    #[test]
    fn restore_destination_removes_partial_file_on_read_error() -> Result<()> {
        struct FailingReader;
        impl std::io::Read for FailingReader {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("truncated archive"))
            }
        }

        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        let path = AnchoredSystemPathBuf::try_from("index.js")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;

        assert!(
            dir_cache
                .destination(&path)?
                .write_regular(&mut FailingReader, 0o644)
                .is_err()
        );
        assert_eq!(std::fs::read_dir(output_dir.path())?.count(), 0);

        Ok(())
    }

    #[test]
    fn restore_destination_writes_contents_and_reports_metadata() -> Result<()> {
        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;
        for (name, len) in [
            ("empty", 0),
            ("small", 1),
            ("medium", 20_000),
            ("large", 700_001),
        ] {
            let contents: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let path = AnchoredSystemPathBuf::try_from(format!("nested/dir/{name}"))?;
            let metadata = dir_cache
                .destination(&path)?
                .write_regular(&mut contents.as_slice(), 0o644)?
                .expect("unix restores report metadata");
            let restored = anchor.resolve(&path);
            assert_eq!(std::fs::read(restored.as_path())?, contents);
            assert_eq!(metadata.len(), len as u64);
            assert_eq!(
                metadata.modified()?,
                restored.symlink_metadata()?.modified()?
            );
        }

        Ok(())
    }

    #[test]
    fn restore_destination_is_stable_when_intermediate_directory_is_replaced() -> Result<()> {
        let outside_dir = tempdir()?;
        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        let path = AnchoredSystemPathBuf::try_from("escape/payload")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;
        let destination = dir_cache.destination(&path)?;

        let escape = anchor.join_component("escape");
        let detached = anchor.join_component("detached");
        std::fs::rename(escape.as_path(), detached.as_path())?;
        escape.symlink_to_dir(outside_dir.path().to_string_lossy())?;

        destination.write_regular(&mut &b"restored"[..], 0o644)?;

        assert!(!outside_dir.path().join("payload").exists());
        assert_eq!(
            std::fs::read(detached.join_component("payload").as_path())?,
            b"restored"
        );

        Ok(())
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use anyhow::Result;
    use tempfile::tempdir;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

    use crate::cache_archive::restore_directory::CachedDirTree;

    #[test]
    fn restore_root_does_not_follow_reparse_point() -> Result<()> {
        let container = tempdir()?;
        let container = AbsoluteSystemPathBuf::try_from(container.path())?;
        let real_root = container.join_component("real");
        real_root.create_dir_all()?;
        let linked_root = container.join_component("linked");
        linked_root.symlink_to_dir(real_root.as_str())?;

        assert!(CachedDirTree::new(linked_root).is_err());

        Ok(())
    }

    #[test]
    fn restore_destination_replaces_final_symlink() -> Result<()> {
        let outside_dir = tempdir()?;
        let outside_target = outside_dir.path().join("target.js");
        std::fs::write(&outside_target, b"do not overwrite")?;
        let outside_target = AbsoluteSystemPathBuf::try_from(outside_target.as_path())?;

        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        let path = AnchoredSystemPathBuf::try_from("index.js")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;
        let destination = dir_cache.destination(&path)?;
        anchor
            .join_component("index.js")
            .symlink_to_file(outside_target.as_str())?;

        destination.write_regular(&mut &b"restored"[..], 0)?;

        assert_eq!(
            std::fs::read(outside_target.as_path())?,
            b"do not overwrite"
        );
        assert_eq!(
            std::fs::read(anchor.join_component("index.js").as_path())?,
            b"restored"
        );

        Ok(())
    }

    #[test]
    fn restore_destination_replaces_final_directory_symlink() -> Result<()> {
        let outside_dir = tempdir()?;
        std::fs::write(outside_dir.path().join("child"), b"keep")?;

        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        let path = AnchoredSystemPathBuf::try_from("index.js")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;
        let destination = dir_cache.destination(&path)?;
        anchor
            .join_component("index.js")
            .symlink_to_dir(outside_dir.path().to_string_lossy())?;

        destination.write_regular(&mut &b"restored"[..], 0)?;

        assert_eq!(std::fs::read(outside_dir.path().join("child"))?, b"keep");
        assert_eq!(
            std::fs::read(anchor.join_component("index.js").as_path())?,
            b"restored"
        );

        Ok(())
    }

    #[test]
    fn restore_destination_refuses_to_replace_non_empty_directory() -> Result<()> {
        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        let directory = anchor.join_component("folder");
        directory.create_dir_all()?;
        std::fs::write(directory.join_component("child").as_path(), b"keep")?;
        let path = AnchoredSystemPathBuf::try_from("folder")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;

        assert!(
            dir_cache
                .destination(&path)?
                .write_regular(&mut &b"restored"[..], 0)
                .is_err()
        );
        assert_eq!(
            std::fs::read(directory.join_component("child").as_path())?,
            b"keep"
        );

        Ok(())
    }

    #[test]
    fn restore_destination_locks_intermediate_directory() -> Result<()> {
        let output_dir = tempdir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(output_dir.path())?;
        let path = AnchoredSystemPathBuf::try_from("escape/payload")?;
        let dir_cache = CachedDirTree::new(anchor.clone())?;
        let destination = dir_cache.destination(&path)?;

        let escape = anchor.join_component("escape");
        let detached = anchor.join_component("detached");
        assert!(std::fs::rename(escape.as_path(), detached.as_path()).is_err());

        destination.write_regular(&mut &b"restored"[..], 0)?;
        assert_eq!(
            std::fs::read(escape.join_component("payload").as_path())?,
            b"restored"
        );

        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
impl CachedDirTree {
    pub fn safe_mkdir_file(
        &mut self,
        anchor: &AbsoluteSystemPath,
        processed_name: &AnchoredSystemPath,
    ) -> Result<(), Error> {
        let parent = processed_name.as_path().parent();
        // Handles ./foo and foo
        let is_root_file = parent == Some(Path::new(".")) || parent == Some(Path::new(""));
        if !is_root_file && let Some(dir) = processed_name.parent() {
            self.safe_mkdir_all(anchor, dir, 0o755)?;
        }

        Ok(())
    }
}
