//! Extracting a config's values must not copy the enclosing config into every
//! item: a generator config with N entries stays O(N) memory instead of growing
//! to O(N²) while `turbo trace` reads it.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    sync::atomic::{AtomicUsize, Ordering},
};

use turborepo_trace_tasks::{
    registry::{RecognizeCx, registry},
    shell,
    spec::TaskSpec,
};

/// Entries in the config. Each one is two extracted values, so a per-value copy
/// of the config is what makes memory quadratic.
const ENTRIES: usize = 1000;

/// Ceiling for [`ENTRIES`]'s config, which costs about 2 MB with the enclosing
/// config shared. A copy per value costs hundreds of megabytes at this size.
const BUDGET: usize = 64 * 1024 * 1024;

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
    let dir = std::env::temp_dir().join(format!("tt-config-scope-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = String::from("version: \"2\"\nsql:\n");
    for i in 0..ENTRIES {
        config.push_str(&format!(
            "  - engine: postgresql\n    schema: db/schema-{i}.sql\n    queries: \
             db/query-{i}.sql\n"
        ));
    }
    std::fs::write(dir.join("sqlc.yaml"), config).unwrap();
    let env = BTreeMap::new();
    let cmd = shell::parse("sqlc generate", &dir, &env).commands.remove(0);
    let cx = RecognizeCx {
        repo_root: &dir,
        package_root: &dir,
        env: &env,
        task_name: None,
        scripts: &[],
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
    std::fs::remove_dir_all(&dir).unwrap();
}
