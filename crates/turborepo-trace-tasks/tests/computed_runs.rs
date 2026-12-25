//! A command with many computed task references (`turbo run $A $A …`) records
//! one computed/unknown classification, not a copy of the whole command line
//! per reference: recognizing compact script text costs memory linear in its
//! length, not quadratic.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use turborepo_trace_tasks::{
    registry::{Budget, Recognition, RecognizeCx, registry},
    shell,
    spec::{TaskSpec, TestRun},
};

fn test_fs() -> &'static turborepo_trace_core::Fsx {
    Box::leak(Box::new(turborepo_trace_core::Fsx::default()))
}

/// Computed task arguments in one script line: about 15 kB of `package.json`
/// text, which is what turns a copy of the command per reference into tens of
/// megabytes.
const REFERENCES: usize = 5_000;

/// Ceiling for recognizing [`REFERENCES`]' arguments, which costs a few MB.
/// A copy of the command text per computed reference costs tens of MB at this
/// length and grows quadratically.
const BUDGET: usize = 32 * 1024 * 1024;

/// Serializes the measurement windows that reset the process-global [`PEAK`].
static MEASURE: Mutex<()> = Mutex::new(());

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

/// Recognizes `script` as the command line of a package script and returns the
/// recognized spec and the peak allocation during recognition.
fn recognize(script: &str) -> (Recognition, TaskSpec, usize) {
    let _measured = MEASURE.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir();
    let env = BTreeMap::new();
    let cmd = shell::parse(script, &dir, &env).commands.remove(0);
    let __ws_91 = turborepo_trace_tasks::sources::Workspace::from_roots(&dir, Vec::<String>::new());
    let cx = RecognizeCx {
        workspace: &__ws_91,
        repo_root: &dir,
        package_root: &dir,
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
    let rep = registry().recognize(&cmd, &cx, &mut out);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    out.normalize();
    (rep.recognition, out, peak)
}

#[test]
fn computed_task_arguments_share_one_diagnostic() {
    for script in [
        format!("turbo run {}", "$A ".repeat(REFERENCES)),
        format!("turbo test {}", "$A ".repeat(REFERENCES)),
    ] {
        let (recognition, out, peak) = recognize(&script);
        assert_eq!(recognition, Recognition::Partial);
        let classified = out
            .runs
            .iter()
            .filter(|r| matches!(r, TestRun::Computed { .. } | TestRun::Unknown { .. }))
            .count();
        assert_eq!(
            classified, 1,
            "one classification per command: {:?}",
            out.runs
        );
        assert!(
            peak < BUDGET,
            "{REFERENCES} computed references peaked at {} MB, over the {} MB budget",
            peak / (1024 * 1024),
            BUDGET / (1024 * 1024)
        );
    }
}

/// A runtime-selected package-manager script still records the computed task
/// reference and any literal test-runner prefix in the command.
#[test]
fn a_computed_jest_script_keeps_its_literal_test_launch() {
    for script in ["pnpm run jest:$SHARD", "npm run \"jest:$SHARD\""] {
        let (recognition, out, _) = recognize(script);
        assert_eq!(recognition, Recognition::Partial, "{script}");
        assert!(
            out.runs
                .iter()
                .any(|r| matches!(r, TestRun::Computed { .. })),
            "{script}: {:?}",
            out.runs
        );
        assert!(
            out.runs.iter().any(|r| matches!(
                r,
                TestRun::Tests { framework, .. } if framework == "jest"
            )),
            "{script}: {:?}",
            out.runs
        );
    }
}
