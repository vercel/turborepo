//! A script that duplicates a variable in sequential assignments (`A=$A$A`)
//! asks the shell parser for exponentially more memory than its source, since
//! each assignment stores the whole expanded value and the next one copies it
//! twice. Parsing stays within a fixed budget: past it the variable is
//! dropped and the word is a dynamic shell uncertainty.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use turborepo_trace_tasks::shell;

/// Doublings in the reported script. Each line is eight bytes of source, so
/// twenty of them fit in a couple hundred bytes of `package.json`, while the
/// unbounded parser holds 10 × 2²⁰ bytes of the value at the last one.
const DOUBLINGS: usize = 22;

/// Ceiling for parsing that script, which costs a few hundred kB. The
/// unbounded parser peaks tens of megabytes here and doubles for every
/// assignment added.
const BUDGET: usize = 16 * 1024 * 1024;

/// The live heap, and its high-water mark, so one parse can be measured.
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

/// A seed assignment followed by one that doubles the value per line.
fn doubling_script(doublings: usize) -> String {
    let mut script = String::from("A=0123456789\n");
    for _ in 0..doublings {
        script.push_str("A=$A$A\n");
    }
    script.push_str("node build.js $A\n");
    script
}

#[test]
fn a_doubling_script_stays_within_the_expansion_budget() {
    let script = doubling_script(DOUBLINGS);
    let env = BTreeMap::new();
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let parsed = shell::parse(&script, Path::new("/r/pkg"), &env);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    assert!(
        peak < BUDGET,
        "{DOUBLINGS} doublings peaked at {} MB, over the {} MB budget",
        peak / (1024 * 1024),
        BUDGET / (1024 * 1024)
    );
    assert!(!parsed.uncertainties.is_empty());
    assert!(parsed.expansion_budget_exhausted);
}
