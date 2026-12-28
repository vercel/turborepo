//! Where the cases proptest found and that are checked in live: proptest
//! derives the file from the module's source path, so a merged program keeps
//! them under `tests/proptest-regressions/`, beside this entry file. A module
//! that moves without its file still passes, it simply replays nothing, so
//! this test reads the file back through proptest's own resolution.

use proptest::test_runner::{FailurePersistence, FileFailurePersistence};

/// The modules that check in the cases proptest found.
#[test]
fn the_checked_in_cases_are_where_proptest_reads_them() {
    for source in [
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/store/compose.rs"),
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/store/cutoff.rs"),
    ] {
        let seeds = FileFailurePersistence::default().load_persisted_failures2(Some(source));
        assert!(
            !seeds.is_empty(),
            "{source}: proptest reads no persisted case from beside it"
        );
    }
}
