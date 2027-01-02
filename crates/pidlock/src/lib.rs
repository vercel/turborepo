//! Process ID lock file management used by the daemon
//! Forked from the `pidlock` crate in order to add Windows support and the
//! ability to query the owner of the pidlock.

#![deny(clippy::all)]

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process,
};

use log::warn;
use thiserror::Error;
use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};

/// Errors that may occur during the `Pidlock` lifetime.
#[derive(Debug, Error)]
pub enum PidlockError {
    /// A lock already exists
    #[error("lock exists at \"{0}\", please remove it")]
    LockExists(PathBuf),
    /// An operation was attempted in the wrong state, e.g. releasing before
    /// acquiring.
    #[error("invalid state")]
    InvalidState,
    /// The lock is already owned by a running process
    #[error("already owned")]
    AlreadyOwned,
    #[error("pid file error: {0}")]
    File(#[from] PidFileError),
}

/// Errors that can occur when dealing with the file
/// on disk.
#[derive(Debug, Error)]
pub enum PidFileError {
    #[error("Error reading pid file {1}: {0}")]
    IO(io::Error, String),
    #[error("Error opening pid file {1}: {0}")]
    Open(io::Error, String),
    #[error("Error writing pid file {1}: {0}")]
    Write(io::Error, String),
    #[error("Invalid pid {contents} in file {file}: {error}")]
    Invalid {
        error: String,
        contents: String,
        file: String,
    },
    #[error("Failed to remove pid file {1}: {0}")]
    FailedDelete(io::Error, String),
}

/// A result from a Pidlock operation
type PidlockResult = Result<(), PidlockError>;

/// States a Pidlock can be in during its lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PidlockState {
    /// A new pidlock, unacquired
    New,
    /// A lock is acquired
    Acquired,
    /// A lock is released
    Released,
}

impl PidlockState {
    fn begin_acquire(self) -> PidlockResult {
        match self {
            Self::New => Ok(()),
            Self::Acquired | Self::Released => Err(PidlockError::InvalidState),
        }
    }

    fn begin_release(self) -> PidlockResult {
        match self {
            Self::Acquired => Ok(()),
            Self::New | Self::Released => Err(PidlockError::InvalidState),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnerDecision {
    Missing,
    Live(u32),
    ClearStale,
    Invalid(String),
}

fn decide_owner(contents: Option<&str>, process_exists: impl FnOnce(i32) -> bool) -> OwnerDecision {
    let Some(contents) = contents else {
        return OwnerDecision::Missing;
    };

    match contents.trim().parse::<i32>() {
        Ok(pid) if process_exists(pid) => match u32::try_from(pid) {
            Ok(pid) => OwnerDecision::Live(pid),
            Err(e) => OwnerDecision::Invalid(e.to_string()),
        },
        Ok(_) => OwnerDecision::ClearStale,
        Err(e) => OwnerDecision::Invalid(e.to_string()),
    }
}

enum CreatePidFileError {
    AlreadyExists,
    Open(io::Error),
    Write(io::Error),
}

trait PidlockIo {
    fn read_pid_file(&self, path: &Path) -> Result<Option<String>, io::Error>;
    fn process_exists(&self, pid: i32) -> bool;
    fn remove_pid_file(&self, path: &Path) -> Result<(), io::Error>;
    fn create_pid_file(&self, path: &Path, pid: u32) -> Result<(), CreatePidFileError>;
}

struct OsPidlockIo;

impl PidlockIo for OsPidlockIo {
    fn read_pid_file(&self, path: &Path) -> Result<Option<String>, io::Error> {
        match read_regular_file_bounded(path, MAX_CONFIG_FILE_BYTES) {
            Ok(contents) => Ok(Some(contents)),
            Err(io_err) if io_err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(io_err) => Err(io_err),
        }
    }

    fn process_exists(&self, pid: i32) -> bool {
        process_exists(pid)
    }

    fn remove_pid_file(&self, path: &Path) -> Result<(), io::Error> {
        fs::remove_file(path)
    }

    fn create_pid_file(&self, path: &Path, pid: u32) -> Result<(), CreatePidFileError> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).map_err(CreatePidFileError::Open)?;
        }

        let mut file = match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(CreatePidFileError::AlreadyExists);
            }
            Err(e) => return Err(CreatePidFileError::Open(e)),
        };

        file.write_all(pid.to_string().as_bytes())
            .map_err(CreatePidFileError::Write)
    }
}

/// Check whether a process exists, used to determine whether a pid file is
/// stale.
///
/// # Safety
///
/// This function uses unsafe methods to determine process existence. The
/// function itself is private, and the input is validated prior to call.
fn process_exists(pid: i32) -> bool {
    #[cfg(target_os = "windows")]
    unsafe {
        // If GetExitCodeProcess returns STILL_ACTIVE, then the process
        // doesn't have an exit code (...or exited with code 259)
        use windows_sys::Win32::{
            Foundation::{CloseHandle, STILL_ACTIVE},
            System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_INFORMATION},
        };
        let handle = OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid as u32);
        let mut code = 0;
        GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        code == STILL_ACTIVE as u32
    }

    #[cfg(not(target_os = "windows"))]
    unsafe {
        // From the POSIX standard: If sig is 0 (the null signal), error checking
        // is performed but no signal is actually sent. The null signal can be
        // used to check the validity of pid.
        let result = libc::kill(pid, 0);
        result == 0
    }
}

/// A pid-centered lock. A lock is considered "acquired" when a file exists on
/// disk at the path specified, containing the process id of the locking
/// process.
pub struct Pidlock {
    /// The current process id
    pid: u32,
    /// A path to the lock file
    path: PathBuf,
    /// Current state of the Pidlock
    state: PidlockState,
}

impl Pidlock {
    /// Create a new Pidlock at the provided path.
    pub fn new(path: PathBuf) -> Self {
        Pidlock {
            pid: process::id(),
            path,
            state: PidlockState::New,
        }
    }

    /// Acquire a lock.
    pub fn acquire(&mut self) -> PidlockResult {
        self.acquire_with(&OsPidlockIo)
    }

    fn acquire_with(&mut self, io: &impl PidlockIo) -> PidlockResult {
        self.state.begin_acquire()?;

        if self.get_owner_with(io)?.is_some() {
            return Err(PidlockError::AlreadyOwned);
        }

        match io.create_pid_file(&self.path, self.pid) {
            Ok(()) => {
                self.state = PidlockState::Acquired;
                Ok(())
            }
            Err(CreatePidFileError::AlreadyExists) => {
                Err(PidlockError::LockExists(self.path.clone()))
            }
            Err(CreatePidFileError::Open(e)) => {
                Err(PidFileError::Open(e, self.path.display().to_string()).into())
            }
            Err(CreatePidFileError::Write(e)) => {
                Err(PidFileError::Write(e, self.path.display().to_string()).into())
            }
        }
    }

    /// Returns true when the lock is in an acquired state.
    pub fn locked(&self) -> bool {
        self.state == PidlockState::Acquired
    }

    /// Release the lock.
    fn release(&mut self) -> PidlockResult {
        self.release_with(&OsPidlockIo)
    }

    fn release_with(&mut self, io: &impl PidlockIo) -> PidlockResult {
        self.state.begin_release()?;

        io.remove_pid_file(&self.path)
            .map_err(|e| PidFileError::FailedDelete(e, self.path.display().to_string()))?;

        self.state = PidlockState::Released;
        Ok(())
    }

    /// Gets the owner of this lockfile, returning the pid. If the lock file
    /// doesn't exist, or the specified pid is not a valid process id on the
    /// system, it clears it.
    pub fn get_owner(&self) -> Result<Option<u32>, PidFileError> {
        self.get_owner_with(&OsPidlockIo)
    }

    fn get_owner_with(&self, io: &impl PidlockIo) -> Result<Option<u32>, PidFileError> {
        let contents = match io.read_pid_file(&self.path) {
            Ok(contents) => contents,
            Err(io_err) => {
                warn!("corrupted/invalid pid file at {:?}: {}", self.path, io_err);
                return Err(PidFileError::IO(io_err, self.path.display().to_string()));
            }
        };

        match decide_owner(contents.as_deref(), |pid| io.process_exists(pid)) {
            OwnerDecision::Missing => Ok(None),
            OwnerDecision::Live(pid) => Ok(Some(pid)),
            OwnerDecision::ClearStale => {
                warn!("stale pid file at {:?}", self.path);
                io.remove_pid_file(&self.path)
                    .map_err(|e| PidFileError::FailedDelete(e, self.path.display().to_string()))?;
                Ok(None)
            }
            OwnerDecision::Invalid(error) => Err(PidFileError::Invalid {
                error,
                contents: contents.unwrap_or_default(),
                file: self.path.display().to_string(),
            }),
        }
    }
}

impl Drop for Pidlock {
    fn drop(&mut self) {
        if self.locked() {
            self.release().ok();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::{
        assert_matches,
        cell::RefCell,
        collections::BTreeSet,
        fs,
        io::{self, Write},
        path::{Path, PathBuf},
        process,
    };

    use proptest::prelude::*;

    use super::{
        CreatePidFileError, OwnerDecision, PidFileError, Pidlock, PidlockError, PidlockIo,
        PidlockState, decide_owner,
    };

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    enum FakePidFile {
        #[default]
        Missing,
        Contents(String),
        Corrupted,
    }

    #[derive(Debug, Default)]
    struct FakeWorld {
        file: FakePidFile,
        live_pids: BTreeSet<i32>,
        inject_concurrent_create: Option<u32>,
        fail_next_remove: bool,
        fail_next_open: bool,
        fail_next_write: bool,
    }

    struct FakeIo {
        world: RefCell<FakeWorld>,
    }

    impl FakeIo {
        fn new(world: FakeWorld) -> Self {
            Self {
                world: RefCell::new(world),
            }
        }
    }

    impl PidlockIo for FakeIo {
        fn read_pid_file(&self, _path: &Path) -> Result<Option<String>, io::Error> {
            match &self.world.borrow().file {
                FakePidFile::Missing => Ok(None),
                FakePidFile::Contents(s) => Ok(Some(s.clone())),
                FakePidFile::Corrupted => {
                    Err(io::Error::new(io::ErrorKind::InvalidData, "invalid utf-8"))
                }
            }
        }

        fn process_exists(&self, pid: i32) -> bool {
            self.world.borrow().live_pids.contains(&pid)
        }

        fn remove_pid_file(&self, _path: &Path) -> Result<(), io::Error> {
            let mut world = self.world.borrow_mut();
            if world.fail_next_remove {
                world.fail_next_remove = false;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "delete failed",
                ));
            }
            match world.file {
                FakePidFile::Missing => Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
                FakePidFile::Contents(_) | FakePidFile::Corrupted => {
                    world.file = FakePidFile::Missing;
                    Ok(())
                }
            }
        }

        fn create_pid_file(&self, _path: &Path, pid: u32) -> Result<(), CreatePidFileError> {
            let mut world = self.world.borrow_mut();
            if let Some(rival_pid) = world.inject_concurrent_create.take() {
                world.file = FakePidFile::Contents(rival_pid.to_string());
                return Err(CreatePidFileError::AlreadyExists);
            }
            if world.fail_next_open {
                world.fail_next_open = false;
                return Err(CreatePidFileError::Open(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "open failed",
                )));
            }
            if !matches!(world.file, FakePidFile::Missing) {
                return Err(CreatePidFileError::AlreadyExists);
            }
            if world.fail_next_write {
                world.fail_next_write = false;
                world.file = FakePidFile::Contents(String::new());
                return Err(CreatePidFileError::Write(io::Error::other("write failed")));
            }
            world.file = FakePidFile::Contents(pid.to_string());
            Ok(())
        }
    }

    fn fake_pidlock(pid: u32, state: PidlockState) -> Pidlock {
        Pidlock {
            pid,
            path: PathBuf::from("/nonexistent-pidlock-test-dir/turbod.pid"),
            state,
        }
    }

    fn make_pid_path() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::TempDir::with_prefix("pidlock").unwrap();
        let path = tmp.path().join("pidfile");
        (tmp, path)
    }

    #[test]
    fn owner_decision_table() {
        assert_eq!(decide_owner(None, |_| true), OwnerDecision::Missing);
        assert_eq!(decide_owner(Some("42"), |_| true), OwnerDecision::Live(42));
        assert_eq!(
            decide_owner(Some("  42\n"), |pid| pid == 42),
            OwnerDecision::Live(42)
        );
        assert_eq!(
            decide_owner(Some("42"), |_| false),
            OwnerDecision::ClearStale
        );
        assert_matches!(
            decide_owner(Some("-1"), |_| true),
            OwnerDecision::Invalid(_)
        );
        assert_eq!(
            decide_owner(Some("-1"), |_| false),
            OwnerDecision::ClearStale
        );
        assert_matches!(
            decide_owner(Some("not-a-pid"), |_| true),
            OwnerDecision::Invalid(_)
        );
        assert_matches!(decide_owner(Some(""), |_| true), OwnerDecision::Invalid(_));
        assert_matches!(
            decide_owner(Some("99999999999999"), |_| true),
            OwnerDecision::Invalid(_)
        );
    }

    #[test]
    fn pidlock_state_transition_table() {
        for state in [PidlockState::Acquired, PidlockState::Released] {
            let io = FakeIo::new(FakeWorld::default());
            let mut lock = fake_pidlock(100, state);
            assert_matches!(lock.acquire_with(&io), Err(PidlockError::InvalidState));
            assert_eq!(lock.state, state);
            assert_eq!(lock.locked(), state == PidlockState::Acquired);
            assert_eq!(io.world.borrow().file, FakePidFile::Missing);
        }

        for state in [PidlockState::New, PidlockState::Released] {
            let io = FakeIo::new(FakeWorld {
                file: FakePidFile::Contents("100".to_string()),
                ..Default::default()
            });
            let mut lock = fake_pidlock(100, state);
            assert_matches!(lock.release_with(&io), Err(PidlockError::InvalidState));
            assert_eq!(lock.state, state);
            assert_eq!(
                io.world.borrow().file,
                FakePidFile::Contents("100".to_string())
            );
        }

        {
            let io = FakeIo::new(FakeWorld {
                file: FakePidFile::Contents("200".to_string()),
                live_pids: BTreeSet::from([200]),
                ..Default::default()
            });
            let mut lock = fake_pidlock(100, PidlockState::New);
            assert_matches!(lock.acquire_with(&io), Err(PidlockError::AlreadyOwned));
            assert!(!lock.locked());
            assert_eq!(
                io.world.borrow().file,
                FakePidFile::Contents("200".to_string())
            );
        }

        {
            let io = FakeIo::new(FakeWorld {
                inject_concurrent_create: Some(200),
                ..Default::default()
            });
            let mut lock = fake_pidlock(100, PidlockState::New);
            assert_matches!(lock.acquire_with(&io), Err(PidlockError::LockExists(_)));
            assert!(!lock.locked());
            assert_eq!(
                io.world.borrow().file,
                FakePidFile::Contents("200".to_string())
            );
        }

        {
            let io = FakeIo::new(FakeWorld {
                file: FakePidFile::Contents("999".to_string()),
                live_pids: BTreeSet::from([100]),
                ..Default::default()
            });
            let mut lock = fake_pidlock(100, PidlockState::New);
            lock.acquire_with(&io).unwrap();
            assert!(lock.locked());
            assert_eq!(
                io.world.borrow().file,
                FakePidFile::Contents("100".to_string())
            );
            lock.release_with(&io).unwrap();
            assert!(!lock.locked());
            assert_eq!(lock.state, PidlockState::Released);
            assert_eq!(io.world.borrow().file, FakePidFile::Missing);
        }

        for (fail_open, fail_write) in [(true, false), (false, true)] {
            let io = FakeIo::new(FakeWorld {
                fail_next_open: fail_open,
                fail_next_write: fail_write,
                ..Default::default()
            });
            let mut lock = fake_pidlock(100, PidlockState::New);
            let err = lock.acquire_with(&io).unwrap_err();
            if fail_open {
                assert_matches!(err, PidlockError::File(PidFileError::Open(..)));
            } else {
                assert_matches!(err, PidlockError::File(PidFileError::Write(..)));
            }
            assert!(!lock.locked());
        }

        {
            let io = FakeIo::new(FakeWorld {
                file: FakePidFile::Contents("100".to_string()),
                fail_next_remove: true,
                ..Default::default()
            });
            let mut lock = fake_pidlock(100, PidlockState::Acquired);
            assert_matches!(
                lock.release_with(&io),
                Err(PidlockError::File(PidFileError::FailedDelete(..)))
            );
            assert!(lock.locked());
            lock.release_with(&io).unwrap();
            assert!(!lock.locked());
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum LockOp {
        Acquire(usize),
        Release(usize),
        GetOwner(usize),
        ConcurrentRaceAcquire(usize),
        MarkProcessDead(usize),
        ExternalDelete,
        WriteInvalid,
        WriteCorrupt,
        FailNextDelete,
    }

    fn lock_op_strategy() -> impl Strategy<Value = LockOp> {
        prop_oneof![
            (0usize..2).prop_map(LockOp::Acquire),
            (0usize..2).prop_map(LockOp::Release),
            (0usize..2).prop_map(LockOp::GetOwner),
            (0usize..2).prop_map(LockOp::ConcurrentRaceAcquire),
            (0usize..2).prop_map(LockOp::MarkProcessDead),
            Just(LockOp::ExternalDelete),
            Just(LockOp::WriteInvalid),
            Just(LockOp::WriteCorrupt),
            Just(LockOp::FailNextDelete),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn concurrent_pidlock_histories_preserve_single_owner_and_stale_cleanup(
            ops in proptest::collection::vec(lock_op_strategy(), 1..40)
        ) {
            let pids = [101u32, 202u32];
            let io = FakeIo::new(FakeWorld {
                live_pids: BTreeSet::from([101, 202]),
                ..Default::default()
            });
            let mut handles = [
                fake_pidlock(pids[0], PidlockState::New),
                fake_pidlock(pids[1], PidlockState::New),
            ];
            let mut oracle_states = [PidlockState::New, PidlockState::New];

            for op in ops {
                match op {
                    LockOp::Acquire(idx) | LockOp::ConcurrentRaceAcquire(idx) => {
                        let prev_state = oracle_states[idx];
                        let rival_pid = pids[1 - idx];
                        if matches!(op, LockOp::ConcurrentRaceAcquire(_)) {
                            io.world.borrow_mut().inject_concurrent_create = Some(rival_pid);
                        }
                        let file_before = io.world.borrow().file.clone();
                        let res = handles[idx].acquire_with(&io);
                        io.world.borrow_mut().inject_concurrent_create = None;

                        match prev_state {
                            PidlockState::Acquired | PidlockState::Released => {
                                prop_assert!(matches!(res, Err(PidlockError::InvalidState)));
                                prop_assert_eq!(io.world.borrow().file.clone(), file_before);
                            }
                            PidlockState::New => match res {
                                Ok(()) => {
                                    oracle_states[idx] = PidlockState::Acquired;
                                    prop_assert_eq!(
                                        io.world.borrow().file.clone(),
                                        FakePidFile::Contents(pids[idx].to_string())
                                    );
                                }
                                Err(PidlockError::AlreadyOwned) => {
                                    if let FakePidFile::Contents(ref s) = io.world.borrow().file {
                                        let owner: i32 = s.trim().parse().unwrap();
                                        prop_assert!(io.world.borrow().live_pids.contains(&owner));
                                    } else {
                                        prop_assert!(false, "AlreadyOwned requires a live pidfile");
                                    }
                                }
                                Err(PidlockError::LockExists(_)) => {
                                    prop_assert_ne!(
                                        io.world.borrow().file.clone(),
                                        FakePidFile::Missing
                                    );
                                }
                                Err(PidlockError::File(_)) => {}
                                Err(PidlockError::InvalidState) => {
                                    prop_assert!(false, "New handle must not return InvalidState");
                                }
                            },
                        }
                    }
                    LockOp::Release(idx) => {
                        let prev_state = oracle_states[idx];
                        let file_before = io.world.borrow().file.clone();
                        let res = handles[idx].release_with(&io);
                        match prev_state {
                            PidlockState::New | PidlockState::Released => {
                                prop_assert!(matches!(res, Err(PidlockError::InvalidState)));
                                prop_assert_eq!(io.world.borrow().file.clone(), file_before);
                            }
                            PidlockState::Acquired => match res {
                                Ok(()) => {
                                    oracle_states[idx] = PidlockState::Released;
                                    prop_assert_eq!(
                                        io.world.borrow().file.clone(),
                                        FakePidFile::Missing
                                    );
                                }
                                Err(PidlockError::File(PidFileError::FailedDelete(..))) => {
                                    // Failed delete keeps handle locked so Drop can still retry.
                                }
                                Err(other) => {
                                    prop_assert!(false, "unexpected release error: {other}");
                                }
                            },
                        }
                    }
                    LockOp::GetOwner(idx) => {
                        let res = handles[idx].get_owner_with(&io);
                        match res {
                            Ok(Some(owner)) => {
                                prop_assert!(io.world.borrow().live_pids.contains(&(owner as i32)));
                            }
                            Ok(None) => {
                                prop_assert_eq!(
                                    io.world.borrow().file.clone(),
                                    FakePidFile::Missing
                                );
                            }
                            Err(PidFileError::Invalid { .. } | PidFileError::IO(..)) => {}
                            Err(PidFileError::FailedDelete(..)) => {}
                            Err(other) => {
                                prop_assert!(false, "unexpected get_owner error: {other}");
                            }
                        }
                    }
                    LockOp::MarkProcessDead(idx) => {
                        io.world.borrow_mut().live_pids.remove(&(pids[idx] as i32));
                    }
                    LockOp::ExternalDelete => {
                        io.world.borrow_mut().file = FakePidFile::Missing;
                    }
                    LockOp::WriteInvalid => {
                        io.world.borrow_mut().file = FakePidFile::Contents("not-a-pid".to_string());
                    }
                    LockOp::WriteCorrupt => {
                        io.world.borrow_mut().file = FakePidFile::Corrupted;
                    }
                    LockOp::FailNextDelete => {
                        io.world.borrow_mut().fail_next_remove = true;
                    }
                }

                for i in 0..2 {
                    prop_assert_eq!(handles[i].state, oracle_states[i]);
                    prop_assert_eq!(handles[i].locked(), oracle_states[i] == PidlockState::Acquired);
                }
            }
        }
    }

    #[test]
    fn os_acquire_owner_and_drop_lifecycle() {
        let (_tmp, pid_path) = make_pid_path();
        {
            let mut pidfile = Pidlock::new(pid_path.clone());
            assert!(!pidfile.locked());
            assert_eq!(pidfile.get_owner().unwrap(), None);

            pidfile.acquire().unwrap();
            assert!(pidfile.locked());
            assert_eq!(pidfile.get_owner().unwrap(), Some(process::id()));
            assert!(pid_path.exists());
        }
        assert!(
            !pid_path.exists(),
            "dropping an acquired Pidlock must remove its pidfile"
        );

        let mut pidfile = Pidlock::new(pid_path.clone());
        pidfile.acquire().unwrap();
        pidfile.release().unwrap();
        assert!(!pidfile.locked());
        assert!(!pid_path.exists());
    }

    #[test]
    fn os_acquire_rejects_live_owner() {
        let (_tmp, pid_path) = make_pid_path();
        let mut orig_pidfile = Pidlock::new(pid_path.clone());
        orig_pidfile.acquire().unwrap();

        let mut second = Pidlock::new(pid_path);
        assert_matches!(second.acquire(), Err(PidlockError::AlreadyOwned));
        assert!(!second.locked());
        orig_pidfile.release().unwrap();
    }

    #[test]
    fn os_release_missing_file_returns_failed_delete() {
        let (_tmp, pid_path) = make_pid_path();
        let mut pidfile = Pidlock::new(pid_path.clone());
        pidfile.acquire().unwrap();
        fs::remove_file(pid_path).unwrap();

        assert_matches!(
            pidfile.release(),
            Err(PidlockError::File(PidFileError::FailedDelete(..)))
        );
    }

    #[test]
    fn os_clears_stale_pid_file_and_acquires() {
        let (_tmp, path) = make_pid_path();
        fs::write(&path, i32::MAX.to_string()).unwrap();

        let mut pidfile = Pidlock::new(path);
        pidfile.acquire().unwrap();
        assert!(pidfile.locked());
        assert_eq!(pidfile.get_owner().unwrap(), Some(process::id()));
    }

    #[test]
    fn os_rejects_invalid_and_corrupted_pid_files() {
        let (_tmp, invalid_path) = make_pid_path();
        fs::write(&invalid_path, "not-a-pid").unwrap();
        let mut invalid_lock = Pidlock::new(invalid_path);
        assert_matches!(
            invalid_lock.acquire(),
            Err(PidlockError::File(PidFileError::Invalid { .. }))
        );

        let (_tmp2, corrupt_path) = make_pid_path();
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&corrupt_path)
            .unwrap();
        file.write_all(&[0xff, 0xff, 0xff, 0xff]).unwrap();
        drop(file);

        let mut corrupt_lock = Pidlock::new(corrupt_path);
        assert_matches!(
            corrupt_lock.acquire(),
            Err(PidlockError::File(PidFileError::IO(..)))
        );
    }
}
