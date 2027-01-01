use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, SystemTime},
};

use notify::{
    Event, EventHandler, EventKind,
    event::{CreateKind, DataChange, ModifyKind, RemoveKind},
};

const MAX_CONTENT_COMPARE_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
enum FileState {
    Missing,
    Present(FileFingerprint),
    Unreadable(std::io::ErrorKind),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    content: Option<Box<[u8]>>,
}

struct SharedState {
    watched: HashMap<PathBuf, FileState>,
    stopped: bool,
}

/// Watches exact Git control file paths outside the repository root without
/// subscribing their parent directories (such as `$HOME`) to a recursive OS
/// watcher.
pub(crate) struct ControlFileWatcher {
    shared: Arc<(Mutex<SharedState>, Condvar)>,
    poll_interval: Duration,
    event_handler: Option<Box<dyn EventHandler>>,
    thread: Option<JoinHandle<()>>,
}

impl ControlFileWatcher {
    pub(crate) fn new<F: EventHandler>(
        paths: HashSet<PathBuf>,
        poll_interval: Duration,
        event_handler: F,
    ) -> std::io::Result<Self> {
        let watched: HashMap<PathBuf, FileState> = paths
            .into_iter()
            .map(|path| {
                let state = snapshot_file(&path);
                (path, state)
            })
            .collect();
        let has_paths = !watched.is_empty();
        let mut watcher = Self {
            shared: Arc::new((
                Mutex::new(SharedState {
                    watched,
                    stopped: false,
                }),
                Condvar::new(),
            )),
            poll_interval,
            event_handler: Some(Box::new(event_handler)),
            thread: None,
        };
        if has_paths {
            watcher.ensure_thread_started()?;
        }
        Ok(watcher)
    }

    pub(crate) fn reconcile(&mut self, desired: HashSet<PathBuf>) -> std::io::Result<()> {
        let (lock, condvar) = &*self.shared;
        let additions: Vec<PathBuf> = {
            let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.watched.retain(|path, _| desired.contains(path));
            desired
                .iter()
                .filter(|path| !state.watched.contains_key(*path))
                .cloned()
                .collect()
        };

        let new_snapshots: Vec<(PathBuf, FileState)> = additions
            .into_iter()
            .map(|path| {
                let state = snapshot_file(&path);
                (path, state)
            })
            .collect();

        let has_paths = {
            let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for (path, snapshot) in new_snapshots {
                state.watched.insert(path, snapshot);
            }
            condvar.notify_all();
            !state.watched.is_empty()
        };

        if has_paths {
            self.ensure_thread_started()?;
        }
        Ok(())
    }

    fn ensure_thread_started(&mut self) -> std::io::Result<()> {
        if self.thread.is_some() {
            return Ok(());
        }
        let shared = self.shared.clone();
        let poll_interval = self.poll_interval;
        let event_handler = self.event_handler.take().ok_or_else(|| {
            std::io::Error::other("control-file watcher event handler already consumed")
        })?;
        let handle = thread::Builder::new()
            .name("turbo control-file watcher".to_string())
            .spawn(move || poll_loop(shared, poll_interval, event_handler))?;
        self.thread = Some(handle);
        Ok(())
    }
}

impl Drop for ControlFileWatcher {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.shared;
        {
            let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.stopped = true;
            condvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) fn external_control_paths(repo_root: &Path, controls: &[PathBuf]) -> HashSet<PathBuf> {
    let canonical_root = std::fs::canonicalize(repo_root).ok();
    controls
        .iter()
        .filter(|control| {
            !control.starts_with(repo_root)
                && canonical_root
                    .as_deref()
                    .is_none_or(|canonical| !control.starts_with(canonical))
        })
        .cloned()
        .collect()
}

fn poll_loop(
    shared: Arc<(Mutex<SharedState>, Condvar)>,
    poll_interval: Duration,
    mut event_handler: Box<dyn EventHandler>,
) {
    let (lock, condvar) = &*shared;
    loop {
        let paths: Vec<PathBuf> = {
            let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !state.stopped && state.watched.is_empty() {
                state = condvar
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if state.stopped {
                return;
            }
            let (guard, _) = condvar
                .wait_timeout(state, poll_interval)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.stopped {
                return;
            }
            guard.watched.keys().cloned().collect()
        };

        let snapshots: Vec<(PathBuf, FileState)> = paths
            .into_iter()
            .map(|path| {
                let state = snapshot_file(&path);
                (path, state)
            })
            .collect();

        let events: Vec<Event> = {
            let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.stopped {
                return;
            }
            let mut events = Vec::new();
            for (path, current) in snapshots {
                if let Some(previous) = state.watched.get_mut(&path)
                    && let Some(event) = transition_event(&path, previous, &current)
                {
                    *previous = current;
                    events.push(event);
                }
            }
            events
        };

        for event in events {
            event_handler.handle_event(Ok(event));
        }
    }
}

fn snapshot_file(path: &Path) -> FileState {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return FileState::Missing;
        }
        Err(error) => return FileState::Unreadable(error.kind()),
    };

    let len = metadata.len();
    let content = if metadata.is_file() && len <= MAX_CONTENT_COMPARE_BYTES {
        read_bounded_content(path)
    } else {
        None
    };

    #[cfg(unix)]
    let (dev, ino, ctime, ctime_nsec) = {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };

    FileState::Present(FileFingerprint {
        len,
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        dev,
        #[cfg(unix)]
        ino,
        #[cfg(unix)]
        ctime,
        #[cfg(unix)]
        ctime_nsec,
        content,
    })
}

fn read_bounded_content(path: &Path) -> Option<Box<[u8]>> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_CONTENT_COMPARE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 <= MAX_CONTENT_COMPARE_BYTES {
        Some(bytes.into_boxed_slice())
    } else {
        None
    }
}

fn transition_event(path: &Path, previous: &FileState, current: &FileState) -> Option<Event> {
    if previous == current {
        return None;
    }
    let kind = match (previous, current) {
        (FileState::Missing, FileState::Present(_)) => EventKind::Create(CreateKind::File),
        (FileState::Present(_), FileState::Missing) => EventKind::Remove(RemoveKind::File),
        _ => EventKind::Modify(ModifyKind::Data(DataChange::Any)),
    };
    Some(Event::new(kind).add_path(path.to_path_buf()))
}
