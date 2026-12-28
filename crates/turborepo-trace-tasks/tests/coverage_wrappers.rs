//! A chain of coverage wrappers (`c8 c8 c8 …`) is one command line, unwrapped
//! in a single frame: recognizing a script of N wrappers costs O(N) memory and
//! time, not a copy of the remaining arguments per wrapper. A script committed
//! with a pathological chain must not be able to exhaust memory.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    sync::atomic::{AtomicUsize, Ordering},
};

use turborepo_trace_tasks::{
    registry::{Budget, Recognition, RecognizeCx, registry},
    shell,
    spec::{TaskSpec, TestRun},
};

fn test_fs() -> &'static turborepo_trace_core::Fsx {
    Box::leak(Box::new(turborepo_trace_core::Fsx::default()))
}

/// Wrappers in the chain: the arguments of a 600 kB script, which is what turns
/// a command copy per wrapper level into hundreds of megabytes.
const WRAPPERS: usize = 200_000;

/// Ceiling for recognizing [`WRAPPERS`]' chain, which costs about 25 MB (the
/// parsed arguments and one shifted copy of them). A copy per wrapper level
/// costs hundreds of megabytes at this length.
const BUDGET: usize = 64 * 1024 * 1024;

/// The live heap, and its high-water mark, so one recognition can be measured.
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

/// Recognizes `script` as the command line of a package script. Nothing is
/// written: the directory only has to be one the command can be resolved
/// against.
fn recognize(script: &str) -> (Recognition, TaskSpec) {
    let dir = std::env::temp_dir();
    let env = BTreeMap::new();
    let cmd = shell::parse(script, &dir, &env).commands.remove(0);
    let __ws_84 = turborepo_trace_tasks::sources::Workspace::from_roots(&dir, Vec::<String>::new());
    let cx = RecognizeCx {
        workspace: &__ws_84,
        repo_root: &dir,
        package_root: &dir,
        env: &env,
        task_name: None,
        scripts: &[],
        depth: 0,
        budget: &Budget::default(),
        fs: test_fs(),
    };
    let mut out = TaskSpec::default();
    let rep = registry().recognize(&cmd, &cx, &mut out);
    out.normalize();
    (rep.recognition, out)
}

#[test]
fn a_long_chain_of_coverage_wrappers_is_unwrapped_in_one_frame() {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let (recognition, out) = recognize(&format!("{}jest", "c8 ".repeat(WRAPPERS)));
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    assert_eq!(recognition, Recognition::Partial);
    assert!(
        out.uncertainties
            .iter()
            .any(|u| u.detail.ends_with("nested too deeply")),
        "the chain stops at the recognition depth: {:?}",
        out.uncertainties
            .iter()
            .map(|u| &u.detail)
            .collect::<Vec<_>>()
    );
    assert!(
        peak < BUDGET,
        "{WRAPPERS} wrappers peaked at {} MB, over the {} MB budget",
        peak / (1024 * 1024),
        BUDGET / (1024 * 1024)
    );
}

#[test]
fn an_ordinary_chain_still_reaches_the_command_it_wraps() {
    let (recognition, out) = recognize("c8 nyc --reporter=lcov jest");
    assert_eq!(recognition, Recognition::Full);
    assert!(
        out.runs
            .iter()
            .any(|r| matches!(r, TestRun::Tests { framework, .. } if framework == "jest")),
        "the wrapped test runner is what the script runs: {:?}",
        out.runs
    );
}

#[test]
fn wrappers_before_another_wrapper_still_count_toward_the_depth_bound() {
    // `env` hands the chain back to recognition one level deeper, so the 14
    // wrappers before it are already past the 16 levels a command may nest.
    let (recognition, out) = recognize(&format!("{}env c8 c8 c8 jest", "c8 ".repeat(14)));
    assert_eq!(recognition, Recognition::Partial);
    assert!(
        out.uncertainties
            .iter()
            .any(|u| u.detail.ends_with("nested too deeply")),
        "the whole chain is one nesting: {:?}",
        out.uncertainties
            .iter()
            .map(|u| &u.detail)
            .collect::<Vec<_>>()
    );
}

#[test]
fn the_wrapper_the_registry_charged_is_not_counted_twice() {
    // 15 wrappers and `jest` are 16 commands, the deepest a tree may nest: the
    // registry charged the first wrapper's level itself.
    let (recognition, out) = recognize(&format!("{}jest", "c8 ".repeat(15)));
    assert_eq!(recognition, Recognition::Full, "{:?}", out.uncertainties);
    // One more wrapper is a 17th command: the chain stops there.
    let (recognition, _) = recognize(&format!("{}jest", "c8 ".repeat(16)));
    assert_eq!(recognition, Recognition::Partial);
}
