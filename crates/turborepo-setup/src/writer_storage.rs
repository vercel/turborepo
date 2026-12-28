//! Writer-only bookkeeping; readers must not acquire or initialize storage.

#[cfg(windows)]
use std::{fs, path::PathBuf};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

const MAX_BYTES: usize = 1024 * 1024;
const WRITER: &str = "writer";
const STAGED: &str = "staged";
const TARGET: &str = "turbo.lock";

struct Directory {
    file: File,
    #[cfg(windows)]
    path: PathBuf,
}

fn validate(file: &File, directory: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("setup storage is a reparse point"));
        }
    }
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        return Err(io::Error::other("invalid setup storage file type"));
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[allow(clippy::expect_used)]
fn test_store_root() -> io::Result<&'static Path> {
    static STORE: std::sync::OnceLock<(tempfile::TempDir, std::path::PathBuf)> =
        std::sync::OnceLock::new();
    let (_, root) = STORE.get_or_init(|| {
        let temp = tempfile::tempdir().expect("create test store tempdir");
        let root = temp.path().join("store");
        (temp, root)
    });
    Ok(root)
}

#[cfg(all(test, unix))]
#[allow(clippy::expect_used)]
pub(crate) fn test_anchor(root: &Path) -> std::path::PathBuf {
    let canonical = root.canonicalize().expect("canonicalize test root");
    let store = lock_store(&canonical).expect("open test store");
    store.repo(&canonical)
}

#[cfg(unix)]
fn data_dir_from(
    xdg: Option<std::path::PathBuf>,
    home: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    xdg.filter(|path| path.is_absolute()).or_else(|| {
        home.filter(|path| path.is_absolute())
            .map(|home| home.join(".local/share"))
    })
}

#[cfg(all(unix, not(test)))]
#[allow(clippy::disallowed_methods)]
fn data_dir() -> Option<std::path::PathBuf> {
    data_dir_from(
        std::env::var_os("XDG_DATA_HOME").map(std::path::PathBuf::from),
        std::env::var_os("HOME").map(std::path::PathBuf::from),
    )
}

#[cfg(all(unix, not(test)))]
#[allow(clippy::disallowed_methods)]
fn runtime_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
}

#[cfg(unix)]
fn lock_root_in(data: Option<std::path::PathBuf>) -> io::Result<std::path::PathBuf> {
    data.map(|data| data.join("turborepo").join("locks"))
        .ok_or_else(|| io::Error::other("cannot locate the user data directory"))
}

#[cfg(unix)]
fn lock_root_candidates_from(
    data: Option<std::path::PathBuf>,
    runtime: Option<std::path::PathBuf>,
) -> Vec<std::path::PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(root) = lock_root_in(data) {
        candidates.push(root);
    }
    if let Some(runtime) = runtime {
        candidates.push(runtime.join("turborepo").join("locks"));
    }
    candidates
        .push(Path::new("/tmp").join(format!("turborepo-locks-{}", unsafe { libc::geteuid() })));
    candidates
}

#[cfg(all(unix, not(test)))]
fn lock_root_candidates() -> Vec<std::path::PathBuf> {
    lock_root_candidates_from(data_dir(), runtime_dir())
}

#[cfg(unix)]
fn lock_store_from_candidates(
    root: &Path,
    candidates: &[std::path::PathBuf],
) -> io::Result<turborepo_tool_install::UserStore> {
    for candidate in candidates {
        if let Ok(store) = turborepo_tool_install::UserStore::at(candidate, root) {
            return Ok(store);
        }
    }
    Err(io::Error::other(
        "cannot locate a private setup lock directory",
    ))
}

#[cfg(unix)]
fn lock_store(root: &Path) -> io::Result<turborepo_tool_install::UserStore> {
    #[cfg(test)]
    {
        turborepo_tool_install::UserStore::at(test_store_root().map_err(io::Error::other)?, root)
            .map_err(io::Error::other)
    }
    #[cfg(not(test))]
    {
        lock_store_from_candidates(root, &lock_root_candidates())
            .or_else(|_| turborepo_tool_install::UserStore::locate(root).map_err(io::Error::other))
    }
}

#[cfg(all(unix, any(test, feature = "test-support")))]
pub(crate) fn existing_lock_anchor(root: &Path) -> io::Result<Option<std::path::PathBuf>> {
    let root = root.canonicalize()?;
    #[cfg(test)]
    {
        let store_root = test_store_root()?;
        match turborepo_tool_install::UserStore::existing(store_root, &root)
            .map_err(io::Error::other)?
        {
            Some(store) => Ok(Some(store.repo(&root))),
            None => Ok(None),
        }
    }
    #[cfg(not(test))]
    {
        for candidate in lock_root_candidates() {
            if let Ok(Some(store)) = turborepo_tool_install::UserStore::existing(&candidate, &root)
            {
                return Ok(Some(store.repo(&root)));
            }
        }
        if let Ok(default) = turborepo_tool_install::UserStore::default_root()
            && let Ok(Some(store)) = turborepo_tool_install::UserStore::existing(&default, &root)
        {
            return Ok(Some(store.repo(&root)));
        }
        Ok(None)
    }
}

#[cfg(unix)]
fn lock_anchor(root: &Path) -> io::Result<Directory> {
    use std::os::unix::fs::MetadataExt;

    let store = lock_store(root)?;
    let store_root = Directory::root(store.root())?;
    let repos = store_root.child("repos")?;
    let metadata = repos.file.metadata()?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::other("unsafe setup lock store"));
    }
    let name = store
        .repo(root)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("invalid setup lock name"))?
        .to_owned();
    let anchor = repos.child(&name)?;
    let metadata = anchor.file.metadata()?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other("setup lock directory is not private"));
    }
    Ok(anchor)
}

impl Directory {
    fn root(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        let file = File::from(rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?);
        #[cfg(windows)]
        let file = Self::windows_open(path, true, false, false)?;
        validate(&file, true)?;
        Ok(Self {
            file,
            #[cfg(windows)]
            path: path.into(),
        })
    }

    fn child(&self, name: &str) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, mkdirat, openat};
            match mkdirat(&self.file, name, Mode::from_raw_mode(0o700)) {
                Ok(()) => {}
                Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            let file = File::from(openat(
                &self.file,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            validate(&file, true)?;
            Ok(Self { file })
        }
        #[cfg(windows)]
        {
            let path = self.path.join(name);
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            Self::root(&path)
        }
    }

    #[cfg(windows)]
    fn windows_open(
        path: &Path,
        directory: bool,
        create: bool,
        exclusive: bool,
    ) -> io::Result<File> {
        use std::os::windows::fs::OpenOptionsExt;
        let mut options = fs::OpenOptions::new();
        options
            .read(true)
            .write(create)
            .create(create && !exclusive)
            .create_new(exclusive)
            .custom_flags(0x00200000 | if directory { 0x02000000 } else { 0 });
        if directory || create && !exclusive {
            // Pin every directory and the persistent writer inode against deletion.
            options.share_mode(0x1 | 0x2);
        }
        let file = options.open(path)?;
        validate(&file, directory)?;
        Ok(file)
    }

    fn open(&self, name: &str, create: bool, exclusive: bool) -> io::Result<File> {
        #[cfg(unix)]
        let file = {
            use rustix::fs::{Mode, OFlags, openat};
            let mut flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            flags |= if create {
                OFlags::RDWR | OFlags::CREATE
            } else {
                OFlags::RDONLY
            };
            if exclusive {
                flags |= OFlags::EXCL;
            }
            File::from(openat(&self.file, name, flags, Mode::from_raw_mode(0o600))?)
        };
        #[cfg(windows)]
        let file = Self::windows_open(&self.path.join(name), false, create, exclusive)?;
        validate(&file, false)?;
        Ok(file)
    }

    fn optional(&self, name: &str) -> io::Result<Option<File>> {
        match self.open(name, false, false) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn remove_stage(&self) -> io::Result<()> {
        #[cfg(unix)]
        rustix::fs::unlinkat(&self.file, STAGED, rustix::fs::AtFlags::empty())?;
        #[cfg(windows)]
        fs::remove_file(self.path.join(STAGED))?;
        Ok(())
    }

    fn promote(&self, root: &Self) -> io::Result<()> {
        #[cfg(unix)]
        rustix::fs::renameat(&self.file, STAGED, &root.file, TARGET)?;
        #[cfg(windows)]
        fs::rename(self.path.join(STAGED), root.path.join(TARGET))?;
        Ok(())
    }
}

/// Exclusive transaction guard. The persistent writer file is never removed.
/// All operations use pinned directory handles, not unchecked directory paths.
/// No schema/resolver work happens here; callers compare snapshots under this
/// guard before promotion. Root ancestors are caller-selected and stable.
pub struct WriterStorage {
    root: Directory,
    _cache: Directory,
    storage: Directory,
    #[cfg(unix)]
    anchor: Directory,
    _guard: File,
    writer_owner_pid: u32,
    #[cfg(unix)]
    anchor_owner_pid: u32,
}

// Own cleanup only after lock succeeds. Local guards unwind
// writer-before-anchor on every fallible acquire path, then transfer ownership
// to WriterStorage.
struct AcquiredLock<'a> {
    file: Option<&'a File>,
    owner_pid: u32,
}

impl<'a> AcquiredLock<'a> {
    fn acquire(file: &'a File) -> io::Result<Self> {
        let owner_pid = std::process::id();
        Self::from_result(file, file.lock(), owner_pid)
    }

    fn from_result(file: &'a File, result: io::Result<()>, owner_pid: u32) -> io::Result<Self> {
        result?;
        Ok(Self {
            file: Some(file),
            owner_pid,
        })
    }

    fn transfer(mut self) -> u32 {
        self.file = None;
        // Preserve the acquirer's PID even if transfer happens in a fork copy.
        self.owner_pid
    }
}

impl Drop for AcquiredLock<'_> {
    fn drop(&mut self) {
        if self.owner_pid != std::process::id() {
            return;
        }
        if let Some(file) = self.file {
            // File close is insufficient when a child inherited this flock.
            let _ = file.unlock();
        }
    }
}

impl Drop for WriterStorage {
    fn drop(&mut self) {
        // Keep the stable anchor excluded until the writer inode is released.
        // Fork copies only close File fields, not the acquirer's shared locks.
        let pid = std::process::id();
        if self.writer_owner_pid == pid {
            let _ = self._guard.unlock();
        }
        #[cfg(unix)]
        if self.anchor_owner_pid == pid {
            let _ = self.anchor.file.unlock();
        }
    }
}

impl WriterStorage {
    pub fn acquire(root: &Path) -> io::Result<Self> {
        Self::acquire_with(root, |_| Ok(()))
    }

    fn acquire_with(
        root: &Path,
        mut after_lock: impl FnMut(&mut AcquiredLock<'_>) -> io::Result<()>,
    ) -> io::Result<Self> {
        let root_path = root.canonicalize()?;
        let root = Directory::root(&root_path)?;
        // Unix permits renaming an open cache directory. Serialize writers on
        // an owner-private directory in the user's tool store, keyed to the
        // canonical root, so a recreated cache cannot split concurrent writers
        // and a read-only local user cannot lock the repository directory to
        // block them. Windows directory handles already deny deletion of the
        // pinned chain.
        #[cfg(unix)]
        let anchor = lock_anchor(&root_path)?;
        #[cfg(unix)]
        let mut anchor_lock = AcquiredLock::acquire(&anchor.file)?;
        #[cfg(unix)]
        after_lock(&mut anchor_lock)?;
        let cache = root.child(".turbo")?;
        let storage = cache.child("setup-lock")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if root.file.metadata()?.dev() != storage.file.metadata()?.dev() {
                return Err(io::Error::other(
                    "setup staging must share the lock filesystem",
                ));
            }
        }
        let guard = storage.open(WRITER, true, false)?;
        let mut writer_lock = AcquiredLock::acquire(&guard)?;
        after_lock(&mut writer_lock)?;
        // A prior process may have died after creating/flushing its stage.
        // Inspect without following links, then remove only this owned entry.
        if let Some(file) = storage.optional(STAGED)? {
            drop(file);
            storage.remove_stage()?;
        }
        // No fallible work remains: the returned owner now releases both locks.
        let writer_owner_pid = writer_lock.transfer();
        #[cfg(unix)]
        let anchor_owner_pid = anchor_lock.transfer();
        Ok(Self {
            root,
            _cache: cache,
            storage,
            #[cfg(unix)]
            anchor,
            _guard: guard,
            writer_owner_pid,
            #[cfg(unix)]
            anchor_owner_pid,
        })
    }

    /// Match the actual pinned root, not a caller-provided path spelling.
    pub(crate) fn matches_root(&self, root: &same_file::Handle) -> io::Result<bool> {
        Ok(same_file::Handle::from_file(self.root.file.try_clone()?)? == *root)
    }

    pub fn read_lock(&self) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = self.root.optional(TARGET)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(io::Error::other("setup lock exceeds byte limit"));
        }
        Ok(Some(bytes))
    }

    /// Caller supplies a complete, validated bounded selection. Never publish
    /// partial bytes. There is no fallible operation after atomic promotion.
    pub fn replace(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.replace_with(bytes, || Ok(()))
    }

    fn replace_with(
        &mut self,
        bytes: &[u8],
        before_promote: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.replace_checked(bytes, |_| before_promote())
    }

    /// Run a final precondition after staging/flush, under this stable guard.
    /// Any error aborts promotion and cleans the owned stage without changing
    /// the previous lock. No callback runs after atomic promotion.
    pub fn replace_checked(
        &mut self,
        bytes: &[u8],
        before_promote: impl FnOnce(&Self) -> io::Result<()>,
    ) -> io::Result<()> {
        if bytes.len() > MAX_BYTES {
            return Err(io::Error::other("setup lock exceeds byte limit"));
        }
        self.read_lock()?;
        let mut file = self.storage.open(STAGED, true, true)?;
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            before_promote(self)?;
            self.read_lock()?;
            drop(file);
            self.storage.promote(&self.root)
        })();
        if result.is_err() {
            // Cleanup failure leaves only owned state for next acquire.
            let _ = self.storage.remove_stage();
        }
        result
    }
}

#[cfg(test)]
mod tests;
