use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    path::Path,
};

/// Reads a configuration file a checkout places at `path`, refusing to follow a
/// link and refusing anything that is not a regular file.
///
/// A checkout can commit a symlink where a configuration file is expected, and
/// point it at a device, a FIFO or a socket: reading one of those never ends or
/// blocks the open itself. The file is therefore opened without following links
/// and without blocking, the handle is rechecked after the open, and at most
/// `limit` bytes are buffered, so a file that keeps growing is refused instead
/// of read in full.
///
/// A missing file is reported as [`io::ErrorKind::NotFound`] so a caller can
/// treat an optional file as absent.
pub fn read_regular_file_bounded(path: impl AsRef<Path>, limit: u64) -> io::Result<String> {
    let path = path.as_ref();

    // Refuse before the open, so a FIFO is never opened even to be refused.
    let linked = std::fs::symlink_metadata(path)?;
    if !linked.is_file() {
        return Err(refused(path, "is not a regular file"));
    }

    let file = open_without_following(path)?;
    // The handle decides, not the path: a link swapped in since the check above
    // fails this one too.
    if !file.metadata()?.is_file() {
        return Err(refused(path, "is not a regular file"));
    }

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

    String::from_utf8(bytes).map_err(|_| refused(path, "is not valid UTF-8"))
}

fn refused(path: &Path, reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} {reason}", path.display()),
    )
}

// `O_NOFOLLOW` refuses a link swapped in between the check above and the open,
// and `O_NONBLOCK` keeps such a FIFO from blocking that open.
#[cfg(unix)]
fn open_without_following(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(windows)]
fn open_without_following(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused(path, "is not a regular file"));
    }
    Ok(file)
}

#[cfg(test)]
mod test {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn reads_a_regular_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let path = dir.path().join("config.yml");
        fs::write(&path, "setting: value\n")?;

        assert_eq!(read_regular_file_bounded(&path, 1024)?, "setting: value\n");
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

    // The reported shape: a committed link to a host stream. It is refused
    // before the open, so the read never starts.
    #[cfg(unix)]
    #[test]
    fn refuses_a_link_to_a_device() -> Result<(), Box<dyn std::error::Error>> {
        if !Path::new("/dev/zero").exists() {
            return Ok(());
        }
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let path = dir.path().join("config.yml");
        std::os::unix::fs::symlink("/dev/zero", &path)?;

        assert!(read_regular_file_bounded(&path, 1024).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_link_to_a_regular_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let target = dir.path().join("real.yml");
        fs::write(&target, "setting: value\n")?;
        let link = dir.path().join("link.yml");
        std::os::unix::fs::symlink(&target, &link)?;

        assert!(read_regular_file_bounded(&link, 1024).is_err());
        Ok(())
    }
}
