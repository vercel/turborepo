//! Exclusive store publish lock serializing target identity verification,
//! optional retirement of an observed entry, and atomic rename across
//! concurrent publishers in the same process or separate processes.
//!
//! The lock is a persistent file in the store that only this user can open:
//! whoever can open a lock file, even read-only, can hold it forever. The
//! store's directories may be readable by others, and a named Windows mutex
//! can be created first by another account, so neither is locked.

use std::{fs::File, io, path::Path};

use crate::Error;

pub(crate) const NAME: &str = ".publish-lock";

pub(crate) struct PublishLock(File);

fn io_error(source: io::Error) -> Error {
    Error::Io {
        operation: "publish_lock",
        source,
    }
}

impl PublishLock {
    pub(crate) fn acquire(tmp: &Path) -> Result<Self, Error> {
        let file = open(tmp)?;
        file.lock().map_err(io_error)?;
        Ok(Self(file))
    }

    #[cfg(test)]
    pub(crate) fn try_acquire(tmp: &Path) -> Result<Option<Self>, Error> {
        let file = open(tmp)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(source)) => Err(io_error(source)),
        }
    }
}

impl Drop for PublishLock {
    fn drop(&mut self) {
        // Closing is not enough while a forked child shares the descriptor.
        let _ = self.0.unlock();
    }
}

fn open(tmp: &Path) -> Result<File, Error> {
    open_private(&tmp.parent().ok_or(Error::UnsafePath)?.join(NAME))
}

#[cfg(unix)]
fn open_private(path: &Path) -> Result<File, Error> {
    use std::os::unix::fs::MetadataExt;

    use rustix::{
        fs::{CWD, Mode, OFlags, openat},
        io::Errno,
    };

    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let existing = || openat(CWD, path, flags, Mode::empty()).map(File::from);
    let opened = match existing() {
        Err(Errno::NOENT) => {
            let create = flags | OFlags::CREATE | OFlags::EXCL;
            #[cfg(target_os = "macos")]
            let created = darwin::create(path, create);
            #[cfg(not(target_os = "macos"))]
            let created = openat(CWD, path, create, Mode::RUSR | Mode::WUSR).map(File::from);
            match created {
                Err(Errno::EXIST) => existing(),
                created => created,
            }
        }
        opened => opened,
    };
    let file = opened.map_err(|source| match source {
        Errno::LOOP | Errno::ISDIR => Error::UnsafePath,
        source => io_error(source.into()),
    })?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
        || !crate::private_to_user(metadata.mode(), metadata.uid())
    {
        return Err(Error::UnsafePath);
    }
    #[cfg(target_os = "macos")]
    if darwin::has_acl(&file).map_err(io_error)? {
        return Err(Error::UnsafePath);
    }
    Ok(file)
}

#[cfg(windows)]
fn open_private(path: &Path) -> Result<File, Error> {
    crate::dacl::open_lock_file(path).map_err(|source| {
        // Refusals of the object itself carry no OS error code.
        if source.raw_os_error().is_none() {
            Error::UnsafePath
        } else {
            io_error(source)
        }
    })
}

#[cfg(not(any(unix, windows)))]
fn open_private(_: &Path) -> Result<File, Error> {
    Err(Error::UnsupportedPlatform)
}

/// macOS extended ACLs grant access that mode 0600 does not show, and new
/// files inherit them from their directory.
#[cfg(target_os = "macos")]
mod darwin {
    use std::{
        ffi::{CString, c_char, c_int, c_uint, c_void},
        fs::File,
        io,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
        path::Path,
        ptr::null_mut,
    };

    use rustix::{fs::OFlags, io::Errno};

    // Darwin sys/acl.h and sys/fcntl.h.
    const ACL_TYPE_EXTENDED: c_uint = 0x100;
    const ACL_FLAG_NO_INHERIT: c_uint = 1 << 17;
    const FILESEC_MODE: c_uint = 4;
    const FILESEC_ACL: c_uint = 5;

    unsafe extern "C" {
        fn acl_init(count: c_int) -> *mut c_void;
        fn acl_get_fd_np(fd: c_int, kind: c_uint) -> *mut c_void;
        fn acl_valid(acl: *mut c_void) -> c_int;
        fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_flagset_np(object: *mut c_void, flags: *mut *mut c_void) -> c_int;
        fn acl_add_flag_np(flags: *mut c_void, flag: c_uint) -> c_int;
        fn acl_set_flagset_np(object: *mut c_void, flags: *mut c_void) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
        fn filesec_init() -> *mut c_void;
        fn filesec_set_property(sec: *mut c_void, property: c_uint, value: *const c_void) -> c_int;
        fn filesec_free(sec: *mut c_void);
        fn openx_np(path: *const c_char, flags: c_int, sec: *mut c_void) -> c_int;
    }

    struct Acl(*mut c_void);
    impl Drop for Acl {
        fn drop(&mut self) {
            // SAFETY: an ACL allocation this value owns, freed once.
            unsafe { acl_free(self.0) };
        }
    }

    struct FileSec(*mut c_void);
    impl Drop for FileSec {
        fn drop(&mut self) {
            // SAFETY: a filesec allocation this value owns, freed once.
            unsafe { filesec_free(self.0) };
        }
    }

    fn check(status: c_int) -> Result<(), Errno> {
        if status == 0 { Ok(()) } else { Err(errno()) }
    }

    fn errno() -> Errno {
        io::Error::last_os_error()
            .raw_os_error()
            .map_or(Errno::IO, Errno::from_raw_os_error)
    }

    /// Creates a mode 0600 file that never carries an inherited ACL, so no
    /// other user can open it between its creation and its validation.
    pub(super) fn create(path: &Path, flags: OFlags) -> Result<File, Errno> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| Errno::INVAL)?;
        let mode: u16 = 0o600;
        // SAFETY: both allocations are checked and owned by guards, every
        // property points to a live value of the type Darwin expects, and
        // `path` is NUL-terminated.
        unsafe {
            let acl = acl_init(1);
            if acl.is_null() {
                return Err(errno());
            }
            let acl = Acl(acl);
            let mut acl_flags = null_mut();
            check(acl_get_flagset_np(acl.0, &mut acl_flags))?;
            check(acl_add_flag_np(acl_flags, ACL_FLAG_NO_INHERIT))?;
            check(acl_set_flagset_np(acl.0, acl_flags))?;

            let sec = filesec_init();
            if sec.is_null() {
                return Err(errno());
            }
            let sec = FileSec(sec);
            check(filesec_set_property(
                sec.0,
                FILESEC_MODE,
                (&raw const mode).cast(),
            ))?;
            check(filesec_set_property(
                sec.0,
                FILESEC_ACL,
                (&raw const acl.0).cast(),
            ))?;
            let fd = openx_np(path.as_ptr(), flags.bits() as c_int, sec.0);
            if fd < 0 {
                return Err(errno());
            }
            Ok(File::from_raw_fd(fd))
        }
    }

    /// Whether `file` has any extended ACL entry. Query errors fail closed.
    pub(super) fn has_acl(file: &File) -> io::Result<bool> {
        // SAFETY: the descriptor is live; Darwin allocates an independent copy.
        let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            // Darwin reports an absent extended ACL as ENOENT.
            return match errno() {
                Errno::NOENT => Ok(false),
                error => Err(error.into()),
            };
        }
        let acl = Acl(acl);
        let mut entry = null_mut();
        // SAFETY: a live ACL and local output storage.
        unsafe {
            check(acl_valid(acl.0))?;
            // Darwin returns EINVAL past the end of a valid ACL.
            match check(acl_get_entry(acl.0, 0, &mut entry)) {
                Ok(()) => Ok(true),
                Err(Errno::INVAL) => Ok(false),
                Err(error) => Err(error.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    struct Fixture {
        _home: tempfile::TempDir,
        store: crate::UserStore,
    }

    impl Fixture {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let repo = home.path().join("repo");
            fs::create_dir(&repo).unwrap();
            let store = crate::UserStore::at(&home.path().join("store"), &repo).unwrap();
            drop(store.begin_setup(&repo, crate::Reuse::Sealed).unwrap());
            Self { _home: home, store }
        }

        fn lock_path(&self) -> PathBuf {
            self.store.root().join(NAME)
        }

        fn refused(&self) -> bool {
            matches!(
                PublishLock::acquire(&self.store.tmp()),
                Err(Error::UnsafePath)
            )
        }
    }

    #[test]
    fn publish_lock_excludes_concurrent_threads_and_leaves_tmp_empty() {
        let f = Fixture::new();
        let tmp = f.store.tmp();

        let held = PublishLock::acquire(&tmp).unwrap();
        let blocked = std::thread::scope(|scope| {
            scope
                .spawn(|| PublishLock::try_acquire(&tmp).unwrap().is_none())
                .join()
                .unwrap()
        });
        assert!(blocked);
        drop(held);
        assert!(PublishLock::try_acquire(&tmp).unwrap().is_some());
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn publish_lock_refuses_files_others_can_open() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let f = Fixture::new();
        let path = f.lock_path();
        drop(PublishLock::acquire(&f.store.tmp()).unwrap());
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(f.refused());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let other = f.store.root().join("other");
        fs::hard_link(&path, &other).unwrap();
        assert!(f.refused());

        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        assert!(f.refused());

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(f.refused());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn publish_lock_neither_inherits_nor_accepts_acls() {
        let add = |path: &Path, entry: &str| {
            let output = std::process::Command::new("/bin/chmod")
                .args(["+a", entry])
                .arg(path)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        let f = Fixture::new();
        add(
            f.store.root(),
            "group:everyone allow read,search,file_inherit,directory_inherit",
        );
        let inherited = f.store.root().join("inherited");
        assert!(darwin::has_acl(&File::create(&inherited).unwrap()).unwrap());

        drop(PublishLock::acquire(&f.store.tmp()).unwrap());
        let path = f.lock_path();
        assert!(!darwin::has_acl(&File::open(&path).unwrap()).unwrap());
        drop(PublishLock::acquire(&f.store.tmp()).unwrap());

        add(&path, "group:everyone allow read");
        assert!(f.refused());
    }

    #[cfg(windows)]
    #[test]
    fn publish_lock_is_private_and_refuses_shared_files() {
        let f = Fixture::new();
        let path = f.lock_path();
        drop(PublishLock::acquire(&f.store.tmp()).unwrap());
        crate::dacl::check(&crate::dacl::open(&path, false).unwrap()).unwrap();
        drop(PublishLock::acquire(&f.store.tmp()).unwrap());

        let output = std::process::Command::new("icacls")
            .arg(&path)
            .args(["/grant", "*S-1-5-32-545:(R)"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(f.refused());
    }
}
