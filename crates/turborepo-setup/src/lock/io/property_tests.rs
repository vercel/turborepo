use std::{collections::BTreeSet, fs};

use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};

use super::super::{
    LOCK_NAME, Lock, Snapshot, StorageError, WriteOutcome, probe_native_in, records, write,
};
use crate::lock::{
    Document, Ecosystems,
    test_state::{
        RepoState, Transition, arb_ecosystems, arb_repo_state, arb_transition, lock_from_snapshot,
        normalized_declaration_map,
    },
};

const DEFAULT_IO_CASES: u32 = 48;
const EXTENDED_IO_CASES: u32 = 384;

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(file!()),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })
}

fn check_snapshot_and_io_transition(
    ecosystems: Ecosystems,
    initial: RepoState,
    transitions: Vec<Transition>,
    bundled_npm: bool,
) -> Result<(), TestCaseError> {
    let root = initial.init_repo();
    let snap_a = Snapshot::capture_with(root.path(), ecosystems).unwrap();

    // `probe_native_in` covers every native tool except Python (which Snapshot
    // adds on top when `ecosystems.python` is enabled).
    let probed_a = probe_native_in(root.path(), ecosystems).unwrap();
    let mut snap_non_python = normalized_declaration_map(snap_a.declarations());
    snap_non_python.remove("python");
    prop_assert_eq!(normalized_declaration_map(&probed_a), snap_non_python);

    let lock_a = lock_from_snapshot(&snap_a, None, 1, bundled_npm);
    let canonical_a = lock_a.canonical_bytes().unwrap();
    prop_assert_eq!(canonical_a.last(), Some(&b'\n'));
    prop_assert_eq!(&Lock::parse(&canonical_a).unwrap(), &lock_a);

    let mut reordered_doc: Document = lock_a.document().clone();
    for tool in reordered_doc.tools.values_mut() {
        tool.declarations.reverse();
    }
    let reordered_lock = Lock::new(reordered_doc).unwrap();
    prop_assert_eq!(&reordered_lock.canonical_bytes().unwrap(), &canonical_a);
    let compact_reordered = serde_json::to_vec(reordered_lock.document()).unwrap();
    prop_assert!(records(Some(&compact_reordered), &canonical_a));
    prop_assert!(lock_a.matches_native(snap_a.declarations()).unwrap());
    prop_assert!(snap_a.matches_additional(&lock_a));
    prop_assert!(snap_a.additional_drift(&lock_a).is_empty());

    prop_assert_eq!(snap_a.commit(&lock_a).unwrap(), WriteOutcome::Written);
    prop_assert_eq!(
        &fs::read(root.path().join(LOCK_NAME)).unwrap(),
        &canonical_a
    );
    prop_assert!(matches!(
        snap_a.commit(&lock_a),
        Err(StorageError::Conflict)
    ));
    let published = snap_a.after_publication(&lock_a).unwrap();
    published.ensure_current().unwrap();
    prop_assert_eq!(published.commit(&lock_a).unwrap(), WriteOutcome::Unchanged);

    fs::write(root.path().join(LOCK_NAME), &compact_reordered).unwrap();
    prop_assert_eq!(
        write(root.path(), &lock_a).unwrap(),
        WriteOutcome::Unchanged
    );
    prop_assert_eq!(
        &fs::read(root.path().join(LOCK_NAME)).unwrap(),
        &compact_reordered
    );
    fs::write(root.path().join(LOCK_NAME), &canonical_a).unwrap();
    published.ensure_current().unwrap();

    let mut next_state = initial.clone();
    for transition in transitions {
        next_state.apply(transition);
    }
    next_state.write_to(root.path());

    let snap_b = Snapshot::capture_with(root.path(), ecosystems).unwrap();
    prop_assert_eq!(snap_b.previous_lock(), Some(&lock_a));

    let expected_native_same = normalized_declaration_map(snap_a.declarations())
        == normalized_declaration_map(snap_b.declarations());
    prop_assert_eq!(
        lock_a.matches_native(snap_b.declarations()).unwrap(),
        expected_native_same
    );

    let expected_additional_drift: BTreeSet<String> = snap_a
        .additional_tools()
        .keys()
        .chain(snap_b.additional_tools().keys())
        .filter(|id| snap_a.additional_tools().get(*id) != snap_b.additional_tools().get(*id))
        .cloned()
        .collect();
    prop_assert_eq!(
        &snap_b.additional_drift(&lock_a),
        &expected_additional_drift
    );
    prop_assert_eq!(
        snap_b.matches_additional(&lock_a),
        expected_additional_drift.is_empty()
    );

    let cas_still_current = published.ensure_current().is_ok();
    if !cas_still_current {
        prop_assert!(matches!(
            published.commit(&lock_a),
            Err(StorageError::Conflict)
        ));
        prop_assert_eq!(
            &fs::read(root.path().join(LOCK_NAME)).unwrap(),
            &canonical_a
        );
    } else {
        prop_assert!(expected_native_same);
        prop_assert!(expected_additional_drift.is_empty());
    }

    let lock_b = lock_from_snapshot(&snap_b, Some(&lock_a), 2, bundled_npm);
    let canonical_b = lock_b.canonical_bytes().unwrap();
    let expected_outcome = if canonical_b == canonical_a {
        WriteOutcome::Unchanged
    } else {
        WriteOutcome::Written
    };
    prop_assert_eq!(snap_b.commit(&lock_b).unwrap(), expected_outcome);
    prop_assert_eq!(
        &fs::read(root.path().join(LOCK_NAME)).unwrap(),
        &canonical_b
    );
    let read_back = Lock::read(root.path()).unwrap();
    prop_assert_eq!(read_back.as_ref(), Some(&lock_b));

    let snap_c = Snapshot::capture_with(root.path(), ecosystems).unwrap();
    prop_assert_eq!(snap_c.commit(&lock_b).unwrap(), WriteOutcome::Unchanged);
    prop_assert_eq!(
        &fs::read(root.path().join(LOCK_NAME)).unwrap(),
        &canonical_b
    );

    Ok(())
}

#[test]
fn proptest_snapshot_declarations_matches_native_and_canonical_writes() {
    proptest!(
        proptest_config(DEFAULT_IO_CASES),
        |(ecosystems in arb_ecosystems(),
          initial in arb_repo_state(),
          transitions in proptest::collection::vec(arb_transition(), 1..=3),
          bundled_npm in any::<bool>())| {
            check_snapshot_and_io_transition(ecosystems, initial, transitions, bundled_npm)?;
        }
    );
}

#[test]
#[ignore = "extended proptest exploration for lock/io snapshots and canonical writes"]
fn extended_snapshot_declarations_and_io_exploration() {
    proptest!(
        proptest_config(EXTENDED_IO_CASES),
        |(ecosystems in arb_ecosystems(),
          initial in arb_repo_state(),
          transitions in proptest::collection::vec(arb_transition(), 1..=3),
          bundled_npm in any::<bool>())| {
            check_snapshot_and_io_transition(ecosystems, initial, transitions, bundled_npm)?;
        }
    );
}
