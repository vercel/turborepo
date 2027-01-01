#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;

use super::{
    CatalogPolicy, CatalogResolution, DependencyOffline, Error, LockMode, LockedMode,
    LockedProvisionRequest, Mode, OnlineProvisionKind, PlanMode, ProvisionRequest, RequestFlags,
    SetupRequest, Unsupported, ValidatedRequest,
};

fn all_flags() -> impl Iterator<Item = RequestFlags> {
    (0u16..512).map(|bits| RequestFlags {
        plan: bits & (1 << 0) != 0,
        check: bits & (1 << 1) != 0,
        no_lock: bits & (1 << 2) != 0,
        frozen: bits & (1 << 3) != 0,
        no_frozen: bits & (1 << 4) != 0,
        force: bits & (1 << 5) != 0,
        offline: bits & (1 << 6) != 0,
        tools_only: bits & (1 << 7) != 0,
        update_lock: bits & (1 << 8) != 0,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectedError {
    FrozenUpdateLock,
    NotImplemented,
    OfflineUpdateLock,
    NoLockDependencies,
}

fn classify_error(error: &Error) -> ExpectedError {
    match error {
        Error::FrozenUpdateLock => ExpectedError::FrozenUpdateLock,
        Error::NotImplemented => ExpectedError::NotImplemented,
        Error::Unsupported(Unsupported::OfflineUpdateLock) => ExpectedError::OfflineUpdateLock,
        Error::Unsupported(Unsupported::NoLockDependencies) => ExpectedError::NoLockDependencies,
        other => panic!("unexpected request validation error: {other:?}"),
    }
}

/// Independent specification of normalized mode and lock policy.
fn expected_normalized(flags: RequestFlags, is_ci: bool) -> (Mode, LockMode) {
    let mode = if flags.plan {
        Mode::Plan
    } else if flags.check {
        Mode::Check
    } else {
        Mode::Provision
    };
    let lock = if flags.no_lock {
        LockMode::NoLock
    } else if flags.frozen || (is_ci && !flags.no_frozen) {
        LockMode::Frozen
    } else {
        LockMode::Write
    };
    (mode, lock)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum StateKey {
    Check,
    Plan { mode: u8, offline: bool },
    NoLock,
    Offline { frozen: bool, force: bool },
    OnlineWrite { refresh: bool },
    OnlineForceWrite,
    OnlineFrozen { force: bool },
}

fn state_key(validated: ValidatedRequest) -> StateKey {
    match validated {
        ValidatedRequest::Check(_) => StateKey::Check,
        ValidatedRequest::Plan(plan) => StateKey::Plan {
            mode: match plan.mode() {
                PlanMode::Local => 0,
                PlanMode::Refresh => 1,
                PlanMode::Force => 2,
                PlanMode::Frozen => 3,
            },
            offline: plan.offline(),
        },
        ValidatedRequest::Provision(ProvisionRequest::NoLock(_)) => StateKey::NoLock,
        ValidatedRequest::Provision(ProvisionRequest::Offline(offline)) => StateKey::Offline {
            frozen: offline.lock() == LockedMode::Frozen,
            force: offline.force(),
        },
        ValidatedRequest::Provision(ProvisionRequest::Online(online)) => match online.kind() {
            OnlineProvisionKind::Write { refresh } => StateKey::OnlineWrite { refresh },
            OnlineProvisionKind::ForceWrite => StateKey::OnlineForceWrite,
            OnlineProvisionKind::Frozen { force } => StateKey::OnlineFrozen { force },
        },
    }
}

#[test]
fn exhaustive_normalization_and_validation_table() {
    let mut total = 0usize;
    let mut accepted = 0usize;
    let mut frozen_update_lock = 0usize;
    let mut not_implemented = 0usize;
    let mut offline_update_lock = 0usize;
    let mut no_lock_dependencies = 0usize;
    let mut reachable = BTreeSet::new();

    for flags in all_flags() {
        for is_ci in [false, true] {
            let (expected_mode, expected_lock) = expected_normalized(flags, is_ci);
            let normalized = SetupRequest::new(flags, is_ci);

            if flags.update_lock && expected_lock == LockMode::Frozen {
                for _tools_only in [false, true] {
                    total += 1;
                    frozen_update_lock += 1;
                }
                assert_eq!(
                    classify_error(&normalized.unwrap_err()),
                    ExpectedError::FrozenUpdateLock,
                    "flags={flags:?} is_ci={is_ci}"
                );
                continue;
            }

            let request = normalized.unwrap_or_else(|error| {
                panic!(
                    "expected normalization to succeed for flags={flags:?} is_ci={is_ci}: {error}"
                )
            });
            assert_eq!(request.mode(), expected_mode);
            assert_eq!(request.lock(), expected_lock);
            assert_eq!(request.force(), flags.force);
            assert_eq!(request.offline(), flags.offline);
            assert_eq!(request.tools_only(), flags.tools_only);
            assert_eq!(request.update_lock(), flags.update_lock);

            for tools_only in [false, true] {
                total += 1;
                let expected_err = match expected_mode {
                    Mode::Check => {
                        (expected_lock == LockMode::NoLock || flags.force || flags.update_lock)
                            .then_some(ExpectedError::NotImplemented)
                    }
                    Mode::Plan => (expected_lock == LockMode::NoLock
                        || (flags.force && flags.update_lock))
                        .then_some(ExpectedError::NotImplemented),
                    Mode::Provision => match expected_lock {
                        LockMode::NoLock => {
                            if flags.force || flags.update_lock || flags.offline {
                                Some(ExpectedError::NotImplemented)
                            } else if !tools_only {
                                Some(ExpectedError::NoLockDependencies)
                            } else {
                                None
                            }
                        }
                        LockMode::Write | LockMode::Frozen => {
                            if flags.force && flags.update_lock {
                                Some(ExpectedError::NotImplemented)
                            } else if flags.offline && flags.update_lock {
                                Some(ExpectedError::OfflineUpdateLock)
                            } else {
                                None
                            }
                        }
                    },
                };

                let result = request.validate(tools_only);
                if let Some(expected) = expected_err {
                    let actual = classify_error(&result.unwrap_err());
                    assert_eq!(
                        actual, expected,
                        "flags={flags:?} is_ci={is_ci} tools_only={tools_only}"
                    );
                    match expected {
                        ExpectedError::FrozenUpdateLock => unreachable!(),
                        ExpectedError::NotImplemented => not_implemented += 1,
                        ExpectedError::OfflineUpdateLock => offline_update_lock += 1,
                        ExpectedError::NoLockDependencies => no_lock_dependencies += 1,
                    }
                    continue;
                }

                let validated = result.unwrap_or_else(|error| {
                    panic!(
                        "expected validation to accept flags={flags:?} is_ci={is_ci} \
                         tools_only={tools_only}: {error}"
                    )
                });
                accepted += 1;
                reachable.insert(state_key(validated));

                let expected_catalog = if expected_lock == LockMode::Write
                    && expected_mode != Mode::Check
                    && !flags.force
                {
                    if flags.offline {
                        CatalogPolicy::RefuseOffline
                    } else if flags.update_lock {
                        CatalogPolicy::Resolve(CatalogResolution::Refresh)
                    } else {
                        CatalogPolicy::Resolve(CatalogResolution::Local)
                    }
                } else {
                    CatalogPolicy::Skip
                };
                assert_eq!(
                    validated.catalog_policy(),
                    expected_catalog,
                    "catalog policy mismatch for flags={flags:?} is_ci={is_ci}"
                );

                let expected_dep_offline = match expected_mode {
                    Mode::Check => DependencyOffline::Online,
                    Mode::Plan if flags.offline => DependencyOffline::ReportOnly,
                    Mode::Plan => DependencyOffline::Online,
                    Mode::Provision if flags.offline => DependencyOffline::Enforce,
                    Mode::Provision => DependencyOffline::Online,
                };
                assert_eq!(
                    validated.dependency_offline(),
                    expected_dep_offline,
                    "dependency offline mismatch for flags={flags:?} is_ci={is_ci}"
                );

                match validated {
                    ValidatedRequest::Check(_) => {
                        assert_eq!(expected_mode, Mode::Check);
                        assert_ne!(expected_lock, LockMode::NoLock);
                        assert!(!flags.force && !flags.update_lock);
                    }
                    ValidatedRequest::Plan(plan) => {
                        assert_eq!(expected_mode, Mode::Plan);
                        assert_ne!(expected_lock, LockMode::NoLock);
                        assert!(!(flags.force && flags.update_lock));
                        assert_eq!(plan.offline(), flags.offline);
                        let expected_plan_mode = if flags.force {
                            PlanMode::Force
                        } else if expected_lock == LockMode::Frozen {
                            PlanMode::Frozen
                        } else if flags.update_lock {
                            PlanMode::Refresh
                        } else {
                            PlanMode::Local
                        };
                        assert_eq!(plan.mode(), expected_plan_mode);
                        let expected_res = match expected_catalog {
                            CatalogPolicy::Resolve(resolution) => Some(resolution),
                            CatalogPolicy::Skip | CatalogPolicy::RefuseOffline => None,
                        };
                        assert_eq!(plan.catalog_resolution(), expected_res);
                    }
                    ValidatedRequest::Provision(ProvisionRequest::NoLock(_)) => {
                        assert_eq!(expected_mode, Mode::Provision);
                        assert_eq!(expected_lock, LockMode::NoLock);
                        assert!(!flags.force && !flags.offline && !flags.update_lock);
                        assert!(tools_only);
                    }
                    ValidatedRequest::Provision(ProvisionRequest::Offline(offline)) => {
                        let locked = LockedProvisionRequest::from(offline);
                        assert_eq!(expected_mode, Mode::Provision);
                        assert!(flags.offline && !flags.update_lock);
                        assert!(locked.is_offline());
                        assert_eq!(locked.force(), flags.force);
                        assert_eq!(locked.is_frozen(), expected_lock == LockMode::Frozen);
                        assert_eq!(locked.write_resolution(), None);
                    }
                    ValidatedRequest::Provision(ProvisionRequest::Online(online)) => {
                        let locked = LockedProvisionRequest::from(online);
                        assert_eq!(expected_mode, Mode::Provision);
                        assert!(!flags.offline);
                        assert!(!locked.is_offline());
                        assert_eq!(locked.force(), flags.force);
                        assert_eq!(locked.is_frozen(), expected_lock == LockMode::Frozen);
                        let expected_write = if expected_lock == LockMode::Write && !flags.force {
                            Some(if flags.update_lock {
                                CatalogResolution::Refresh
                            } else {
                                CatalogResolution::Local
                            })
                        } else {
                            None
                        };
                        assert_eq!(locked.write_resolution(), expected_write);
                    }
                }
            }
        }
    }

    assert_eq!(total, 2048);
    assert_eq!(
        accepted
            + frozen_update_lock
            + not_implemented
            + offline_update_lock
            + no_lock_dependencies,
        total
    );
    // 1 Check + 8 Plan + 1 NoLock + 4 Offline + 5 Online = 19 distinct states.
    assert_eq!(reachable.len(), 19);
    assert!(accepted > 0);
    assert!(frozen_update_lock > 0);
    assert!(not_implemented > 0);
    assert!(offline_update_lock > 0);
    assert!(no_lock_dependencies > 0);
}

#[test]
fn diagnostic_precedence_and_error_text_for_conflicting_requests() {
    // Frozen + update_lock fails during normalization before any mode or force
    // checks.
    for (flags, is_ci) in [
        (
            RequestFlags {
                plan: true,
                frozen: true,
                force: true,
                update_lock: true,
                ..Default::default()
            },
            false,
        ),
        (
            RequestFlags {
                check: true,
                update_lock: true,
                ..Default::default()
            },
            true,
        ),
        (
            RequestFlags {
                force: true,
                offline: true,
                update_lock: true,
                ..Default::default()
            },
            true,
        ),
    ] {
        let error = SetupRequest::new(flags, is_ci).unwrap_err();
        assert!(matches!(error, Error::FrozenUpdateLock));
        assert!(
            error
                .to_string()
                .contains("--update-lock cannot be used in frozen mode"),
            "{error}"
        );
    }

    // --no-lock overrides CI-inferred frozen mode, so --no-lock --update-lock
    // normalizes to NoLock and fails validation with NotImplemented rather than
    // FrozenUpdateLock.
    let no_lock_update = SetupRequest::new(
        RequestFlags {
            no_lock: true,
            update_lock: true,
            ..Default::default()
        },
        true,
    )
    .unwrap();
    assert_eq!(no_lock_update.lock(), LockMode::NoLock);
    let error = no_lock_update.validate(true).unwrap_err();
    assert!(matches!(error, Error::NotImplemented));
    assert!(
        error
            .to_string()
            .contains("this setup mode is not implemented"),
        "{error}"
    );

    // NotImplemented takes precedence over OfflineUpdateLock and
    // NoLockDependencies.
    for (flags, tools_only) in [
        (
            RequestFlags {
                offline: true,
                force: true,
                no_frozen: true,
                tools_only: true,
                update_lock: true,
                ..Default::default()
            },
            true,
        ),
        (
            RequestFlags {
                no_lock: true,
                offline: true,
                update_lock: true,
                ..Default::default()
            },
            false,
        ),
        (
            RequestFlags {
                no_lock: true,
                offline: true,
                ..Default::default()
            },
            false,
        ),
        (
            RequestFlags {
                no_lock: true,
                force: true,
                ..Default::default()
            },
            false,
        ),
        (
            RequestFlags {
                plan: true,
                no_lock: true,
                ..Default::default()
            },
            false,
        ),
        (
            RequestFlags {
                check: true,
                no_lock: true,
                ..Default::default()
            },
            false,
        ),
    ] {
        let request = SetupRequest::new(flags, false).unwrap();
        assert!(
            matches!(request.validate(tools_only), Err(Error::NotImplemented)),
            "flags={flags:?} tools_only={tools_only}"
        );
    }

    // Provisioning rejects --offline --update-lock with OfflineUpdateLock, whereas
    // --plan admits it so plan::propose reports missing offline resolution cache.
    let offline_refresh = SetupRequest::new(
        RequestFlags {
            offline: true,
            no_frozen: true,
            tools_only: true,
            update_lock: true,
            ..Default::default()
        },
        false,
    )
    .unwrap();
    let error = offline_refresh.validate(true).unwrap_err();
    assert!(matches!(
        error,
        Error::Unsupported(Unsupported::OfflineUpdateLock)
    ));
    assert!(
        error
            .to_string()
            .contains("offline cannot resolve --update-lock"),
        "{error}"
    );

    let offline_plan_refresh = SetupRequest::new(
        RequestFlags {
            plan: true,
            offline: true,
            no_frozen: true,
            tools_only: true,
            update_lock: true,
            ..Default::default()
        },
        false,
    )
    .unwrap();
    let validated = offline_plan_refresh.validate(true).unwrap();
    assert!(matches!(
        validated,
        ValidatedRequest::Plan(plan) if plan.mode() == PlanMode::Refresh && plan.offline()
    ));

    // --no-lock checks effective tools_only (which can come from turbo.json policy
    // even when CLI --tools-only was not passed).
    let no_lock = SetupRequest::new(
        RequestFlags {
            no_lock: true,
            ..Default::default()
        },
        false,
    )
    .unwrap();
    let error = no_lock.validate(false).unwrap_err();
    assert!(matches!(
        error,
        Error::Unsupported(Unsupported::NoLockDependencies)
    ));
    assert!(
        error
            .to_string()
            .contains("--no-lock cannot install locked dependencies"),
        "{error}"
    );
    assert!(matches!(
        no_lock.validate(true),
        Ok(ValidatedRequest::Provision(ProvisionRequest::NoLock(_)))
    ));
}
