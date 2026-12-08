use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

/// The most a configuration, manifest or preference file may hold.
///
/// These are the files a checkout commits at a fixed name, and no repository
/// keeps one near this size: `turbo.json`, a `package.json`, an `.npmrc`, a
/// `tsconfig.json`.
pub const MAX_CONFIG_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// The most a lockfile, a checksum file, a cache manifest, or a source file a
/// tracer reads may hold.
///
/// A large monorepo legitimately keeps a lockfile or a committed bundle at tens
/// of megabytes.
pub const MAX_METADATA_FILE_BYTES: u64 = 128 * 1024 * 1024;

/// The most a trace shard, the largest file turbo reads back, may hold.
pub const MAX_TRACE_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;

/// Opens the file a checkout places at `path`, refusing anything the open did
/// not land on as a regular file.
///
/// A checkout can commit a symlink where a file is expected and point it at a
/// device, a FIFO or a socket. Reading one of those never ends, or blocks the
/// open itself, so the file is opened without blocking and the opened handle is
/// what decides: a link to a regular file is read as the regular file it names,
/// and a link to a stream is refused.
///
/// The caller reads through the returned handle under its own bound, so a file
/// that keeps growing is refused rather than read in full.
pub fn open_regular_file(path: impl AsRef<Path>) -> io::Result<File> {
    let path = path.as_ref();
    let file = open_without_blocking(path)?;
    if !file.metadata()?.is_file() {
        return Err(refused(path, "is not a regular file"));
    }
    Ok(file)
}

/// Reads the file a checkout places at `path`, refusing anything that is not a
/// regular file and anything larger than `limit` bytes.
///
/// A missing file is reported as [`io::ErrorKind::NotFound`] so a caller can
/// treat an optional file as absent.
pub fn read_regular_file_bounded(path: impl AsRef<Path>, limit: u64) -> io::Result<String> {
    let path = path.as_ref();
    let bytes = read_regular_file_bounded_bytes(path, limit)?;
    String::from_utf8(bytes).map_err(|_| refused(path, "is not valid UTF-8"))
}

/// [`read_regular_file_bounded`] for a file whose bytes the caller parses
/// itself.
pub fn read_regular_file_bounded_bytes(path: impl AsRef<Path>, limit: u64) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    let file = open_regular_file(path)?;
    let mut bytes = Vec::new();
    (&file)
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(refused(
            path,
            format!("is larger than the {limit} byte limit"),
        ));
    }
    Ok(bytes)
}

fn refused(path: &Path, reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} {reason}", path.display()),
    )
}

// `O_NONBLOCK` keeps the open of a FIFO from blocking on a writer that never
// comes; the handle check above then refuses it.
#[cfg(unix)]
fn open_without_blocking(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

// Windows opens the target of a link as it opens any other path, and a device
// or a pipe is refused by the handle check above.
#[cfg(not(unix))]
fn open_without_blocking(path: &Path) -> io::Result<File> {
    File::open(path)
}

#[cfg(test)]
mod test {
    use std::{
        fs,
        time::{Duration, Instant},
    };

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn reads_a_regular_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let path = dir.path().join("config.yml");
        fs::write(&path, "setting: value\n")?;

        assert_eq!(read_regular_file_bounded(&path, 1024)?, "setting: value\n");
        assert_eq!(
            read_regular_file_bounded_bytes(&path, 1024)?,
            b"setting: value\n"
        );
        Ok(())
    }

    #[test]
    fn reports_a_missing_file_as_not_found() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let error = read_regular_file_bounded(dir.path().join("absent.yml"), 1024)
            .expect_err("a missing file is an error");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        Ok(())
    }

    #[test]
    fn refuses_a_directory() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;

        assert!(read_regular_file_bounded(dir.path(), 1024).is_err());
        Ok(())
    }

    #[test]
    fn refuses_a_file_past_the_limit() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let path = dir.path().join("config.yml");
        fs::write(&path, "a".repeat(2048))?;

        assert!(read_regular_file_bounded(&path, 1024).is_err());
        assert_eq!(read_regular_file_bounded(&path, 2048)?, "a".repeat(2048));
        Ok(())
    }

    // A repository may commit a manifest or a configuration as a link to
    // another file it tracks, and that keeps working.
    #[cfg(unix)]
    #[test]
    fn reads_a_link_to_a_regular_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let target = dir.path().join("real.yml");
        fs::write(&target, "setting: value\n")?;
        let link = dir.path().join("link.yml");
        std::os::unix::fs::symlink(&target, &link)?;

        assert_eq!(read_regular_file_bounded(&link, 1024)?, "setting: value\n");
        Ok(())
    }

    // The reported shape: a committed link to a host stream. It is refused on
    // the opened handle, so the read never starts.
    #[cfg(unix)]
    #[test]
    fn refuses_a_link_to_a_device() -> Result<(), Box<dyn std::error::Error>> {
        if !Path::new("/dev/zero").exists() {
            return Ok(());
        }
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let path = dir.path().join("config.yml");
        std::os::unix::fs::symlink("/dev/zero", &path)?;

        let started = Instant::now();
        assert!(read_regular_file_bounded(&path, 1024).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        Ok(())
    }

    // A FIFO blocks a plain open until a writer appears; the open here asks for
    // no blocking and the handle check refuses it.
    #[cfg(unix)]
    #[test]
    fn refuses_a_fifo() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let path = dir.path().join("config.yml");
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: `name` is a valid NUL-terminated path, and the call only
        // creates a FIFO at it.
        let created = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(created, 0, "mkfifo failed");

        let started = Instant::now();
        assert!(read_regular_file_bounded(&path, 1024).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        Ok(())
    }
}
