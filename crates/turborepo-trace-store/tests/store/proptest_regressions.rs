use proptest::test_runner::{FailurePersistence, FileFailurePersistence};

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
