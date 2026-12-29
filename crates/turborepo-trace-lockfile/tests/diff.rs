#![allow(clippy::unwrap_used, clippy::expect_used)]

use turborepo_trace_lockfile::{Lockfile, LockfileKind, diff, parse};

fn pnpm(src: &str) -> Lockfile {
    parse(LockfileKind::Pnpm, src).unwrap_or_else(|e| panic!("{e}\n{src}"))
}

fn npm(src: &str) -> Lockfile {
    parse(LockfileKind::Npm, src).unwrap_or_else(|e| panic!("{e}\n{src}"))
}

fn yarn(src: &str) -> Lockfile {
    parse(LockfileKind::YarnClassic, src).unwrap_or_else(|e| panic!("{e}\n{src}"))
}

#[macro_use]
#[path = "../../turborepo-lockfiles/tests/support/diff_spec.rs"]
mod diff_spec;

lockfile_diff_spec! {
    api: turborepo_trace_lockfile,
    parse: { pnpm, npm, yarn },
    diff: diff,
}
