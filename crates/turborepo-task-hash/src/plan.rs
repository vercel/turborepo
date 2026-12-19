//! The plan that hashes a run's tasks in dependency order.
//!
//! A task's hash folds in the hashes of the tasks it depends on, so every task
//! is hashed after its dependencies. Some hashes also wait until a dependency
//! has run, because they include its outputs: [`HashPlan::compute`] records
//! those as deferred, and [`HashPlan::resolve`] fills one in once its
//! dependencies have finished.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use turborepo_engine::{Built, Engine, TaskDefinitionInfo, TaskNode};
use turborepo_env::EnvironmentVariableMap;
use turborepo_hash::FileHashes;
use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_scm::{OidHash, SCM};
use turborepo_task_id::TaskId;
use turborepo_telemetry::events::{
    EventBuilder, generic::GenericEventBuilder, task::PackageTaskEventBuilder,
};
use turborepo_types::{EnvMode, TaskDefinitionHashInfo};

use crate::{DeferredHashInputs, Error, TaskHashRequest, TaskHasher};

/// A task's hash, with the environment its command runs with.
pub struct HashedTask {
    pub task_hash: String,
    pub execution_env: EnvironmentVariableMap,
}

/// What the plan knows about one task: its hash, or that the hash has to wait
/// for a dependency to run.
pub enum PrecomputedTask {
    Ready(HashedTask),
    Deferred,
}

/// The hashed outputs of the tasks a waiting task depends on, with the tasks
/// that produced them.
pub struct DependencyOutputHashes {
    pub hashes: Option<Arc<FileHashes<OidHash>>>,
    pub producers: HashSet<TaskId<'static>>,
}

/// Every task's hash, and the order the tasks were hashed in.
pub struct ComputedHashes {
    tasks: HashMap<TaskId<'static>, PrecomputedTask>,
    order: Vec<TaskId<'static>>,
}

impl ComputedHashes {
    /// Takes a task's hash. Each task is dispatched exactly once, so taking it
    /// avoids cloning the environment map.
    pub fn take(&mut self, task_id: &TaskId<'static>) -> Option<PrecomputedTask> {
        self.tasks.remove(task_id)
    }

    pub fn get(&self, task_id: &TaskId<'static>) -> Option<&PrecomputedTask> {
        self.tasks.get(task_id)
    }

    /// The task IDs in the order they were hashed: by topological level,
    /// dependencies first. Empty in a dry run.
    pub fn order(&self) -> &[TaskId<'static>] {
        &self.order
    }
}

/// The one plan that decides the order in which a run's tasks are hashed, and
/// which of those hashes must wait for a dependency to run.
pub struct HashPlan<'a> {
    hasher: TaskHasher<'a>,
    package_graph: &'a PackageGraph,
    scm: &'a SCM,
    global_env_mode: EnvMode,
}

impl<'a> HashPlan<'a> {
    pub fn new(
        hasher: TaskHasher<'a>,
        package_graph: &'a PackageGraph,
        scm: &'a SCM,
        global_env_mode: EnvMode,
    ) -> Self {
        Self {
            hasher,
            package_graph,
            scm,
            global_env_mode,
        }
    }

    pub fn hasher(&self) -> &TaskHasher<'a> {
        &self.hasher
    }
}

impl<'a> HashPlan<'a> {
    /// Hashes every task in the graph, dependencies first.
    ///
    /// Independent tasks are hashed in parallel within topological waves, so a
    /// task's dependencies are always hashed before it is. A dry run reports
    /// the deferred tasks instead of hashing them, and records no order.
    pub fn compute<T>(
        &self,
        engine: &Engine<Built, T>,
        telemetry: &GenericEventBuilder,
        dry: bool,
    ) -> Result<ComputedHashes, Error>
    where
        T: TaskDefinitionInfo + TaskDefinitionHashInfo + Clone + Sync,
    {
        use petgraph::algo::toposort;
        use rayon::prelude::*;

        let graph = engine.task_graph();
        let mut sorted = toposort(graph, None).map_err(|_| Error::TaskGraphCycle)?;
        // toposort returns dependents before dependencies (edges point
        // dependent→dependency via Outgoing). Reverse so dependencies
        // come first.
        sorted.reverse();

        // Compute depth (topological level) for each node so we can process
        // independent tasks in parallel within each wave. Dependencies
        // (Outgoing neighbors) must have lower depth.
        let mut depth: HashMap<petgraph::graph::NodeIndex, usize> = HashMap::new();
        for &node_idx in &sorted {
            let max_dep_depth = graph
                .neighbors_directed(node_idx, petgraph::Direction::Outgoing)
                .filter_map(|dep| depth.get(&dep))
                .max()
                .copied();
            let d = match max_dep_depth {
                Some(dd) => dd + 1,
                None => 0,
            };
            depth.insert(node_idx, d);
        }

        let max_depth = depth.values().max().copied().unwrap_or(0);

        // Group task nodes by depth level.
        let mut waves: Vec<Vec<petgraph::graph::NodeIndex>> = vec![Vec::new(); max_depth + 1];
        for &node_idx in &sorted {
            let d = depth[&node_idx];
            waves[d].push(node_idx);
        }

        let mut results: HashMap<TaskId<'static>, PrecomputedTask> =
            HashMap::with_capacity(sorted.len());
        let mut order: Vec<TaskId<'static>> = Vec::with_capacity(sorted.len());
        // Task IDs that resolved to `PrecomputedTask::Deferred` so far.
        // Deferral is rare (JIT inputs or dependency-output inputs), so
        // most runs never insert here and the per-task dependency scan
        // below short-circuits on `is_empty`.
        let mut deferred: HashSet<TaskId<'static>> = HashSet::new();

        // Process each wave in parallel. Within a wave, all dependencies
        // have already been hashed in earlier waves, and `results` /
        // `deferred` are only written between waves, so wave workers read
        // them without locking.
        //
        // Deep dependency chains produce long tails of single-task waves;
        // dispatching those through rayon costs more than the hashing
        // itself, so small waves run inline.
        const PAR_WAVE_MIN_TASKS: usize = 4;
        type HashResult = Result<Option<(TaskId<'static>, PrecomputedTask)>, Error>;
        for wave in &waves {
            let hash_one = |&node_idx: &petgraph::graph::NodeIndex| -> HashResult {
                let node = &graph[node_idx];
                let TaskNode::Task(task_id) = node else {
                    return Ok(None);
                };

                let task_definition = engine
                    .task_definition(task_id)
                    .ok_or_else(|| Error::MissingPipelineEntry(task_id.clone()))?;

                let dependency_set = engine
                    .dependencies(task_id)
                    .ok_or_else(|| Error::MissingPipelineEntry(task_id.clone()))?;

                let has_deferred_dependency = !deferred.is_empty()
                    && dependency_set.iter().any(|dependency| {
                        let TaskNode::Task(dependency_task_id) = dependency else {
                            return false;
                        };

                        deferred.contains(dependency_task_id)
                    });

                if task_definition.inputs().has_deferred_inputs() || has_deferred_dependency {
                    if dry {
                        let package_name = PackageName::from(task_id.package());
                        let package_context = self
                            .package_graph
                            .package_task_context(&package_name)
                            .ok_or_else(|| {
                                Error::MissingPackageContext(package_name.to_string())
                            })?;
                        self.hasher.insert_deferred_hash(
                            task_id,
                            task_definition,
                            &package_context,
                        )?;
                    }
                    return Ok(Some((task_id.clone(), PrecomputedTask::Deferred)));
                }

                self.hash_ready_task(engine, telemetry, task_id)
                    .map(|precomputed_task| Some((task_id.clone(), precomputed_task)))
            };

            let wave_results: Vec<HashResult> = if wave.len() >= PAR_WAVE_MIN_TASKS {
                wave.par_iter().map(hash_one).collect()
            } else {
                wave.iter().map(hash_one).collect()
            };

            for result in wave_results {
                if let Some((task_id, precomputed)) = result? {
                    if matches!(precomputed, PrecomputedTask::Deferred) {
                        deferred.insert(task_id.clone());
                    }
                    if !dry {
                        order.push(task_id.clone());
                    }
                    results.insert(task_id, precomputed);
                }
            }
        }

        Ok(ComputedHashes {
            tasks: results,
            order,
        })
    }

    /// Hashes one waiting task now that its dependencies have run, and unblocks
    /// the tasks that were waiting only on it.
    pub fn resolve<T>(
        &self,
        computed: &mut ComputedHashes,
        engine: &Engine<Built, T>,
        task_id: &TaskId<'static>,
        telemetry: &GenericEventBuilder,
        dependency_output_hashes: DependencyOutputHashes,
    ) -> Result<HashedTask, Error>
    where
        T: TaskDefinitionInfo + TaskDefinitionHashInfo + Clone + Sync,
    {
        let DependencyOutputHashes { hashes, producers } = dependency_output_hashes;

        let package_name = PackageName::from(task_id.package());
        let package_context = self
            .package_graph
            .package_task_context(&package_name)
            .ok_or_else(|| Error::MissingPackageContext(package_name.to_string()))?;
        let task_definition = engine
            .task_definition(task_id)
            .ok_or_else(|| Error::MissingPipelineEntry(task_id.clone()))?;
        let dependency_set = engine
            .dependencies(task_id)
            .ok_or_else(|| Error::MissingPipelineEntry(task_id.clone()))?;

        let package_task_event =
            PackageTaskEventBuilder::new(task_id.package(), task_id.task()).with_parent(telemetry);
        let task_hash_telemetry = package_task_event.child();

        let task_hash = if task_definition.inputs().has_deferred_inputs() {
            self.hasher.calculate_task_hash_with_deferred_inputs(
                TaskHashRequest {
                    task_id,
                    task_definition,
                    package_context: &package_context,
                    dependency_set: &dependency_set,
                    telemetry: task_hash_telemetry,
                },
                DeferredHashInputs {
                    scm: self.scm,
                    repo_root: self.hasher.repository_root(),
                    // Deferred inputs are hashed after dependencies run. Read them
                    // from disk instead of consulting the run-start repo index.
                    repo_index: None,
                    dependency_output_hashes: hashes,
                    dependency_output_producers: &producers,
                },
            )?
        } else {
            self.hasher.calculate_task_hash(
                task_id,
                task_definition,
                &package_context,
                &dependency_set,
                task_hash_telemetry,
            )?
        };

        let execution_env = self.hasher.env(task_id, task_definition)?;

        self.unblock_waiting_tasks(computed, engine, telemetry)?;

        Ok(HashedTask {
            task_hash,
            execution_env,
        })
    }

    fn hash_ready_task<T>(
        &self,
        engine: &Engine<Built, T>,
        telemetry: &GenericEventBuilder,
        task_id: &TaskId<'static>,
    ) -> Result<PrecomputedTask, Error>
    where
        T: TaskDefinitionInfo + TaskDefinitionHashInfo + Clone + Sync,
    {
        let package_name = PackageName::from(task_id.package());
        let package_context = self
            .package_graph
            .package_task_context(&package_name)
            .ok_or_else(|| Error::MissingPackageContext(package_name.to_string()))?;

        let task_definition = engine
            .task_definition(task_id)
            .ok_or_else(|| Error::MissingPipelineEntry(task_id.clone()))?;

        let task_env_mode = task_definition.env_mode().unwrap_or(self.global_env_mode);

        let dependency_set = engine
            .dependencies(task_id)
            .ok_or_else(|| Error::MissingPipelineEntry(task_id.clone()))?;

        let package_task_event =
            PackageTaskEventBuilder::new(task_id.package(), task_id.task()).with_parent(telemetry);
        package_task_event.track_env_mode(&task_env_mode.to_string());

        let task_hash_telemetry = package_task_event.child();
        let task_hash = self.hasher.calculate_task_hash(
            task_id,
            task_definition,
            &package_context,
            &dependency_set,
            task_hash_telemetry,
        )?;

        let execution_env = self.hasher.env(task_id, task_definition)?;

        Ok(PrecomputedTask::Ready(HashedTask {
            task_hash,
            execution_env,
        }))
    }

    fn unblock_waiting_tasks<T>(
        &self,
        computed: &mut ComputedHashes,
        engine: &Engine<Built, T>,
        telemetry: &GenericEventBuilder,
    ) -> Result<(), Error>
    where
        T: TaskDefinitionInfo + TaskDefinitionHashInfo + Clone + Sync,
    {
        use rayon::prelude::*;

        // Build incremental readiness once: an unresolved-dependency count
        // per deferred task and reverse edges from each unhashed dependency
        // to the deferred tasks waiting on it. Hashing a task then touches
        // only its dependents instead of rescanning every candidate each
        // round.
        let task_hash_tracker = self.hasher.task_hash_tracker();
        let mut pending_deps: HashMap<TaskId<'static>, usize> = HashMap::new();
        let mut waiting_on: HashMap<TaskId<'static>, Vec<TaskId<'static>>> = HashMap::new();
        let mut ready: Vec<TaskId<'static>> = Vec::new();

        for (task_id, precomputed_task) in computed.tasks.iter() {
            if !matches!(precomputed_task, PrecomputedTask::Deferred) {
                continue;
            }

            let Some(task_definition) = engine.task_definition(task_id) else {
                return Err(Error::MissingPipelineEntry(task_id.clone()));
            };
            if task_definition.inputs().has_deferred_inputs() {
                continue;
            }

            let mut pending = 0;
            for dependency in engine
                .dependencies(task_id)
                .ok_or_else(|| Error::MissingPipelineEntry(task_id.clone()))?
                .iter()
            {
                let TaskNode::Task(dependency_task_id) = dependency else {
                    continue;
                };
                if task_hash_tracker.hash(dependency_task_id).is_none() {
                    pending += 1;
                    waiting_on
                        .entry(dependency_task_id.clone())
                        .or_default()
                        .push(task_id.clone());
                }
            }

            if pending == 0 {
                ready.push(task_id.clone());
            } else {
                pending_deps.insert(task_id.clone(), pending);
            }
        }

        while !ready.is_empty() {
            type HashResult = Result<(TaskId<'static>, PrecomputedTask), Error>;
            let hash_results: Vec<HashResult> = ready
                .par_iter()
                .map(|task_id| {
                    self.hash_ready_task(engine, telemetry, task_id)
                        .map(|precomputed_task| (task_id.clone(), precomputed_task))
                })
                .collect();

            let mut next_ready = Vec::new();
            for result in hash_results {
                let (task_id, precomputed_task) = result?;
                computed.tasks.insert(task_id.clone(), precomputed_task);

                // Unblock the deferred tasks that were waiting only on this
                // hash (among others they still wait for).
                if let Some(waiters) = waiting_on.remove(&task_id) {
                    for waiter in waiters {
                        let Some(pending) = pending_deps.get_mut(&waiter) else {
                            continue;
                        };
                        *pending -= 1;
                        if *pending == 0 {
                            pending_deps.remove(&waiter);
                            next_ready.push(waiter);
                        }
                    }
                }
            }
            ready = next_ready;
        }

        Ok(())
    }
}
