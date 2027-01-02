#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    io,
    rc::Rc,
    time::Duration,
};

use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};

use crate::{
    EnvKey, Error, Reclaimed, Reuse,
    reclaim::{
        GENERATIONS_KEPT, MIN_AGE, ReclaimEnvEntry, ReclaimOps, ReclaimTreeEntry, STAGING_MIN_AGE,
        plan_env_reclaim, reclaim_with,
    },
    store::{
        AcquireOps, AcquireOutcome, EnsureOutcome, EntryId, PendingAttempt, PublishDecision,
        PublishMode, PublishOps, RenameOutcome, RetireDecision, ReuseDecision, SealedAttempt,
        StageOps, acquire_tree_with, decide_publish_outcome, ensure_tree_with,
    },
};

const DEFAULT_CASES: u32 = 64;
const EXTENDED_CASES: u32 = 512;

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

fn env_key(index: usize) -> EnvKey {
    EnvKey::try_from(format!("{index:064x}")).unwrap()
}

fn tree_key(index: usize) -> String {
    format!("{index:032x}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TreeHealth {
    Healthy,
    TamperedContent,
    MissingExecutable,
    Unsealed,
}

impl TreeHealth {
    fn tree_state_usable(self) -> bool {
        matches!(self, Self::Healthy | Self::TamperedContent)
    }

    fn hash_matches(self) -> bool {
        matches!(self, Self::Healthy)
    }

    fn seal_valid(self) -> bool {
        !matches!(self, Self::Unsealed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DamageKind {
    TamperContent,
    RemoveExecutable,
    CorruptSeal,
}

impl DamageKind {
    fn apply(self) -> TreeHealth {
        match self {
            Self::TamperContent => TreeHealth::TamperedContent,
            Self::RemoveExecutable => TreeHealth::MissingExecutable,
            Self::CorruptSeal => TreeHealth::Unsealed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StageFault {
    None,
    PopulateFail,
    SealFail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublishFault {
    None,
    LockFail,
    RetireFail,
    SyncFail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TargetEntry {
    id: EntryId,
    health: TreeHealth,
    published_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingSlot(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SealedSlot(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StagingSlot {
    created_at: u64,
    sealed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EnvRecord {
    published_at: u64,
    trees: BTreeSet<String>,
}

enum OwnerState {
    Idle,
    Pending(PendingAttempt<PendingSlot>),
    Sealed(SealedAttempt<SealedSlot>),
}

struct MemLockGuard {
    held: Rc<Cell<bool>>,
}

impl Drop for MemLockGuard {
    fn drop(&mut self) {
        self.held.set(false);
    }
}

struct MemStore {
    now: u64,
    next_entry_id: u64,
    next_staging_id: u64,
    next_env_index: usize,
    primary_tree_key: String,
    target: Option<TargetEntry>,
    staging: BTreeMap<u64, StagingSlot>,
    envs: BTreeMap<EnvKey, EnvRecord>,
    live_env: Option<EnvKey>,
    lock_held: Rc<Cell<bool>>,
    stage_fault: StageFault,
    publish_fault: PublishFault,
    last_retire_happened: bool,
}

impl MemStore {
    fn new() -> Self {
        Self {
            now: 100_000,
            next_entry_id: 1,
            next_staging_id: 1,
            next_env_index: 1,
            primary_tree_key: tree_key(1),
            target: None,
            staging: BTreeMap::new(),
            envs: BTreeMap::new(),
            live_env: None,
            lock_held: Rc::new(Cell::new(false)),
            stage_fault: StageFault::None,
            publish_fault: PublishFault::None,
            last_retire_happened: false,
        }
    }

    fn alloc_entry_id(&mut self) -> EntryId {
        let id = EntryId::new(1, self.next_entry_id);
        self.next_entry_id += 1;
        id
    }

    fn record_env_for_primary(&mut self) {
        let key = env_key(self.next_env_index);
        self.next_env_index += 1;
        let trees = BTreeSet::from([self.primary_tree_key.clone()]);
        self.envs.insert(
            key.clone(),
            EnvRecord {
                published_at: self.now,
                trees,
            },
        );
        self.live_env = Some(key);
    }

    fn with_faults(&mut self, stage: StageFault, publish: PublishFault) -> &mut Self {
        self.stage_fault = stage;
        self.publish_fault = publish;
        self.last_retire_happened = false;
        self
    }
}

impl AcquireOps for MemStore {
    type Staged = PendingSlot;

    fn tree_usable(&mut self) -> Result<bool, Error> {
        Ok(self.target.is_some_and(|t| t.health.tree_state_usable()))
    }

    fn verify_tree_hash(&mut self) -> Result<bool, Error> {
        Ok(self.target.is_some_and(|t| t.health.hash_matches()))
    }

    fn observed_target_id(&self) -> Option<EntryId> {
        self.target.map(|t| t.id)
    }

    fn create_staging(&mut self) -> Result<PendingSlot, Error> {
        let id = self.next_staging_id;
        self.next_staging_id += 1;
        self.staging.insert(
            id,
            StagingSlot {
                created_at: self.now,
                sealed: false,
            },
        );
        Ok(PendingSlot(id))
    }
}

impl StageOps for MemStore {
    type Staged = PendingSlot;
    type Sealed = SealedSlot;

    fn populate(&mut self, staged: &mut PendingSlot) -> Result<(), Error> {
        if self.stage_fault == StageFault::PopulateFail {
            return Err(Error::Io {
                operation: "stage",
                source: io::Error::other("injected populate failure"),
            });
        }
        if !self.staging.contains_key(&staged.0) {
            return Err(Error::Io {
                operation: "stage",
                source: io::Error::from(io::ErrorKind::NotFound),
            });
        }
        Ok(())
    }

    fn seal(&mut self, staged: PendingSlot) -> Result<SealedSlot, (PendingSlot, Error)> {
        if self.stage_fault == StageFault::SealFail {
            return Err((
                staged,
                Error::Io {
                    operation: "seal",
                    source: io::Error::other("injected seal failure"),
                },
            ));
        }
        let Some(slot) = self.staging.get_mut(&staged.0) else {
            return Err((
                staged,
                Error::Io {
                    operation: "seal",
                    source: io::Error::from(io::ErrorKind::NotFound),
                },
            ));
        };
        slot.sealed = true;
        Ok(SealedSlot(staged.0))
    }

    fn discard_staged(&mut self, staged: PendingSlot) {
        self.staging.remove(&staged.0);
    }
}

impl PublishOps for MemStore {
    type Sealed = SealedSlot;
    type LockGuard = MemLockGuard;

    fn lock_publish(&mut self) -> Result<MemLockGuard, Error> {
        assert!(!self.lock_held.get(), "publish lock re-entered");
        if self.publish_fault == PublishFault::LockFail {
            return Err(Error::Io {
                operation: "publish_lock",
                source: io::Error::other("injected publish lock failure"),
            });
        }
        self.lock_held.set(true);
        Ok(MemLockGuard {
            held: Rc::clone(&self.lock_held),
        })
    }

    fn target_id(&mut self) -> Option<EntryId> {
        assert!(
            self.lock_held.get(),
            "target_id called without publish lock"
        );
        self.target.map(|t| t.id)
    }

    fn retire_target(&mut self) -> Result<(), Error> {
        assert!(
            self.lock_held.get(),
            "retire_target called without publish lock"
        );
        if self.publish_fault == PublishFault::RetireFail {
            return Err(Error::Io {
                operation: "publish",
                source: io::Error::other("injected retire failure"),
            });
        }
        self.last_retire_happened = true;
        self.target = None;
        Ok(())
    }

    fn rename_staged(&mut self, sealed: SealedSlot) -> Result<(), (SealedSlot, io::Error)> {
        assert!(
            self.lock_held.get(),
            "rename_staged called without publish lock"
        );
        let Some(slot) = self.staging.get(&sealed.0).copied() else {
            return Err((sealed, io::Error::from(io::ErrorKind::NotFound)));
        };
        assert!(slot.sealed, "unsealed slot reached rename_staged");
        if self.target.is_some() {
            return Err((sealed, io::Error::from(io::ErrorKind::AlreadyExists)));
        }
        self.staging.remove(&sealed.0);
        let id = self.alloc_entry_id();
        self.target = Some(TargetEntry {
            id,
            health: TreeHealth::Healthy,
            published_at: self.now,
        });
        self.record_env_for_primary();
        Ok(())
    }

    fn discard_sealed(&mut self, sealed: SealedSlot) {
        self.staging.remove(&sealed.0);
    }

    fn target_valid(&mut self) -> Result<bool, Error> {
        assert!(
            self.lock_held.get(),
            "target_valid called without publish lock"
        );
        Ok(self.target.is_some_and(|t| t.health.seal_valid()))
    }

    fn sync_parent(&mut self) -> Result<(), Error> {
        assert!(
            self.lock_held.get(),
            "sync_parent called without publish lock"
        );
        if self.publish_fault == PublishFault::SyncFail {
            return Err(Error::Io {
                operation: "sync_directory",
                source: io::Error::other("injected sync failure"),
            });
        }
        Ok(())
    }
}

impl ReclaimOps for MemStore {
    type EnvPath = EnvKey;
    type TreePath = String;
    type StagingPath = u64;

    fn list_envs(&mut self) -> Result<Vec<ReclaimEnvEntry<EnvKey>>, Error> {
        Ok(self
            .envs
            .iter()
            .map(|(env, record)| ReclaimEnvEntry {
                env: env.clone(),
                age: Duration::from_secs(self.now.saturating_sub(record.published_at)),
                path: env.clone(),
            })
            .collect())
    }

    fn sealed_trees(&mut self, env: &EnvKey) -> Result<Option<BTreeSet<String>>, Error> {
        Ok(self.envs.get(env).map(|record| record.trees.clone()))
    }

    fn remove_env(&mut self, path: &EnvKey) -> bool {
        self.envs.remove(path).is_some()
    }

    fn list_trees(&mut self) -> Result<Vec<ReclaimTreeEntry<String>>, Error> {
        Ok(self
            .target
            .iter()
            .map(|_| ReclaimTreeEntry {
                key: self.primary_tree_key.clone(),
                path: self.primary_tree_key.clone(),
            })
            .collect())
    }

    fn tree_age(&mut self, _path: &String) -> Option<Duration> {
        self.now
            .checked_sub(self.target?.published_at)
            .map(Duration::from_secs)
    }

    fn remove_tree(&mut self, path: &String) -> bool {
        if *path == self.primary_tree_key && self.target.is_some() {
            self.target = None;
            true
        } else {
            false
        }
    }

    fn list_staging(&mut self) -> Result<Vec<u64>, Error> {
        Ok(self.staging.keys().copied().collect())
    }

    fn staging_age(&mut self, path: &u64) -> Option<Duration> {
        self.now
            .checked_sub(self.staging.get(path)?.created_at)
            .map(Duration::from_secs)
    }

    fn remove_staging(&mut self, path: &u64) -> bool {
        self.staging.remove(path).is_some()
    }
}

#[derive(Clone, Copy, Debug)]
enum HistoryEvent {
    Acquire { owner: usize, verified: bool },
    StageAndSeal { owner: usize, fault: StageFault },
    AbortCrash { owner: usize },
    Publish { owner: usize, fault: PublishFault },
    FreshEnsure { verified: bool },
    Damage(DamageKind),
    InjectUnsealed,
    AdvanceClock(u64),
    Reclaim { stale_live: bool },
}

const OWNER_COUNT: usize = 3;

struct PublicationSim {
    store: MemStore,
    owners: [OwnerState; OWNER_COUNT],
}

impl PublicationSim {
    fn new() -> Self {
        Self {
            store: MemStore::new(),
            owners: [OwnerState::Idle, OwnerState::Idle, OwnerState::Idle],
        }
    }

    fn step(&mut self, event: HistoryEvent) -> Result<(), TestCaseError> {
        match event {
            HistoryEvent::Acquire { owner, verified } => {
                if !matches!(self.owners[owner], OwnerState::Idle) {
                    return Ok(());
                }
                let reuse = if verified {
                    Reuse::Verified
                } else {
                    Reuse::Sealed
                };
                let staging_before = self.store.staging.len();
                let outcome = acquire_tree_with(reuse, None, &mut self.store).unwrap();
                match outcome {
                    AcquireOutcome::Reused => {
                        prop_assert_eq!(self.store.staging.len(), staging_before);
                    }
                    AcquireOutcome::Staged(attempt) => {
                        prop_assert_eq!(self.store.staging.len(), staging_before + 1);
                        self.owners[owner] = OwnerState::Pending(attempt);
                    }
                }
            }
            HistoryEvent::StageAndSeal { owner, fault } => {
                let state = std::mem::replace(&mut self.owners[owner], OwnerState::Idle);
                let OwnerState::Pending(attempt) = state else {
                    self.owners[owner] = state;
                    return Ok(());
                };
                let slot_id = attempt.staged.0;
                let target_before = self.store.target;
                let ops = self.store.with_faults(fault, PublishFault::None);
                match attempt.stage_and_seal_with(ops) {
                    Ok(sealed) => {
                        prop_assert_eq!(fault, StageFault::None);
                        prop_assert!(self.store.staging.get(&slot_id).is_some_and(|s| s.sealed));
                        prop_assert_eq!(self.store.target, target_before);
                        self.owners[owner] = OwnerState::Sealed(sealed);
                    }
                    Err(_) => {
                        prop_assert!(!self.store.staging.contains_key(&slot_id));
                        prop_assert_eq!(self.store.target, target_before);
                    }
                }
            }
            HistoryEvent::AbortCrash { owner } => {
                let target_before = self.store.target;
                let state = std::mem::replace(&mut self.owners[owner], OwnerState::Idle);
                match state {
                    OwnerState::Idle => {}
                    OwnerState::Pending(attempt) => {
                        prop_assert_eq!(self.store.target, target_before);
                        let _leaked = attempt;
                    }
                    OwnerState::Sealed(attempt) => {
                        prop_assert_eq!(self.store.target, target_before);
                        let _leaked = attempt;
                    }
                }
            }
            HistoryEvent::Publish { owner, fault } => {
                let state = std::mem::replace(&mut self.owners[owner], OwnerState::Idle);
                let OwnerState::Sealed(attempt) = state else {
                    self.owners[owner] = state;
                    return Ok(());
                };
                let mode = attempt.mode;
                let slot_id = attempt.sealed.0;
                let slot_existed = self.store.staging.contains_key(&slot_id);
                let before = self.store.target;
                let ops = self.store.with_faults(StageFault::None, fault);
                let result = attempt.publish_with(ops);

                prop_assert!(!self.store.lock_held.get());
                prop_assert!(!self.store.staging.contains_key(&slot_id));

                if let Some(current) = before {
                    let is_stale = match mode {
                        PublishMode::PreserveExisting => true,
                        PublishMode::ReplaceExisting(observed) => observed != current.id,
                    };
                    if is_stale || current.health == TreeHealth::Healthy {
                        prop_assert!(!self.store.last_retire_happened);
                    }
                }

                match result {
                    Ok(PublishDecision::Published) => {
                        prop_assert!(slot_existed);
                        prop_assert_ne!(fault, PublishFault::LockFail);
                        prop_assert_ne!(fault, PublishFault::SyncFail);
                        if fault == PublishFault::RetireFail {
                            prop_assert!(!self.store.last_retire_happened);
                        }
                        let after = self.store.target.expect("Published must install target");
                        prop_assert_eq!(after.health, TreeHealth::Healthy);
                        if let Some(prev) = before {
                            prop_assert_ne!(after.id, prev.id);
                        }
                    }
                    Ok(PublishDecision::AcceptedConcurrent) => {
                        prop_assert_eq!(self.store.target, before);
                        prop_assert!(self.store.target.is_some_and(|t| t.health.seal_valid()));
                    }
                    Ok(PublishDecision::RetryRequired) => unreachable!(),
                    Err(_) => {
                        if fault != PublishFault::SyncFail {
                            if self.store.last_retire_happened {
                                prop_assert!(!slot_existed);
                                prop_assert_eq!(self.store.target, None);
                            } else {
                                prop_assert_eq!(self.store.target, before);
                            }
                        }
                    }
                }
            }
            HistoryEvent::FreshEnsure { verified } => {
                let reuse = if verified {
                    Reuse::Verified
                } else {
                    Reuse::Sealed
                };
                let staging_before = self.store.staging.len();
                let ops = self.store.with_faults(StageFault::None, PublishFault::None);
                let outcome = ensure_tree_with(reuse, None, ops).unwrap();
                prop_assert_eq!(self.store.staging.len(), staging_before);
                match outcome {
                    EnsureOutcome::Reused => {
                        prop_assert!(
                            self.store
                                .target
                                .is_some_and(|t| t.health.tree_state_usable())
                        );
                    }
                    EnsureOutcome::Published(PublishDecision::Published) => {
                        prop_assert!(
                            self.store
                                .target
                                .is_some_and(|t| t.health == TreeHealth::Healthy)
                        );
                    }
                    EnsureOutcome::Published(PublishDecision::AcceptedConcurrent) => {
                        prop_assert!(self.store.target.is_some_and(|t| t.health.seal_valid()));
                    }
                    EnsureOutcome::Published(PublishDecision::RetryRequired) => unreachable!(),
                }
            }
            HistoryEvent::Damage(kind) => {
                if let Some(target) = &mut self.store.target {
                    target.health = kind.apply();
                }
            }
            HistoryEvent::InjectUnsealed => {
                if self.store.target.is_none() {
                    let id = self.store.alloc_entry_id();
                    self.store.target = Some(TargetEntry {
                        id,
                        health: TreeHealth::Unsealed,
                        published_at: self.store.now,
                    });
                }
            }
            HistoryEvent::AdvanceClock(delta) => {
                self.store.now = self.store.now.saturating_add(delta);
            }
            HistoryEvent::Reclaim { stale_live } => {
                let live = if stale_live {
                    BTreeSet::new()
                } else {
                    self.store.live_env.iter().cloned().collect()
                };
                self.run_reclaim_and_verify(&live)?;
            }
        }
        Ok(())
    }

    fn run_reclaim_and_verify(&mut self, live: &BTreeSet<EnvKey>) -> Result<(), TestCaseError> {
        let target_before = self.store.target;
        let staging_before = self.store.staging.clone();
        let live_envs_before: Vec<EnvKey> = live
            .iter()
            .filter(|env| self.store.envs.contains_key(*env))
            .cloned()
            .collect();
        let target_kept_by_live = live_envs_before.iter().any(|env| {
            self.store
                .envs
                .get(env)
                .is_some_and(|record| record.trees.contains(&self.store.primary_tree_key))
        });

        let reclaimed = reclaim_with(live, &mut self.store).unwrap();

        if let Some(target) = target_before {
            let tree_age = Duration::from_secs(self.store.now.saturating_sub(target.published_at));
            if tree_age < MIN_AGE || target_kept_by_live {
                prop_assert_eq!(self.store.target, Some(target));
                prop_assert_eq!(reclaimed.trees, 0);
            }
        }
        for (id, slot) in &staging_before {
            let slot_age = Duration::from_secs(self.store.now.saturating_sub(slot.created_at));
            if slot_age < STAGING_MIN_AGE {
                prop_assert!(self.store.staging.contains_key(id));
            } else {
                prop_assert!(!self.store.staging.contains_key(id));
            }
        }
        for env in &live_envs_before {
            prop_assert!(self.store.envs.contains_key(env));
        }

        let repeat = reclaim_with(live, &mut self.store).unwrap();
        prop_assert_eq!(repeat, Reclaimed::default());
        Ok(())
    }

    fn verify_idempotent_recovery(&mut self) -> Result<(), TestCaseError> {
        let ops = self.store.with_faults(StageFault::None, PublishFault::None);
        let outcome = ensure_tree_with(Reuse::Verified, None, ops).unwrap();
        let converged = self
            .store
            .target
            .expect("verified ensure must leave a healthy target");
        prop_assert_eq!(converged.health, TreeHealth::Healthy);
        if matches!(outcome, EnsureOutcome::Reused) && self.store.live_env.is_none() {
            self.store.record_env_for_primary();
        }
        if let Some(live) = &self.store.live_env {
            if !self.store.envs.contains_key(live) {
                self.store.record_env_for_primary();
            }
        } else {
            self.store.record_env_for_primary();
        }

        let staging_before_repeat = self.store.staging.len();
        let ops = self.store.with_faults(StageFault::None, PublishFault::None);
        prop_assert_eq!(
            ensure_tree_with(Reuse::Sealed, None, ops).unwrap(),
            EnsureOutcome::Reused
        );
        let ops = self.store.with_faults(StageFault::None, PublishFault::None);
        prop_assert_eq!(
            ensure_tree_with(Reuse::Verified, None, ops).unwrap(),
            EnsureOutcome::Reused
        );
        prop_assert_eq!(self.store.staging.len(), staging_before_repeat);
        prop_assert_eq!(self.store.target, Some(converged));

        for owner in 0..OWNER_COUNT {
            let state = std::mem::replace(&mut self.owners[owner], OwnerState::Idle);
            match state {
                OwnerState::Idle => {}
                OwnerState::Pending(attempt) => {
                    let ops = self.store.with_faults(StageFault::None, PublishFault::None);
                    if let Ok(sealed) = attempt.stage_and_seal_with(ops) {
                        let ops = self.store.with_faults(StageFault::None, PublishFault::None);
                        let res = sealed.publish_with(ops);
                        prop_assert!(matches!(res, Ok(PublishDecision::AcceptedConcurrent)));
                        prop_assert!(!self.store.last_retire_happened);
                    }
                    prop_assert_eq!(self.store.target, Some(converged));
                }
                OwnerState::Sealed(attempt) => {
                    let ops = self.store.with_faults(StageFault::None, PublishFault::None);
                    let res = attempt.publish_with(ops);
                    prop_assert!(matches!(res, Ok(PublishDecision::AcceptedConcurrent)));
                    prop_assert!(!self.store.last_retire_happened);
                    prop_assert_eq!(self.store.target, Some(converged));
                }
            }
        }

        self.store.now = self.store.now.saturating_add(STAGING_MIN_AGE.as_secs());
        let live: BTreeSet<EnvKey> = self.store.live_env.iter().cloned().collect();
        self.run_reclaim_and_verify(&live)?;
        prop_assert!(self.store.staging.is_empty());
        prop_assert_eq!(self.store.target, Some(converged));
        Ok(())
    }
}

fn arb_damage() -> impl Strategy<Value = DamageKind> {
    prop_oneof![
        Just(DamageKind::TamperContent),
        Just(DamageKind::RemoveExecutable),
        Just(DamageKind::CorruptSeal),
    ]
}

fn arb_stage_fault() -> impl Strategy<Value = StageFault> {
    prop_oneof![
        6 => Just(StageFault::None),
        2 => Just(StageFault::PopulateFail),
        2 => Just(StageFault::SealFail),
    ]
}

fn arb_publish_fault() -> impl Strategy<Value = PublishFault> {
    prop_oneof![
        7 => Just(PublishFault::None),
        1 => Just(PublishFault::LockFail),
        1 => Just(PublishFault::RetireFail),
        1 => Just(PublishFault::SyncFail),
    ]
}

fn arb_clock_delta() -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0),
        Just(1),
        Just(MIN_AGE.as_secs() - 1),
        Just(MIN_AGE.as_secs()),
        Just(STAGING_MIN_AGE.as_secs() - 1),
        Just(STAGING_MIN_AGE.as_secs()),
    ]
}

fn arb_history_event() -> impl Strategy<Value = HistoryEvent> {
    prop_oneof![
        5 => (0..OWNER_COUNT, any::<bool>())
            .prop_map(|(owner, verified)| HistoryEvent::Acquire { owner, verified }),
        5 => (0..OWNER_COUNT, arb_stage_fault())
            .prop_map(|(owner, fault)| HistoryEvent::StageAndSeal { owner, fault }),
        2 => (0..OWNER_COUNT).prop_map(|owner| HistoryEvent::AbortCrash { owner }),
        5 => (0..OWNER_COUNT, arb_publish_fault())
            .prop_map(|(owner, fault)| HistoryEvent::Publish { owner, fault }),
        2 => any::<bool>().prop_map(|verified| HistoryEvent::FreshEnsure { verified }),
        3 => arb_damage().prop_map(HistoryEvent::Damage),
        2 => Just(HistoryEvent::InjectUnsealed),
        2 => arb_clock_delta().prop_map(HistoryEvent::AdvanceClock),
        2 => any::<bool>().prop_map(|stale_live| HistoryEvent::Reclaim { stale_live }),
    ]
}

fn run_publication_history(events: Vec<HistoryEvent>) -> Result<(), TestCaseError> {
    let mut sim = PublicationSim::new();
    for event in events {
        sim.step(event)?;
    }
    sim.verify_idempotent_recovery()
}

#[derive(Clone, Debug)]
struct ReclaimScenario {
    envs: Vec<(u64, bool, BTreeSet<usize>, bool)>,
    trees: Vec<(usize, Option<u64>, bool)>,
    staging: Vec<(Option<u64>, bool)>,
    corrupt_env: Option<usize>,
}

fn arb_age_secs() -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0),
        Just(MIN_AGE.as_secs() - 1),
        Just(MIN_AGE.as_secs()),
        Just(MIN_AGE.as_secs() + 1),
        Just(STAGING_MIN_AGE.as_secs() - 1),
        Just(STAGING_MIN_AGE.as_secs()),
        Just(STAGING_MIN_AGE.as_secs() + 1),
    ]
}

fn arb_opt_age_secs() -> impl Strategy<Value = Option<u64>> {
    prop_oneof![
        1 => Just(None),
        5 => arb_age_secs().prop_map(Some),
    ]
}

fn arb_reclaim_scenario(
    max_envs: usize,
    max_trees: usize,
    max_staging: usize,
) -> impl Strategy<Value = ReclaimScenario> {
    (
        prop::collection::vec(
            (
                arb_age_secs(),
                any::<bool>(),
                prop::collection::btree_set(0..6usize, 0..=3),
                any::<bool>(),
            ),
            0..=max_envs,
        ),
        prop::collection::vec(
            (0..6usize, arb_opt_age_secs(), any::<bool>()),
            0..=max_trees,
        ),
        prop::collection::vec((arb_opt_age_secs(), any::<bool>()), 0..=max_staging),
        prop::option::weighted(0.25, 0..max_envs.max(1)),
    )
        .prop_map(|(envs, trees, staging, corrupt_env)| ReclaimScenario {
            envs,
            trees,
            staging,
            corrupt_env,
        })
}

#[derive(Default)]
struct MockReclaimStore {
    envs: BTreeMap<usize, (EnvKey, Duration, BTreeSet<String>, bool)>,
    trees: BTreeMap<usize, (String, Option<Duration>, bool)>,
    staging: BTreeMap<usize, (Option<Duration>, bool)>,
    corrupt_env: Option<EnvKey>,
    list_trees_called: bool,
    list_staging_called: bool,
    removed_envs: Vec<usize>,
    removed_trees: Vec<usize>,
    removed_staging: Vec<usize>,
    /// Each removal refreshes the entry after it, as a concurrent setup would.
    refresh_next_on_removal: bool,
}

impl ReclaimOps for MockReclaimStore {
    type EnvPath = usize;
    type TreePath = usize;
    type StagingPath = usize;

    fn list_envs(&mut self) -> Result<Vec<ReclaimEnvEntry<usize>>, Error> {
        Ok(self
            .envs
            .iter()
            .map(|(id, (env, age, _, _))| ReclaimEnvEntry {
                env: env.clone(),
                age: *age,
                path: *id,
            })
            .collect())
    }

    fn sealed_trees(&mut self, env: &EnvKey) -> Result<Option<BTreeSet<String>>, Error> {
        if self.corrupt_env.as_ref() == Some(env) {
            return Err(Error::Io {
                operation: "sealed_trees",
                source: io::Error::other("corrupt seal"),
            });
        }
        Ok(self
            .envs
            .values()
            .find(|(key, _, _, _)| key == env)
            .map(|(_, _, trees, _)| trees.clone()))
    }

    fn remove_env(&mut self, path: &usize) -> bool {
        if self.envs.get(path).is_some_and(|(_, _, _, ok)| *ok) {
            self.envs.remove(path);
            self.removed_envs.push(*path);
            true
        } else {
            false
        }
    }

    fn list_trees(&mut self) -> Result<Vec<ReclaimTreeEntry<usize>>, Error> {
        self.list_trees_called = true;
        Ok(self
            .trees
            .iter()
            .map(|(id, (key, _, _))| ReclaimTreeEntry {
                key: key.clone(),
                path: *id,
            })
            .collect())
    }

    fn tree_age(&mut self, path: &usize) -> Option<Duration> {
        self.trees.get(path)?.1
    }

    fn remove_tree(&mut self, path: &usize) -> bool {
        if self.trees.get(path).is_some_and(|(_, _, ok)| *ok) {
            self.trees.remove(path);
            self.removed_trees.push(*path);
            if self.refresh_next_on_removal
                && let Some((_, age, _)) = self.trees.get_mut(&(path + 1))
            {
                *age = Some(Duration::ZERO);
            }
            true
        } else {
            false
        }
    }

    fn list_staging(&mut self) -> Result<Vec<usize>, Error> {
        self.list_staging_called = true;
        Ok(self.staging.keys().copied().collect())
    }

    fn staging_age(&mut self, path: &usize) -> Option<Duration> {
        self.staging.get(path)?.0
    }

    fn remove_staging(&mut self, path: &usize) -> bool {
        if self.staging.get(path).is_some_and(|(_, ok)| *ok) {
            self.staging.remove(path);
            self.removed_staging.push(*path);
            if self.refresh_next_on_removal
                && let Some((age, _)) = self.staging.get_mut(&(path + 1))
            {
                *age = Some(Duration::ZERO);
            }
            true
        } else {
            false
        }
    }
}

fn check_reclaim_scenario(scenario: ReclaimScenario) -> Result<(), TestCaseError> {
    let mut live = BTreeSet::new();
    let mut envs = BTreeMap::new();
    let mut seals: BTreeMap<EnvKey, BTreeSet<String>> = BTreeMap::new();

    for (idx, (age_secs, is_live, tree_ids, remove_ok)) in scenario.envs.iter().enumerate() {
        let key = env_key(idx + 1);
        if *is_live {
            live.insert(key.clone());
        }
        let tree_keys: BTreeSet<String> = tree_ids.iter().map(|t| tree_key(*t)).collect();
        seals.insert(key.clone(), tree_keys.clone());
        envs.insert(
            idx,
            (key, Duration::from_secs(*age_secs), tree_keys, *remove_ok),
        );
    }

    let mut seen_tree_keys = BTreeSet::new();
    let mut trees = BTreeMap::new();
    for (idx, (tree_id, age_secs, remove_ok)) in scenario.trees.iter().enumerate() {
        let key = tree_key(*tree_id);
        if !seen_tree_keys.insert(key.clone()) {
            continue;
        }
        trees.insert(idx, (key, age_secs.map(Duration::from_secs), *remove_ok));
    }

    let mut staging = BTreeMap::new();
    for (idx, (age_secs, remove_ok)) in scenario.staging.iter().enumerate() {
        staging.insert(idx, (age_secs.map(Duration::from_secs), *remove_ok));
    }

    let corrupt_key = scenario
        .corrupt_env
        .filter(|&i| i < scenario.envs.len())
        .map(|i| env_key(i + 1));

    let mut unreferenced: Vec<(Duration, EnvKey, usize)> = envs
        .iter()
        .filter(|(_, (env, _, _, _))| !live.contains(env))
        .map(|(id, (env, age, _, _))| (*age, env.clone(), *id))
        .collect();
    unreferenced.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));

    let mut expected_surviving_envs: BTreeSet<EnvKey> = live.clone();
    let mut expected_doomed_envs = Vec::new();
    for (rank, (age, env, id)) in unreferenced.iter().enumerate() {
        if rank >= GENERATIONS_KEPT && *age >= MIN_AGE {
            expected_doomed_envs.push(*id);
        } else {
            expected_surviving_envs.insert(env.clone());
        }
    }

    let expected_seal_err = corrupt_key
        .as_ref()
        .is_some_and(|key| expected_surviving_envs.contains(key));

    let mut mock = MockReclaimStore {
        envs: envs.clone(),
        trees: trees.clone(),
        staging: staging.clone(),
        corrupt_env: corrupt_key.clone(),
        ..MockReclaimStore::default()
    };

    let result = reclaim_with(&live, &mut mock);
    if expected_seal_err {
        prop_assert!(result.is_err());
        prop_assert!(!mock.list_trees_called);
        prop_assert!(!mock.list_staging_called);
        prop_assert!(mock.removed_envs.is_empty());
        prop_assert!(mock.removed_trees.is_empty());
        prop_assert!(mock.removed_staging.is_empty());
        return Ok(());
    }

    let reclaimed = result.unwrap();
    prop_assert!(mock.list_trees_called);
    prop_assert!(mock.list_staging_called);

    let mut expected_keep_trees = BTreeSet::new();
    for env in &expected_surviving_envs {
        if let Some(referenced) = seals.get(env) {
            expected_keep_trees.extend(referenced.iter().cloned());
        }
    }

    let expected_removed_envs: Vec<usize> = expected_doomed_envs
        .iter()
        .copied()
        .filter(|id| envs[id].3)
        .collect();
    let expected_removed_trees: Vec<usize> = trees
        .iter()
        .filter(|(_, (key, age, remove_ok))| {
            *remove_ok && !expected_keep_trees.contains(key) && age.is_some_and(|a| a >= MIN_AGE)
        })
        .map(|(id, _)| *id)
        .collect();
    let expected_removed_staging: Vec<usize> = staging
        .iter()
        .filter(|(_, (age, remove_ok))| *remove_ok && age.is_some_and(|a| a >= STAGING_MIN_AGE))
        .map(|(id, _)| *id)
        .collect();

    prop_assert_eq!(&mock.removed_envs, &expected_removed_envs);
    prop_assert_eq!(&mock.removed_trees, &expected_removed_trees);
    prop_assert_eq!(&mock.removed_staging, &expected_removed_staging);
    prop_assert_eq!(
        reclaimed,
        Reclaimed {
            envs: mock.removed_envs.len(),
            trees: mock.removed_trees.len(),
            staging: mock.removed_staging.len(),
        }
    );

    let repeat = reclaim_with(&live, &mut mock).unwrap();
    prop_assert_eq!(repeat, Reclaimed::default());
    Ok(())
}

#[test]
fn exhaustive_publish_retire_and_outcome_tables() {
    let id1 = EntryId::new(1, 10);
    let id2 = EntryId::new(1, 20);

    let modes = [
        (None, PublishMode::PreserveExisting),
        (Some(id1), PublishMode::ReplaceExisting(id1)),
    ];
    let currents = [None, Some(id1), Some(id2)];
    for (observed, expected_mode) in modes {
        let mode = PublishMode::from_observed(observed);
        assert_eq!(mode, expected_mode);
        for current in currents {
            let expected = match (mode, current) {
                (PublishMode::ReplaceExisting(o), Some(c)) if o == c => {
                    RetireDecision::RetireObserved
                }
                _ => RetireDecision::KeepTarget,
            };
            assert_eq!(mode.retire_decision(current), expected);
        }
    }

    for rename in [RenameOutcome::Renamed, RenameOutcome::TargetExists] {
        for target_valid in [false, true] {
            let expected = match (rename, target_valid) {
                (RenameOutcome::Renamed, _) => PublishDecision::Published,
                (RenameOutcome::TargetExists, true) => PublishDecision::AcceptedConcurrent,
                (RenameOutcome::TargetExists, false) => PublishDecision::RetryRequired,
            };
            assert_eq!(decide_publish_outcome(rename, target_valid), expected);
        }
    }

    for reuse in [Reuse::Sealed, Reuse::Verified] {
        for usable in [false, true] {
            for cached in [None, Some(false), Some(true)] {
                let expected = match (reuse, usable, cached) {
                    (_, false, _) => ReuseDecision::Stage,
                    (Reuse::Sealed, true, _) => ReuseDecision::Reuse,
                    (Reuse::Verified, true, Some(true)) => ReuseDecision::Reuse,
                    (Reuse::Verified, true, Some(false)) => ReuseDecision::Stage,
                    (Reuse::Verified, true, None) => ReuseDecision::VerifyTreeHash,
                };
                assert_eq!(ReuseDecision::for_tree(reuse, usable, cached), expected);
            }
        }
    }
}

#[test]
fn exhaustive_reclaim_boundary_and_phase_order_matrix() {
    let live_env = env_key(1);
    let kept_gen = env_key(2);
    let young_env = env_key(3);
    let exact_min_env = env_key(4);

    let live = BTreeSet::from([live_env.clone()]);
    let envs = vec![
        ReclaimEnvEntry {
            env: live_env.clone(),
            age: Duration::from_secs(10_000),
            path: "live",
        },
        ReclaimEnvEntry {
            env: kept_gen.clone(),
            age: MIN_AGE,
            path: "kept-gen",
        },
        ReclaimEnvEntry {
            env: young_env.clone(),
            age: MIN_AGE - Duration::from_secs(1),
            path: "young-env",
        },
        ReclaimEnvEntry {
            env: exact_min_env.clone(),
            age: MIN_AGE,
            path: "exact-min-env",
        },
    ];
    let trees = [
        (tree_key(1), Some(MIN_AGE)),                          // live
        (tree_key(2), Some(MIN_AGE)),                          // kept generation
        (tree_key(3), Some(MIN_AGE)),                          // young env
        (tree_key(4), Some(MIN_AGE - Duration::from_secs(1))), // orphan, young
        (tree_key(5), None),                                   // orphan, future
        (tree_key(6), Some(MIN_AGE)),                          // orphan, exact min
    ];
    let staging = [
        None,
        Some(STAGING_MIN_AGE - Duration::from_secs(1)),
        Some(STAGING_MIN_AGE),
    ];
    let seals = BTreeMap::from([
        (live_env.clone(), BTreeSet::from([tree_key(1)])),
        (kept_gen.clone(), BTreeSet::from([tree_key(2)])),
        (young_env.clone(), BTreeSet::from([tree_key(3)])),
        (exact_min_env.clone(), BTreeSet::from([tree_key(6)])),
    ]);

    let mut mock = MockReclaimStore {
        envs: envs
            .iter()
            .enumerate()
            .map(|(id, entry)| {
                let sealed = seals[&entry.env].clone();
                (id, (entry.env.clone(), entry.age, sealed, true))
            })
            .collect(),
        trees: trees
            .into_iter()
            .enumerate()
            .map(|(id, (key, age))| (id, (key, age, true)))
            .collect(),
        staging: staging
            .into_iter()
            .enumerate()
            .map(|(id, age)| (id, (age, true)))
            .collect(),
        ..MockReclaimStore::default()
    };

    let env_plan = plan_env_reclaim(&live, envs, |env| Ok(seals.get(env).cloned())).unwrap();
    assert_eq!(env_plan.remove_envs, vec!["kept-gen", "exact-min-env"]);

    reclaim_with(&live, &mut mock).unwrap();
    assert_eq!(mock.removed_trees, vec![1, 5]);
    assert_eq!(mock.removed_staging, vec![2]);

    let old_role_envs = vec![
        ReclaimEnvEntry {
            env: env_key(10),
            age: MIN_AGE * 2,
            path: "live",
        },
        ReclaimEnvEntry {
            env: env_key(11),
            age: MIN_AGE,
            path: "rank0-replaced",
        },
        ReclaimEnvEntry {
            env: env_key(12),
            age: MIN_AGE * 3,
            path: "doomed",
        },
    ];
    let old_role_live = BTreeSet::from([env_key(10)]);
    for (corrupt, should_fail) in [
        (env_key(10), true),
        (env_key(11), true),
        (env_key(12), false),
    ] {
        let res = plan_env_reclaim(&old_role_live, old_role_envs.clone(), |env| {
            if *env == corrupt {
                Err(Error::Io {
                    operation: "sealed_trees",
                    source: io::Error::other("corrupt"),
                })
            } else {
                Ok(Some(BTreeSet::new()))
            }
        });
        assert_eq!(res.is_err(), should_fail, "corrupt old role env {corrupt}");
    }

    let young_role_envs = vec![
        ReclaimEnvEntry {
            env: env_key(20),
            age: MIN_AGE * 2,
            path: "live",
        },
        ReclaimEnvEntry {
            env: env_key(21),
            age: MIN_AGE - Duration::from_secs(2),
            path: "rank0-youngest",
        },
        ReclaimEnvEntry {
            env: env_key(22),
            age: MIN_AGE - Duration::from_secs(1),
            path: "rank1-young",
        },
        ReclaimEnvEntry {
            env: env_key(23),
            age: MIN_AGE,
            path: "rank2-doomed",
        },
    ];
    let young_role_live = BTreeSet::from([env_key(20)]);
    for (corrupt, should_fail) in [
        (env_key(20), true),
        (env_key(21), true),
        (env_key(22), true),
        (env_key(23), false),
    ] {
        let res = plan_env_reclaim(&young_role_live, young_role_envs.clone(), |env| {
            if *env == corrupt {
                Err(Error::Io {
                    operation: "sealed_trees",
                    source: io::Error::other("corrupt"),
                })
            } else {
                Ok(Some(BTreeSet::new()))
            }
        });
        assert_eq!(
            res.is_err(),
            should_fail,
            "corrupt young role env {corrupt}"
        );
    }
}

#[test]
fn reclaim_preserves_phase_order_error_precedence_and_spares_tree_repaired_during_seals() {
    struct PhasedOps {
        seal_error: bool,
        staging_list_error: bool,
        replace_tree_during_seal: bool,
        tree_age: Duration,
        events: Vec<&'static str>,
    }

    impl ReclaimOps for PhasedOps {
        type EnvPath = &'static str;
        type TreePath = &'static str;
        type StagingPath = &'static str;

        fn list_envs(&mut self) -> Result<Vec<ReclaimEnvEntry<&'static str>>, Error> {
            self.events.push("list_envs");
            Ok(vec![
                ReclaimEnvEntry {
                    env: env_key(1),
                    age: MIN_AGE * 2,
                    path: "live",
                },
                ReclaimEnvEntry {
                    env: env_key(2),
                    age: MIN_AGE,
                    path: "kept",
                },
                ReclaimEnvEntry {
                    env: env_key(3),
                    age: MIN_AGE * 2,
                    path: "doomed",
                },
            ])
        }

        fn sealed_trees(&mut self, env: &EnvKey) -> Result<Option<BTreeSet<String>>, Error> {
            self.events.push("sealed_trees");
            if self.seal_error && *env == env_key(2) {
                return Err(Error::Io {
                    operation: "sealed_trees",
                    source: io::Error::other("corrupt retained seal"),
                });
            }
            if self.replace_tree_during_seal && *env == env_key(1) {
                self.tree_age = Duration::ZERO;
            }
            Ok(Some(BTreeSet::new()))
        }

        fn remove_env(&mut self, _path: &&'static str) -> bool {
            self.events.push("remove_env");
            true
        }

        fn list_trees(&mut self) -> Result<Vec<ReclaimTreeEntry<&'static str>>, Error> {
            self.events.push("list_trees");
            Ok(vec![ReclaimTreeEntry {
                key: tree_key(9),
                path: "orphan-tree",
            }])
        }

        fn tree_age(&mut self, _path: &&'static str) -> Option<Duration> {
            self.events.push("tree_age");
            Some(self.tree_age)
        }

        fn remove_tree(&mut self, _path: &&'static str) -> bool {
            self.events.push("remove_tree");
            true
        }

        fn list_staging(&mut self) -> Result<Vec<&'static str>, Error> {
            self.events.push("list_staging");
            if self.staging_list_error {
                return Err(Error::Io {
                    operation: "staging_entries",
                    source: io::Error::other("tmp unreadable"),
                });
            }
            Ok(vec!["old-staging"])
        }

        fn staging_age(&mut self, _path: &&'static str) -> Option<Duration> {
            Some(STAGING_MIN_AGE)
        }

        fn remove_staging(&mut self, _path: &&'static str) -> bool {
            self.events.push("remove_staging");
            true
        }
    }

    let live = BTreeSet::from([env_key(1)]);

    let mut seal_err_ops = PhasedOps {
        seal_error: true,
        staging_list_error: true,
        replace_tree_during_seal: false,
        tree_age: MIN_AGE * 2,
        events: Vec::new(),
    };
    let err = reclaim_with(&live, &mut seal_err_ops).unwrap_err();
    assert!(matches!(
        err,
        Error::Io {
            operation: "sealed_trees",
            ..
        }
    ));
    assert_eq!(
        seal_err_ops.events,
        vec!["list_envs", "sealed_trees", "sealed_trees"]
    );

    let mut staging_err_ops = PhasedOps {
        seal_error: false,
        staging_list_error: true,
        replace_tree_during_seal: false,
        tree_age: MIN_AGE * 2,
        events: Vec::new(),
    };
    let err = reclaim_with(&live, &mut staging_err_ops).unwrap_err();
    assert!(matches!(
        err,
        Error::Io {
            operation: "staging_entries",
            ..
        }
    ));
    assert_eq!(
        staging_err_ops.events,
        vec![
            "list_envs",
            "sealed_trees",
            "sealed_trees",
            "remove_env",
            "list_trees",
            "tree_age",
            "remove_tree",
            "list_staging",
        ]
    );

    let mut repaired_during_seal_ops = PhasedOps {
        seal_error: false,
        staging_list_error: false,
        replace_tree_during_seal: true,
        tree_age: MIN_AGE * 2,
        events: Vec::new(),
    };
    let reclaimed = reclaim_with(&live, &mut repaired_during_seal_ops).unwrap();
    assert_eq!(
        reclaimed,
        Reclaimed {
            envs: 1,
            trees: 0,
            staging: 1,
        }
    );
    assert!(!repaired_during_seal_ops.events.contains(&"remove_tree"));
}

#[test]
fn regression_reclaim_spares_entries_replaced_during_an_earlier_removal() {
    let mut mock = MockReclaimStore {
        trees: (0..3)
            .map(|id| (id, (tree_key(id), Some(MIN_AGE * 2), true)))
            .collect(),
        staging: (0..3)
            .map(|id| (id, (Some(STAGING_MIN_AGE * 2), true)))
            .collect(),
        refresh_next_on_removal: true,
        ..MockReclaimStore::default()
    };

    let reclaimed = reclaim_with(&BTreeSet::new(), &mut mock).unwrap();

    assert_eq!(mock.removed_trees, vec![0, 2]);
    assert_eq!(mock.removed_staging, vec![0, 2]);
    assert_eq!(
        reclaimed,
        Reclaimed {
            envs: 0,
            trees: 2,
            staging: 2,
        }
    );
}

#[test]
fn regression_stale_replace_owner_cannot_retire_concurrently_published_tree() {
    let mut sim = PublicationSim::new();
    sim.step(HistoryEvent::Acquire {
        owner: 0,
        verified: false,
    })
    .unwrap();
    sim.step(HistoryEvent::StageAndSeal {
        owner: 0,
        fault: StageFault::None,
    })
    .unwrap();
    sim.step(HistoryEvent::Publish {
        owner: 0,
        fault: PublishFault::None,
    })
    .unwrap();
    sim.step(HistoryEvent::Damage(DamageKind::TamperContent))
        .unwrap();
    let damaged_id = sim.store.target.unwrap().id;

    sim.step(HistoryEvent::Acquire {
        owner: 0,
        verified: true,
    })
    .unwrap();
    sim.step(HistoryEvent::Acquire {
        owner: 1,
        verified: true,
    })
    .unwrap();

    sim.step(HistoryEvent::StageAndSeal {
        owner: 1,
        fault: StageFault::None,
    })
    .unwrap();
    sim.step(HistoryEvent::Publish {
        owner: 1,
        fault: PublishFault::None,
    })
    .unwrap();
    let repaired = sim.store.target.unwrap();
    assert_ne!(repaired.id, damaged_id);
    assert_eq!(repaired.health, TreeHealth::Healthy);

    sim.step(HistoryEvent::StageAndSeal {
        owner: 0,
        fault: StageFault::None,
    })
    .unwrap();
    sim.step(HistoryEvent::Publish {
        owner: 0,
        fault: PublishFault::None,
    })
    .unwrap();
    assert_eq!(sim.store.target, Some(repaired));
    assert!(sim.store.staging.is_empty());
}

#[test]
fn regression_stale_preserve_owner_refuses_corrupt_interloper_until_fresh_retry() {
    let mut sim = PublicationSim::new();
    sim.step(HistoryEvent::Acquire {
        owner: 0,
        verified: false,
    })
    .unwrap();
    sim.step(HistoryEvent::InjectUnsealed).unwrap();
    let interloper = sim.store.target.unwrap();
    sim.step(HistoryEvent::StageAndSeal {
        owner: 0,
        fault: StageFault::None,
    })
    .unwrap();
    sim.step(HistoryEvent::Publish {
        owner: 0,
        fault: PublishFault::None,
    })
    .unwrap();
    assert_eq!(sim.store.target, Some(interloper));
    assert!(sim.store.staging.is_empty());

    sim.verify_idempotent_recovery().unwrap();
    assert_ne!(sim.store.target.unwrap().id, interloper.id);
}

#[test]
fn regression_clean_abort_and_failed_publish_clean_staging_and_preserve_target() {
    let mut sim = PublicationSim::new();
    sim.step(HistoryEvent::FreshEnsure { verified: false })
        .unwrap();
    sim.step(HistoryEvent::Damage(DamageKind::TamperContent))
        .unwrap();
    let damaged = sim.store.target.unwrap();

    for fault in [StageFault::PopulateFail, StageFault::SealFail] {
        sim.step(HistoryEvent::Acquire {
            owner: 0,
            verified: true,
        })
        .unwrap();
        assert_eq!(sim.store.staging.len(), 1);
        sim.step(HistoryEvent::StageAndSeal { owner: 0, fault })
            .unwrap();
        assert!(sim.store.staging.is_empty());
        assert_eq!(sim.store.target, Some(damaged));
    }

    for fault in [PublishFault::LockFail, PublishFault::RetireFail] {
        sim.step(HistoryEvent::Acquire {
            owner: 0,
            verified: true,
        })
        .unwrap();
        sim.step(HistoryEvent::StageAndSeal {
            owner: 0,
            fault: StageFault::None,
        })
        .unwrap();
        assert_eq!(sim.store.staging.len(), 1);
        sim.step(HistoryEvent::Publish { owner: 0, fault }).unwrap();
        assert!(sim.store.staging.is_empty());
        assert_eq!(sim.store.target, Some(damaged));
    }

    sim.verify_idempotent_recovery().unwrap();
    assert_ne!(sim.store.target.unwrap().id, damaged.id);
    assert_eq!(sim.store.target.unwrap().health, TreeHealth::Healthy);
}

#[test]
fn regression_crash_staging_cleaned_after_age_limit_without_touching_live_tree() {
    let mut sim = PublicationSim::new();
    sim.step(HistoryEvent::Acquire {
        owner: 0,
        verified: false,
    })
    .unwrap();
    sim.step(HistoryEvent::AbortCrash { owner: 0 }).unwrap();
    assert_eq!(sim.store.target, None);
    assert_eq!(sim.store.staging.len(), 1);

    sim.step(HistoryEvent::FreshEnsure { verified: false })
        .unwrap();
    let live_target = sim.store.target.unwrap();
    assert_eq!(sim.store.staging.len(), 1);

    sim.step(HistoryEvent::AdvanceClock(STAGING_MIN_AGE.as_secs() - 1))
        .unwrap();
    sim.step(HistoryEvent::Reclaim { stale_live: false })
        .unwrap();
    assert_eq!(sim.store.staging.len(), 1);
    assert_eq!(sim.store.target, Some(live_target));

    sim.step(HistoryEvent::AdvanceClock(1)).unwrap();
    sim.step(HistoryEvent::Reclaim { stale_live: false })
        .unwrap();
    assert!(sim.store.staging.is_empty());
    assert_eq!(sim.store.target, Some(live_target));
}

#[test]
fn proptest_publication_histories_prevent_stale_retirement_and_recover_idempotently() {
    let mut runner = proptest::test_runner::TestRunner::new(proptest_config(DEFAULT_CASES));
    runner
        .run(
            &prop::collection::vec(arb_history_event(), 1..=18),
            run_publication_history,
        )
        .unwrap();
}

#[test]
fn proptest_reclaim_histories_preserve_live_recent_and_young_entries_idempotently() {
    let mut runner = proptest::test_runner::TestRunner::new(proptest_config(DEFAULT_CASES));
    runner
        .run(&arb_reclaim_scenario(6, 6, 4), check_reclaim_scenario)
        .unwrap();
}

#[test]
#[ignore = "extended proptest exploration for publication and recovery histories"]
fn extended_publication_histories_exploration() {
    let mut runner = proptest::test_runner::TestRunner::new(proptest_config(EXTENDED_CASES));
    runner
        .run(
            &prop::collection::vec(arb_history_event(), 1..=40),
            run_publication_history,
        )
        .unwrap();
}

#[test]
#[ignore = "extended proptest exploration for reclaim histories"]
fn extended_reclaim_histories_exploration() {
    let mut runner = proptest::test_runner::TestRunner::new(proptest_config(EXTENDED_CASES));
    runner
        .run(&arb_reclaim_scenario(10, 10, 8), check_reclaim_scenario)
        .unwrap();
}
