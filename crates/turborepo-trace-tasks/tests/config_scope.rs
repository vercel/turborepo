//! Extracting a config's values must not copy the enclosing config into every
//! item: a generator config with N entries stays O(N) memory instead of growing
//! to O(N²) while `turbo trace` reads it.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use turborepo_trace_tasks::{
    registry::{Budget, RecognizeCx, registry},
    shell,
    spec::TaskSpec,
};

fn test_fs() -> &'static turborepo_trace_core::Fsx {
    Box::leak(Box::new(turborepo_trace_core::Fsx::default()))
}

/// Entries in the config. Each one is two extracted values, so a per-value copy
/// of the config is what makes memory quadratic.
const ENTRIES: usize = 1000;

/// Ceiling for [`ENTRIES`]'s config, which costs about 2 MB with the enclosing
/// config shared. A copy per value costs hundreds of megabytes at this size.
const BUDGET: usize = 64 * 1024 * 1024;

/// A directory of our own in the system temporary directory, removed when the
/// test ends. `create_dir` refuses a path that exists, so a directory another
/// local user prepared is never written into, and the mode keeps them from
/// writing into ours.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let base = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        for attempt in 0..1024 {
            let dir = base.join(format!(
                "tt-config-scope-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let private = std::fs::Permissions::from_mode(0o700);
                        std::fs::set_permissions(&dir, private).unwrap();
                    }
                    return Self(dir);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("could not create {}: {e}", dir.display()),
            }
        }
        panic!("no unused name for a temporary directory in the system temp dir");
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// Writes `contents` to `name` in this directory. `create_new` refuses an
    /// entry that is already there, so a link another local user planted is
    /// never written through.
    fn write_file(&self, name: &str, contents: &str) {
        let path = self.0.join(name);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.write_all(contents.as_bytes()).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The live heap, and its high-water mark, so one extraction can be measured.
struct Counted;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

impl Counted {
    fn add(n: usize) {
        let live = LIVE.fetch_add(n, Ordering::Relaxed) + n;
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            Self::add(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            Self::add(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(p, layout) }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, new) };
        if !q.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            Self::add(new);
        }
        q
    }
}

#[global_allocator]
static GLOBAL: Counted = Counted;

#[test]
fn a_large_config_is_extracted_without_copying_it_per_value() {
    let dir = TempDir::new();
    let mut config = String::from("version: \"2\"\nsql:\n");
    for i in 0..ENTRIES {
        config.push_str(&format!(
            "  - engine: postgresql\n    schema: db/schema-{i}.sql\n    queries: \
             db/query-{i}.sql\n"
        ));
    }
    dir.write_file("sqlc.yaml", &config);
    let env = BTreeMap::new();
    let cmd = shell::parse("sqlc generate", dir.path(), &env)
        .commands
        .remove(0);
    let __ws_152 =
        turborepo_trace_tasks::sources::Workspace::from_roots(dir.path(), Vec::<String>::new());
    let cx = RecognizeCx {
        workspace: &__ws_152,
        repo_root: dir.path(),
        package_root: dir.path(),
        env: &env,
        task_name: None,
        scripts: &[],
        depth: 0,
        budget: &Budget::default(),
        fs: test_fs(),
    };
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let mut out = TaskSpec::default();
    registry().recognize(&cmd, &cx, &mut out);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    out.normalize();
    assert_eq!(out.inputs.len(), ENTRIES * 2);
    assert!(
        peak < BUDGET,
        "{ENTRIES} entries peaked at {} MB, over the {} MB budget",
        peak / (1024 * 1024),
        BUDGET / (1024 * 1024)
    );
}
