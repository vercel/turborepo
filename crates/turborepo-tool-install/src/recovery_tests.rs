#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};

use crate::{
    EnvKey, Error, Reuse,
    reclaim::{
        GENERATIONS_KEPT, MIN_AGE, ReclaimEnvEntry, ReclaimPlan, ReclaimStagingEntry,
        ReclaimTreeEntry, STAGING_MIN_AGE, plan_reclaim,
    },
    store::{
        EntryId, PublishDecision, PublishMode, RenameOutcome, RetireDecision, ReuseDecision,
        decide_publish_outcome,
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
struct TargetEntry {
    id: EntryId,
    health: TreeHealth,
    published_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnerState {
    Idle,
    Staged {
        mode: PublishMode,
        staging_id: u64,
        sealed: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StagingOwner {
    Active(usize),
    Crashed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StagingSlot {
    created_at: u64,
    owner: StagingOwner,
    sealed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EnvRecord {
    published_at: u64,
    trees: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug)]
enum HistoryEvent {
    Acquire { owner: usize, verified: bool },
    Seal { owner: usize },
    AbortClean { owner: usize },
    AbortCrash { owner: usize },
    Publish { owner: usize },
    Damage(DamageKind),
    InjectUnsealed,
    AdvanceClock(u64),
    Reclaim { stale_live: bool },
}

const OWNER_COUNT: usize = 3;

struct PublicationSim {
    now: u64,
    next_entry_id: u64,
    next_staging_id: u64,
    next_env_index: usize,
    primary_tree_key: String,
    target: Option<TargetEntry>,
    owners: [OwnerState; OWNER_COUNT],
    staging: BTreeMap<u64, StagingSlot>,
    envs: BTreeMap<EnvKey, EnvRecord>,
    live_env: Option<EnvKey>,
}

impl PublicationSim {
    fn new() -> Self {
        Self {
            now: 100_000,
            next_entry_id: 1,
            next_staging_id: 1,
            next_env_index: 1,
            primary_tree_key: tree_key(1),
            target: None,
            owners: [OwnerState::Idle; OWNER_COUNT],
            staging: BTreeMap::new(),
            envs: BTreeMap::new(),
            live_env: None,
        }
    }

    fn alloc_entry_id(&mut self) -> EntryId {
        let id = EntryId::new(1, self.next_entry_id);
        self.next_entry_id += 1;
        id
    }

    fn alloc_staging(&mut self, owner: usize) -> u64 {
        let id = self.next_staging_id;
        self.next_staging_id += 1;
        self.staging.insert(
            id,
            StagingSlot {
                created_at: self.now,
                owner: StagingOwner::Active(owner),
                sealed: false,
            },
        );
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

    fn check_reuse(&self, reuse: Reuse) -> bool {
        let (usable, hash_ok) = match self.target {
            Some(entry) => (
                entry.health.tree_state_usable(),
                entry.health.hash_matches(),
            ),
            None => (false, false),
        };
        match ReuseDecision::for_tree(reuse, usable, None) {
            ReuseDecision::Reuse => true,
            ReuseDecision::Stage => false,
            ReuseDecision::VerifyTreeHash => hash_ok,
        }
    }

    fn step(&mut self, event: HistoryEvent) -> Result<(), TestCaseError> {
        match event {
            HistoryEvent::Acquire { owner, verified } => {
                if self.owners[owner] != OwnerState::Idle {
                    return Ok(());
                }
                let reuse = if verified {
                    Reuse::Verified
                } else {
                    Reuse::Sealed
                };
                if self.check_reuse(reuse) {
                    return Ok(());
                }
                let observed = self.target.map(|t| t.id);
                let mode = PublishMode::from_observed(observed);
                let staging_id = self.alloc_staging(owner);
                self.owners[owner] = OwnerState::Staged {
                    mode,
                    staging_id,
                    sealed: false,
                };
            }
            HistoryEvent::Seal { owner } => {
                if let OwnerState::Staged {
                    staging_id, sealed, ..
                } = &mut self.owners[owner]
                {
                    if let Some(slot) = self.staging.get_mut(staging_id) {
                        slot.sealed = true;
                        *sealed = true;
                    } else {
                        self.owners[owner] = OwnerState::Idle;
                    }
                }
            }
            HistoryEvent::AbortClean { owner } => {
                let before = self.target;
                if let OwnerState::Staged { staging_id, .. } = self.owners[owner] {
                    self.staging.remove(&staging_id);
                    self.owners[owner] = OwnerState::Idle;
                }
                prop_assert_eq!(self.target, before);
            }
            HistoryEvent::AbortCrash { owner } => {
                let before = self.target;
                if let OwnerState::Staged { staging_id, .. } = self.owners[owner] {
                    if let Some(slot) = self.staging.get_mut(&staging_id) {
                        slot.owner = StagingOwner::Crashed;
                    }
                    self.owners[owner] = OwnerState::Idle;
                }
                prop_assert_eq!(self.target, before);
            }
            HistoryEvent::Publish { owner } => {
                let OwnerState::Staged {
                    mode,
                    staging_id,
                    sealed,
                } = self.owners[owner]
                else {
                    return Ok(());
                };
                if !sealed {
                    return Ok(());
                }
                self.owners[owner] = OwnerState::Idle;
                let Some(slot) = self.staging.remove(&staging_id) else {
                    return Ok(());
                };
                prop_assert!(slot.sealed);

                let before = self.target;
                let retire = mode.retire_decision(before.map(|t| t.id));

                if let Some(current) = before {
                    let is_stale = match mode {
                        PublishMode::PreserveExisting => true,
                        PublishMode::ReplaceExisting(observed) => observed != current.id,
                    };
                    if is_stale {
                        prop_assert_eq!(retire, RetireDecision::KeepTarget);
                    }
                    if current.health == TreeHealth::Healthy {
                        prop_assert_eq!(retire, RetireDecision::KeepTarget);
                    }
                }

                if retire == RetireDecision::RetireObserved {
                    let retired = before.expect("RetireObserved requires an existing target");
                    prop_assert_ne!(retired.health, TreeHealth::Healthy);
                    self.target = None;
                }

                let (rename, target_valid) = match self.target {
                    None => (RenameOutcome::Renamed, true),
                    Some(existing) => (RenameOutcome::TargetExists, existing.health.seal_valid()),
                };
                match decide_publish_outcome(rename, target_valid) {
                    PublishDecision::Published => {
                        let id = self.alloc_entry_id();
                        self.target = Some(TargetEntry {
                            id,
                            health: TreeHealth::Healthy,
                            published_at: self.now,
                        });
                        self.record_env_for_primary();
                    }
                    PublishDecision::AcceptedConcurrent => {
                        prop_assert_eq!(self.target, before);
                        prop_assert!(self.target.is_some_and(|t| t.health.seal_valid()));
                    }
                    PublishDecision::RetryRequired => {
                        prop_assert_eq!(self.target, before);
                        prop_assert!(self.target.is_some_and(|t| !t.health.seal_valid()));
                    }
                }
            }
            HistoryEvent::Damage(kind) => {
                if let Some(target) = &mut self.target {
                    target.health = kind.apply();
                }
            }
            HistoryEvent::InjectUnsealed => {
                if self.target.is_none() {
                    let id = self.alloc_entry_id();
                    self.target = Some(TargetEntry {
                        id,
                        health: TreeHealth::Unsealed,
                        published_at: self.now,
                    });
                }
            }
            HistoryEvent::AdvanceClock(delta) => {
                self.now = self.now.saturating_add(delta);
            }
            HistoryEvent::Reclaim { stale_live } => {
                let live = if stale_live {
                    BTreeSet::new()
                } else {
                    self.live_env.iter().cloned().collect()
                };
                self.run_reclaim_and_verify(&live)?;
            }
        }

        for owner_state in self.owners {
            if let OwnerState::Staged {
                staging_id, sealed, ..
            } = owner_state
                && let Some(slot) = self.staging.get(&staging_id)
            {
                prop_assert_eq!(slot.sealed, sealed);
            }
        }
        Ok(())
    }

    fn plan_current_reclaim(&self, live: &BTreeSet<EnvKey>) -> ReclaimPlan<ReclaimTarget> {
        let envs = self
            .envs
            .iter()
            .map(|(env, record)| ReclaimEnvEntry {
                env: env.clone(),
                age: Duration::from_secs(self.now.saturating_sub(record.published_at)),
                path: ReclaimTarget::Env(env.clone()),
            })
            .collect();
        let trees = self
            .target
            .iter()
            .map(|entry| ReclaimTreeEntry {
                key: self.primary_tree_key.clone(),
                age: self
                    .now
                    .checked_sub(entry.published_at)
                    .map(Duration::from_secs),
                path: ReclaimTarget::PrimaryTree,
            })
            .collect();
        let staging = self
            .staging
            .iter()
            .map(|(id, slot)| ReclaimStagingEntry {
                age: self
                    .now
                    .checked_sub(slot.created_at)
                    .map(Duration::from_secs),
                path: ReclaimTarget::Staging(*id),
            })
            .collect();

        plan_reclaim(live, envs, trees, staging, |env| {
            Ok(self.envs.get(env).map(|record| record.trees.clone()))
        })
        .unwrap()
    }

    fn run_reclaim_and_verify(&mut self, live: &BTreeSet<EnvKey>) -> Result<(), TestCaseError> {
        let plan = self.plan_current_reclaim(live);

        if let Some(target) = self.target {
            let tree_age = Duration::from_secs(self.now.saturating_sub(target.published_at));
            if tree_age < MIN_AGE {
                prop_assert!(plan.remove_trees.is_empty());
            }
        }

        for target in &plan.remove_staging {
            let ReclaimTarget::Staging(id) = target else {
                unreachable!()
            };
            let slot = self.staging[id];
            let slot_age = Duration::from_secs(self.now.saturating_sub(slot.created_at));
            prop_assert!(slot_age >= STAGING_MIN_AGE);
        }

        for item in plan.remove_envs {
            if let ReclaimTarget::Env(env) = item {
                prop_assert!(!live.contains(&env));
                self.envs.remove(&env);
            }
        }
        for item in plan.remove_trees {
            if item == ReclaimTarget::PrimaryTree {
                self.target = None;
            }
        }
        for item in plan.remove_staging {
            if let ReclaimTarget::Staging(id) = item {
                self.staging.remove(&id);
            }
        }

        let repeat = self.plan_current_reclaim(live);
        prop_assert_eq!(repeat, ReclaimPlan::default());
        Ok(())
    }

    fn verify_idempotent_recovery(&mut self) -> Result<(), TestCaseError> {
        for owner in 0..OWNER_COUNT {
            if let OwnerState::Staged { staging_id, .. } = self.owners[owner] {
                self.staging.remove(&staging_id);
                self.owners[owner] = OwnerState::Idle;
            }
        }

        if !self.check_reuse(Reuse::Verified) {
            let mode = PublishMode::from_observed(self.target.map(|t| t.id));
            let staging_id = self.alloc_staging(0);
            self.owners[0] = OwnerState::Staged {
                mode,
                staging_id,
                sealed: false,
            };
            self.step(HistoryEvent::Seal { owner: 0 })?;
            self.step(HistoryEvent::Publish { owner: 0 })?;
        }
        let converged = self.target.expect("recovery must leave a healthy target");
        prop_assert_eq!(converged.health, TreeHealth::Healthy);
        if self.live_env.is_none() || !self.envs.contains_key(self.live_env.as_ref().unwrap()) {
            self.record_env_for_primary();
        }

        prop_assert!(self.check_reuse(Reuse::Sealed));
        prop_assert!(self.check_reuse(Reuse::Verified));
        let staging_before = self.staging.len();
        self.step(HistoryEvent::Acquire {
            owner: 0,
            verified: false,
        })?;
        self.step(HistoryEvent::Acquire {
            owner: 1,
            verified: true,
        })?;
        prop_assert_eq!(self.owners[0], OwnerState::Idle);
        prop_assert_eq!(self.owners[1], OwnerState::Idle);
        prop_assert_eq!(self.staging.len(), staging_before);
        prop_assert_eq!(self.target, Some(converged));

        self.now = self.now.saturating_add(STAGING_MIN_AGE.as_secs());
        let live: BTreeSet<EnvKey> = self.live_env.iter().cloned().collect();
        self.run_reclaim_and_verify(&live)?;
        prop_assert!(self.staging.is_empty());
        prop_assert_eq!(self.target, Some(converged));
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReclaimTarget {
    Env(EnvKey),
    PrimaryTree,
    Staging(u64),
}

fn arb_damage() -> impl Strategy<Value = DamageKind> {
    prop_oneof![
        Just(DamageKind::TamperContent),
        Just(DamageKind::RemoveExecutable),
        Just(DamageKind::CorruptSeal),
    ]
}

fn arb_clock_delta() -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0),
        Just(60),
        Just(MIN_AGE.as_secs() - 1),
        Just(MIN_AGE.as_secs()),
        Just(STAGING_MIN_AGE.as_secs() - 1),
        Just(STAGING_MIN_AGE.as_secs()),
    ]
}

fn arb_history_event() -> impl Strategy<Value = HistoryEvent> {
    prop_oneof![
        3 => (0..OWNER_COUNT, any::<bool>()).prop_map(|(owner, verified)| HistoryEvent::Acquire { owner, verified }),
        3 => (0..OWNER_COUNT).prop_map(|owner| HistoryEvent::Seal { owner }),
        2 => (0..OWNER_COUNT).prop_map(|owner| HistoryEvent::AbortClean { owner }),
        2 => (0..OWNER_COUNT).prop_map(|owner| HistoryEvent::AbortCrash { owner }),
        4 => (0..OWNER_COUNT).prop_map(|owner| HistoryEvent::Publish { owner }),
        2 => arb_damage().prop_map(HistoryEvent::Damage),
        1 => Just(HistoryEvent::InjectUnsealed),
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
struct ReclaimCaseEnv {
    age_secs: u64,
    live: bool,
    unreadable_seal: bool,
    tree_indices: Vec<usize>,
}

#[derive(Clone, Debug)]
struct ReclaimCaseTree {
    age_secs: Option<u64>,
}

#[derive(Clone, Debug)]
struct ReclaimCaseStaging {
    age_secs: Option<u64>,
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
        0u64..=(STAGING_MIN_AGE.as_secs() * 2),
    ]
}

fn arb_opt_age_secs() -> impl Strategy<Value = Option<u64>> {
    prop_oneof![
        1 => Just(None),
        5 => arb_age_secs().prop_map(Some),
    ]
}

fn arb_reclaim_env(tree_count: usize) -> impl Strategy<Value = ReclaimCaseEnv> {
    let trees_strat = if tree_count == 0 {
        Just(Vec::new()).boxed()
    } else {
        prop::collection::vec(0..tree_count, 0..=3).boxed()
    };
    (arb_age_secs(), any::<bool>(), any::<bool>(), trees_strat).prop_map(
        |(age_secs, live, unreadable_seal, tree_indices)| ReclaimCaseEnv {
            age_secs,
            live,
            unreadable_seal,
            tree_indices,
        },
    )
}

fn arb_reclaim_scenario() -> impl Strategy<
    Value = (
        Vec<ReclaimCaseEnv>,
        Vec<ReclaimCaseTree>,
        Vec<ReclaimCaseStaging>,
    ),
> {
    (0usize..=6).prop_flat_map(|tree_count| {
        let envs = prop::collection::vec(arb_reclaim_env(tree_count), 0..=6);
        let trees = prop::collection::vec(
            arb_opt_age_secs().prop_map(|age_secs| ReclaimCaseTree { age_secs }),
            tree_count..=tree_count,
        );
        let staging = prop::collection::vec(
            arb_opt_age_secs().prop_map(|age_secs| ReclaimCaseStaging { age_secs }),
            0..=6,
        );
        (envs, trees, staging)
    })
}

fn check_reclaim_scenario(
    case_envs: Vec<ReclaimCaseEnv>,
    case_trees: Vec<ReclaimCaseTree>,
    case_staging: Vec<ReclaimCaseStaging>,
) -> Result<(), TestCaseError> {
    let mut live = BTreeSet::new();
    let mut seal_map: BTreeMap<EnvKey, Result<BTreeSet<String>, ()>> = BTreeMap::new();
    let mut env_entries = Vec::new();
    for (idx, item) in case_envs.iter().enumerate() {
        let key = env_key(idx + 1);
        if item.live {
            live.insert(key.clone());
        }
        if item.unreadable_seal {
            seal_map.insert(key.clone(), Err(()));
        } else {
            let refs = item.tree_indices.iter().map(|&t| tree_key(t + 1)).collect();
            seal_map.insert(key.clone(), Ok(refs));
        }
        env_entries.push(ReclaimEnvEntry {
            env: key,
            age: Duration::from_secs(item.age_secs),
            path: idx,
        });
    }
    let tree_entries: Vec<_> = case_trees
        .iter()
        .enumerate()
        .map(|(idx, item)| ReclaimTreeEntry {
            key: tree_key(idx + 1),
            age: item.age_secs.map(Duration::from_secs),
            path: idx,
        })
        .collect();
    let staging_entries: Vec<_> = case_staging
        .iter()
        .enumerate()
        .map(|(idx, item)| ReclaimStagingEntry {
            age: item.age_secs.map(Duration::from_secs),
            path: idx,
        })
        .collect();

    let mut unreferenced: Vec<(Duration, EnvKey, usize)> = env_entries
        .iter()
        .filter(|e| !live.contains(&e.env))
        .map(|e| (e.age, e.env.clone(), e.path))
        .collect();
    unreferenced.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));

    let mut surviving_envs: BTreeSet<EnvKey> = live.clone();
    let mut expected_remove_envs = BTreeSet::new();
    for (rank, (age, env, idx)) in unreferenced.iter().enumerate() {
        if rank >= GENERATIONS_KEPT && *age >= MIN_AGE {
            expected_remove_envs.insert(*idx);
        } else {
            surviving_envs.insert(env.clone());
        }
    }

    let expect_error = surviving_envs
        .iter()
        .any(|env| matches!(seal_map.get(env), Some(Err(()))));

    let result = plan_reclaim(
        &live,
        env_entries.clone(),
        tree_entries.clone(),
        staging_entries.clone(),
        |env| match seal_map.get(env) {
            Some(Ok(trees)) => Ok(Some(trees.clone())),
            Some(Err(())) => Err(Error::UnsafePath),
            None => Ok(None),
        },
    );

    if expect_error {
        prop_assert!(result.is_err());
        return Ok(());
    }

    let plan = result.unwrap();
    let actual_remove_envs: BTreeSet<usize> = plan.remove_envs.iter().copied().collect();
    prop_assert_eq!(&actual_remove_envs, &expected_remove_envs);

    let mut protected_trees = BTreeSet::new();
    for env in &surviving_envs {
        if let Some(Ok(trees)) = seal_map.get(env) {
            protected_trees.extend(trees.iter().cloned());
        }
    }
    let expected_remove_trees: BTreeSet<usize> = tree_entries
        .iter()
        .filter(|entry| {
            !protected_trees.contains(&entry.key) && entry.age.is_some_and(|age| age >= MIN_AGE)
        })
        .map(|entry| entry.path)
        .collect();
    let actual_remove_trees: BTreeSet<usize> = plan.remove_trees.iter().copied().collect();
    prop_assert_eq!(&actual_remove_trees, &expected_remove_trees);

    let expected_remove_staging: BTreeSet<usize> = staging_entries
        .iter()
        .filter(|entry| entry.age.is_some_and(|age| age >= STAGING_MIN_AGE))
        .map(|entry| entry.path)
        .collect();
    let actual_remove_staging: BTreeSet<usize> = plan.remove_staging.iter().copied().collect();
    prop_assert_eq!(&actual_remove_staging, &expected_remove_staging);

    let remaining_envs: Vec<_> = env_entries
        .into_iter()
        .filter(|e| !actual_remove_envs.contains(&e.path))
        .collect();
    let remaining_trees: Vec<_> = tree_entries
        .into_iter()
        .filter(|t| !actual_remove_trees.contains(&t.path))
        .collect();
    let remaining_staging: Vec<_> = staging_entries
        .into_iter()
        .filter(|s| !actual_remove_staging.contains(&s.path))
        .collect();

    let repeat = plan_reclaim(
        &live,
        remaining_envs,
        remaining_trees,
        remaining_staging,
        |env| match seal_map.get(env) {
            Some(Ok(trees)) => Ok(Some(trees.clone())),
            Some(Err(())) => Err(Error::UnsafePath),
            None => Ok(None),
        },
    )
    .unwrap();
    prop_assert_eq!(repeat, ReclaimPlan::default());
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
fn exhaustive_reclaim_boundary_and_seal_error_matrix() {
    let live_env = env_key(1);
    let kept_gen = env_key(2);
    let young_env = env_key(3);
    let exact_min_env = env_key(4);
    let live = BTreeSet::from([live_env.clone()]);

    let envs = vec![
        ReclaimEnvEntry {
            env: live_env.clone(),
            age: MIN_AGE + Duration::from_secs(3600),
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
    let trees = vec![
        ReclaimTreeEntry {
            key: tree_key(1),
            age: Some(MIN_AGE + Duration::from_secs(10)),
            path: "live-tree",
        },
        ReclaimTreeEntry {
            key: tree_key(2),
            age: Some(MIN_AGE + Duration::from_secs(10)),
            path: "kept-gen-tree",
        },
        ReclaimTreeEntry {
            key: tree_key(3),
            age: Some(MIN_AGE + Duration::from_secs(10)),
            path: "young-env-tree",
        },
        ReclaimTreeEntry {
            key: tree_key(4),
            age: Some(MIN_AGE - Duration::from_secs(1)),
            path: "orphan-young-tree",
        },
        ReclaimTreeEntry {
            key: tree_key(5),
            age: None,
            path: "orphan-future-tree",
        },
        ReclaimTreeEntry {
            key: tree_key(6),
            age: Some(MIN_AGE),
            path: "orphan-exact-min-tree",
        },
    ];
    let staging = vec![
        ReclaimStagingEntry {
            age: None,
            path: "future-staging",
        },
        ReclaimStagingEntry {
            age: Some(STAGING_MIN_AGE - Duration::from_secs(1)),
            path: "young-staging",
        },
        ReclaimStagingEntry {
            age: Some(STAGING_MIN_AGE),
            path: "exact-min-staging",
        },
    ];

    let seals = BTreeMap::from([
        (live_env.clone(), BTreeSet::from([tree_key(1)])),
        (kept_gen.clone(), BTreeSet::from([tree_key(2)])),
        (young_env.clone(), BTreeSet::from([tree_key(3)])),
        (exact_min_env.clone(), BTreeSet::from([tree_key(6)])),
    ]);

    let plan = plan_reclaim(&live, envs.clone(), trees.clone(), staging.clone(), |env| {
        Ok(seals.get(env).cloned())
    })
    .unwrap();
    assert_eq!(plan.remove_envs, vec!["kept-gen", "exact-min-env"]);
    assert_eq!(
        plan.remove_trees,
        vec!["kept-gen-tree", "orphan-exact-min-tree"]
    );
    assert_eq!(plan.remove_staging, vec!["exact-min-staging"]);

    let role_envs = vec![
        ReclaimEnvEntry {
            env: live_env.clone(),
            age: MIN_AGE * 2,
            path: "live",
        },
        ReclaimEnvEntry {
            env: young_env.clone(),
            age: Duration::from_secs(10),
            path: "rank0-young",
        },
        ReclaimEnvEntry {
            env: env_key(5),
            age: MIN_AGE - Duration::from_secs(1),
            path: "rank1-young",
        },
        ReclaimEnvEntry {
            env: exact_min_env.clone(),
            age: MIN_AGE,
            path: "rank2-doomed",
        },
    ];
    for (corrupt_env, expect_err) in [
        (&live_env, true),
        (&young_env, true),
        (&env_key(5), true),
        (&exact_min_env, false),
    ] {
        let res = plan_reclaim(&live, role_envs.clone(), Vec::new(), Vec::new(), |env| {
            if env == corrupt_env {
                Err(Error::UnsafePath)
            } else {
                Ok(Some(BTreeSet::new()))
            }
        });
        assert_eq!(res.is_err(), expect_err, "corrupt env {corrupt_env}");
        if !expect_err {
            assert_eq!(res.unwrap().remove_envs, vec!["rank2-doomed"]);
        }
    }
}

#[test]
fn regression_stale_replace_owner_cannot_retire_concurrently_published_tree() {
    let mut sim = PublicationSim::new();
    sim.step(HistoryEvent::Acquire {
        owner: 0,
        verified: false,
    })
    .unwrap();
    sim.step(HistoryEvent::Seal { owner: 0 }).unwrap();
    sim.step(HistoryEvent::Publish { owner: 0 }).unwrap();
    sim.step(HistoryEvent::Damage(DamageKind::TamperContent))
        .unwrap();
    let damaged_id = sim.target.unwrap().id;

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

    sim.step(HistoryEvent::Seal { owner: 1 }).unwrap();
    sim.step(HistoryEvent::Publish { owner: 1 }).unwrap();
    let repaired = sim.target.unwrap();
    assert_ne!(repaired.id, damaged_id);
    assert_eq!(repaired.health, TreeHealth::Healthy);

    sim.step(HistoryEvent::Seal { owner: 0 }).unwrap();
    sim.step(HistoryEvent::Publish { owner: 0 }).unwrap();
    assert_eq!(sim.target, Some(repaired));
    assert!(sim.staging.is_empty());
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
    let interloper = sim.target.unwrap();
    sim.step(HistoryEvent::Seal { owner: 0 }).unwrap();
    sim.step(HistoryEvent::Publish { owner: 0 }).unwrap();
    assert_eq!(sim.target, Some(interloper));
    assert!(sim.staging.is_empty());

    sim.verify_idempotent_recovery().unwrap();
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
    assert_eq!(sim.target, None);
    assert_eq!(sim.staging.len(), 1);

    sim.step(HistoryEvent::Acquire {
        owner: 1,
        verified: false,
    })
    .unwrap();
    sim.step(HistoryEvent::Seal { owner: 1 }).unwrap();
    sim.step(HistoryEvent::Publish { owner: 1 }).unwrap();
    let published = sim.target.unwrap();

    sim.step(HistoryEvent::AdvanceClock(STAGING_MIN_AGE.as_secs() - 1))
        .unwrap();
    sim.step(HistoryEvent::Reclaim { stale_live: false })
        .unwrap();
    assert_eq!(sim.staging.len(), 1);
    assert_eq!(sim.target, Some(published));

    sim.step(HistoryEvent::AdvanceClock(1)).unwrap();
    sim.step(HistoryEvent::Reclaim { stale_live: false })
        .unwrap();
    assert!(sim.staging.is_empty());
    assert_eq!(sim.target, Some(published));
}

#[test]
fn proptest_publication_histories_prevent_stale_retirement_and_recover_idempotently() {
    proptest!(
        proptest_config(DEFAULT_CASES),
        |(events in prop::collection::vec(arb_history_event(), 1..=24))| {
            run_publication_history(events)?;
        }
    );
}

#[test]
fn proptest_reclaim_histories_preserve_live_recent_and_young_entries_idempotently() {
    proptest!(
        proptest_config(DEFAULT_CASES),
        |((envs, trees, staging) in arb_reclaim_scenario())| {
            check_reclaim_scenario(envs, trees, staging)?;
        }
    );
}

#[test]
#[ignore = "extended proptest exploration for publication and recovery histories"]
fn extended_publication_histories_exploration() {
    proptest!(
        proptest_config(EXTENDED_CASES),
        |(events in prop::collection::vec(arb_history_event(), 1..=40))| {
            run_publication_history(events)?;
        }
    );
}

#[test]
#[ignore = "extended proptest exploration for reclaim histories"]
fn extended_reclaim_histories_exploration() {
    proptest!(
        proptest_config(EXTENDED_CASES),
        |((envs, trees, staging) in arb_reclaim_scenario())| {
            check_reclaim_scenario(envs, trees, staging)?;
        }
    );
}
