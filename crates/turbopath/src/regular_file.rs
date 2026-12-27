use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU32, Ordering},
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

/// Writes `contents` to the entry `path` names, without writing through a
/// symbolic link a checkout commits there.
///
/// The bytes go to an exclusively created temporary name beside `path`, and the
/// finished file is renamed over it. A rename replaces the directory entry
/// itself, so a link at `path` becomes a regular file holding `contents` and
/// the host file it names is never opened for writing. The temporary file lives
/// in the directory the caller already resolved, so a link cannot capture it
/// either.
pub fn write_regular_file_replacing(
    path: impl AsRef<Path>,
    contents: impl AsRef<[u8]>,
) -> io::Result<()> {
    let path = path.as_ref();
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let (temporary, mut file) = create_temporary(directory)?;
    let written = file.write_all(contents.as_ref());
    drop(file);

    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }

    std::fs::rename(&temporary, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

/// Writes `contents` to the file `components` names beneath `anchor`,
/// creating missing directories without following a link at any component from
/// `anchor` down.
///
/// A link committed in place of one of the directories is refused rather than
/// followed. The file is written to a temporary name in the opened directory
/// and renamed over the final component, so a link at the final name becomes a
/// regular file holding `contents` and the host file it names keeps its bytes.
pub fn write_regular_file_replacing_under(
    anchor: impl AsRef<Path>,
    components: &[&str],
    contents: impl AsRef<[u8]>,
) -> io::Result<()> {
    let anchor = anchor.as_ref();
    let Some((file_name, directories)) = components.split_last() else {
        return Err(refused(anchor, "names no file"));
    };
    for component in components {
        if component.is_empty()
            || *component == "."
            || *component == ".."
            || component.contains('/')
            || component.contains('\\')
            || component.contains('\0')
        {
            return Err(refused(
                anchor,
                format!("has an invalid path component {component:?}"),
            ));
        }
    }

    #[cfg(unix)]
    {
        write_under_unix(anchor, directories, file_name, contents.as_ref())
    }
    #[cfg(not(unix))]
    {
        write_under_path(anchor, directories, file_name, contents.as_ref())
    }
}

#[cfg(unix)]
fn write_under_unix(
    anchor: &Path,
    directories: &[&str],
    file_name: &str,
    contents: &[u8],
) -> io::Result<()> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
    };

    let anchor_name = CString::new(anchor.as_os_str().as_bytes())
        .map_err(|_| refused(anchor, "contains a NUL byte"))?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: `anchor_name` is a valid NUL-terminated path.
    let fd = unsafe { libc::open(anchor_name.as_ptr(), flags) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `open` returned a new owned file descriptor.
    let mut directory = unsafe { OwnedFd::from_raw_fd(fd) };

    for component in directories {
        let name = CString::new(*component).map_err(|_| refused(anchor, "contains a NUL byte"))?;
        // SAFETY: `name` is a valid NUL-terminated path component and
        // `directory` owns a directory descriptor.
        let created = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o777) };
        if created == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EEXIST) {
                return Err(error);
            }
        }
        let open_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `name` is a valid NUL-terminated path component and
        // `directory` owns a directory descriptor.
        let next = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), open_flags) };
        if next == -1 {
            let error = io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(libc::ELOOP) | Some(libc::ENOTDIR)
            ) {
                return Err(refused(
                    anchor,
                    format!("uses a link or non-directory at {component}"),
                ));
            }
            return Err(error);
        }
        // SAFETY: `openat` returned a new owned file descriptor.
        directory = unsafe { OwnedFd::from_raw_fd(next) };
    }

    let name = CString::new(file_name).map_err(|_| refused(anchor, "contains a NUL byte"))?;
    let (temporary, mut file) = create_temporary_at(&directory, anchor)?;
    let written = file.write_all(contents);
    drop(file);
    // SAFETY: `temporary` is a valid NUL-terminated name in `directory`.
    if let Err(error) = written {
        unsafe { libc::unlinkat(directory.as_raw_fd(), temporary.as_ptr(), 0) };
        return Err(error);
    }
    // SAFETY: both names are valid and `directory` owns a live directory
    // descriptor. The rename replaces the final entry without following it.
    let renamed = unsafe {
        libc::renameat(
            directory.as_raw_fd(),
            temporary.as_ptr(),
            directory.as_raw_fd(),
            name.as_ptr(),
        )
    };
    if renamed == -1 {
        let error = io::Error::last_os_error();
        // SAFETY: `temporary` is a valid NUL-terminated name in `directory`.
        unsafe { libc::unlinkat(directory.as_raw_fd(), temporary.as_ptr(), 0) };
        return Err(error);
    }
    Ok(())
}

#[cfg(unix)]
fn create_temporary_at(
    directory: &std::os::fd::OwnedFd,
    anchor: &Path,
) -> io::Result<(std::ffi::CString, File)> {
    use std::{
        ffi::CString,
        os::fd::{AsRawFd, FromRawFd},
    };

    for _ in 0..TEMPORARY_ATTEMPTS {
        let temporary = format!(
            ".turbo-write.{}.{}.tmp",
            process::id(),
            TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let temporary =
            CString::new(temporary).map_err(|_| refused(anchor, "contains a NUL byte"))?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `temporary` is a valid NUL-terminated name and `directory`
        // owns a live directory descriptor.
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                temporary.as_ptr(),
                flags,
                0o666 as libc::c_uint,
            )
        };
        if fd != -1 {
            // SAFETY: `openat` returned a new owned file descriptor.
            return Ok((temporary, unsafe { File::from_raw_fd(fd) }));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    Err(refused(anchor, "has no unused temporary file name"))
}

#[cfg(not(unix))]
fn write_under_path(
    anchor: &Path,
    directories: &[&str],
    file_name: &str,
    contents: &[u8],
) -> io::Result<()> {
    let mut directory = anchor.to_path_buf();
    for component in directories {
        directory.push(component);
        create_or_check_directory(&directory)?;
    }
    write_regular_file_replacing(directory.join(file_name), contents)
}

#[cfg(windows)]
fn create_or_check_directory(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;

    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_attributes() & 0x400 != 0 || !metadata.is_dir() {
                return Err(refused(path, "is a link or not a directory"));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match std::fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            let metadata = std::fs::symlink_metadata(path)?;
            if metadata.file_attributes() & 0x400 != 0 || !metadata.is_dir() {
                return Err(refused(path, "is a link or not a directory"));
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(any(unix, windows)))]
fn create_or_check_directory(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(refused(path, "is a link or not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => match std::fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(refused(path, "is not a directory"))
            }
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    }
}

const TEMPORARY_ATTEMPTS: u32 = 32;

static TEMPORARY_COUNTER: AtomicU32 = AtomicU32::new(0);

fn create_temporary(directory: &Path) -> io::Result<(PathBuf, File)> {
    for _ in 0..TEMPORARY_ATTEMPTS {
        // Independent of the destination name, so a destination the filesystem
        // accepts leaves room for it.
        let temporary = directory.join(format!(
            ".turbo-write.{}.{}.tmp",
            process::id(),
            TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));

        match create_exclusively(&temporary) {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }

    Err(refused(directory, "has no unused temporary file name"))
}

// `create_new` is `O_CREAT | O_EXCL`, which fails on a link at the name instead
// of opening what it names; `O_NOFOLLOW` says the same at the open itself.
#[cfg(unix)]
fn create_exclusively(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn create_exclusively(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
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

    #[test]
    fn writes_a_new_regular_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let path = dir.path().join("summary.txt");

        write_regular_file_replacing(&path, "summary\n")?;

        assert_eq!(fs::read_to_string(&path)?, "summary\n");
        Ok(())
    }

    // A name the filesystem accepts is long enough to leave no room for the
    // same name plus a temporary suffix.
    #[test]
    fn writes_a_file_near_the_name_limit() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let name = format!("{}.summary.json", "a".repeat(240));
        assert_eq!(name.len(), 253);
        let path = dir.path().join(&name);

        write_regular_file_replacing(&path, "summary\n")?;

        assert_eq!(fs::read_to_string(&path)?, "summary\n");
        Ok(())
    }

    #[test]
    fn replaces_an_existing_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let path = dir.path().join("summary.txt");
        fs::write(&path, "first run\n")?;

        write_regular_file_replacing(&path, "second run\n")?;

        assert_eq!(fs::read_to_string(&path)?, "second run\n");
        Ok(())
    }

    // The reported shape: a checkout commits the companion name as a link to a
    // host file. The entry is replaced and the host file keeps its bytes.
    #[cfg(unix)]
    #[test]
    fn replaces_a_link_instead_of_writing_through_it() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let host_file = dir.path().join("host.txt");
        fs::write(&host_file, "do not overwrite\n")?;
        let path = dir.path().join("summary.txt");
        std::os::unix::fs::symlink(&host_file, &path)?;

        write_regular_file_replacing(&path, "summary\n")?;

        assert_eq!(fs::read_to_string(&host_file)?, "do not overwrite\n");
        assert!(!path.symlink_metadata()?.is_symlink());
        assert_eq!(fs::read_to_string(&path)?, "summary\n");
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

    #[test]
    fn writes_a_file_and_creates_missing_directories() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;

        write_regular_file_replacing_under(
            dir.path(),
            &[".turbo", "preferences", "tui.json"],
            "{}",
        )?;

        assert_eq!(
            fs::read_to_string(dir.path().join(".turbo/preferences/tui.json"))?,
            "{}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_intermediate_directory() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let anchor = dir.path().join("repo");
        fs::create_dir(&anchor)?;
        let outside = dir.path().join("outside");
        fs::create_dir(&outside)?;
        let host_file = outside.join("tui.json");
        fs::write(&host_file, "do not overwrite\n")?;
        std::os::unix::fs::symlink(&outside, anchor.join(".turbo"))?;

        assert!(
            write_regular_file_replacing_under(
                &anchor,
                &[".turbo", "preferences", "tui.json"],
                "{}"
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&host_file)?, "do not overwrite\n");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replaces_a_final_link_under_directories() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::with_prefix("turbo_regular_file")?;
        let anchor = dir.path().join("repo");
        let preferences = anchor.join(".turbo/preferences");
        fs::create_dir_all(&preferences)?;
        let host_file = dir.path().join("host.txt");
        fs::write(&host_file, "do not overwrite\n")?;
        let path = preferences.join("tui.json");
        std::os::unix::fs::symlink(&host_file, &path)?;

        write_regular_file_replacing_under(&anchor, &[".turbo", "preferences", "tui.json"], "{}")?;

        assert_eq!(fs::read_to_string(&host_file)?, "do not overwrite\n");
        assert!(!path.symlink_metadata()?.is_symlink());
        assert_eq!(fs::read_to_string(&path)?, "{}");
        Ok(())
    }
}
