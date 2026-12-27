#[cfg(not(windows))]
use std::os::unix::fs::symlink as symlink_file;
#[cfg(not(windows))]
use std::os::unix::fs::symlink as symlink_dir;
#[cfg(windows)]
use std::os::windows::fs::{symlink_dir, symlink_file};
use std::{
    fmt,
    fs::{File, Metadata, OpenOptions, Permissions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use camino::{Utf8Component, Utf8Components, Utf8Path, Utf8PathBuf};
use fs_err as fs;
use path_clean::PathClean;

use crate::{
    AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf, PathError, RelativeUnixPath,
};

fn clean_utf8_path(path: Utf8PathBuf) -> Utf8PathBuf {
    match Utf8PathBuf::from_path_buf(path.as_std_path().clean()) {
        Ok(cleaned) => cleaned,
        Err(_) => path,
    }
}

/// Models how two paths relate to each other
#[derive(Debug, PartialEq, Eq)]
pub enum PathRelation {
    /// e.g. /a/b vs /a/c
    Divergent,
    /// e.g. /a vs /a/b
    Parent,
    /// e.g. /a/b vs /a
    Child,
}

#[derive(Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct AbsoluteSystemPath(Utf8Path);

impl ToOwned for AbsoluteSystemPath {
    type Owned = AbsoluteSystemPathBuf;

    fn to_owned(&self) -> Self::Owned {
        AbsoluteSystemPathBuf(self.0.to_owned())
    }
}

impl AsRef<AbsoluteSystemPath> for AbsoluteSystemPath {
    fn as_ref(&self) -> &AbsoluteSystemPath {
        self
    }
}

impl fmt::Display for AbsoluteSystemPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.as_str())
    }
}

impl AsRef<Path> for AbsoluteSystemPath {
    fn as_ref(&self) -> &Path {
        self.0.as_std_path()
    }
}

impl AbsoluteSystemPath {
    /// Validates that the path is absolute and creates an `AbsoluteSystemPath`.
    /// Does *not* validate that the path is a system path. See module
    /// documentation for an explanation why.
    ///
    /// # Arguments
    ///
    /// * `value`: The path to convert to an absolute system path
    ///
    /// returns: Result<&AbsoluteSystemPath, PathError>
    ///
    /// # Examples
    ///
    /// ```
    /// use turbopath::AbsoluteSystemPath;
    /// #[cfg(unix)]
    /// {
    ///   assert!(AbsoluteSystemPath::new("/foo/bar").is_ok());
    ///   assert!(AbsoluteSystemPath::new("foo/bar").is_err());
    ///   assert!(AbsoluteSystemPath::new("C:\\foo\\bar").is_err());
    /// }
    ///
    /// #[cfg(windows)]
    /// {
    ///   assert!(AbsoluteSystemPath::new("C:\\foo\\bar").is_ok());
    ///   assert!(AbsoluteSystemPath::new("foo\\bar").is_err());
    ///   assert!(AbsoluteSystemPath::new("/foo/bar").is_err());
    /// }
    /// ```
    pub fn new<P: AsRef<str> + ?Sized>(value: &P) -> Result<&Self, PathError> {
        let path: &Utf8Path = value.as_ref().into();
        Self::from_utf8_path(path)
    }

    /// Converts a standard library `Path` to an `AbsoluteSystemPath`
    /// Errors if `Path` is not valid Unicode or if it's relative.
    pub fn from_std_path(path: &Path) -> Result<&Self, PathError> {
        let path: &Utf8Path = path.try_into()?;
        Self::from_utf8_path(path)
    }

    /// Converts a `Utf8Path` to an `AbsoluteSystemPath`.
    /// Errors if `Utf8Path` is relative.
    fn from_utf8_path(path: &Utf8Path) -> Result<&Self, PathError> {
        if path.is_relative() {
            return Err(PathError::NotAbsolute(path.to_string()));
        }
        Ok(Self::new_unchecked(path))
    }

    pub(crate) fn new_unchecked(path: &Utf8Path) -> &Self {
        unsafe { &*(path as *const Utf8Path as *const Self) }
    }

    pub fn as_path(&self) -> &Utf8Path {
        &self.0
    }

    pub fn as_std_path(&self) -> &Path {
        self.0.as_std_path()
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_str().as_bytes()
    }

    pub fn exists(&self) -> bool {
        self.0.exists()
    }

    pub fn ancestors(&self) -> impl Iterator<Item = &AbsoluteSystemPath> {
        self.0.ancestors().map(Self::new_unchecked)
    }

    pub fn create(&self) -> Result<File, io::Error> {
        File::create(&self.0)
    }

    /// Recursively creates a directory and all of its parent components
    /// if they are missing.
    pub fn create_dir_all(&self) -> Result<(), io::Error> {
        fs::create_dir_all(&self.0)
    }

    /// Creates a directory and sets its permissions. Refuses to follow a
    /// symlink at the destination path.
    pub fn create_dir_all_with_permissions(
        &self,
        permissions: Permissions,
    ) -> Result<(), io::Error> {
        let (create, change_perms) = match fs::symlink_metadata(&self.0) {
            Ok(info) if info.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to use symlink as directory: {self}"),
                ));
            }
            Ok(info) if info.is_dir() && info.permissions() == permissions => {
                // Directory already exists with correct permissions
                (false, false)
            }
            Ok(info) if info.is_dir() => (false, true),
            Ok(_) => {
                // Path exists as a file
                self.remove_file()?;
                (true, true)
            }
            // If this errors then the path doesn't exist and we can create it as expected
            Err(_) => (true, true),
        };
        if create {
            self.create_dir_all()?;
        }
        if change_perms {
            self.set_dir_permissions(permissions)?;
        }

        Ok(())
    }

    /// Like [`Self::create_dir_all_with_permissions`], but resolves every
    /// component below `root` without following symlinks. Use this when
    /// untrusted users can modify entries inside `root`.
    pub fn create_dir_all_with_permissions_under(
        &self,
        root: &AbsoluteSystemPath,
        permissions: Permissions,
    ) -> Result<(), io::Error> {
        if !root.contains(self) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("directory {self} is outside root {root}"),
            ));
        }
        let (create, change_perms) = match fs::symlink_metadata(&self.0) {
            Ok(info) if info.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to use symlink as directory: {self}"),
                ));
            }
            Ok(info) if info.is_dir() && info.permissions() == permissions => (false, false),
            Ok(info) if info.is_dir() => (false, true),
            Ok(_) => {
                self.remove_file()?;
                (true, true)
            }
            Err(_) => (true, true),
        };
        if create {
            // Create the directory without following symlinks below `root`.
            root.create_dir_all()?;
            let relative = root
                .anchor(self)
                .map_err(|error| io::Error::other(error.to_string()))?;
            let mut cursor = root.to_owned();
            for component in relative.components() {
                let piece = component.as_os_str().to_string_lossy();
                if !matches!(component, Utf8Component::Normal(_)) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid directory path: {self}"),
                    ));
                }
                cursor = cursor.join_component(&piece);
                match std::fs::create_dir(cursor.as_std_path()) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                let metadata = std::fs::symlink_metadata(cursor.as_std_path())?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing to use symlink as directory: {cursor}"),
                    ));
                }
            }
        }
        if change_perms {
            self.set_dir_permissions_under(root, permissions)?;
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn open_chain_from_dir(
        start: std::os::fd::RawFd,
        relative: &Path,
        flags: libc::c_int,
    ) -> Result<Option<std::os::fd::OwnedFd>, io::Error> {
        use std::{
            ffi::CString,
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd},
                unix::ffi::OsStrExt,
            },
        };

        let mut current: Option<OwnedFd> = None;
        for component in relative.components() {
            let std::path::Component::Normal(part) = component else {
                if matches!(component, std::path::Component::CurDir) {
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid directory path: {}", relative.display()),
                ));
            };
            let Ok(part) = CString::new(part.as_bytes()) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains a null byte",
                ));
            };
            let parent = current.as_ref().map_or(start, |fd| fd.as_raw_fd());
            // SAFETY: `parent` is an open directory descriptor and `part` is a
            // valid NUL-terminated component.
            let next = unsafe { libc::openat(parent, part.as_ptr(), flags) };
            if next < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `next` is a freshly opened descriptor.
            current = Some(unsafe { OwnedFd::from_raw_fd(next) });
        }
        Ok(current)
    }

    #[cfg(target_os = "macos")]
    fn fchmodat_no_follow(
        dirfd: libc::c_int,
        path: &std::ffi::CStr,
        permissions: Permissions,
    ) -> Result<(), io::Error> {
        use std::os::unix::fs::PermissionsExt;

        let mode = libc::mode_t::try_from(permissions.mode())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid file mode"))?;
        // SAFETY: `dirfd` is `AT_FDCWD` or an open directory descriptor,
        // `path` is NUL-terminated, and the flags are constants.
        let result =
            unsafe { libc::fchmodat(dirfd, path.as_ptr(), mode, libc::AT_SYMLINK_NOFOLLOW) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(target_os = "macos")]
    fn set_dir_permissions(&self, permissions: Permissions) -> Result<(), io::Error> {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, io::FromRawFd},
        };

        let path = CString::new(self.0.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "path contains a null byte")
        })?;
        let open_dir = |flags: libc::c_int| -> Result<File, io::Error> {
            // SAFETY: `path` is valid and flags are constants.
            let fd = unsafe { libc::open(path.as_ptr(), flags) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a freshly opened descriptor owned by this File.
            Ok(unsafe { File::from_raw_fd(fd) })
        };
        match open_dir(libc::O_EXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW) {
            Ok(dir) => return dir.set_permissions(permissions),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            Err(error) => return Err(error),
        }
        match open_dir(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW) {
            Ok(dir) => dir.set_permissions(permissions),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                Self::fchmodat_no_follow(libc::AT_FDCWD, &path, permissions)
            }
            Err(error) => Err(error),
        }
    }

    #[cfg(target_os = "linux")]
    fn set_dir_permissions(&self, permissions: Permissions) -> Result<(), io::Error> {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
        };

        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.0)
        {
            Ok(dir) => return dir.set_permissions(permissions),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            Err(error) => return Err(error),
        }
        let path = CString::new(self.0.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "path contains a null byte")
        })?;
        // SAFETY: `path` is valid and flags are constants.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let result = fs::set_permissions(format!("/proc/self/fd/{fd}"), permissions);
        // SAFETY: `fd` is open and not used afterwards.
        unsafe {
            libc::close(fd);
        }
        result
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn set_dir_permissions_under(
        &self,
        root: &AbsoluteSystemPath,
        permissions: Permissions,
    ) -> Result<(), io::Error> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

        #[cfg(target_os = "linux")]
        let root_dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(root.as_std_path())?;
        #[cfg(target_os = "macos")]
        let root_dir = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_EXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(root.as_std_path())
        {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(root.as_std_path())?,
            Err(error) => return Err(error),
        };
        let relative = root
            .anchor(self)
            .map_err(|error| io::Error::other(error.to_string()))?;

        #[cfg(target_os = "macos")]
        let flags = libc::O_EXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        #[cfg(target_os = "linux")]
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        #[cfg(target_os = "linux")]
        let (fd, fallback) =
            match Self::open_chain_from_dir(root_dir.as_raw_fd(), relative.as_path(), flags) {
                Ok(fd) => (fd, false),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => (
                    Self::open_chain_from_dir(
                        root_dir.as_raw_fd(),
                        relative.as_path(),
                        libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
                    )?,
                    true,
                ),
                Err(error) => return Err(error),
            };
        #[cfg(target_os = "macos")]
        let fd = match Self::open_chain_from_dir(root_dir.as_raw_fd(), relative.as_path(), flags) {
            Ok(fd) => fd,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                match Self::open_chain_from_dir(
                    root_dir.as_raw_fd(),
                    relative.as_path(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
                ) {
                    Ok(fd) => fd,
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                        let relative_path = relative.as_path();
                        let Some(file_name) = relative_path.file_name() else {
                            return self.set_dir_permissions(permissions);
                        };
                        let parent_relative =
                            relative_path.parent().unwrap_or_else(|| Path::new(""));
                        let parent_fd = if parent_relative.as_os_str().is_empty() {
                            None
                        } else {
                            Self::open_chain_from_dir(
                                root_dir.as_raw_fd(),
                                parent_relative,
                                libc::O_EXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW,
                            )?
                        };
                        let parent_fd = parent_fd
                            .as_ref()
                            .map_or(root_dir.as_raw_fd(), |fd| fd.as_raw_fd());
                        let Some(file_name) = file_name.to_str() else {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "path is not valid UTF-8",
                            ));
                        };
                        let name = std::ffi::CString::new(file_name).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidInput, "path contains a null byte")
                        })?;
                        return Self::fchmodat_no_follow(parent_fd, &name, permissions);
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };

        match fd {
            #[cfg(target_os = "linux")]
            Some(fd) if fallback => {
                fs::set_permissions(format!("/proc/self/fd/{}", fd.as_raw_fd()), permissions)
            }
            Some(fd) => File::from(fd).set_permissions(permissions),
            None => self.set_dir_permissions(permissions),
        }
    }

    #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
    fn set_dir_permissions(&self, permissions: Permissions) -> Result<(), io::Error> {
        use std::os::unix::fs::OpenOptionsExt;

        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.0)?;
        dir.set_permissions(permissions)
    }

    #[cfg(not(unix))]
    fn set_dir_permissions(&self, permissions: Permissions) -> Result<(), io::Error> {
        fs::set_permissions(&self.0, permissions)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn set_dir_permissions_under(
        &self,
        _root: &AbsoluteSystemPath,
        permissions: Permissions,
    ) -> Result<(), io::Error> {
        self.set_dir_permissions(permissions)
    }

    /// Creates or truncates a file, then write the
    /// given contents to it
    pub fn create_with_contents<B: AsRef<[u8]>>(&self, contents: B) -> Result<(), io::Error> {
        let mut f = fs::File::create(&self.0)?;
        f.write_all(contents.as_ref())?;
        Ok(())
    }

    /// Creates or truncates a file with owner-only permissions (0o600),
    /// then writes the given contents to it. On Unix, the mode is set
    /// atomically at creation time to avoid a window of permissive access.
    /// If the file already exists, permissions are explicitly tightened.
    /// On Windows, this behaves identically to `create_with_contents`.
    #[cfg(unix)]
    pub fn create_with_contents_secret<B: AsRef<[u8]>>(
        &self,
        contents: B,
    ) -> Result<(), io::Error> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true).mode(0o600);
        let mut f = opts.open(&self.0)?;
        // OpenOptions::mode only applies when the file is newly created.
        // If the file already existed, we must explicitly restrict permissions.
        f.set_permissions(Permissions::from_mode(0o600))?;
        f.write_all(contents.as_ref())?;
        Ok(())
    }

    /// Creates or truncates a file with owner-only permissions (0o600),
    /// then writes the given contents to it. On Unix, the mode is set
    /// atomically at creation time to avoid a window of permissive access.
    /// On Windows, this behaves identically to `create_with_contents`.
    #[cfg(windows)]
    pub fn create_with_contents_secret<B: AsRef<[u8]>>(
        &self,
        contents: B,
    ) -> Result<(), io::Error> {
        self.create_with_contents(contents)
    }

    /// Removes a directory at this path, after removing all its contents. Use
    /// carefully! This function does not follow symbolic links and it will
    /// simply remove the symbolic link itself.
    pub fn remove_dir_all(&self) -> Result<(), io::Error> {
        fs::remove_dir_all(&self.0)
    }

    pub fn rename(&self, other: &Self) -> Result<(), io::Error> {
        fs::rename(&self.0, &other.0)
    }

    pub fn try_exists(&self) -> Result<bool, PathError> {
        // try_exists is an experimental API and not yet in fs_err
        std::fs::exists(&self.0).map_err(|source| crate::PathError::IO {
            operation: "try_exists",
            source,
        })
    }

    pub fn extension(&self) -> Option<&str> {
        self.0.extension()
    }

    /// Intended for joining literals or obviously single-token strings
    pub fn join_component(&self, segment: &str) -> AbsoluteSystemPathBuf {
        debug_assert!(!segment.contains(std::path::MAIN_SEPARATOR));
        AbsoluteSystemPathBuf(clean_utf8_path(self.0.join(segment)))
    }

    /// Intended for joining a path composed of literals
    pub fn join_components(&self, segments: &[&str]) -> AbsoluteSystemPathBuf {
        debug_assert!(
            !segments
                .iter()
                .any(|segment| segment.contains(std::path::MAIN_SEPARATOR))
        );
        AbsoluteSystemPathBuf(clean_utf8_path(
            self.0.join(segments.join(std::path::MAIN_SEPARATOR_STR)),
        ))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn join_unix_path(&self, unix_path: impl AsRef<RelativeUnixPath>) -> AbsoluteSystemPathBuf {
        let tail = unix_path.as_ref().to_system_path_buf();
        AbsoluteSystemPathBuf(match self.0.join(tail).as_std_path().clean().try_into() {
            Ok(path) => path,
            Err(err) => panic!("joined path is absolute and valid utf8: {err:?}"),
        })
    }

    /// Joins a normalized relative Unix path without resolving `.` or `..`.
    /// Use `join_unix_path` unless the caller knows the path is normalized.
    pub fn join_unix_path_unchecked(
        &self,
        unix_path: impl AsRef<RelativeUnixPath>,
    ) -> AbsoluteSystemPathBuf {
        #[cfg(unix)]
        {
            AbsoluteSystemPathBuf(self.0.join(unix_path.as_ref().as_str()))
        }

        #[cfg(windows)]
        {
            let tail = unix_path.as_ref().to_system_path_buf();
            AbsoluteSystemPathBuf(self.0.join(tail))
        }
    }

    /// Note: This does not handle resolutions, so `../` in a path won't
    /// resolve.
    pub fn anchor(&self, path: &AbsoluteSystemPath) -> Result<AnchoredSystemPathBuf, PathError> {
        AnchoredSystemPathBuf::new(self, path)
    }

    pub fn ensure_dir(&self) -> Result<(), io::Error> {
        if let Some(parent) = self.0.parent() {
            fs::create_dir_all(parent)
        } else {
            Ok(())
        }
    }

    pub fn symlink_to_file<P: AsRef<str>>(&self, to: P) -> Result<(), PathError> {
        let target = to.as_ref();
        symlink_file(target, &self.0).map_err(|source| crate::PathError::IO {
            operation: "symlink_to_file",
            source,
        })?;
        Ok(())
    }

    pub fn symlink_to_dir<P: AsRef<str>>(&self, to: P) -> Result<(), PathError> {
        let target = to.as_ref();
        symlink_dir(target, &self.0).map_err(|source| crate::PathError::IO {
            operation: "symlink_to_dir",
            source,
        })?;

        Ok(())
    }

    pub fn resolve(&self, path: &AnchoredSystemPath) -> AbsoluteSystemPathBuf {
        let path = self.0.join(path);
        AbsoluteSystemPathBuf(path)
    }

    /// Lexically cleans a path by doing the following:
    /// 1. Reduce multiple slashes to a single slash.
    /// 2. Eliminate . path name elements (the current directory).
    /// 3. Eliminate .. path name elements (the parent directory) and the non-.
    ///    non-.., element that precedes them.
    /// 4. Eliminate .. elements that begin a rooted path, that is, replace /..
    ///    by / at the beginning of a path.
    /// 5. Leave intact .. elements that begin a non-rooted path.
    pub fn clean(&self) -> Result<AbsoluteSystemPathBuf, PathError> {
        let cleaned_path = self
            .0
            .as_std_path()
            .clean()
            .try_into()
            .map_err(|_| PathError::InvalidUnicode(self.0.as_str().to_owned()))?;

        Ok(AbsoluteSystemPathBuf(cleaned_path))
    }

    /// Canonicalizes a path. Uses `dunce` to avoid UNC paths when possible.
    pub fn to_realpath(&self) -> Result<AbsoluteSystemPathBuf, PathError> {
        let realpath = dunce::canonicalize(&self.0).map_err(|source| crate::PathError::IO {
            operation: "to_realpath",
            source,
        })?;
        Ok(AbsoluteSystemPathBuf(Utf8PathBuf::try_from(realpath)?))
    }

    /// Gets metadata on path.
    /// NOTE: This is *not* lstat. If this is a symlink, it
    /// will return metadata for the target.
    pub fn stat(&self) -> Result<Metadata, PathError> {
        fs::metadata(&self.0).map_err(|source| crate::PathError::IO {
            operation: "stat",
            source,
        })
    }

    /// The equivalent of lstat. Returns the metadata for this file,
    /// even if it is a symlink
    pub fn symlink_metadata(&self) -> Result<Metadata, PathError> {
        fs::symlink_metadata(&self.0).map_err(|source| crate::PathError::IO {
            operation: "symlink_metadata",
            source,
        })
    }

    pub fn read_link(&self) -> Result<Utf8PathBuf, io::Error> {
        self.0.read_link_utf8()
    }

    pub fn remove_file(&self) -> Result<(), io::Error> {
        fs::remove_file(&self.0)
    }

    pub fn remove_dir(&self) -> Result<(), io::Error> {
        fs::remove_dir(&self.0)
    }

    pub fn components(&self) -> Utf8Components<'_> {
        self.0.components()
    }

    pub fn collapse(&self) -> AbsoluteSystemPathBuf {
        let mut stack = vec![];
        for segment in self.0.components() {
            match segment {
                // skip over prefix/root dir
                // we can ignore this
                Utf8Component::CurDir => {
                    continue;
                }
                Utf8Component::ParentDir => {
                    // should error if there's nothing popped
                    stack.pop();
                }
                c => stack.push(c),
            }
        }
        debug_assert!(
            matches!(
                stack.first(),
                Some(Utf8Component::RootDir) | Some(Utf8Component::Prefix(_))
            ),
            "expected absolute path to start with root/prefix"
        );

        match AbsoluteSystemPathBuf::new(stack.into_iter().collect::<Utf8PathBuf>()) {
            Ok(path) => path,
            Err(err) => panic!("collapsed path should be absolute: {err:?}"),
        }
    }

    // TODO: consider consolidating with `relation_to_path` below
    pub fn contains(&self, other: &Self) -> bool {
        // On windows, trying to get a relative path between files on different volumes
        // is an error. We don't care about the error, it's good enough for us to say
        // that one path doesn't contain the other if they're on different volumes.
        #[cfg(windows)]
        if self.components().next() != other.components().next() {
            return false;
        }
        let this = self.collapse();
        let other = other.collapse();
        let rel = AnchoredSystemPathBuf::relative_path_between(&this, &other);
        rel.components().next() != Some(Utf8Component::ParentDir)
    }

    /// relation_to_path does a lexical comparison of path components to
    /// determine how this path relates to the given path. In the event that
    /// the paths are the same, we return `Parent`, much the way that `contains`
    /// would return `true`.
    pub fn relation_to_path(&self, other: &Self) -> PathRelation {
        let mut self_components = self.components();
        let mut other_components = other.components();
        loop {
            match (self_components.next(), other_components.next()) {
                // Non-matching component, the paths diverge
                (Some(self_component), Some(other_component))
                    if self_component != other_component =>
                {
                    return PathRelation::Divergent;
                }
                // A matching component, continue iterating
                (Some(_), Some(_)) => {}
                // We've reached the end of a possible parent without hitting a
                // non-matching component. Return Parent.
                (None, _) => return PathRelation::Parent,
                // We've hit the end of the other path without hitting the
                // end of this path. Since we haven't hit a non-matching component,
                // our path must be a child
                (_, None) => return PathRelation::Child,
            }
        }
    }

    pub fn parent(&self) -> Option<&AbsoluteSystemPath> {
        self.0.parent().map(Self::new_unchecked)
    }

    pub fn file_name(&self) -> Option<&str> {
        self.0.file_name()
    }

    /// Opens file and sets the `FILE_FLAG_SEQUENTIAL_SCAN` flag on Windows to
    /// help with performance
    pub fn open(&self) -> Result<File, io::Error> {
        let mut options = OpenOptions::new();
        options.read(true);

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            use crate::FILE_FLAG_SEQUENTIAL_SCAN;

            options.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
        }

        options.open(&self.0)
    }

    pub fn open_with_options(&self, open_options: OpenOptions) -> Result<File, io::Error> {
        open_options.open(&self.0)
    }

    pub fn read(&self) -> Result<Vec<u8>, io::Error> {
        std::fs::read(self.as_path())
    }

    pub fn read_to_string(&self) -> Result<String, io::Error> {
        fs::read_to_string(&self.0)
    }

    /// Attempts to read a file returning None if the file does not exist
    /// For all other scenarios passes through the `read_to_string` results.
    pub fn read_existing_to_string(&self) -> Result<Option<String>, io::Error> {
        fs::read_to_string(&self.0).map(Some).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(e)
            }
        })
    }

    /// [`Self::read`] for a file a checkout places at this path: refuses
    /// anything that is not a regular file and anything over `limit` bytes.
    pub fn read_bounded(&self, limit: u64) -> Result<Vec<u8>, io::Error> {
        crate::read_regular_file_bounded_bytes(&self.0, limit)
    }

    /// [`Self::read_to_string`] for a file a checkout places at this path:
    /// refuses anything that is not a regular file and anything over `limit`
    /// bytes.
    pub fn read_to_string_bounded(&self, limit: u64) -> Result<String, io::Error> {
        crate::read_regular_file_bounded(&self.0, limit)
    }

    /// [`Self::read_existing_to_string`] for a file a checkout places at this
    /// path: a missing file is `None`, anything that is not a regular file or
    /// is over `limit` bytes is an error.
    pub fn read_existing_to_string_bounded(&self, limit: u64) -> Result<Option<String>, io::Error> {
        crate::read_regular_file_bounded(&self.0, limit)
            .map(Some)
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(e)
                }
            })
    }

    #[cfg(unix)]
    pub fn set_mode(&self, mode: u32) -> Result<(), io::Error> {
        use std::os::unix::fs::PermissionsExt;

        let permissions = Permissions::from_mode(mode);
        fs::set_permissions(&self.0, permissions)?;

        Ok(())
    }

    /// Checks if this path is the direct parent of the given path.
    ///
    /// Returns `true` if this path is the immediate parent directory
    /// of `possible_child`, `false` otherwise.
    ///
    /// # Examples
    ///
    /// ```
    /// # use turbopath::AbsoluteSystemPath;
    /// # use std::path::Path;
    /// # #[cfg(unix)]
    /// # {
    /// let parent = AbsoluteSystemPath::new("/foo/bar").unwrap();
    /// let child = AbsoluteSystemPath::new("/foo/bar/baz").unwrap();
    /// let grandchild = AbsoluteSystemPath::new("/foo/bar/baz/qux").unwrap();
    /// let sibling = AbsoluteSystemPath::new("/foo/qux").unwrap();
    ///
    /// assert!(parent.is_parent(&child));
    /// assert!(!parent.is_parent(&grandchild)); // Not direct parent
    /// assert!(!parent.is_parent(&sibling));
    /// assert!(!parent.is_parent(&parent)); // Not parent of itself
    /// # }
    /// ```
    pub fn is_parent(&self, possible_child: &AbsoluteSystemPath) -> bool {
        let Some(parent) = possible_child.parent() else {
            return false;
        };
        parent == self
    }
}

impl PartialEq<AbsoluteSystemPath> for Path {
    fn eq(&self, other: &AbsoluteSystemPath) -> bool {
        Utf8Path::from_path(self)
            .map(|path| &other.0 == path)
            .unwrap_or(false)
    }
}

impl PartialEq<AbsoluteSystemPath> for PathBuf {
    fn eq(&self, other: &AbsoluteSystemPath) -> bool {
        self.as_path().eq(other)
    }
}

impl PartialEq<&AbsoluteSystemPath> for Path {
    fn eq(&self, other: &&AbsoluteSystemPath) -> bool {
        Utf8Path::from_path(self)
            .map(|path| &other.0 == path)
            .unwrap_or(false)
    }
}

impl PartialEq<&AbsoluteSystemPath> for PathBuf {
    fn eq(&self, other: &&AbsoluteSystemPath) -> bool {
        self.as_path().eq(other)
    }
}

impl<'a> TryFrom<&'a Path> for &'a AbsoluteSystemPath {
    type Error = PathError;

    fn try_from(value: &'a Path) -> Result<Self, Self::Error> {
        AbsoluteSystemPath::from_std_path(value)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use test_case::test_case;

    use super::*;

    #[test]
    fn test_create_absolute_path() -> Result<()> {
        #[cfg(unix)]
        {
            let absolute_path = AbsoluteSystemPath::new("/foo/bar")?;
            assert_eq!(absolute_path.to_string(), "/foo/bar");
        }

        #[cfg(windows)]
        {
            let absolute_path = AbsoluteSystemPath::new(r"C:\foo\bar")?;
            assert_eq!(absolute_path.to_string(), r"C:\foo\bar");
        }

        Ok(())
    }

    #[test]
    fn test_resolve_empty() {
        let root = AbsoluteSystemPathBuf::cwd().unwrap();
        let empty = AnchoredSystemPathBuf::try_from("").unwrap();
        let result = root.resolve(&empty);
        assert_eq!(result, root);
    }

    #[test_case(&["foo", "bar"], &["foo", "bar"] ; "no collapse")]
    #[test_case(&["foo", "..", "bar"], &["bar"] ; "parent traversal")]
    #[test_case(&["foo", ".", "bar"], &["foo", "bar"] ; "current dir")]
    #[test_case(&["foo", "bar", "..", "bar"], &["foo", "bar"] ; "re-entry")]
    fn test_collapse(input: &[&str], expected: &[&str]) {
        let root = if cfg!(windows) { "C:\\" } else { "/" };

        let path = AbsoluteSystemPathBuf::new(root)
            .unwrap()
            .join_components(input);

        let expected = AbsoluteSystemPathBuf::new(root)
            .unwrap()
            .join_components(expected);

        assert_eq!(path.collapse(), expected);
    }

    #[test_case(&["elsewhere"], false ; "no shared prefix")]
    #[test_case(&["some", "sibling"], false ; "sibling")]
    #[test_case(&["some", "path"], true ; "reflexive")]
    #[test_case(&["some", "path", "..", "path", "inside", "parent"], true ; "re-enters base")]
    #[test_case(&["some", "path", "inside", "..", "inside", "parent"], true ; "re-enters child")]
    #[test_case(&["some", "path", "inside", "..", "..", "outside", "parent"], false ; "exits base")]
    #[test_case(&["some", "path2"], false ; "lexical prefix match")]
    fn test_contains(other: &[&str], expected: bool) {
        let root_token = match cfg!(windows) {
            true => "C:\\",
            false => "/",
        };

        let base = AbsoluteSystemPathBuf::new(
            [root_token, "some", "path"].join(std::path::MAIN_SEPARATOR_STR),
        )
        .unwrap();
        let other = AbsoluteSystemPathBuf::new(
            std::iter::once(root_token)
                .chain(other.iter().copied())
                .collect::<Vec<_>>()
                .join(std::path::MAIN_SEPARATOR_STR),
        )
        .unwrap();

        assert_eq!(base.contains(&other), expected);
    }

    #[test]
    fn test_read_non_existing_to_string() -> Result<()> {
        let test_dir = tempfile::TempDir::with_prefix("read-existing")?;
        let test_path = test_dir.path().join("foo");
        let path = AbsoluteSystemPathBuf::new(test_path.to_str().unwrap())?;
        assert_eq!(path.read_existing_to_string()?, None);
        Ok(())
    }

    #[test]
    fn test_read_existing_to_string() -> Result<()> {
        let test_dir = tempfile::TempDir::with_prefix("read-existing")?;
        let test_path = test_dir.path().join("foo");
        let path = AbsoluteSystemPathBuf::new(test_path.to_str().unwrap())?;
        path.create_with_contents("hi there!")?;
        assert_eq!(
            path.read_existing_to_string()?.as_deref(),
            Some("hi there!")
        );
        Ok(())
    }

    // Constructing a windows permissions struct is only possible by calling
    // fs::metadata so we only run these tests on unix.
    #[cfg(unix)]
    mod unix {
        use std::os::unix::fs::PermissionsExt;

        use test_case::test_case;

        use super::*;
        const PERMISSION_MASK: u32 = 0o777;

        #[test_case(false, None, Permissions::from_mode(0o777) ; "dir doesn't exist")]
        #[test_case(false, Some(Permissions::from_mode(0o666)), Permissions::from_mode(0o755) ; "path exists as file")]
        #[test_case(true, Some(Permissions::from_mode(0o755)), Permissions::from_mode(0o655) ; "dir exists with incorrect mode")]
        #[test_case(false, Some(Permissions::from_mode(0o755)), Permissions::from_mode(0o755) ; "dir exists with correct mode")]
        fn test_mkdir_all_with_perms(
            is_dir: bool,
            mode: Option<Permissions>,
            expected: Permissions,
        ) -> Result<()> {
            let test_dir = tempfile::TempDir::with_prefix("mkdir-all")?;

            let test_path = test_dir.path().join("foo");

            if let Some(perm) = mode {
                if is_dir {
                    fs::create_dir(&test_path)?;
                } else {
                    fs::File::create(&test_path)?;
                }
                fs::set_permissions(&test_path, perm)?;
            }

            let path = AbsoluteSystemPathBuf::new(test_path.to_str().unwrap())?;
            path.create_dir_all_with_permissions(expected.clone())?;

            let actual = fs::metadata(path.as_path())?;

            assert!(actual.is_dir());

            assert_eq!(
                actual.permissions().mode() & PERMISSION_MASK,
                expected.mode()
            );

            Ok(())
        }

        #[test]
        fn create_dir_all_with_permissions_rejects_symlink() -> Result<()> {
            let test_dir = tempfile::TempDir::with_prefix("mkdir-all-symlink")?;
            let target = test_dir.path().join("target");
            fs::create_dir(&target)?;
            fs::set_permissions(&target, Permissions::from_mode(0o700))?;
            let link = test_dir.path().join("link");
            std::os::unix::fs::symlink(&target, &link)?;

            let path = AbsoluteSystemPathBuf::new(link.to_str().unwrap())?;
            let error = path
                .create_dir_all_with_permissions(Permissions::from_mode(0o755))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(
                fs::metadata(&target)?.permissions().mode() & PERMISSION_MASK,
                0o700
            );
            assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
            Ok(())
        }

        #[test]
        fn create_dir_all_with_permissions_repairs_unreadable_directory() -> Result<()> {
            let test_dir = tempfile::TempDir::with_prefix("mkdir-all-unreadable")?;
            let target = test_dir.path().join("out");
            fs::create_dir(&target)?;
            fs::set_permissions(&target, Permissions::from_mode(0o300))?;

            let path = AbsoluteSystemPathBuf::new(target.to_str().unwrap())?;
            path.create_dir_all_with_permissions(Permissions::from_mode(0o755))?;
            assert_eq!(
                fs::metadata(&target)?.permissions().mode() & PERMISSION_MASK,
                0o755
            );
            Ok(())
        }

        #[test]
        fn create_dir_all_with_permissions_repairs_unsearchable_directory() -> Result<()> {
            let test_dir = tempfile::TempDir::with_prefix("mkdir-all-unsearchable")?;
            let target = test_dir.path().join("out");
            fs::create_dir(&target)?;
            fs::set_permissions(&target, Permissions::from_mode(0o600))?;

            let path = AbsoluteSystemPathBuf::new(target.to_str().unwrap())?;
            path.create_dir_all_with_permissions(Permissions::from_mode(0o755))?;
            assert_eq!(
                fs::metadata(&target)?.permissions().mode() & PERMISSION_MASK,
                0o755
            );
            Ok(())
        }

        #[test]
        fn create_dir_all_with_permissions_under_repairs_unsearchable_directory() -> Result<()> {
            let test_dir = tempfile::TempDir::with_prefix("mkdir-all-under-unsearchable")?;
            let root = AbsoluteSystemPathBuf::new(test_dir.path().to_str().unwrap())?;
            let target = test_dir.path().join("out");
            fs::create_dir(&target)?;
            fs::set_permissions(&target, Permissions::from_mode(0o600))?;

            let path = AbsoluteSystemPathBuf::new(target.to_str().unwrap())?;
            path.create_dir_all_with_permissions_under(&root, Permissions::from_mode(0o755))?;
            assert_eq!(
                fs::metadata(&target)?.permissions().mode() & PERMISSION_MASK,
                0o755
            );
            Ok(())
        }

        #[test]
        fn create_dir_all_with_permissions_repairs_directories_without_read_or_search() -> Result<()>
        {
            for mode in [0o000, 0o200] {
                let test_dir = tempfile::TempDir::with_prefix("mkdir-all-inaccessible")?;
                let root = AbsoluteSystemPathBuf::new(test_dir.path().to_str().unwrap())?;
                let standalone = test_dir.path().join("standalone");
                let rooted = test_dir.path().join("rooted");
                fs::create_dir(&standalone)?;
                fs::create_dir(&rooted)?;
                fs::set_permissions(&standalone, Permissions::from_mode(mode))?;
                fs::set_permissions(&rooted, Permissions::from_mode(mode))?;

                AbsoluteSystemPathBuf::new(standalone.to_str().unwrap())?
                    .create_dir_all_with_permissions(Permissions::from_mode(0o755))?;
                AbsoluteSystemPathBuf::new(rooted.to_str().unwrap())?
                    .create_dir_all_with_permissions_under(&root, Permissions::from_mode(0o755))?;
                assert_eq!(
                    fs::metadata(&standalone)?.permissions().mode() & PERMISSION_MASK,
                    0o755
                );
                assert_eq!(
                    fs::metadata(&rooted)?.permissions().mode() & PERMISSION_MASK,
                    0o755
                );
            }
            Ok(())
        }

        #[test]
        fn create_dir_all_with_permissions_under_supports_write_and_search_root() -> Result<()> {
            let test_dir = tempfile::TempDir::with_prefix("mkdir-all-under-write-search")?;
            let root = AbsoluteSystemPathBuf::new(test_dir.path().to_str().unwrap())?;
            let target = root.join_components(&["apps", "web"]);
            fs::set_permissions(test_dir.path(), Permissions::from_mode(0o300))?;

            let result =
                target.create_dir_all_with_permissions_under(&root, Permissions::from_mode(0o755));
            let restore = fs::set_permissions(test_dir.path(), Permissions::from_mode(0o700));
            restore?;
            result?;
            assert_eq!(
                fs::metadata(target.as_std_path())?.permissions().mode() & PERMISSION_MASK,
                0o755
            );
            Ok(())
        }

        #[test]
        fn test_create_with_contents_secret_sets_owner_only_permissions() -> Result<()> {
            let test_dir = tempfile::TempDir::with_prefix("secret-file")?;
            let test_path = test_dir.path().join("secret.json");
            let path = AbsoluteSystemPathBuf::new(test_path.to_str().unwrap())?;

            path.create_with_contents_secret(r#"{"token":"secret"}"#)?;

            let metadata = fs::metadata(path.as_path())?;
            let mode = metadata.permissions().mode() & PERMISSION_MASK;
            assert_eq!(mode, 0o600, "secret file should be owner-only (0o600)");

            let contents = path.read_to_string()?;
            assert_eq!(contents, r#"{"token":"secret"}"#);

            Ok(())
        }

        #[test]
        fn test_create_with_contents_secret_overwrites_permissive_file() -> Result<()> {
            let test_dir = tempfile::TempDir::with_prefix("secret-overwrite")?;
            let test_path = test_dir.path().join("secret.json");
            let path = AbsoluteSystemPathBuf::new(test_path.to_str().unwrap())?;

            // Create a file with world-readable permissions first
            path.create_with_contents("old contents")?;
            path.set_mode(0o644)?;

            // Overwrite with secret contents
            path.create_with_contents_secret(r#"{"token":"new_secret"}"#)?;

            let metadata = fs::metadata(path.as_path())?;
            let mode = metadata.permissions().mode() & PERMISSION_MASK;
            assert_eq!(
                mode, 0o600,
                "overwritten file should have restricted permissions"
            );

            let contents = path.read_to_string()?;
            assert_eq!(contents, r#"{"token":"new_secret"}"#);

            Ok(())
        }
    }

    #[test_case(&["a", "b"], &["a", "b"], PathRelation::Parent ; "equal paths return parent")]
    #[test_case(&["a"], &["a", "b"], PathRelation::Parent ; "a is a parent of a/b")]
    #[test_case(&["a", "b"], &["a"], PathRelation::Child ; "a/b is a child of a")]
    #[test_case(&["a", "b"], &["a", "c"], PathRelation::Divergent ; "a/b and a/c are divergent")]
    fn test_path_relation(
        abs_path_components: &[&str],
        other_components: &[&str],
        expected: PathRelation,
    ) {
        #[cfg(windows)]
        let root = "C:\\";
        #[cfg(not(windows))]
        let root = "/";

        let abs_path = AbsoluteSystemPathBuf::try_from(root)
            .unwrap()
            .join_components(abs_path_components);
        let other_path = AbsoluteSystemPathBuf::try_from(root)
            .unwrap()
            .join_components(other_components);

        let relation = abs_path.relation_to_path(&other_path);
        assert_eq!(relation, expected);
    }

    #[test_case(&["foo", "bar"], &["foo", "bar", "baz"], true ; "parent is direct parent of child")]
    #[test_case(&["foo"], &["foo", "bar"], true ; "root parent is direct parent")]
    #[test_case(&["foo", "bar"], &["foo", "bar", "baz", "qux"], false ; "not direct parent of grandchild")]
    #[test_case(&["foo", "bar"], &["foo", "baz"], false ; "not parent of sibling")]
    #[test_case(&["foo", "bar"], &["foo"], false ; "child is not parent of parent")]
    #[test_case(&["foo", "bar"], &["foo", "bar"], false ; "path is not parent of itself")]
    #[test_case(&[], &["foo"], true ; "root is parent of top-level dir")]
    #[test_case(&["foo", "bar"], &["completely", "different"], false ; "unrelated paths")]
    fn test_is_parent(parent_components: &[&str], child_components: &[&str], expected: bool) {
        let root = if cfg!(windows) { "C:\\" } else { "/" };

        let parent_path = AbsoluteSystemPathBuf::try_from(root)
            .unwrap()
            .join_components(parent_components);
        let child_path = AbsoluteSystemPathBuf::try_from(root)
            .unwrap()
            .join_components(child_components);

        assert_eq!(parent_path.is_parent(&child_path), expected);
    }
}
