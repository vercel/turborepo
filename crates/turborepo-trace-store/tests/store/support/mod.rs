//! Test support: the synthetic monorepo generator and its PRNG.
// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

pub(crate) mod monorepo;

/// A small deterministic PRNG (xorshift64*), so generated inputs are identical
/// across runs and machines.
#[derive(Clone, Debug)]
pub(crate) struct Rng(u64);

impl Rng {
    /// Creates a generator; a zero seed is replaced by a constant.
    pub(crate) fn new(seed: u64) -> Self {
        Rng(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    /// Next 64 random bits.
    pub(crate) fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A value in `0..n` (`0` when `n == 0`).
    pub(crate) fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }
}

use std::path::Path;

/// The JavaScript workspace members a fixture declares, as the host supplies
/// them to a build.
pub(crate) fn members(root: &Path) -> turborepo_trace_store::workspace::Members {
    turborepo_trace_store::workspace::Members(std::sync::Arc::new(
        turborepo_trace_store::workspace::ListedMembers {
            js: turborepo_trace_testkit::declared_workspace_dirs(root),
            cargo: None,
            model: turborepo_trace_testkit::repo_model(root),
        },
    ))
}
