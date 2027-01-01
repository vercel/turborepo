use std::{cell::Cell, collections::BTreeSet, fs, io, path::Path};

use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};

use super::*;
use crate::lock::{
    Document, Ecosystems, Lock, Snapshot, WriteOutcome,
    test_state::{
        AdditionalDecl, ConfigFile, GoDecl, GoSource, GoVersionDecl, ManagerDecl, ManagerKind,
        ManagerSource, NodeDecl, NodeRequest, NodeSource, PythonDecl, PythonRequest, PythonSource,
        RepoState, RustChannel, RustDecl, RustSource, Transition, UvDecl, UvRequest, UvSource,
        arb_ecosystems, arb_repo_state, arb_transition, expected_plan, resolve_from_snapshot,
    },
};

const DEFAULT_RECONCILE_CASES: u32 = 48;
const EXTENDED_RECONCILE_CASES: u32 = 384;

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

fn read_lock_bytes(root: &Path) -> Option<Vec<u8>> {
    match fs::read(root.join("turbo.lock")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => panic!("unexpected error reading turbo.lock: {error}"),
    }
}

fn never_resolve(_: Resolution<'_>) -> Result<Lock, Error> {
    panic!("resolver should not be invoked")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepAction {
    Local { offline_fail: bool },
    Refresh { keep_pins: bool, offline_fail: bool },
    Frozen { offline: bool },
    NoLock { offline: bool },
    RepeatOffline,
}

fn arb_step_action() -> impl Strategy<Value = StepAction> {
    prop_oneof![
        4 => any::<bool>().prop_map(|offline_fail| StepAction::Local { offline_fail }),
        2 => (any::<bool>(), any::<bool>()).prop_map(|(keep_pins, offline_fail)| {
            StepAction::Refresh {
                keep_pins,
                offline_fail,
            }
        }),
        2 => any::<bool>().prop_map(|offline| StepAction::Frozen { offline }),
        2 => any::<bool>().prop_map(|offline| StepAction::NoLock { offline }),
        1 => Just(StepAction::RepeatOffline),
    ]
}

fn error_tag(error: &Error) -> (&'static str, Option<BTreeSet<String>>) {
    match error {
        Error::Missing => ("missing", None),
        Error::Drift(ids) => ("drift", Some(ids.clone())),
        Error::Unresolved(ids) => ("unresolved", Some(ids.clone())),
        Error::Unaffected(id) => ("unaffected", Some(BTreeSet::from([id.clone()]))),
        Error::Resolution(_) => ("resolution", None),
        Error::Storage(_) => ("storage", None),
        Error::Lock(_) => ("lock", None),
    }
}

fn assert_repeat_idempotence(
    root: &Path,
    ecosystems: Ecosystems,
    prev_snapshot: &Snapshot,
    committed: &Lock,
) -> Result<(), TestCaseError> {
    let expected_bytes = committed.canonical_bytes().unwrap();
    let on_disk = read_lock_bytes(root);
    prop_assert_eq!(on_disk.as_deref(), Some(expected_bytes.as_slice()));
    let read_back = Lock::read(root).unwrap();
    prop_assert_eq!(read_back.as_ref(), Some(committed));

    let published = prev_snapshot.after_publication(committed).unwrap();
    published.ensure_current().unwrap();

    let fresh = Snapshot::capture_with(root, ecosystems).unwrap();
    prop_assert_eq!(fresh.previous_lock(), Some(committed));

    let proposed = propose(
        &fresh,
        Mode::Local,
        true,
        never_resolve,
        |_| Ok(()),
        || Ok(()),
    )
    .unwrap();
    prop_assert_eq!(&proposed.lock, committed);
    prop_assert_eq!(&proposed.publication, &None);

    for mode in [Mode::Local, Mode::Frozen, Mode::NoLock] {
        let repeated = reconcile(&fresh, mode, true, never_resolve).unwrap();
        prop_assert_eq!(&repeated.lock, committed);
        prop_assert_eq!(
            &repeated.publication,
            &if mode == Mode::Local {
                Some(WriteOutcome::Unchanged)
            } else {
                None
            }
        );
        let bytes_now = read_lock_bytes(root);
        prop_assert_eq!(bytes_now.as_deref(), Some(expected_bytes.as_slice()));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resolve_step(
    input: Resolution<'_>,
    calls: &Cell<usize>,
    expected_plan: &crate::lock::test_state::ExpectedPlan,
    mode: Mode,
    offline: bool,
    offline_fail: bool,
    keep_pins: bool,
    step_gen: u32,
    bundled_npm: bool,
) -> Result<Lock, Error> {
    calls.set(calls.get() + 1);
    assert_eq!(input.version_ids(), &expected_plan.version_ids);
    assert_eq!(input.ownership_ids(), &expected_plan.ownership_ids);
    assert_eq!(input.offline(), offline);
    assert_eq!(input.refresh(), mode == Mode::Refresh);
    if offline_fail && input.offline() {
        return Err(Error::Resolution("offline metadata unavailable".into()));
    }
    if keep_pins
        && mode == Mode::Refresh
        && expected_plan.changed.is_empty()
        && let Some(prev) = input.previous_selection()
    {
        let native_only = Lock::new(Document {
            schema_version: SCHEMA_VERSION,
            tools: prev
                .tools()
                .iter()
                .filter(|(id, _)| input.snapshot().declarations().contains_key(*id))
                .map(|(id, tool)| (id.clone(), tool.clone()))
                .collect(),
        })?;
        return Ok(native_only);
    }
    resolve_from_snapshot(input, step_gen, bundled_npm)
}

fn run_reconcile_history(
    ecosystems: Ecosystems,
    initial: RepoState,
    bundled_npm: bool,
    steps: Vec<(Transition, StepAction)>,
) -> Result<(), TestCaseError> {
    let mut state = initial;
    let root = state.init_repo();
    let mut generation: u32 = 1;

    for (transition, action) in steps {
        if action != StepAction::RepeatOffline {
            state.apply(transition);
            state.write_to(root.path());
        }

        let snapshot = Snapshot::capture_with(root.path(), ecosystems).unwrap();
        let previous = snapshot.previous_lock().cloned();
        let before_bytes = read_lock_bytes(root.path());
        let had_turbo_dir = root.path().join(".turbo").exists();

        let (mode, offline, keep_pins, offline_fail) = match action {
            StepAction::Local { offline_fail } => (Mode::Local, offline_fail, false, offline_fail),
            StepAction::Refresh {
                keep_pins,
                offline_fail,
            } => (Mode::Refresh, offline_fail, keep_pins, offline_fail),
            StepAction::Frozen { offline } => (Mode::Frozen, offline, false, false),
            StepAction::NoLock { offline } => (Mode::NoLock, offline, false, false),
            StepAction::RepeatOffline => (Mode::Local, true, false, true),
        };

        let plan = expected_plan(&snapshot, previous.as_ref(), mode);
        let step_gen = generation;

        let propose_calls = Cell::new(0usize);
        let proposed = propose(
            &snapshot,
            mode,
            offline,
            |input| {
                resolve_step(
                    input,
                    &propose_calls,
                    &plan,
                    mode,
                    offline,
                    offline_fail,
                    keep_pins,
                    step_gen,
                    bundled_npm,
                )
            },
            |_| Ok(()),
            || Ok(()),
        );
        prop_assert_eq!(&read_lock_bytes(root.path()), &before_bytes);
        if !had_turbo_dir {
            prop_assert!(!root.path().join(".turbo").exists());
        }
        prop_assert!(!root.path().join(".turbo/setup-lock/staged").exists());
        if let Ok(outcome) = &proposed {
            prop_assert_eq!(&outcome.publication, &None);
        }

        let needs_resolver = !plan.version_ids.is_empty() || !plan.ownership_ids.is_empty();

        if mode == Mode::Local
            && needs_resolver
            && previous.is_some()
            && let Ok(proposed_ok) = &proposed
            && let Some(unaffected_id) = proposed_ok
                .lock
                .tools()
                .keys()
                .find(|id| {
                    snapshot.declarations().contains_key(*id)
                        && !plan.version_ids.contains(*id)
                        && !plan.ownership_ids.contains(*id)
                })
                .cloned()
        {
            let tampered = {
                let mut doc = Document {
                    schema_version: SCHEMA_VERSION,
                    tools: proposed_ok
                        .lock
                        .tools()
                        .iter()
                        .filter(|(id, _)| snapshot.declarations().contains_key(*id))
                        .map(|(id, tool)| (id.clone(), tool.clone()))
                        .collect(),
                };
                doc.tools.get_mut(&unaffected_id).unwrap().version =
                    crate::lock::test_state::version_for(&unaffected_id, step_gen + 99);
                Lock::new(doc).unwrap()
            };
            let err =
                reconcile(&snapshot, Mode::Local, false, |_| Ok(tampered.clone())).unwrap_err();
            prop_assert_eq!(
                error_tag(&err),
                ("unaffected", Some(BTreeSet::from([unaffected_id])))
            );
            prop_assert_eq!(&read_lock_bytes(root.path()), &before_bytes);
        }

        let reconcile_calls = Cell::new(0usize);
        let reconciled = reconcile(&snapshot, mode, offline, |input| {
            resolve_step(
                input,
                &reconcile_calls,
                &plan,
                mode,
                offline,
                offline_fail,
                keep_pins,
                step_gen,
                bundled_npm,
            )
        });
        prop_assert_eq!(propose_calls.get(), reconcile_calls.get());
        prop_assert!(!root.path().join(".turbo/setup-lock/staged").exists());

        if mode == Mode::Frozen && previous.is_none() {
            prop_assert_eq!(reconcile_calls.get(), 0);
            prop_assert!(matches!(proposed, Err(Error::Missing)));
            prop_assert!(matches!(reconciled, Err(Error::Missing)));
            prop_assert_eq!(&read_lock_bytes(root.path()), &before_bytes);
            if !had_turbo_dir {
                prop_assert!(!root.path().join(".turbo").exists());
            }
            continue;
        }
        if !plan.changed.is_empty()
            && (mode == Mode::Frozen || (mode == Mode::NoLock && previous.is_some()))
        {
            prop_assert_eq!(reconcile_calls.get(), 0);
            prop_assert_eq!(
                error_tag(proposed.as_ref().unwrap_err()),
                ("drift", Some(plan.changed.clone()))
            );
            prop_assert_eq!(
                error_tag(reconciled.as_ref().unwrap_err()),
                ("drift", Some(plan.changed.clone()))
            );
            prop_assert_eq!(&read_lock_bytes(root.path()), &before_bytes);
            continue;
        }

        prop_assert_eq!(reconcile_calls.get(), usize::from(needs_resolver));

        if needs_resolver && offline_fail && offline {
            prop_assert!(matches!(proposed, Err(Error::Resolution(_))));
            prop_assert!(matches!(reconciled, Err(Error::Resolution(_))));
            prop_assert_eq!(&read_lock_bytes(root.path()), &before_bytes);
            continue;
        }

        let proposed = proposed.unwrap();
        let reconciled = reconciled.unwrap();
        prop_assert_eq!(&proposed.lock, &reconciled.lock);

        let expected_ids: BTreeSet<String> = snapshot
            .declarations()
            .keys()
            .chain(snapshot.additional_tools().keys())
            .cloned()
            .collect();
        let actual_ids: BTreeSet<String> = reconciled.lock.tools().keys().cloned().collect();
        prop_assert_eq!(actual_ids, expected_ids);

        for (id, expected_add) in snapshot.additional_tools() {
            prop_assert_eq!(&reconciled.lock.tools()[id], expected_add);
        }

        if let Some(prev) = &previous {
            for (id, tool) in reconciled.lock.tools() {
                if !plan.version_ids.contains(id)
                    && !plan.ownership_ids.contains(id)
                    && !snapshot.additional_tools().contains_key(id)
                {
                    prop_assert_eq!(tool, &prev.tools()[id]);
                }
            }
        }

        match mode {
            Mode::Local | Mode::Refresh => {
                let expected_pub = if previous.as_ref() == Some(&reconciled.lock) {
                    WriteOutcome::Unchanged
                } else {
                    WriteOutcome::Written
                };
                prop_assert_eq!(reconciled.publication, Some(expected_pub));
                assert_repeat_idempotence(root.path(), ecosystems, &snapshot, &reconciled.lock)?;
            }
            Mode::Frozen | Mode::NoLock => {
                prop_assert_eq!(reconciled.publication, None);
                prop_assert_eq!(read_lock_bytes(root.path()), before_bytes);
                if !had_turbo_dir {
                    prop_assert!(!root.path().join(".turbo").exists());
                }
            }
        }

        if needs_resolver {
            generation += 1;
        }
    }

    Ok(())
}

#[test]
fn exhaustive_mode_and_lock_presence_matrix() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum DriftKind {
        None,
        Changed,
        Relocated,
    }

    let base = RepoState {
        node: Some(NodeDecl {
            source: NodeSource::Nvmrc,
            request: NodeRequest::V24,
        }),
        manager: Some(ManagerDecl {
            kind: ManagerKind::Pnpm,
            source: ManagerSource::PackageManager,
            variant: 0,
        }),
        additional: AdditionalDecl {
            config: ConfigFile::TurboJson,
            tool_a: Some(0),
            tool_b: None,
        },
        ..RepoState::empty()
    };

    for mode in [Mode::Local, Mode::Refresh, Mode::Frozen, Mode::NoLock] {
        for offline in [false, true] {
            let root = base.init_repo();
            let snap = Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap();
            let expected_ids = BTreeSet::from(["node".to_string(), "pnpm".to_string()]);

            let propose_res = propose(
                &snap,
                mode,
                offline,
                |input| {
                    assert_eq!(input.version_ids(), &expected_ids);
                    assert!(input.ownership_ids().is_empty());
                    assert_eq!(input.offline(), offline);
                    assert_eq!(input.refresh(), mode == Mode::Refresh);
                    resolve_from_snapshot(input, 1, false)
                },
                |_| Ok(()),
                || Ok(()),
            );
            assert!(read_lock_bytes(root.path()).is_none());
            assert!(!root.path().join(".turbo").exists());

            let reconcile_res = reconcile(&snap, mode, offline, |input| {
                assert_eq!(input.version_ids(), &expected_ids);
                assert!(input.ownership_ids().is_empty());
                assert_eq!(input.offline(), offline);
                assert_eq!(input.refresh(), mode == Mode::Refresh);
                resolve_from_snapshot(input, 1, false)
            });

            match mode {
                Mode::Frozen => {
                    assert!(matches!(propose_res, Err(Error::Missing)));
                    assert!(matches!(reconcile_res, Err(Error::Missing)));
                    assert!(read_lock_bytes(root.path()).is_none());
                    assert!(!root.path().join(".turbo").exists());
                }
                Mode::NoLock => {
                    let p = propose_res.unwrap();
                    let r = reconcile_res.unwrap();
                    assert_eq!(p.lock, r.lock);
                    assert_eq!(p.publication, None);
                    assert_eq!(r.publication, None);
                    assert!(read_lock_bytes(root.path()).is_none());
                    assert!(!root.path().join(".turbo").exists());
                }
                Mode::Local | Mode::Refresh => {
                    let p = propose_res.unwrap();
                    let r = reconcile_res.unwrap();
                    assert_eq!(p.lock, r.lock);
                    assert_eq!(p.publication, None);
                    assert_eq!(r.publication, Some(WriteOutcome::Written));
                    assert_eq!(
                        read_lock_bytes(root.path()).unwrap(),
                        r.lock.canonical_bytes().unwrap()
                    );
                }
            }
        }
    }

    for mode in [Mode::Local, Mode::Refresh, Mode::Frozen, Mode::NoLock] {
        for drift in [DriftKind::None, DriftKind::Changed, DriftKind::Relocated] {
            for offline in [false, true] {
                let mut state = base.clone();
                let root = state.init_repo();
                let init_snap = Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap();
                let initial_lock = reconcile(&init_snap, Mode::Local, false, |input| {
                    resolve_from_snapshot(input, 1, false)
                })
                .unwrap()
                .lock;
                let before_bytes = read_lock_bytes(root.path()).unwrap();

                match drift {
                    DriftKind::None => {}
                    DriftKind::Changed => {
                        state.node = Some(NodeDecl {
                            source: NodeSource::Nvmrc,
                            request: NodeRequest::V25,
                        });
                        state.write_to(root.path());
                    }
                    DriftKind::Relocated => {
                        state.node = Some(NodeDecl {
                            source: NodeSource::NodeVersion,
                            request: NodeRequest::V24,
                        });
                        state.write_to(root.path());
                    }
                }

                let snap = Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap();
                let calls = Cell::new(0usize);
                let res = reconcile(&snap, mode, offline, |input| {
                    calls.set(calls.get() + 1);
                    assert_eq!(input.offline(), offline);
                    assert_eq!(input.refresh(), mode == Mode::Refresh);
                    resolve_from_snapshot(input, 2, false)
                });

                match (mode, drift) {
                    (Mode::Frozen | Mode::NoLock, DriftKind::Changed | DriftKind::Relocated) => {
                        assert_eq!(calls.get(), 0);
                        assert_eq!(
                            error_tag(res.as_ref().unwrap_err()),
                            ("drift", Some(BTreeSet::from(["node".into()])))
                        );
                        assert_eq!(read_lock_bytes(root.path()).unwrap(), before_bytes);
                    }
                    (Mode::Frozen | Mode::NoLock, DriftKind::None) => {
                        assert_eq!(calls.get(), 0);
                        let outcome = res.unwrap();
                        assert_eq!(outcome.lock, initial_lock);
                        assert_eq!(outcome.publication, None);
                        assert_eq!(read_lock_bytes(root.path()).unwrap(), before_bytes);
                    }
                    (Mode::Local, DriftKind::None) => {
                        assert_eq!(calls.get(), 0);
                        let outcome = res.unwrap();
                        assert_eq!(outcome.lock, initial_lock);
                        assert_eq!(outcome.publication, Some(WriteOutcome::Unchanged));
                        assert_eq!(read_lock_bytes(root.path()).unwrap(), before_bytes);
                    }
                    (Mode::Local, DriftKind::Changed | DriftKind::Relocated) => {
                        assert_eq!(calls.get(), 1);
                        let outcome = res.unwrap();
                        assert_eq!(outcome.publication, Some(WriteOutcome::Written));
                        assert_eq!(outcome.lock.tools()["pnpm"], initial_lock.tools()["pnpm"]);
                        assert_eq!(
                            outcome.lock.tools()["tool-a"],
                            initial_lock.tools()["tool-a"]
                        );
                        assert_ne!(outcome.lock.tools()["node"], initial_lock.tools()["node"]);
                    }
                    (Mode::Refresh, _) => {
                        assert_eq!(calls.get(), 1);
                        let outcome = res.unwrap();
                        assert_eq!(outcome.publication, Some(WriteOutcome::Written));
                        assert_ne!(outcome.lock.tools()["node"], initial_lock.tools()["node"]);
                        assert_ne!(outcome.lock.tools()["pnpm"], initial_lock.tools()["pnpm"]);
                        assert_eq!(
                            outcome.lock.tools()["tool-a"],
                            initial_lock.tools()["tool-a"]
                        );
                        let fresh =
                            Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap();
                        let repeated = reconcile(&fresh, Mode::Local, true, never_resolve).unwrap();
                        assert_eq!(repeated.lock, outcome.lock);
                        assert_eq!(repeated.publication, Some(WriteOutcome::Unchanged));
                    }
                }
            }
        }
    }

    let root = base.init_repo();
    let init_snap = Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap();
    let old = reconcile(&init_snap, Mode::Local, false, |input| {
        resolve_from_snapshot(input, 1, false)
    })
    .unwrap()
    .lock;
    let mtime_before = fs::metadata(root.path().join("turbo.lock"))
        .unwrap()
        .modified()
        .unwrap();
    let noop_refresh = reconcile(
        &Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap(),
        Mode::Refresh,
        false,
        |input| {
            assert_eq!(
                input.version_ids(),
                &BTreeSet::from(["node".into(), "pnpm".into()])
            );
            let native_only = Lock::new(Document {
                schema_version: SCHEMA_VERSION,
                tools: old
                    .tools()
                    .iter()
                    .filter(|(id, _)| *id != "tool-a")
                    .map(|(id, tool)| (id.clone(), tool.clone()))
                    .collect(),
            })
            .unwrap();
            Ok(native_only)
        },
    )
    .unwrap();
    assert_eq!(noop_refresh.publication, Some(WriteOutcome::Unchanged));
    assert_eq!(
        fs::metadata(root.path().join("turbo.lock"))
            .unwrap()
            .modified()
            .unwrap(),
        mtime_before
    );

    let mut multi_node = base.clone();
    multi_node.node = Some(NodeDecl {
        source: NodeSource::NvmrcAndNodeVersion,
        request: NodeRequest::V24,
    });
    let compact_root = multi_node.init_repo();
    let init_multi = Snapshot::capture_with(compact_root.path(), Ecosystems::default()).unwrap();
    let multi_lock = reconcile(&init_multi, Mode::Local, false, |input| {
        resolve_from_snapshot(input, 1, false)
    })
    .unwrap()
    .lock;
    let mut reordered_doc = multi_lock.document().clone();
    reordered_doc
        .tools
        .get_mut("node")
        .unwrap()
        .declarations
        .reverse();
    let compact = serde_json::to_vec(&reordered_doc).unwrap();
    fs::write(compact_root.path().join("turbo.lock"), &compact).unwrap();
    for mode in [Mode::Local, Mode::Frozen, Mode::NoLock] {
        let snap = Snapshot::capture_with(compact_root.path(), Ecosystems::default()).unwrap();
        let outcome = reconcile(&snap, mode, true, never_resolve).unwrap();
        assert_eq!(outcome.lock.tools()["node"].version, "24.0.1");
        assert_eq!(read_lock_bytes(compact_root.path()).unwrap(), compact);
    }

    let mut drifted = base.clone();
    drifted.node = Some(NodeDecl {
        source: NodeSource::Nvmrc,
        request: NodeRequest::V25,
    });
    drifted.write_to(root.path());
    let before = read_lock_bytes(root.path()).unwrap();
    let snap = Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap();
    for offline in [false, true] {
        let err = reconcile(&snap, Mode::Local, offline, |input| {
            assert_eq!(input.offline(), offline);
            Err(Error::Resolution("metadata unavailable".into()))
        })
        .unwrap_err();
        assert!(matches!(err, Error::Resolution(_)));
        assert_eq!(read_lock_bytes(root.path()).unwrap(), before);
        assert!(!root.path().join(".turbo/setup-lock/staged").exists());
    }
    let reject = |_: &Lock| Err(io::Error::other("host plan rejected"));
    assert!(
        propose(
            &snap,
            Mode::Local,
            false,
            |input| resolve_from_snapshot(input, 2, false),
            reject,
            || Ok(()),
        )
        .is_err()
    );
    assert!(
        reconcile_checked(
            &snap,
            Mode::Local,
            false,
            |input| resolve_from_snapshot(input, 2, false),
            reject,
            || Ok(()),
        )
        .is_err()
    );
    assert_eq!(read_lock_bytes(root.path()).unwrap(), before);
    assert!(!root.path().join(".turbo/setup-lock/staged").exists());
}

#[test]
fn exhaustive_node_manager_ownership_transitions() {
    let managers = [
        None,
        Some(ManagerKind::Npm),
        Some(ManagerKind::Pnpm),
        Some(ManagerKind::Yarn),
        Some(ManagerKind::Bun),
    ];

    for prev_mgr in managers {
        for next_mgr in managers {
            let mut state = RepoState {
                node: Some(NodeDecl {
                    source: NodeSource::Nvmrc,
                    request: NodeRequest::V24,
                }),
                manager: prev_mgr.map(|kind| ManagerDecl {
                    kind,
                    source: ManagerSource::PackageManager,
                    variant: 0,
                }),
                ..RepoState::empty()
            };
            let root = state.init_repo();
            let init_snap = Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap();
            let initial = reconcile(&init_snap, Mode::Local, false, |input| {
                resolve_from_snapshot(input, 1, true)
            })
            .unwrap()
            .lock;

            state.manager = next_mgr.map(|kind| ManagerDecl {
                kind,
                source: ManagerSource::PackageManager,
                variant: 0,
            });
            state.write_to(root.path());

            let snap = Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap();
            let expected_version_ids: BTreeSet<String> = match next_mgr {
                Some(kind) if next_mgr != prev_mgr => BTreeSet::from([kind.name().into()]),
                _ => BTreeSet::new(),
            };
            let npm_or_pnpm_changed = prev_mgr != next_mgr
                && matches!(prev_mgr, Some(ManagerKind::Npm | ManagerKind::Pnpm))
                || (prev_mgr != next_mgr
                    && matches!(next_mgr, Some(ManagerKind::Npm | ManagerKind::Pnpm)));
            let expected_ownership_ids: BTreeSet<String> = if npm_or_pnpm_changed {
                BTreeSet::from(["node".into()])
            } else {
                BTreeSet::new()
            };

            let calls = Cell::new(0usize);
            let outcome = reconcile(&snap, Mode::Local, false, |input| {
                calls.set(calls.get() + 1);
                assert_eq!(input.version_ids(), &expected_version_ids);
                assert_eq!(input.ownership_ids(), &expected_ownership_ids);
                resolve_from_snapshot(input, 2, true)
            })
            .unwrap();

            let expected_calls =
                usize::from(!expected_version_ids.is_empty() || !expected_ownership_ids.is_empty());
            assert_eq!(calls.get(), expected_calls, "{prev_mgr:?} -> {next_mgr:?}");
            assert_eq!(outcome.lock.tools()["node"].version, "24.0.1");
            assert_eq!(
                outcome.lock.tools()["node"]
                    .options
                    .contains_key("bundled-npm"),
                next_mgr != Some(ManagerKind::Npm)
            );
            if !npm_or_pnpm_changed {
                assert_eq!(outcome.lock.tools()["node"], initial.tools()["node"]);
            }
        }
    }

    let mut state = RepoState {
        node: Some(NodeDecl {
            source: NodeSource::Nvmrc,
            request: NodeRequest::V24,
        }),
        manager: Some(ManagerDecl {
            kind: ManagerKind::Pnpm,
            source: ManagerSource::PackageManager,
            variant: 0,
        }),
        ..RepoState::empty()
    };
    let root = state.init_repo();
    let initial = reconcile(
        &Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap(),
        Mode::Local,
        false,
        |input| resolve_from_snapshot(input, 1, true),
    )
    .unwrap()
    .lock;

    state.node = None;
    state.write_to(root.path());
    let manager_only = reconcile(
        &Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap(),
        Mode::Local,
        true,
        never_resolve,
    )
    .unwrap();
    assert_eq!(manager_only.lock.tools().len(), 1);
    assert_eq!(manager_only.lock.tools()["pnpm"], initial.tools()["pnpm"]);

    state.manager = None;
    state.write_to(root.path());
    let empty = reconcile(
        &Snapshot::capture_with(root.path(), Ecosystems::default()).unwrap(),
        Mode::Local,
        true,
        never_resolve,
    )
    .unwrap();
    assert!(empty.lock.tools().is_empty());
}

#[test]
fn exhaustive_relocation_matrix_across_all_ecosystems() {
    let all_ecosystems = Ecosystems {
        python: true,
        rust: true,
        go: true,
    };

    let base = RepoState {
        node: Some(NodeDecl {
            source: NodeSource::Nvmrc,
            request: NodeRequest::V24,
        }),
        manager: Some(ManagerDecl {
            kind: ManagerKind::Pnpm,
            source: ManagerSource::PackageManager,
            variant: 0,
        }),
        rust: Some(RustDecl {
            source: RustSource::Legacy,
            channel: RustChannel::V185,
        }),
        go: Some(GoDecl {
            source: GoSource::GoMod,
            version: GoVersionDecl::V123,
        }),
        python: Some(PythonDecl {
            source: PythonSource::PythonVersion,
            request: PythonRequest::V312,
        }),
        uv: Some(UvDecl {
            source: UvSource::UvToml,
            request: UvRequest::V06,
        }),
        additional: AdditionalDecl {
            config: ConfigFile::TurboJson,
            tool_a: Some(0),
            tool_b: None,
        },
        description_rev: None,
    };

    let cases: Vec<(&str, Transition, BTreeSet<String>, BTreeSet<String>)> = vec![
        (
            "node .nvmrc -> .node-version",
            Transition::RelocateNode(NodeSource::NodeVersion),
            BTreeSet::from(["node".into()]),
            BTreeSet::from(["node".into()]),
        ),
        (
            "node .nvmrc -> package.json engines.node",
            Transition::RelocateNode(NodeSource::Engines),
            BTreeSet::from(["node".into()]),
            BTreeSet::from(["node".into()]),
        ),
        (
            "node .nvmrc -> package.json devEngines.runtime",
            Transition::RelocateNode(NodeSource::DevEngines),
            BTreeSet::from(["node".into()]),
            BTreeSet::from(["node".into()]),
        ),
        (
            "manager packageManager -> devEngines.packageManager",
            Transition::RelocateManager(ManagerSource::DevEngines),
            BTreeSet::from(["pnpm".into()]),
            BTreeSet::from(["pnpm".into()]),
        ),
        (
            "rust rust-toolchain -> rust-toolchain.toml (relocates both rust & rustup)",
            Transition::RelocateRust,
            BTreeSet::from(["rust".into(), "rustup".into()]),
            BTreeSet::from(["rust".into(), "rustup".into()]),
        ),
        (
            "rust channel edit in same file (only rust drifts, rustup preserved)",
            Transition::SetRust(Some(RustDecl {
                source: RustSource::Legacy,
                channel: RustChannel::V186,
            })),
            BTreeSet::from(["rust".into()]),
            BTreeSet::from(["rust".into()]),
        ),
        (
            "go go.mod -> go.work",
            Transition::RelocateGo,
            BTreeSet::from(["go".into()]),
            BTreeSet::from(["go".into()]),
        ),
        (
            "python .python-version -> pyproject.toml",
            Transition::RelocatePython,
            BTreeSet::from(["python".into()]),
            BTreeSet::from(["python".into()]),
        ),
        (
            "uv uv.toml -> pyproject.toml",
            Transition::RelocateUv,
            BTreeSet::from(["uv".into()]),
            BTreeSet::from(["uv".into()]),
        ),
        (
            "additionalTools turbo.json -> turbo.jsonc (no native resolution)",
            Transition::RelocateConfig,
            BTreeSet::from(["tool-a".into()]),
            BTreeSet::new(),
        ),
    ];

    for (label, transition, expected_drift, expected_version_ids) in cases {
        let mut state = base.clone();
        let root = state.init_repo();
        let init_snap = Snapshot::capture_with(root.path(), all_ecosystems).unwrap();
        let initial = reconcile(&init_snap, Mode::Local, false, |input| {
            resolve_from_snapshot(input, 1, false)
        })
        .unwrap()
        .lock;
        let locked_bytes = read_lock_bytes(root.path()).unwrap();

        state.apply(transition);
        state.write_to(root.path());

        let snap = Snapshot::capture_with(root.path(), all_ecosystems).unwrap();

        for mode in [Mode::Frozen, Mode::NoLock] {
            let err = reconcile(&snap, mode, true, never_resolve).unwrap_err();
            assert_eq!(
                error_tag(&err),
                ("drift", Some(expected_drift.clone())),
                "{label} in {mode:?}"
            );
            assert_eq!(read_lock_bytes(root.path()).unwrap(), locked_bytes);
        }

        let calls = Cell::new(0usize);
        let proposed = propose(
            &snap,
            Mode::Local,
            false,
            |input| {
                calls.set(calls.get() + 1);
                assert_eq!(input.version_ids(), &expected_version_ids, "{label}");
                resolve_from_snapshot(input, 2, false)
            },
            |_| Ok(()),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(proposed.publication, None, "{label}");
        assert_eq!(read_lock_bytes(root.path()).unwrap(), locked_bytes);

        let local_calls = Cell::new(0usize);
        let outcome = reconcile(&snap, Mode::Local, false, |input| {
            local_calls.set(local_calls.get() + 1);
            assert_eq!(input.version_ids(), &expected_version_ids, "{label}");
            resolve_from_snapshot(input, 2, false)
        })
        .unwrap();
        assert_eq!(calls.get(), local_calls.get(), "{label}");
        assert_eq!(outcome.lock, proposed.lock, "{label}");
        assert_eq!(outcome.publication, Some(WriteOutcome::Written), "{label}");

        for (id, old_tool) in initial.tools() {
            if !expected_drift.contains(id) {
                assert_eq!(
                    &outcome.lock.tools()[id],
                    old_tool,
                    "{label}: unaffected tool {id} mutated"
                );
            }
        }

        assert_repeat_idempotence(root.path(), all_ecosystems, &snap, &outcome.lock).unwrap();
    }
}

#[test]
fn proptest_reconciliation_histories_preserve_identities_and_idempotence() {
    proptest!(
        proptest_config(DEFAULT_RECONCILE_CASES),
        |(ecosystems in arb_ecosystems(),
          initial in arb_repo_state(),
          bundled_npm in any::<bool>(),
          steps in proptest::collection::vec((arb_transition(), arb_step_action()), 1..=6))| {
            run_reconcile_history(ecosystems, initial, bundled_npm, steps)?;
        }
    );
}

#[test]
#[ignore = "extended proptest exploration for lock reconciliation histories"]
fn extended_reconciliation_histories_exploration() {
    proptest!(
        proptest_config(EXTENDED_RECONCILE_CASES),
        |(ecosystems in arb_ecosystems(),
          initial in arb_repo_state(),
          bundled_npm in any::<bool>(),
          steps in proptest::collection::vec((arb_transition(), arb_step_action()), 1..=8))| {
            run_reconcile_history(ecosystems, initial, bundled_npm, steps)?;
        }
    );
}
