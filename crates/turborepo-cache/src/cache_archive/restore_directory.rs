use std::{backtrace::Backtrace, io};
#[cfg(unix)]
use std::{
    cell::RefCell,
    ffi::CString,
    os::unix::io::{AsRawFd, FromRawFd},
    rc::Rc,
};
#[cfg(not(any(unix, windows)))]
use std::{collections::HashSet, ffi::OsString};
#[cfg(any(unix, windows))]
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
};
#[cfg(windows)]
use std::{
    fs::OpenOptions,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
};

#[cfg(not(any(unix, windows)))]
use camino::Utf8Component;
#[cfg(any(unix, windows))]
use camino::Utf8Path;
use tar::Entry;
#[cfg(not(any(unix, windows)))]
use tracing::debug;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
};

use super::Error;

/// Cache artifacts must never modify Git metadata, including nested
/// repositories and case variants on case-insensitive filesystems.
pub(crate) fn validate_restore_path(path: &AnchoredSystemPath) -> Result<(), Error> {
    if path
        .components()
        .any(|component| turbopath::is_git_metadata_component(component.as_str()))
    {
        return Err(Error::GitMetadataWrite(
            path.to_string(),
            Backtrace::capture(),
        ));
    }
    Ok(())
}

pub(crate) fn restore_directory(
    dir_cache: &mut CachedDirTree,
    anchor: &AbsoluteSystemPath,
    entry: &Entry<impl io::Read>,
) -> Result<AnchoredSystemPathBuf, Error> {
    let processed_name =
        AnchoredSystemPathBuf::from_system_path(&entry.path().map_err(|source| {
            crate::cache_archive::Error::IO {
                operation: "restore_directory",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            }
        })?)?;

    dir_cache.safe_mkdir_all(
        anchor,
        &processed_name,
        entry
            .header()
            .mode()
            .map_err(|source| crate::cache_archive::Error::IO {
                operation: "restore_directory",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?,
    )?;

    Ok(processed_name)
}

#[cfg(any(unix, windows))]
struct RestoredSymlink {
    // Where the raw target resolved as of this entry, used to place entries
    // written through the link.
    target: AnchoredSystemPathBuf,
    // The target exactly as written. Restoring it verbatim means the kernel,
    // not this restore, decides where the link points once every entry has
    // landed.
    raw: String,
}

pub(crate) struct CachedDirTree {
    // Every supported platform derives restoration from a locked root directory.
    #[cfg(unix)]
    root: Rc<File>,
    #[cfg(windows)]
    root: File,
    #[cfg(windows)]
    root_path: AbsoluteSystemPathBuf,
    // Directories opened for the most recent restore path, outermost first.
    // Archives list entries in walk order, so consecutive entries share most
    // of their parents. Reusing the already-opened descriptors avoids
    // re-walking every component from the root per entry. Each descriptor was
    // opened beneath its parent without following symlinks, exactly as a
    // fresh walk would; the chain is cleared whenever this restore changes
    // which symlinks it has created, since that can retarget a cached path.
    #[cfg(unix)]
    open_chain: RefCell<Vec<(String, Rc<File>)>>,
    // Keys are physical, root-relative locations. This preserves
    // archive-created internal symlinks without following their mutable paths.
    #[cfg(any(unix, windows))]
    restored_symlinks: HashMap<AnchoredSystemPathBuf, RestoredSymlink>,
    #[cfg(not(any(unix, windows)))]
    anchor_at_depth: Vec<AbsoluteSystemPathBuf>,
    #[cfg(not(any(unix, windows)))]
    prefix: Vec<OsString>,
    #[cfg(not(any(unix, windows)))]
    restored_symlinks: HashSet<AnchoredSystemPathBuf>,
}

impl CachedDirTree {
    pub(crate) fn new(initial_anchor: AbsoluteSystemPathBuf) -> Result<Self, Error> {
        #[cfg(unix)]
        {
            let root = open_restore_root(&initial_anchor).map_err(|source| {
                crate::cache_archive::Error::IO {
                    operation: "new",
                    source,
                    backtrace: std::backtrace::Backtrace::capture(),
                }
            })?;
            Ok(Self {
                root: Rc::new(root),
                open_chain: RefCell::new(Vec::new()),
                restored_symlinks: HashMap::new(),
            })
        }

        #[cfg(windows)]
        {
            let root = open_windows_restore_root(&initial_anchor).map_err(|source| Error::IO {
                operation: "restore_root",
                source,
                backtrace: Backtrace::capture(),
            })?;
            Ok(Self {
                root,
                root_path: initial_anchor,
                restored_symlinks: HashMap::new(),
            })
        }

        #[cfg(not(any(unix, windows)))]
        {
            Ok(Self {
                anchor_at_depth: vec![initial_anchor],
                prefix: vec![],
                restored_symlinks: HashSet::new(),
            })
        }
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn record_symlink(
        &mut self,
        path: AnchoredSystemPathBuf,
        logical_target: AnchoredSystemPathBuf,
        raw_target: &str,
    ) -> Result<AnchoredSystemPathBuf, Error> {
        let physical_path = self.physical_entry_path(&path)?;
        let physical_target = if Utf8Path::new(raw_target).is_absolute() {
            self.resolve_restored_symlinks(&logical_target)?
        } else {
            // Parent components are resolved through the restored symlinks
            // rather than removed lexically, because a symlink makes `..`
            // cancel the link's parent instead of its own name.
            let raw_target = AnchoredSystemPath::new(raw_target)?;
            let parent = physical_path
                .parent()
                .unwrap_or_else(|| AnchoredSystemPath::empty());
            self.resolve_restored_symlinks(&parent.to_owned().join(raw_target))?
        };

        self.restored_symlinks.insert(
            physical_path,
            RestoredSymlink {
                target: physical_target.clone(),
                raw: raw_target.to_owned(),
            },
        );
        // The symlink about to be written may replace a directory held open
        // in the chain.
        #[cfg(unix)]
        self.open_chain.get_mut().clear();
        Ok(physical_target)
    }

    #[cfg(not(any(unix, windows)))]
    pub fn record_symlink(
        &mut self,
        path: AnchoredSystemPathBuf,
        logical_target: AnchoredSystemPathBuf,
        _raw_target: &str,
    ) -> Result<AnchoredSystemPathBuf, Error> {
        self.restored_symlinks.insert(path);
        Ok(logical_target)
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn forget_symlink(&mut self, path: &AnchoredSystemPath) -> Result<(), Error> {
        let physical_path = self.physical_entry_path(path)?;
        #[cfg_attr(windows, allow(unused_variables))]
        let removed = self.restored_symlinks.remove(&physical_path).is_some();
        // Paths beneath the forgotten symlink no longer expand through it.
        #[cfg(unix)]
        if removed {
            self.open_chain.get_mut().clear();
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn symlink_target_is_dir(&self, _target: &AnchoredSystemPath) -> bool {
        false
    }

    #[cfg(windows)]
    pub(crate) fn symlink_target_is_dir(&self, target: &AnchoredSystemPath) -> bool {
        self.root_path.resolve(target).as_path().is_dir()
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn safe_mkdir_all(
        &mut self,
        _anchor: &AbsoluteSystemPath,
        processed_name: &AnchoredSystemPath,
        mode: u32,
    ) -> Result<(), Error> {
        validate_restore_path(processed_name)?;
        let expanded = self.resolve_restored_symlinks(processed_name)?;
        validate_restore_path(&expanded)?;
        self.open_or_create_directory(&expanded, mode)?;
        Ok(())
    }

    /// Opens and retains the destination's parent directory so a later path
    /// swap cannot redirect the final filesystem operation.
    #[cfg(any(unix, windows))]
    pub(crate) fn destination(
        &self,
        processed_name: &AnchoredSystemPath,
    ) -> Result<RestoreDestination, Error> {
        validate_restore_path(processed_name)?;
        let file_name = processed_name
            .as_path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                Error::InvalidFilePath(processed_name.to_string(), Backtrace::capture())
            })?;
        let expanded_parent = match processed_name.parent() {
            Some(parent) => self.resolve_restored_symlinks(parent)?,
            None => AnchoredSystemPathBuf::default(),
        };
        validate_restore_path(&expanded_parent)?;
        #[cfg(unix)]
        {
            let directory = self.open_or_create_directory(&expanded_parent, 0o755)?;
            Ok(RestoreDestination {
                directory,
                file_name: path_component_cstring(file_name).map_err(|source| {
                    crate::cache_archive::Error::IO {
                        operation: "destination",
                        source,
                        backtrace: std::backtrace::Backtrace::capture(),
                    }
                })?,
            })
        }

        #[cfg(windows)]
        {
            let parent = self.open_or_create_directory(&expanded_parent, 0o755)?;
            Ok(RestoreDestination {
                _locks: parent.handles,
                parent_path: parent.path,
                file_name: file_name.to_owned(),
            })
        }
    }

    #[cfg(any(unix, windows))]
    fn physical_entry_path(
        &self,
        path: &AnchoredSystemPath,
    ) -> Result<AnchoredSystemPathBuf, Error> {
        let file_name = path
            .as_path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::InvalidFilePath(path.to_string(), Backtrace::capture()))?;
        let mut physical_path = match path.parent() {
            Some(parent) => self.resolve_restored_symlinks(parent)?,
            None => AnchoredSystemPathBuf::default(),
        };
        physical_path.push(file_name);
        validate_restore_path(&physical_path)?;
        Ok(physical_path)
    }

    #[cfg(any(unix, windows))]
    fn resolve_restored_symlinks(
        &self,
        path: &AnchoredSystemPath,
    ) -> Result<AnchoredSystemPathBuf, Error> {
        let mut pending: VecDeque<String> = path
            .components()
            .map(|component| component.as_str().to_owned())
            .collect();
        let mut expanded = AnchoredSystemPathBuf::default();
        let mut expansions = 0;

        while let Some(component) = pending.pop_front() {
            match component.as_str() {
                "." => continue,
                // The kernel resolves `..` against the directory it reached, so
                // it is applied to the expanded path, not the written one.
                ".." => {
                    expanded = expanded
                        .parent()
                        .ok_or_else(|| {
                            Error::LinkOutsideOfDirectory(path.to_string(), Backtrace::capture())
                        })?
                        .to_owned();
                    continue;
                }
                _ => {}
            }

            expanded.push(component.as_str());
            let Some(link) = self.restored_symlinks.get(&expanded) else {
                continue;
            };

            expansions += 1;
            if expansions > 64 {
                return Err(Error::CycleDetected(Backtrace::capture()));
            }

            let suffix = std::mem::take(&mut pending);
            pending.extend(
                link.target
                    .components()
                    .map(|component| component.as_str().to_owned()),
            );
            pending.extend(suffix);
            expanded = AnchoredSystemPathBuf::default();
        }

        Ok(expanded)
    }

    /// Resolves every link this restore wrote against the finished tree. A
    /// later entry can replace a directory that an earlier link's target
    /// climbed through, which retargets that accepted link, so only the
    /// complete link graph says where each link really points. A link that
    /// leaves the anchor is removed rather than left behind for the next
    /// reader to follow.
    #[cfg(any(unix, windows))]
    pub(crate) fn validate_restored_symlinks(
        &self,
        anchor: &AbsoluteSystemPath,
    ) -> Result<(), Error> {
        let real_anchor = anchor.to_realpath()?;
        let mut failure = None;

        for (path, link) in &self.restored_symlinks {
            let inside = if Utf8Path::new(&link.raw).is_absolute() {
                let target = AbsoluteSystemPath::new(&link.raw)?;
                match realpath_existing_prefix(target)? {
                    Some(real_target) => real_target.starts_with(&real_anchor),
                    None => true,
                }
            } else {
                let target = AnchoredSystemPath::new(&link.raw)?;
                let parent = path.parent().unwrap_or_else(|| AnchoredSystemPath::empty());
                self.resolve_restored_symlinks(&parent.to_owned().join(target))
                    .is_ok()
            };

            if !inside {
                remove_restored_symlink(anchor, path);
                failure.get_or_insert_with(|| {
                    Error::LinkOutsideOfDirectory(link.raw.clone(), Backtrace::capture())
                });
            }
        }

        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    #[cfg(unix)]
    fn open_or_create_directory(
        &self,
        path: &AnchoredSystemPath,
        mode: u32,
    ) -> Result<Rc<File>, Error> {
        let mut chain = self.open_chain.borrow_mut();
        let mut directory = self.root.clone();
        for (depth, component) in path.components().enumerate() {
            let component = component.as_str();
            if let Some((name, cached)) = chain.get(depth)
                && name == component
            {
                directory = cached.clone();
                continue;
            }
            chain.truncate(depth);
            directory = Rc::new(
                open_or_create_directory_at(directory.as_raw_fd(), component, mode & 0o777)
                    .map_err(|source| crate::cache_archive::Error::IO {
                        operation: "open_or_create_directory",
                        source,
                        backtrace: std::backtrace::Backtrace::capture(),
                    })?,
            );
            chain.push((component.to_owned(), directory.clone()));
        }
        Ok(directory)
    }

    #[cfg(windows)]
    fn open_or_create_directory(
        &self,
        path: &AnchoredSystemPath,
        _mode: u32,
    ) -> Result<WindowsDirectory, Error> {
        let mut current_path = self.root_path.clone();
        let mut handles = vec![self.root.try_clone().map_err(|source| Error::IO {
            operation: "open_or_create_directory",
            source,
            backtrace: Backtrace::capture(),
        })?];
        for component in path.components() {
            current_path = current_path.join_component(component.as_str());
            handles.push(
                open_or_create_windows_directory(&current_path).map_err(|source| Error::IO {
                    operation: "open_or_create_directory",
                    source,
                    backtrace: Backtrace::capture(),
                })?,
            );
        }
        Ok(WindowsDirectory {
            handles,
            path: current_path,
        })
    }

    #[cfg(not(any(unix, windows)))]
    fn remove_symlink(path: &AbsoluteSystemPath) -> Result<(), Error> {
        // On Windows, directory symlinks require remove_dir rather than
        // remove_file. Try remove_file first; fall back to remove_dir.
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

    #[cfg(not(any(unix, windows)))]
    fn get_starting_point(&mut self, path: &AnchoredSystemPath) -> (AbsoluteSystemPathBuf, usize) {
        let mut i = 0;
        for (idx, (path_component, prefix_component)) in
            path.components().zip(self.prefix.iter()).enumerate()
        {
            i = idx;
            if path_component.as_os_str() != prefix_component.as_os_str() {
                break;
            }
        }
        let anchor = self.anchor_at_depth[i].clone();

        self.anchor_at_depth.truncate(i + 1);
        self.prefix.truncate(i);

        (anchor, i)
    }

    #[cfg(not(any(unix, windows)))]
    fn update(&mut self, anchor: AbsoluteSystemPathBuf, new_component: OsString) {
        self.anchor_at_depth.push(anchor);
        self.prefix.push(new_component);
    }

    #[cfg(not(any(unix, windows)))]
    pub fn safe_mkdir_all(
        &mut self,
        anchor: &AbsoluteSystemPath,
        processed_name: &AnchoredSystemPath,
        mode: u32,
    ) -> Result<(), Error> {
        validate_restore_path(processed_name)?;
        let (mut calculated_anchor, start_idx) = self.get_starting_point(processed_name);
        let components: Vec<_> = processed_name.components().collect();
        let mut current_anchored: Option<AnchoredSystemPathBuf> = None;

        for (idx, component) in components.iter().enumerate() {
            current_anchored = Some(match &current_anchored {
                None => AnchoredSystemPathBuf::try_from(component.as_str())?,
                Some(p) => AnchoredSystemPath::new(p.as_str())?.join_component(component.as_str()),
            });

            if idx < start_idx {
                continue;
            }

            let Some(current) = current_anchored.as_ref() else {
                continue;
            };
            let literal_path = anchor.resolve(AnchoredSystemPath::new(current.as_str())?);
            if let Ok(metadata) = literal_path.symlink_metadata()
                && metadata.is_symlink()
                && !self.restored_symlinks.contains(current)
            {
                debug!(
                    "replacing pre-existing symlink at {:?} with directory",
                    literal_path
                );
                Self::remove_symlink(&literal_path)?;
            }

            calculated_anchor = check_path(
                anchor,
                &calculated_anchor,
                AnchoredSystemPath::new(component.as_str())?,
            )?;

            self.update(
                calculated_anchor.clone(),
                component.as_os_str().to_os_string(),
            );
        }

        let resolved_name = anchor.resolve(processed_name);
        let directory_exists = resolved_name.try_exists();
        if matches!(directory_exists, Ok(false)) {
            create_dir_all_with_mode(&resolved_name, mode)?;
        }

        Ok(())
    }
}

/// Removes a link the restore wrote, without following it. A link left behind
/// by a failed restore is worse than a missing one, because it still points
/// where it pointed when it was accepted.
#[cfg(any(unix, windows))]
fn remove_restored_symlink(anchor: &AbsoluteSystemPath, path: &AnchoredSystemPath) {
    let link = anchor.resolve(path);
    // A directory symlink only removes as a directory on Windows.
    link.remove_file().or_else(|_| link.remove_dir()).ok();
}

#[cfg(unix)]
fn open_restore_root(anchor: &AbsoluteSystemPath) -> io::Result<File> {
    let anchor = CString::new(anchor.as_str()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "cache restore root contains NUL byte",
        )
    })?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(anchor.as_ptr(), flags) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: open returned a new owned file descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(windows)]
struct WindowsDirectory {
    handles: Vec<File>,
    path: AbsoluteSystemPathBuf,
}

#[cfg(windows)]
fn open_windows_restore_root(anchor: &AbsoluteSystemPath) -> io::Result<File> {
    open_windows_directory(anchor)?.ok_or_else(|| {
        io::Error::other(format!(
            "refusing to restore cache through reparse-point root: {anchor}"
        ))
    })
}

#[cfg(windows)]
fn open_or_create_windows_directory(path: &AbsoluteSystemPath) -> io::Result<File> {
    for _ in 0..16 {
        match open_windows_directory(path) {
            Ok(Some(directory)) => return Ok(directory),
            Ok(None) => {
                remove_windows_entry(path)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::fs::create_dir(path.as_path()) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::other(format!(
        "path component changed repeatedly during cache restore: {path}"
    )))
}

#[cfg(windows)]
fn open_windows_directory(path: &AbsoluteSystemPath) -> io::Result<Option<File>> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let mut options = OpenOptions::new();
    options
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let file = path.open_with_options(options)?;
    let attributes = file.metadata()?.file_attributes();
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(None);
    }
    if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("cache restore path component is not a directory: {path}"),
        ));
    }

    Ok(Some(file))
}

#[cfg(windows)]
fn remove_windows_entry(path: &AbsoluteSystemPath) -> io::Result<()> {
    path.remove_file().or_else(|_| path.remove_dir())
}

#[cfg(unix)]
pub(crate) struct RestoreDestination {
    directory: Rc<File>,
    file_name: CString,
}

#[cfg(unix)]
impl RestoreDestination {
    /// Writes the file and returns its metadata as of the final write, when
    /// available, so callers need not stat the path again.
    pub(crate) fn write_regular(
        &self,
        reader: &mut impl io::Read,
        mode: u32,
    ) -> Result<Option<std::fs::Metadata>, Error> {
        // Always write a new inode. Opening an existing leaf directly could
        // modify an out-of-tree hardlink or follow a symlink. Staging under a
        // temporary name is avoided because a killed restore would leave that
        // name behind for the next cache save to archive.
        let mut file = create_new_file_at(self.directory.as_raw_fd(), &self.file_name, mode)
            .map_err(|source| crate::cache_archive::Error::IO {
                operation: "write_regular",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        if let Err(error) = io::copy(reader, &mut file) {
            drop(file);
            unlink_at(self.directory.as_raw_fd(), &self.file_name, 0).ok();
            return Err(crate::cache_archive::Error::IO {
                operation: "write_regular",
                source: error,
                backtrace: std::backtrace::Backtrace::capture(),
            });
        }

        Ok(file.metadata().ok())
    }

    pub(crate) fn write_symlink(&self, target: &str, _target_is_dir: bool) -> Result<(), Error> {
        let target = CString::new(target)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "symlink target contains NUL byte",
                )
            })
            .map_err(|source| crate::cache_archive::Error::IO {
                operation: "write_symlink",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        let parent_fd = self.directory.as_raw_fd();
        for _ in 0..16 {
            let result =
                unsafe { libc::symlinkat(target.as_ptr(), parent_fd, self.file_name.as_ptr()) };
            if result == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(crate::cache_archive::Error::IO {
                    operation: "write_symlink",
                    source: error,
                    backtrace: std::backtrace::Backtrace::capture(),
                });
            }
            // An empty directory may be replaced by a symlink, as before.
            remove_entry_at(parent_fd, &self.file_name, true).map_err(|source| {
                crate::cache_archive::Error::IO {
                    operation: "write_symlink",
                    source,
                    backtrace: std::backtrace::Backtrace::capture(),
                }
            })?;
        }

        Err(Error::IO {
            operation: "write_symlink",
            source: io::Error::other(format!(
                "cache restore destination changed repeatedly: {:?}",
                self.file_name
            )),
            backtrace: std::backtrace::Backtrace::capture(),
        })
    }
}

#[cfg(windows)]
pub(crate) struct RestoreDestination {
    // Keeping every component open without delete sharing prevents the
    // validated Windows path from being replaced before the final operation.
    _locks: Vec<File>,
    parent_path: AbsoluteSystemPathBuf,
    file_name: String,
}

#[cfg(windows)]
impl RestoreDestination {
    /// Returns `None` for the metadata: callers stat the final path instead.
    pub(crate) fn write_regular(
        &self,
        reader: &mut impl io::Read,
        _mode: u32,
    ) -> Result<Option<std::fs::Metadata>, Error> {
        let destination = self.parent_path.join_component(&self.file_name);
        let mut file = create_new_windows_file(&destination).map_err(|source| Error::IO {
            operation: "write_regular",
            source,
            backtrace: Backtrace::capture(),
        })?;
        if let Err(error) = io::copy(reader, &mut file) {
            drop(file);
            remove_windows_entry(&destination).ok();
            return Err(Error::IO {
                operation: "write_regular",
                source: error,
                backtrace: Backtrace::capture(),
            });
        }

        Ok(None)
    }

    pub(crate) fn write_symlink(&self, target: &str, target_is_dir: bool) -> Result<(), Error> {
        let destination = self.parent_path.join_component(&self.file_name);
        for _ in 0..16 {
            let result = if target_is_dir {
                destination.symlink_to_dir(target)
            } else {
                destination.symlink_to_file(target)
            };
            match result {
                Ok(()) => return Ok(()),
                Err(error) if error.is_io_error(io::ErrorKind::AlreadyExists) => {
                    remove_existing_windows_entry(&destination).map_err(|source| Error::IO {
                        operation: "write_symlink",
                        source,
                        backtrace: Backtrace::capture(),
                    })?;
                }
                Err(error) => {
                    return Err(Error::IO {
                        operation: "write_symlink",
                        source: io::Error::other(error),
                        backtrace: Backtrace::capture(),
                    });
                }
            }
        }

        Err(Error::IO {
            operation: "write_symlink",
            source: io::Error::other(format!(
                "cache restore destination changed repeatedly: {destination}"
            )),
            backtrace: Backtrace::capture(),
        })
    }
}

/// Creates `path` as a new file, removing any existing entry first. Creating
/// with `CREATE_NEW` guarantees the handle refers to a file this call created,
/// so restored bytes can never reach an existing hardlink or reparse point.
#[cfg(windows)]
fn create_new_windows_file(path: &AbsoluteSystemPath) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    for _ in 0..16 {
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        let error = match path.open_with_options(options) {
            Ok(file) => return Ok(file),
            Err(error) => error,
        };
        // CreateFile reports ACCESS_DENIED instead of FILE_EXISTS when a
        // directory or a directory symlink holds the name. Only a real
        // directory is kept.
        match path.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => return Err(error),
            Ok(_) if error.kind() == io::ErrorKind::PermissionDenied => {
                remove_existing_windows_entry(path)?;
            }
            _ if error.kind() == io::ErrorKind::AlreadyExists => {
                remove_existing_windows_entry(path)?;
            }
            _ => return Err(error),
        }
    }

    Err(io::Error::other(format!(
        "cache restore destination changed repeatedly: {path}"
    )))
}

/// Removes an entry without following it. An entry that is already gone
/// counts as removed.
#[cfg(windows)]
fn remove_existing_windows_entry(path: &AbsoluteSystemPath) -> io::Result<()> {
    match remove_windows_entry(path) {
        Err(error) if path.symlink_metadata().is_ok() => Err(error),
        _ => Ok(()),
    }
}

#[cfg(unix)]
fn open_or_create_directory_at(parent_fd: i32, component: &str, mode: u32) -> io::Result<File> {
    let component = path_component_cstring(component)?;

    for _ in 0..16 {
        match open_directory_at(parent_fd, &component) {
            Ok(directory) => return Ok(directory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match mkdir_at(parent_fd, &component, mode) {
                    Ok(()) => continue,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                }
            }
            Err(open_error) => match fstat_at_no_follow(parent_fd, &component) {
                Ok(stat) if stat.st_mode & libc::S_IFMT == libc::S_IFLNK => {
                    match unlink_at(parent_fd, &component, 0) {
                        Ok(()) => continue,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                _ => return Err(open_error),
            },
        }
    }

    Err(io::Error::other(format!(
        "path component changed repeatedly during cache restore: {component:?}"
    )))
}

#[cfg(unix)]
fn open_directory_at(parent_fd: i32, component: &CString) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(parent_fd, component.as_ptr(), flags) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: openat returned a new owned file descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn mkdir_at(parent_fd: i32, component: &CString, mode: u32) -> io::Result<()> {
    let result = unsafe { libc::mkdirat(parent_fd, component.as_ptr(), mode as libc::mode_t) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn fstat_at_no_follow(parent_fd: i32, component: &CString) -> io::Result<libc::stat> {
    use std::mem::MaybeUninit;

    let mut stat = MaybeUninit::<libc::stat>::uninit();
    let result = unsafe {
        libc::fstatat(
            parent_fd,
            component.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: fstatat initialized stat when it returned success.
    Ok(unsafe { stat.assume_init() })
}

#[cfg(unix)]
fn unlink_at(parent_fd: i32, component: &CString, flags: i32) -> io::Result<()> {
    let result = unsafe { libc::unlinkat(parent_fd, component.as_ptr(), flags) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Creates `name` as a new regular file beneath `parent_fd`, removing any
/// existing non-directory entry first. `O_EXCL` guarantees the returned
/// descriptor refers to an inode this call created, so restored bytes can
/// never reach an existing hardlink or follow a symlink, even if the entry is
/// swapped between the removal and the create.
#[cfg(unix)]
fn create_new_file_at(parent_fd: i32, name: &CString, mode: u32) -> io::Result<File> {
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    for _ in 0..16 {
        let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags, mode as libc::c_uint) };
        if fd != -1 {
            // SAFETY: openat returned a new owned file descriptor.
            return Ok(unsafe { File::from_raw_fd(fd) });
        }

        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
        remove_entry_at(parent_fd, name, false)?;
    }

    Err(io::Error::other(format!(
        "cache restore destination changed repeatedly: {name:?}"
    )))
}

/// Removes the entry `name` beneath `parent_fd` without following it. A
/// directory is removed only when `allow_empty_directory` is set and it is
/// empty. An entry that is already gone counts as removed.
#[cfg(unix)]
fn remove_entry_at(parent_fd: i32, name: &CString, allow_empty_directory: bool) -> io::Result<()> {
    let error = match unlink_at(parent_fd, name, 0) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => error,
    };

    // Unlinking a directory fails with EISDIR on Linux and EPERM on macOS.
    let is_directory = fstat_at_no_follow(parent_fd, name)
        .is_ok_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFDIR);
    if !is_directory {
        return Err(error);
    }
    if !allow_empty_directory {
        return Err(io::Error::from_raw_os_error(libc::EISDIR));
    }
    match unlink_at(parent_fd, name, libc::AT_REMOVEDIR) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(unix)]
fn path_component_cstring(component: &str) -> io::Result<CString> {
    CString::new(component).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path component contains NUL byte: {component:?}"),
        )
    })
}

#[cfg(not(any(unix, windows)))]
fn create_dir_all_with_mode(path: &AbsoluteSystemPath, _mode: u32) -> io::Result<()> {
    path.create_dir_all()
}

#[cfg(not(any(unix, windows)))]
fn check_path(
    original_anchor: &AbsoluteSystemPath,
    accumulated_anchor: &AbsoluteSystemPath,
    segment: &AnchoredSystemPath,
) -> Result<AbsoluteSystemPathBuf, Error> {
    // Check if the segment itself is sneakily an absolute path...
    // (looking at you, Windows. CON, AUX...)
    if segment
        .components()
        .any(|c| matches!(c, Utf8Component::Prefix(_) | Utf8Component::RootDir))
    {
        return Err(Error::LinkOutsideOfDirectory(
            segment.to_string(),
            Backtrace::capture(),
        ));
    }

    let combined_path = accumulated_anchor.resolve(segment);
    let Ok(file_info) = combined_path.symlink_metadata() else {
        // Getting an error here means we failed to stat the path.
        // Assume that means we're safe and continue.
        return Ok(combined_path);
    };

    // If we don't have a symlink, it's safe
    if !file_info.is_symlink() {
        return Ok(combined_path);
    }

    // Check the real target of any existing path prefix so archive-created
    // symlink chains cannot hide an escape behind lexical cleaning.
    let link_target = combined_path.read_link()?;
    debug!(
        "link source: {:?}, link target {:?}",
        combined_path, link_target
    );
    let link_target_path = if link_target.is_absolute() {
        AbsoluteSystemPathBuf::new(link_target.clone())?
    } else {
        accumulated_anchor.resolve(AnchoredSystemPath::new(link_target.as_str())?)
    };

    let real_anchor = original_anchor.to_realpath()?;
    if let Some(real_target) = realpath_existing_prefix(&link_target_path)?
        && !real_target.starts_with(&real_anchor)
    {
        return Err(Error::LinkOutsideOfDirectory(
            link_target.to_string(),
            Backtrace::capture(),
        ));
    }

    let clean_target = link_target_path.clean()?;
    if clean_target.starts_with(original_anchor) {
        return Ok(clean_target);
    }

    Err(Error::LinkOutsideOfDirectory(
        link_target.to_string(),
        Backtrace::capture(),
    ))
}

pub(crate) fn realpath_existing_prefix(
    path: &AbsoluteSystemPath,
) -> Result<Option<AbsoluteSystemPathBuf>, Error> {
    let mut candidate = path.as_path().to_path_buf();

    loop {
        let candidate_path = AbsoluteSystemPathBuf::try_from(candidate.as_std_path())?;
        match candidate_path.to_realpath() {
            Ok(realpath) => return Ok(Some(realpath)),
            Err(err) if err.is_io_error(io::ErrorKind::NotFound) => {
                if !candidate.pop() {
                    return Ok(None);
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
}
