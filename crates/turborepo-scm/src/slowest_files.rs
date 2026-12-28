//! A small, concurrently-writable structure that tracks the files that take
//! the longest to hash. Hashing reads file contents, so a single large file
//! (e.g. a multi-GB untracked temp file) can dominate startup time. When a
//! consumer such as the file watcher times out waiting for hashing to finish,
//! it can snapshot this structure to point at the likely culprit — including
//! files that are *still being hashed* (the most likely cause of a hang).

use std::{
    cmp::Reverse,
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use turbopath::RelativeUnixPathBuf;

const TOP_N_COMPLETED: usize = 5;

#[derive(Debug, Clone)]
pub struct SlowestFile {
    /// Path relative to the git root (i.e. project-relative), as recorded by
    /// the hashing loop.
    pub path: RelativeUnixPathBuf,
    /// Final hashing duration, or for an in-flight file the time elapsed so
    /// far at the moment of the snapshot.
    pub duration: Duration,
    /// Whether the file was still being hashed when snapshotted.
    pub in_flight: bool,
}

#[derive(Debug, Default)]
struct Inner {
    live: HashMap<u64, (RelativeUnixPathBuf, Instant)>,
    completed: Vec<(RelativeUnixPathBuf, Duration)>,
}

/// Tracks the slowest-to-hash files. Cheap to share via `Arc`; the hot path
/// only locks briefly, and a completed file is only inserted when it beats the
/// current Nth-slowest.
#[derive(Debug, Default)]
pub struct SlowestFiles {
    next_id: AtomicU64,
    inner: Mutex<Inner>,
}

/// RAII guard returned by [`SlowestFiles::start`]. Records the file's hashing
/// duration when dropped, so the caller can't forget to mark completion.
pub struct HashGuard<'a> {
    files: &'a SlowestFiles,
    id: u64,
}

impl Drop for HashGuard<'_> {
    fn drop(&mut self) {
        self.files.finish(self.id);
    }
}

impl SlowestFiles {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that hashing of `path` has started. The returned guard records
    /// the elapsed duration when it is dropped.
    #[must_use]
    pub fn start(&self, path: RelativeUnixPathBuf) -> HashGuard<'_> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut inner) = self.inner.lock() {
            inner.live.insert(id, (path, Instant::now()));
        }
        HashGuard { files: self, id }
    }

    fn finish(&self, id: u64) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let Some((path, started)) = inner.live.remove(&id) else {
            return;
        };
        let elapsed = started.elapsed();

        if inner.completed.len() == TOP_N_COMPLETED {
            match inner.completed.last() {
                Some((_, min)) if elapsed <= *min => return,
                _ => {
                    inner.completed.pop();
                }
            }
        }
        let pos = inner.completed.partition_point(|(_, d)| *d > elapsed);
        inner.completed.insert(pos, (path, elapsed));
    }

    /// Snapshot the slowest files by duration including in-flight files (using
    /// its elapsed-so-far) plus the [`TOP_N_COMPLETED`], sorted slowest-first.
    pub fn snapshot(&self) -> Vec<SlowestFile> {
        let now = Instant::now();
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };

        let mut files: Vec<_> = inner
            .live
            .values()
            .map(|(path, started)| SlowestFile {
                path: path.clone(),
                duration: now.saturating_duration_since(*started),
                in_flight: true,
            })
            .chain(inner.completed.iter().map(|(path, duration)| SlowestFile {
                path: path.clone(),
                duration: *duration,
                in_flight: false,
            }))
            .collect();
        files.sort_by_key(|f| Reverse(f.duration));
        files
    }
}

#[cfg(test)]
mod test {
    use turbopath::RelativeUnixPathBuf;

    use super::{SlowestFiles, TOP_N_COMPLETED};

    fn p(s: &str) -> RelativeUnixPathBuf {
        RelativeUnixPathBuf::new(s).unwrap()
    }

    #[test]
    fn in_flight_files_appear_in_snapshot() {
        let sf = SlowestFiles::new();
        let _guard = sf.start(p("big.tmp"));
        let snap = sf.snapshot();
        assert_eq!(snap.len(), 1);
        assert!(snap[0].in_flight);
        assert_eq!(snap[0].path, p("big.tmp"));
    }

    #[test]
    fn finished_files_move_to_completed() {
        let sf = SlowestFiles::new();
        drop(sf.start(p("a")));
        let snap = sf.snapshot();
        assert_eq!(snap.len(), 1);
        assert!(!snap[0].in_flight);
    }

    #[test]
    fn completed_is_bounded_to_top_n() {
        let sf = SlowestFiles::new();
        for i in 0..(TOP_N_COMPLETED + 10) {
            drop(sf.start(p(&format!("f{i}"))));
        }
        let snap = sf.snapshot();
        assert_eq!(snap.len(), TOP_N_COMPLETED);
    }

    #[test]
    fn longest_running_in_flight_file_ranks_first() {
        let sf = SlowestFiles::new();
        let _slow = sf.start(p("slow"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(sf.start(p("fast")));
        let snap = sf.snapshot();
        assert_eq!(snap[0].path, p("slow"));
        assert!(snap[0].in_flight);
    }

    #[test]
    fn slow_completed_file_outranks_fresh_in_flight() {
        let sf = SlowestFiles::new();
        let slow = sf.start(p("slow"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(slow);
        let _fresh = sf.start(p("fresh"));
        let snap = sf.snapshot();
        assert_eq!(snap[0].path, p("slow"));
        assert!(!snap[0].in_flight);
    }
}
