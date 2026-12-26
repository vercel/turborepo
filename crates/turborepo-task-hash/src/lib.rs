//! turborepo-task-hash: Task hashing utilities for Turborepo cache invalidation
//!
//! This crate provides the core task hashing logic for Turborepo. It computes
//! hashes for tasks based on their inputs (files, environment variables,
//! dependencies) to determine cache invalidation.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

pub mod global_hash;
pub mod plan;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use dashmap::DashMap;
pub use global_hash::*;
pub use plan::*;
use rayon::prelude::*;
use serde::Serialize;
use thiserror::Error;
use tracing::debug;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
    RelativeUnixPathBuf,
};
use turborepo_cache::CacheHitMetadata;
use turborepo_env::{BySource, DetailedMap, EnvironmentVariableMap, WildcardMapCache};
use turborepo_frameworks::{Framework, Slug as FrameworkSlug, infer_framework};
use turborepo_hash::{FileHashes, TaskHashable, TurboHash};
use turborepo_repository::package_graph::{PackageGraph, PackageName, PackageTaskContext};
use turborepo_scm::{OidHash, SCM};
use turborepo_task_graph::TaskNode;
use turborepo_task_id::TaskId;
use turborepo_telemetry::events::task::PackageTaskEventBuilder;
use turborepo_types::{
    EffectiveTaskInputs, EnvMode, HashTrackerCacheHitMetadata, HashTrackerDetailedMap,
    HashTrackerInfo, TaskCommandOverride, TaskDefinitionHashInfo, TaskInputs,
};

fn env_var_names_for_debug_log(env_vars: &EnvironmentVariableMap) -> Vec<String> {
    env_vars.names()
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("Missing pipeline entry: {0}")]
    MissingPipelineEntry(TaskId<'static>),
    #[error("Missing authoritative package task context for {0}.")]
    MissingPackageContext(String),
    #[error("Task {task_id} does not belong to package context {package}.")]
    TaskPackageMismatch {
        task_id: TaskId<'static>,
        package: PackageName,
    },
    #[error("Missing external dependency fingerprint for {0}.")]
    MissingExternalDependencyHash(PackageName),
    #[error(
        "Package context repository root {context_root} does not match hashing repository root \
         {repo_root}."
    )]
    ContextRepositoryRootMismatch {
        context_root: AbsoluteSystemPathBuf,
        repo_root: AbsoluteSystemPathBuf,
    },
    #[error("Cannot find package-file hash for {0}.")]
    MissingPackageFileHash(String),
    #[error("Missing hash for dependent task {0}.")]
    MissingDependencyTaskHash(String),
    #[error("The task graph contains a cycle.")]
    TaskGraphCycle,
    #[error("Cannot acquire lock for task hash tracker.")]
    Mutex,
    #[error(
        "Error processing environment patterns for task {task_id} (including global exclusions): \
         {err}"
    )]
    EnvPattern {
        task_id: TaskId<'static>,
        #[source]
        err: turborepo_env::Error,
    },
    #[error(transparent)]
    Scm(#[from] turborepo_scm::Error),
    #[error(transparent)]
    Env(#[from] turborepo_env::Error),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error(transparent)]
    Hash(#[from] turborepo_hash::Error),
}

#[derive(Debug, Default, Clone)]
pub struct PackageInputsHashes {
    hashes: HashMap<TaskId<'static>, String>,
    expanded_hashes: HashMap<TaskId<'static>, Arc<FileHashes<OidHash>>>,
}

pub const JIT_DEFERRED_TASK_HASH_MESSAGE: &str = "Deferred because JIT hashing mode was used.";
pub const DEPENDENCY_OUTPUTS_DEFERRED_TASK_HASH_MESSAGE: &str =
    "Deferred because dependencyOutputs hashing mode was used.";

fn validate_task_context(
    task_id: &TaskId<'static>,
    package_context: &PackageTaskContext<'_>,
    repository_root: &AbsoluteSystemPath,
) -> Result<(), Error> {
    if package_context.repository_root() != repository_root {
        return Err(Error::ContextRepositoryRootMismatch {
            context_root: package_context.repository_root().to_owned(),
            repo_root: repository_root.to_owned(),
        });
    }
    let task_package = task_id.to_workspace_name();
    if &task_package == package_context.package() {
        Ok(())
    } else {
        Err(Error::TaskPackageMismatch {
            task_id: task_id.clone(),
            package: package_context.package().clone(),
        })
    }
}

impl PackageInputsHashes {
    #[tracing::instrument(skip(all_tasks, package_graph, task_definitions, repo_root, scm))]
    pub fn calculate_file_hashes<'a, T>(
        scm: &SCM,
        all_tasks: impl Iterator<Item = &'a TaskNode>,
        package_graph: &PackageGraph,
        task_definitions: &HashMap<TaskId<'static>, T>,
        repo_root: &AbsoluteSystemPath,
        needs_expanded_hashes: bool,
    ) -> Result<PackageInputsHashes, Error>
    where
        T: TaskDefinitionHashInfo + Sync,
    {
        if package_graph.repo_root() != repo_root {
            return Err(Error::ContextRepositoryRootMismatch {
                context_root: package_graph.repo_root().to_owned(),
                repo_root: repo_root.to_owned(),
            });
        }
        tracing::trace!(scm_manual=%scm.is_manual(), "scm running in {} mode", if scm.is_manual() { "manual" } else { "git" });

        struct TaskInfo<'b> {
            task_id: TaskId<'static>,
            package_path: &'b AnchoredSystemPath,
            inputs: EffectiveTaskInputs<'b>,
        }

        let collect_span = tracing::info_span!("collect_task_hash_keys").entered();
        let mut task_infos = Vec::new();
        for task in all_tasks {
            let TaskNode::Task(task_id) = task else {
                continue;
            };
            let task_definition = task_definitions
                .get(task_id)
                .ok_or_else(|| Error::MissingPipelineEntry(task_id.clone()))?;
            let workspace_name = task_id.to_workspace_name();
            let package_path = package_graph
                .package_task_context(&workspace_name)
                .map(|context| context.directory())
                .ok_or_else(|| Error::MissingPackageContext(workspace_name.to_string()))?;
            task_infos.push(TaskInfo {
                task_id: task_id.clone(),
                package_path,
                inputs: EffectiveTaskInputs {
                    declared: task_definition.inputs(),
                    tracked_outputs: task_definition.outputs(),
                },
            });
        }

        type HashKey<'a> = (AnchoredSystemPathBuf, EffectiveTaskInputs<'a>);
        let mut unique_keys: Vec<HashKey<'_>> = Vec::new();
        let mut key_indices: HashMap<HashKey<'_>, usize> = HashMap::new();
        let mut task_key_map: Vec<usize> = Vec::with_capacity(task_infos.len());

        for info in &task_infos {
            let key = (info.package_path.to_owned(), info.inputs);
            let idx = match key_indices.entry(key) {
                std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let idx = unique_keys.len();
                    unique_keys.push(e.key().clone());
                    e.insert(idx);
                    idx
                }
            };
            task_key_map.push(idx);
        }

        debug!(
            total_tasks = task_infos.len(),
            unique_hash_keys = unique_keys.len(),
            "file hash deduplication"
        );
        drop(collect_span);

        // Phase 2: Compute file hashes in parallel across unique keys. The
        // summary hash of each `FileHashes` is computed here too, once per
        // unique key, so distribution below never re-hashes for the many
        // tasks that share a key.
        // EMFILE (too many open files) errors are handled via retry-with-backoff
        // in the globwalk and hash_objects layers, so we can safely parallelize
        // all keys on rayon without worrying about fd exhaustion.
        let hash_span = tracing::info_span!("hash_unique_inputs").entered();
        // A task's file hashes paired with the key they hash to.
        type FileHashesAndKey = (Arc<FileHashes<OidHash>>, String);
        let file_hash_results: Vec<Result<FileHashesAndKey, Error>> = unique_keys
            .into_par_iter()
            .map(|(package_path, effective_inputs)| {
                let inputs = effective_inputs.declared;
                let mut file_hashes = if !inputs.eager {
                    Arc::new(FileHashes(Vec::new()))
                } else {
                    let all_globs: Vec<_> = inputs.all_globs().collect();
                    let mut hashes = scm.get_package_file_hashes(
                        repo_root,
                        &package_path,
                        &all_globs,
                        inputs.default,
                        None,
                    )?;
                    if let Some(authored) = inputs.explicit_override_globs() {
                        hashes.extend(scm.get_explicit_input_file_hashes(
                            repo_root,
                            &package_path,
                            authored,
                        )?);
                    }
                    let mut hashes: Vec<_> = hashes.into_iter().collect();
                    hashes.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
                    Arc::new(FileHashes(hashes))
                };
                let tracked_outputs = scm.get_tracked_output_hashes(
                    repo_root,
                    &package_path,
                    &effective_inputs.tracked_outputs.inclusions,
                    &effective_inputs.tracked_outputs.exclusions,
                )?;
                if !tracked_outputs.is_empty() {
                    file_hashes = combine_file_hashes(
                        &file_hashes,
                        &FileHashes(tracked_outputs.into_iter().collect()),
                    );
                }
                let hash = file_hashes.as_ref().hash();
                Ok((file_hashes, hash))
            })
            .collect();

        let file_hash_results: Vec<FileHashesAndKey> = file_hash_results
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
        drop(hash_span);

        // Phase 3: Distribute shared results to individual tasks.
        let _span = tracing::info_span!("distribute_task_file_hashes").entered();
        let mut hashes = HashMap::with_capacity(task_infos.len());
        let mut expanded_hashes = if needs_expanded_hashes {
            HashMap::with_capacity(task_infos.len())
        } else {
            HashMap::new()
        };

        for (i, info) in task_infos.into_iter().enumerate() {
            let key_idx = task_key_map[i];
            let (file_hashes, hash) = &file_hash_results[key_idx];

            hashes.insert(info.task_id.clone(), hash.clone());
            if needs_expanded_hashes || info.inputs.declared.has_deferred_inputs() {
                expanded_hashes.insert(info.task_id, Arc::clone(file_hashes));
            }
        }

        Ok(PackageInputsHashes {
            hashes,
            expanded_hashes,
        })
    }
}

/// Collect the stored external resolution fingerprint for every task namespace.
#[tracing::instrument(skip_all)]
pub fn compute_external_deps_hashes(
    package_graph: &PackageGraph,
) -> Result<HashMap<String, String>, Error> {
    package_graph
        .package_resolution_states()
        .into_iter()
        .map(|(package, resolution)| {
            let hash = resolution.task_hash().ok_or_else(|| {
                Error::MissingExternalDependencyHash(PackageName::from(package.as_str()))
            })?;
            Ok((package, hash.to_string()))
        })
        .collect()
}

#[derive(Default, Debug, Clone)]
pub struct TaskHashTracker {
    state: Arc<RwLock<TaskHashTrackerState>>,
}

#[derive(Default, Debug, Serialize)]
pub struct TaskHashTrackerState {
    #[serde(skip)]
    package_task_env_vars: HashMap<TaskId<'static>, DetailedMap>,
    package_task_hashes: HashMap<TaskId<'static>, Arc<str>>,
    #[serde(skip)]
    package_task_framework: HashMap<TaskId<'static>, FrameworkSlug>,
    #[serde(skip)]
    package_task_outputs: HashMap<TaskId<'static>, Vec<AnchoredSystemPathBuf>>,
    #[serde(skip)]
    package_task_cache: HashMap<TaskId<'static>, CacheHitMetadata>,
    #[serde(skip)]
    package_task_inputs_expanded_hashes: HashMap<TaskId<'static>, Arc<FileHashes<OidHash>>>,
}

/// Configuration options consumed by [`TaskHasher`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HashConfig {
    /// Whether to infer the framework for each workspace.
    pub framework_inference: bool,
    /// Whether this is a single-package repo (not a monorepo).
    pub single_package: bool,
    /// Default environment mode when a task definition does not override it.
    pub env_mode: EnvMode,
    /// Arguments passed through to tasks after `--`.
    pub pass_through_args: Vec<String>,
}

/// Computed hash facts for one task: its cache key, the environment its
/// command runs with, and any detected framework.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskFacts {
    pub hash: String,
    pub env: EnvironmentVariableMap,
    pub framework: Option<FrameworkSlug>,
}

/// Information shared by eager and deferred hashing of one task.
pub struct TaskHashRequest<'a, 'context, 'dep, T> {
    pub task_id: &'a TaskId<'static>,
    pub task_definition: &'a T,
    pub package_context: &'a PackageTaskContext<'context>,
    pub dependency_set: &'a [&'dep TaskNode],
    pub telemetry: PackageTaskEventBuilder,
}

/// Repository and dependency outputs needed only for deferred task hashing.
pub struct DeferredHashInputs<'a> {
    pub scm: &'a SCM,
    pub repo_root: &'a AbsoluteSystemPath,
    pub dependency_output_hashes: Option<Arc<FileHashes<OidHash>>>,
    pub dependency_output_producers: &'a HashSet<TaskId<'static>>,
}

/// Caches package-inputs hashes, and package-task hashes.
pub struct TaskHasher<'a> {
    hashes: HashMap<TaskId<'static>, String>,
    config: HashConfig,
    env_at_execution_start: &'a EnvironmentVariableMap,
    global_env: EnvironmentVariableMap,
    global_env_patterns: &'a [String],
    global_hashes: &'a GlobalHashes,
    repository_root: &'a AbsoluteSystemPath,
    task_hash_tracker: TaskHashTracker,
    /// Builtin pass-through env vars matched against the environment once at
    /// construction; the set is invariant for the lifetime of the hasher.
    builtin_pass_through_env: EnvironmentVariableMap,
    /// Memoized wildcard matches so tasks sharing the same `env` or
    /// `passThroughEnv` patterns don't recompile regexes and rescan the
    /// environment.
    wildcard_cache: WildcardMapCache,
    external_deps_hash_cache: HashMap<String, String>,
    /// Memoized framework inference keyed by package name. Inference scans
    /// every known framework's dependency matchers against the package's
    /// external declarations, and the result is identical for every task in
    /// the package, so compute it once per package instead of once per task.
    framework_cache: DashMap<String, Option<&'static Framework>>,
}

impl<'a> TaskHasher<'a> {
    pub fn validate_package_context(
        &self,
        task_id: &TaskId<'static>,
        package_context: &PackageTaskContext<'_>,
    ) -> Result<(), Error> {
        validate_task_context(task_id, package_context, self.repository_root)
    }

    pub fn new(
        package_inputs_hashes: PackageInputsHashes,
        config: HashConfig,
        env_at_execution_start: &'a EnvironmentVariableMap,
        global_hashes: &'a GlobalHashes,
        repository_root: &'a AbsoluteSystemPath,
        global_env: EnvironmentVariableMap,
        global_env_patterns: &'a [String],
    ) -> Self {
        let PackageInputsHashes {
            hashes,
            expanded_hashes,
        } = package_inputs_hashes;

        let builtin_pass_through_env = env_at_execution_start
            .builtin_pass_through_env()
            .unwrap_or_default();

        Self {
            hashes,
            config,
            env_at_execution_start,
            global_hashes,
            repository_root,
            global_env,
            global_env_patterns,
            task_hash_tracker: TaskHashTracker::new(expanded_hashes),
            builtin_pass_through_env,
            wildcard_cache: WildcardMapCache::default(),
            external_deps_hash_cache: HashMap::new(),
            framework_cache: DashMap::new(),
        }
    }

    /// Resolves the effective environment mode for a task.
    pub fn task_env_mode<T: TaskDefinitionHashInfo>(&self, task_definition: &T) -> EnvMode {
        task_definition.env_mode().unwrap_or(self.config.env_mode)
    }

    /// Cache stored external resolution fingerprints for all task namespaces.
    #[tracing::instrument(skip_all)]
    pub fn precompute_external_deps_hashes(
        &mut self,
        package_graph: &PackageGraph,
    ) -> Result<(), Error> {
        if self.config.single_package {
            return Ok(());
        }
        self.external_deps_hash_cache = compute_external_deps_hashes(package_graph)?;
        Ok(())
    }

    /// Install an externally computed dependency-hash cache (see
    /// [`compute_external_deps_hashes`]). Lets callers compute the cache
    /// concurrently with other startup work instead of serially during
    /// hasher construction.
    pub fn set_external_deps_hash_cache(&mut self, cache: HashMap<String, String>) {
        self.external_deps_hash_cache = cache;
    }

    /// Per-package external dependency hashes computed for task hashing.
    /// Exposed so run-summary construction can reuse them instead of
    /// re-sorting and re-hashing each package's transitive closure.
    pub fn external_deps_hash_cache(&self) -> &HashMap<String, String> {
        &self.external_deps_hash_cache
    }

    #[tracing::instrument(skip(self, task_definition, package_context, dependency_set))]
    pub fn calculate_task_hash<T: TaskDefinitionHashInfo>(
        &self,
        task_id: &TaskId<'static>,
        task_definition: &T,
        package_context: &PackageTaskContext<'_>,
        dependency_set: &[&TaskNode],
        telemetry: PackageTaskEventBuilder,
    ) -> Result<TaskFacts, Error> {
        self.validate_package_context(task_id, package_context)?;
        let hash_of_files = self
            .hashes
            .get(task_id)
            .ok_or_else(|| Error::MissingPackageFileHash(task_id.to_string()))?;
        self.calculate_task_hash_with_file_hash(
            TaskHashRequest {
                task_id,
                task_definition,
                package_context,
                dependency_set,
                telemetry,
            },
            hash_of_files,
            None,
        )
    }

    #[tracing::instrument(
        skip_all,
        fields(
            task_id = ?task.task_id,
            telemetry = ?task.telemetry,
            repo_root = ?inputs.repo_root,
            dependency_output_hashes = ?inputs.dependency_output_hashes,
            dependency_output_producers = ?inputs.dependency_output_producers
        )
    )]
    pub fn calculate_task_hash_with_deferred_inputs<T: TaskDefinitionHashInfo>(
        &self,
        task: TaskHashRequest<'_, '_, '_, T>,
        inputs: DeferredHashInputs<'_>,
    ) -> Result<TaskFacts, Error> {
        let TaskHashRequest {
            task_id,
            task_definition,
            package_context,
            dependency_set,
            telemetry,
        } = task;
        let DeferredHashInputs {
            scm,
            repo_root,
            dependency_output_hashes,
            dependency_output_producers,
        } = inputs;
        validate_task_context(task_id, package_context, repo_root)?;
        self.validate_package_context(task_id, package_context)?;
        if repo_root != self.repository_root {
            return Err(Error::ContextRepositoryRootMismatch {
                context_root: self.repository_root.to_owned(),
                repo_root: repo_root.to_owned(),
            });
        }
        let package_path = package_context.directory();
        let jit_hashes = task_definition
            .inputs()
            .has_jit_inputs()
            .then(|| {
                file_hashes_for_inputs(
                    scm,
                    repo_root,
                    package_path,
                    &task_definition.inputs().jit_globs,
                    task_definition.inputs().jit_default,
                )
            })
            .transpose()?;
        let eager_hashes = self
            .task_hash_tracker
            .get_expanded_inputs(task_id)
            .ok_or_else(|| Error::MissingPackageFileHash(task_id.to_string()))?;
        let mut combined_hashes = eager_hashes;
        if let Some(jit_hashes) = jit_hashes {
            combined_hashes = combine_file_hashes(&combined_hashes, &jit_hashes);
        }
        if let Some(dependency_output_hashes) = dependency_output_hashes {
            combined_hashes = combine_file_hashes(&combined_hashes, &dependency_output_hashes);
        }
        let hash_of_files = combined_hashes.as_ref().hash();

        self.task_hash_tracker
            .insert_expanded_inputs(task_id.clone(), combined_hashes);

        self.calculate_task_hash_with_file_hash(
            TaskHashRequest {
                task_id,
                task_definition,
                package_context,
                dependency_set,
                telemetry,
            },
            &hash_of_files,
            Some(dependency_output_producers),
        )
    }

    pub fn insert_deferred_hash<T: TaskDefinitionHashInfo>(
        &self,
        task_id: &TaskId<'static>,
        task_definition: &T,
        package_context: &PackageTaskContext<'_>,
    ) -> Result<(), Error> {
        self.validate_package_context(task_id, package_context)?;
        // Report the same framework and inferred env vars that the hash will
        // include once it is computed at execution time, so a dry run doesn't
        // hide them.
        let framework = self.infer_framework(task_id, package_context);
        let env_vars = self.calculate_env_vars(task_id, task_definition, framework)?;
        self.task_hash_tracker.insert_hash(
            task_id.clone(),
            env_vars,
            Arc::from(deferred_task_hash_message(task_definition.inputs())),
            framework.map(|f| f.slug()),
        );
        Ok(())
    }

    /// Infers the framework of a task's package, if framework inference is
    /// enabled. The result only depends on the package's external
    /// declarations, so it's memoized per package and shared by all of the
    /// package's tasks. A racing recompute between `get` and `insert`
    /// produces the same value, so it's harmless.
    fn infer_framework(
        &self,
        task_id: &TaskId<'static>,
        package_context: &PackageTaskContext<'_>,
    ) -> Option<&'static Framework> {
        if !self.config.framework_inference {
            return None;
        }
        if let Some(cached) = self.framework_cache.get(task_id.package()) {
            return *cached;
        }
        let is_monorepo = !self.config.single_package;
        let inferred = infer_framework(package_context.external_declarations(), is_monorepo);
        self.framework_cache
            .insert(task_id.package().to_string(), inferred);
        inferred
    }

    fn calculate_task_hash_with_file_hash<T: TaskDefinitionHashInfo>(
        &self,
        task: TaskHashRequest<'_, '_, '_, T>,
        hash_of_files: &str,
        excluded_dependency_hashes: Option<&HashSet<TaskId<'static>>>,
    ) -> Result<TaskFacts, Error> {
        let TaskHashRequest {
            task_id,
            task_definition,
            package_context,
            dependency_set,
            telemetry,
        } = task;
        let task_env_mode = self.task_env_mode(task_definition);
        let is_monorepo = !self.config.single_package;

        let framework = self
            .infer_framework(task_id, package_context)
            .inspect(|framework| {
                debug!("auto detected framework for {}", task_id.package());
                debug!(
                    "framework: {}, env_prefix: {:?}",
                    framework.slug(),
                    framework.env(self.env_at_execution_start)
                );
                telemetry.track_framework(framework.slug().to_string());
            });
        let framework_slug = framework.as_ref().map(|f| f.slug());
        let env_vars = self.calculate_env_vars(task_id, task_definition, framework)?;

        let outputs = task_definition.hashable_outputs(task_id, package_context.log_namespace());
        let task_dependency_hashes =
            self.calculate_dependency_hashes(dependency_set, excluded_dependency_hashes)?;
        let external_deps_hash: Option<&str> = if !is_monorepo {
            None
        } else {
            Some(
                self.external_deps_hash_cache
                    .get(task_id.package())
                    .ok_or_else(|| {
                        Error::MissingExternalDependencyHash(package_context.package().clone())
                    })?,
            )
        };

        if !env_vars.all.is_empty() {
            debug!(
                "task hash env var names for {}:{}\n vars: {:?}",
                task_id.package(),
                task_id.task(),
                env_var_names_for_debug_log(&env_vars.all)
            );
        }

        let hashable_env_pairs = env_vars.all.to_hashable();

        let package_dir = package_context.directory().to_unix();
        // We wrap in an Option to mimic Go's serialization of nullable values
        // and retain the existing bytes for every context located at the
        // repository directory, including aggregate Cargo task namespaces.
        // Task identity was independently validated against the context.
        let optional_package_dir = (!package_dir.is_empty()).then_some(package_dir);

        let task_hashable = TaskHashable {
            global_hash: self.global_hashes.for_task(package_context),
            task_dependency_hashes,
            package_dir: optional_package_dir,
            hash_of_files,
            external_deps_hash,
            task: task_id.task(),
            outputs,

            pass_through_args: &self.config.pass_through_args,
            env: task_definition.env(),
            resolved_env_vars: hashable_env_pairs,
            pass_through_env: task_definition.pass_through_env().unwrap_or_default(),
            env_mode: task_env_mode,
            command_override: match task_definition.command() {
                Some(TaskCommandOverride::Argv(argv)) => argv.as_slice(),
                _ => &[],
            },
            command_opt_out: matches!(
                task_definition.command(),
                Some(TaskCommandOverride::OptOut | TaskCommandOverride::Aggregate)
            ),
            experimental_ci: task_definition.experimental_ci(),
            added_args: task_definition.added_args(),
        };

        let task_hash = task_hashable.calculate_task_hash()?;
        let env = self.execution_env(task_env_mode, task_definition, &env_vars.all)?;

        let task_hash_arc: Arc<str> = Arc::from(task_hash.as_str());
        self.task_hash_tracker.insert_hash(
            task_id.clone(),
            env_vars,
            task_hash_arc,
            framework_slug.clone(),
        );

        Ok(TaskFacts {
            hash: task_hash,
            env,
            framework: framework_slug,
        })
    }

    fn calculate_env_vars<T: TaskDefinitionHashInfo>(
        &self,
        task_id: &TaskId<'static>,
        task_definition: &T,
        framework: Option<&Framework>,
    ) -> Result<DetailedMap, Error> {
        if let Some(framework) = framework {
            let mut computed_wildcards = framework.env(self.env_at_execution_start);

            match self.env_at_execution_start.get("TURBO_CI_VENDOR_ENV_KEY") {
                Some(exclude_prefix) if !exclude_prefix.is_empty() => {
                    let computed_exclude = format!("!{exclude_prefix}*");
                    debug!("TURBO_CI_VENDOR_ENV_KEY present; excluding matching env vars");
                    computed_wildcards.push(computed_exclude);
                }
                Some(_) => {
                    debug!("TURBO_CI_VENDOR_ENV_KEY present but empty; no env vars excluded");
                }
                None => {
                    debug!("TURBO_CI_VENDOR_ENV_KEY not present; no env vars excluded");
                }
            }

            // `globalEnv` exclusions opt every package out of the inferred
            // variables they match. They only filter inference: a variable the
            // task lists in its own `env` stays in its hash, as it does in a
            // package without a detected framework.
            computed_wildcards.extend(
                self.global_env_patterns
                    .iter()
                    .filter(|p| p.starts_with('!'))
                    .cloned(),
            );

            let inference = self
                .wildcard_cache
                .get_or_compute(self.env_at_execution_start, &computed_wildcards)
                .map_err(|err| Error::EnvPattern {
                    task_id: task_id.clone().into_owned(),
                    err,
                })?;
            let user_env_var_set = self
                .wildcard_cache
                .get_or_compute(self.env_at_execution_start, task_definition.env())
                .map_err(|err| Error::EnvPattern {
                    task_id: task_id.clone().into_owned(),
                    err,
                })?;

            Ok(DetailedMap::from_task_env_parts(
                &inference.resolved,
                &user_env_var_set.maps,
            ))
        } else {
            let matched = self
                .wildcard_cache
                .get_or_compute(self.env_at_execution_start, task_definition.env())?;

            Ok(DetailedMap {
                by_source: BySource {
                    explicit: matched.resolved.clone(),
                    matching: EnvironmentVariableMap::default(),
                },
                all: matched.resolved.clone(),
            })
        }
    }

    /// Gets the hashes of a task's dependencies. Because the visitor
    /// receives the nodes in topological order, we know that all of
    /// the dependencies have been processed before the current task.
    ///
    /// # Arguments
    ///
    /// * `dependency_set`: The dependencies of the current task
    ///
    /// returns: Result<Vec<String, Global>, Error>
    fn calculate_dependency_hashes(
        &self,
        dependency_set: &[&TaskNode],
        excluded_dependency_hashes: Option<&HashSet<TaskId<'static>>>,
    ) -> Result<Vec<Arc<str>>, Error> {
        let mut dependency_hash_list = self.task_hash_tracker.with_state(|state| {
            let mut dependency_hash_list: Vec<Arc<str>> = Vec::with_capacity(dependency_set.len());
            for dependency_task in dependency_set {
                let TaskNode::Task(dependency_task_id) = dependency_task else {
                    continue;
                };
                if excluded_dependency_hashes
                    .is_some_and(|excluded| excluded.contains(dependency_task_id))
                {
                    continue;
                }

                let dependency_hash = state
                    .package_task_hashes
                    .get(dependency_task_id)
                    .ok_or_else(|| Error::MissingDependencyTaskHash(dependency_task.to_string()))?;
                dependency_hash_list.push(Arc::clone(dependency_hash));
            }

            Ok::<_, Error>(dependency_hash_list)
        })?;

        dependency_hash_list.sort_unstable();
        dependency_hash_list.dedup();

        Ok(dependency_hash_list)
    }

    pub fn into_task_hash_tracker_state(self) -> TaskHashTrackerState {
        self.task_hash_tracker.into_state()
    }

    pub fn task_hash_tracker(&self) -> TaskHashTracker {
        self.task_hash_tracker.clone()
    }

    /// The repository root every package context is validated against.
    pub fn repository_root(&self) -> &'a AbsoluteSystemPath {
        self.repository_root
    }

    fn execution_env<T: TaskDefinitionHashInfo>(
        &self,
        task_env_mode: EnvMode,
        task_definition: &T,
        hashed_env_vars: &EnvironmentVariableMap,
    ) -> Result<EnvironmentVariableMap, Error> {
        match task_env_mode {
            EnvMode::Strict => {
                let task_pass_through = self.wildcard_cache.get_or_compute(
                    self.env_at_execution_start,
                    task_definition.pass_through_env().unwrap_or_default(),
                )?;

                let pass_through_env_vars = turborepo_env::pass_through_env_from_parts(
                    &self.builtin_pass_through_env,
                    &self.global_env,
                    &task_pass_through.maps,
                );

                let mut full_task_env = EnvironmentVariableMap::default();
                full_task_env.union(&pass_through_env_vars);
                full_task_env.union(hashed_env_vars);

                Ok(full_task_env)
            }
            EnvMode::Loose => Ok(self.env_at_execution_start.clone()),
        }
    }
}

pub fn deferred_task_hash_message(inputs: &TaskInputs) -> &'static str {
    if inputs.has_dependency_outputs() {
        DEPENDENCY_OUTPUTS_DEFERRED_TASK_HASH_MESSAGE
    } else {
        JIT_DEFERRED_TASK_HASH_MESSAGE
    }
}

pub fn get_internal_deps_hash(
    scm: &SCM,
    root: &AbsoluteSystemPath,
    package_dirs: Vec<&AnchoredSystemPath>,
) -> Result<String, Error> {
    if package_dirs.is_empty() {
        return Ok("".into());
    }

    let mut file_hashes = package_dirs
        .into_par_iter()
        .map(|package_dir| {
            let hashes =
                scm.get_package_file_hashes::<&str>(root, package_dir, &[], false, None)?;
            let package_prefix = package_dir.to_unix();
            // Package-relative paths repeat across root dependencies, so the key
            // carries the package directory. Colliding keys would drop one
            // dependency's files from the aggregate. The repository root has no
            // directory, so its keys stay as they are.
            hashes
                .into_iter()
                .map(|(path, hash)| {
                    let key = if package_prefix.as_str().is_empty() {
                        path
                    } else {
                        RelativeUnixPathBuf::new(format!("{package_prefix}/{path}"))?
                    };
                    Ok((key, hash))
                })
                .collect::<Result<Vec<_>, Error>>()
        })
        .reduce(
            || Ok(Vec::new()),
            |acc, hashes| {
                let mut acc = acc?;
                acc.extend(hashes?);
                Ok(acc)
            },
        )?;

    file_hashes.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    Ok(FileHashes(file_hashes).try_hash()?)
}

pub fn file_hashes_for_inputs<S: AsRef<str>>(
    scm: &SCM,
    repo_root: &AbsoluteSystemPath,
    package_path: &AnchoredSystemPath,
    globs: &[S],
    default: bool,
) -> Result<Arc<FileHashes<OidHash>>, Error> {
    scm.get_package_file_hashes(repo_root, package_path, globs, default, None)
        .map(|h| {
            let mut v: Vec<_> = h.into_iter().collect();
            v.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            Arc::new(FileHashes(v))
        })
        .map_err(Error::from)
}

pub fn combine_file_hashes(
    eager: &FileHashes<OidHash>,
    jit: &FileHashes<OidHash>,
) -> Arc<FileHashes<OidHash>> {
    let mut combined = BTreeMap::new();
    for (path, hash) in &eager.0 {
        combined.insert(path.clone(), *hash);
    }
    for (path, hash) in &jit.0 {
        combined.insert(path.clone(), *hash);
    }
    Arc::new(FileHashes(combined.into_iter().collect()))
}

impl TaskHashTracker {
    pub fn new(input_expanded_hashes: HashMap<TaskId<'static>, Arc<FileHashes<OidHash>>>) -> Self {
        Self {
            state: Arc::new(RwLock::new(TaskHashTrackerState {
                package_task_inputs_expanded_hashes: input_expanded_hashes,
                ..Default::default()
            })),
        }
    }

    fn read_state(&self) -> RwLockReadGuard<'_, TaskHashTrackerState> {
        match self.state.read() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, TaskHashTrackerState> {
        match self.state.write() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn with_state<T>(&self, f: impl FnOnce(&TaskHashTrackerState) -> T) -> T {
        let state = self.read_state();
        f(&state)
    }

    fn with_state_mut<T>(&self, f: impl FnOnce(&mut TaskHashTrackerState) -> T) -> T {
        let mut state = self.write_state();
        f(&mut state)
    }

    fn into_state(self) -> TaskHashTrackerState {
        match Arc::try_unwrap(self.state) {
            Ok(lock) => match lock.into_inner() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            },
            Err(state) => {
                let mut state = match state.write() {
                    Ok(state) => state,
                    Err(poisoned) => poisoned.into_inner(),
                };
                std::mem::take(&mut *state)
            }
        }
    }

    pub fn hash(&self, task_id: &TaskId) -> Option<Arc<str>> {
        self.with_state(|state| state.package_task_hashes.get(task_id).cloned())
    }

    fn insert_hash(
        &self,
        task_id: TaskId<'static>,
        env_vars: DetailedMap,
        hash: Arc<str>,
        framework_slug: Option<FrameworkSlug>,
    ) {
        self.with_state_mut(|state| {
            state
                .package_task_env_vars
                .insert(task_id.clone(), env_vars);
            if let Some(framework) = framework_slug {
                // Only pay for one extra clone when framework inference is active.
                state
                    .package_task_framework
                    .insert(task_id.clone(), framework);
            }
            state.package_task_hashes.insert(task_id, hash);
        });
    }

    pub fn env_vars(&self, task_id: &TaskId) -> Option<DetailedMap> {
        self.with_state(|state| state.package_task_env_vars.get(task_id).cloned())
    }

    pub fn framework(&self, task_id: &TaskId) -> Option<FrameworkSlug> {
        self.with_state(|state| state.package_task_framework.get(task_id).cloned())
    }

    pub fn expanded_outputs(&self, task_id: &TaskId) -> Option<Vec<AnchoredSystemPathBuf>> {
        self.with_state(|state| state.package_task_outputs.get(task_id).cloned())
    }

    pub fn insert_expanded_outputs(
        &self,
        task_id: TaskId<'static>,
        outputs: Vec<AnchoredSystemPathBuf>,
    ) {
        self.with_state_mut(|state| {
            state.package_task_outputs.insert(task_id, outputs);
        });
    }

    pub fn insert_expanded_inputs(
        &self,
        task_id: TaskId<'static>,
        inputs: Arc<FileHashes<OidHash>>,
    ) {
        self.with_state_mut(|state| {
            state
                .package_task_inputs_expanded_hashes
                .insert(task_id, inputs);
        });
    }

    pub fn cache_status(&self, task_id: &TaskId) -> Option<CacheHitMetadata> {
        self.with_state(|state| state.package_task_cache.get(task_id).cloned())
    }

    pub fn insert_cache_status(&self, task_id: TaskId<'static>, cache_status: CacheHitMetadata) {
        self.with_state_mut(|state| {
            state.package_task_cache.insert(task_id, cache_status);
        });
    }

    /// Records what a finished task's cache did: the cache entry its outputs
    /// came from, and the outputs caching expanded for it.
    pub fn record_cache(
        &self,
        task_id: TaskId<'static>,
        hit: Option<CacheHitMetadata>,
        expanded_outputs: Option<Vec<AnchoredSystemPathBuf>>,
    ) {
        if let Some(hit) = hit {
            self.insert_cache_status(task_id.clone(), hit);
        }
        if let Some(outputs) = expanded_outputs {
            self.insert_expanded_outputs(task_id, outputs);
        }
    }

    pub fn get_expanded_inputs(&self, task_id: &TaskId) -> Option<Arc<FileHashes<OidHash>>> {
        self.with_state(|state| {
            state
                .package_task_inputs_expanded_hashes
                .get(task_id)
                .cloned()
        })
    }
}

// Implement HashTrackerInfo for TaskHashTracker to allow use with
// turborepo-run-summary. The trait is defined in turborepo-types to enable
// proper dependency direction (task-hash doesn't depend on run-summary).
impl HashTrackerInfo for TaskHashTracker {
    fn hash(&self, task_id: &TaskId) -> Option<Arc<str>> {
        TaskHashTracker::hash(self, task_id)
    }

    fn env_vars(&self, task_id: &TaskId) -> Option<HashTrackerDetailedMap> {
        TaskHashTracker::env_vars(self, task_id).map(|detailed| HashTrackerDetailedMap {
            explicit: detailed.by_source.explicit.to_secret_hashable(),
            matching: detailed.by_source.matching.to_secret_hashable(),
        })
    }

    fn cache_status(&self, task_id: &TaskId) -> Option<HashTrackerCacheHitMetadata> {
        TaskHashTracker::cache_status(self, task_id).map(|status| {
            let (local, remote) = match status.source {
                turborepo_cache::CacheSource::Local => (true, false),
                turborepo_cache::CacheSource::Remote => (false, true),
            };
            HashTrackerCacheHitMetadata {
                local,
                remote,
                time_saved: status.time_saved,
                sha: status.sha,
                dirty_hash: status.dirty_hash,
            }
        })
    }

    fn expanded_outputs(&self, task_id: &TaskId) -> Option<Vec<AnchoredSystemPathBuf>> {
        TaskHashTracker::expanded_outputs(self, task_id)
    }

    fn framework(&self, task_id: &TaskId) -> Option<String> {
        TaskHashTracker::framework(self, task_id).map(|f| f.to_string())
    }

    fn expanded_inputs(&self, task_id: &TaskId) -> Option<Vec<(RelativeUnixPathBuf, String)>> {
        TaskHashTracker::get_expanded_inputs(self, task_id).map(|file_hashes| {
            file_hashes
                .0
                .iter()
                .map(|(k, v)| (k.clone(), String::from(*v)))
                .collect()
        })
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use serde_json::json;
    use tempfile::tempdir;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
    use turborepo_cargo as cargo;
    use turborepo_repository::{
        external_resolution::{
            ExternalPackageIdentity, ExternalResolutionData, ExternalResolutionDomain,
            PackageResolution, ResolutionCompleteness,
        },
        package_graph::{PackageGraph, PackageTaskContextKind},
        package_json::PackageJson,
        relationships::{DependencyKind, Relationship},
        toolchain::{
            DiscoverPackagesFuture, DiscoveredPackage, DiscoveredPackages, RepositoryContributor,
            ToolchainId, WorkspaceRoot,
        },
    };
    use turborepo_types::TaskDefinition;

    use super::*;

    #[path = "dependency_outputs_test.rs"]
    mod dependency_outputs;
    #[path = "internal_deps_hash_test.rs"]
    mod internal_deps_hash;
    #[path = "jit_inputs_test.rs"]
    mod jit_inputs;
    #[path = "structured_inputs_test.rs"]
    mod structured_inputs;
    #[path = "tracked_outputs_test.rs"]
    mod tracked_outputs;

    fn test_hash_config(single_package: bool) -> HashConfig {
        HashConfig {
            single_package,
            ..HashConfig::default()
        }
    }

    async fn javascript_graph(repo_root: &AbsoluteSystemPathBuf) -> PackageGraph {
        javascript_graph_at(repo_root, "packages").await
    }

    async fn javascript_graph_at(
        repo_root: &AbsoluteSystemPathBuf,
        packages_dir: &str,
    ) -> PackageGraph {
        let root_json = json!({
            "name": "root",
            "packageManager": "npm@10.0.0",
            "workspaces": [format!("{packages_dir}/*")]
        });
        repo_root
            .join_component("package.json")
            .create_with_contents(serde_json::to_string(&root_json).unwrap())
            .unwrap();
        let app_json = repo_root.join_components(&[packages_dir, "app", "package.json"]);
        app_json.ensure_dir().unwrap();
        app_json
            .create_with_contents(serde_json::to_string(&json!({ "name": "app" })).unwrap())
            .unwrap();
        let other_json = repo_root.join_components(&[packages_dir, "other", "package.json"]);
        other_json.ensure_dir().unwrap();
        other_json
            .create_with_contents(serde_json::to_string(&json!({ "name": "other" })).unwrap())
            .unwrap();

        turborepo_javascript::graph_builder(repo_root, PackageJson::from_value(root_json).unwrap())
            .build()
            .await
            .unwrap()
    }

    /// A monorepo with a Next.js package `web` and a plain package `other`.
    async fn nextjs_graph_at(repo_root: &AbsoluteSystemPathBuf) -> PackageGraph {
        use turborepo_repository::{
            package_manager::JsPackageManager, test_support::StaticPackageDiscovery,
        };

        turborepo_javascript::graph_builder(
            repo_root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(HashMap::from([
            (
                repo_root.join_components(&["apps", "web", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "web",
                    "dependencies": { "next": "^15.0.0" }
                }))
                .unwrap(),
            ),
            (
                repo_root.join_components(&["packages", "other", "package.json"]),
                PackageJson::from_value(json!({ "name": "other" })).unwrap(),
            ),
        ])))
        .build()
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn nextjs_inference_changes_only_its_task_hash_and_env_projection() {
        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = nextjs_graph_at(&repo_root).await;

        let task_id = TaskId::new("web", "build").into_owned();
        let other_task_id = TaskId::new("other", "build").into_owned();
        let definition = TaskDefinition::default();
        let file_hash = FileHashes::<OidHash>(Vec::new()).hash();
        let external_hashes = compute_external_deps_hashes(&graph).unwrap();
        let calculate = |enabled: bool, public_value: &str, unrelated_value: &str| {
            let config = HashConfig {
                framework_inference: enabled,
                ..HashConfig::default()
            };
            let env = EnvironmentVariableMap::from(HashMap::from([
                ("NEXT_PUBLIC_MESSAGE".to_string(), public_value.to_string()),
                ("UNRELATED_VALUE".to_string(), unrelated_value.to_string()),
            ]));
            let mut hasher = TaskHasher::new(
                PackageInputsHashes {
                    hashes: HashMap::from([
                        (task_id.clone(), file_hash.clone()),
                        (other_task_id.clone(), file_hash.clone()),
                    ]),
                    expanded_hashes: HashMap::new(),
                },
                config,
                &env,
                &crate::global_hash::TEST_GLOBAL_HASHES,
                &repo_root,
                EnvironmentVariableMap::default(),
                &[],
            );
            let mut facts = HashMap::new();
            // The graph's own external fingerprints are used by final monorepo hashes.
            hasher.set_external_deps_hash_cache(external_hashes.clone());
            for (package, id) in [("web", &task_id), ("other", &other_task_id)] {
                let task_facts = hasher
                    .calculate_task_hash(
                        id,
                        &definition,
                        &graph
                            .package_task_context(&PackageName::from(package))
                            .unwrap(),
                        &[],
                        PackageTaskEventBuilder::new(
                            package,
                            "build",
                            turborepo_telemetry::Telemetry::default(),
                        ),
                    )
                    .unwrap();
                facts.insert(package, task_facts);
            }
            let tracker = hasher.task_hash_tracker();
            let projected = tracker.env_vars(&task_id).unwrap();
            let web_facts = facts.remove("web").unwrap();
            let other_facts = facts.remove("other").unwrap();
            assert_eq!(web_facts.framework, tracker.framework(&task_id));
            assert_eq!(other_facts.framework, tracker.framework(&other_task_id));
            let hashes = HashMap::from([("web", web_facts.hash), ("other", other_facts.hash)]);
            (
                hashes,
                web_facts.framework,
                other_facts.framework,
                projected,
                web_facts.env,
            )
        };

        let (enabled, framework, other_framework, projected, strict_env) =
            calculate(true, "first", "one");
        let (changed_public, _, _, changed_projection, _) = calculate(true, "second", "one");
        let (changed_unrelated, _, _, _, _) = calculate(true, "first", "two");
        let (
            disabled,
            disabled_framework,
            disabled_other_framework,
            disabled_projection,
            disabled_env,
        ) = calculate(false, "first", "one");
        let (disabled_changed, _, _, _, _) = calculate(false, "second", "one");

        assert_eq!(framework.unwrap().as_str(), "nextjs");
        assert!(other_framework.is_none());
        assert!(disabled_framework.is_none());
        assert!(disabled_other_framework.is_none());
        assert_eq!(
            projected.by_source.matching.names(),
            ["NEXT_PUBLIC_MESSAGE"]
        );
        assert!(projected.by_source.explicit.is_empty());
        assert_eq!(
            projected.all.get("NEXT_PUBLIC_MESSAGE").map(String::as_str),
            Some("first")
        );
        assert_eq!(
            changed_projection
                .all
                .get("NEXT_PUBLIC_MESSAGE")
                .map(String::as_str),
            Some("second")
        );
        assert_eq!(
            strict_env.get("NEXT_PUBLIC_MESSAGE").map(String::as_str),
            Some("first")
        );
        assert!(strict_env.get("UNRELATED_VALUE").is_none());
        assert!(disabled_projection.all.is_empty());
        // NEXT_* is built-in pass-through even without framework inference;
        // unlike the tracked projection, pass-through does not enter the hash.
        assert_eq!(
            disabled_env.get("NEXT_PUBLIC_MESSAGE").map(String::as_str),
            Some("first")
        );

        assert_ne!(enabled["web"], changed_public["web"]);
        assert_eq!(enabled["web"], changed_unrelated["web"]);
        assert_eq!(disabled["web"], disabled_changed["web"]);
        assert_ne!(enabled["web"], disabled["web"]);
        assert_eq!(enabled["other"], changed_public["other"]);
        assert_eq!(enabled["other"], changed_unrelated["other"]);
        assert_eq!(enabled["other"], disabled["other"]);
    }

    #[tokio::test]
    async fn deferred_hash_reports_the_framework_env_its_final_hash_uses() {
        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = nextjs_graph_at(&repo_root).await;
        let external_hashes = compute_external_deps_hashes(&graph).unwrap();

        let task_id = TaskId::new("web", "codegen").into_owned();
        let other_task_id = TaskId::new("other", "codegen").into_owned();
        // Opting out of NEXT_PUBLIC_* does not opt out of the skew protection
        // conditional, so VERCEL_DEPLOYMENT_ID stays in the hash.
        let definition = TaskDefinition {
            env: vec!["!NEXT_PUBLIC_*".to_string()],
            ..Default::default()
        };
        let env = EnvironmentVariableMap::from(HashMap::from([
            (
                "VERCEL_SKEW_PROTECTION_ENABLED".to_string(),
                "1".to_string(),
            ),
            ("VERCEL_DEPLOYMENT_ID".to_string(), "dpl_123".to_string()),
        ]));
        let file_hash = FileHashes::<OidHash>(Vec::new()).hash();

        let project = |deferred: bool| {
            let config = HashConfig {
                framework_inference: true,
                ..HashConfig::default()
            };
            let mut hasher = TaskHasher::new(
                PackageInputsHashes {
                    hashes: HashMap::from([
                        (task_id.clone(), file_hash.clone()),
                        (other_task_id.clone(), file_hash.clone()),
                    ]),
                    expanded_hashes: HashMap::new(),
                },
                config,
                &env,
                &crate::global_hash::TEST_GLOBAL_HASHES,
                &repo_root,
                EnvironmentVariableMap::default(),
                &[],
            );
            hasher.set_external_deps_hash_cache(external_hashes.clone());
            for (package, id) in [("web", &task_id), ("other", &other_task_id)] {
                let context = graph
                    .package_task_context(&PackageName::from(package))
                    .unwrap();
                if deferred {
                    hasher
                        .insert_deferred_hash(id, &definition, &context)
                        .unwrap();
                } else {
                    hasher
                        .calculate_task_hash(
                            id,
                            &definition,
                            &context,
                            &[],
                            PackageTaskEventBuilder::new(
                                package,
                                "codegen",
                                turborepo_telemetry::Telemetry::default(),
                            ),
                        )
                        .unwrap();
                }
            }
            let tracker = hasher.task_hash_tracker();
            (
                tracker.framework(&task_id),
                tracker.env_vars(&task_id).unwrap(),
                tracker.framework(&other_task_id),
                tracker.env_vars(&other_task_id).unwrap(),
            )
        };

        let (framework, env_vars, other_framework, other_env_vars) = project(true);
        let (hashed_framework, hashed_env_vars, _, _) = project(false);

        assert_eq!(framework.as_ref().unwrap().as_str(), "nextjs");
        assert_eq!(
            env_vars.by_source.matching.names(),
            ["VERCEL_DEPLOYMENT_ID"]
        );
        assert_eq!(env_vars.all.to_hashable(), ["VERCEL_DEPLOYMENT_ID=dpl_123"]);
        assert_eq!(framework, hashed_framework);
        assert_eq!(
            env_vars.all.to_hashable(),
            hashed_env_vars.all.to_hashable()
        );
        assert_eq!(
            env_vars.by_source.matching.to_hashable(),
            hashed_env_vars.by_source.matching.to_hashable()
        );
        assert!(other_framework.is_none());
        assert!(other_env_vars.all.is_empty());
    }

    #[tokio::test]
    async fn global_env_exclusions_opt_out_of_inference_but_keep_task_env() {
        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = nextjs_graph_at(&repo_root).await;
        let external_hashes = compute_external_deps_hashes(&graph).unwrap();

        let task_id = TaskId::new("web", "build").into_owned();
        let other_task_id = TaskId::new("other", "build").into_owned();
        // Opt out of inferred NEXT_PUBLIC_* globally, but declare one of them
        // explicitly on the task.
        let global_env_patterns = vec!["!NEXT_PUBLIC_*".to_string()];
        let definition = TaskDefinition {
            env: vec!["NEXT_PUBLIC_API_URL".to_string()],
            ..Default::default()
        };
        let file_hash = FileHashes::<OidHash>(Vec::new()).hash();

        let calculate = |api_url: &str, deferred: bool| {
            let config = HashConfig {
                framework_inference: true,
                ..HashConfig::default()
            };
            let env = EnvironmentVariableMap::from(HashMap::from([
                ("NEXT_PUBLIC_API_URL".to_string(), api_url.to_string()),
                ("NEXT_PUBLIC_INFERRED".to_string(), "inferred".to_string()),
            ]));
            let mut hasher = TaskHasher::new(
                PackageInputsHashes {
                    hashes: HashMap::from([
                        (task_id.clone(), file_hash.clone()),
                        (other_task_id.clone(), file_hash.clone()),
                    ]),
                    expanded_hashes: HashMap::new(),
                },
                config,
                &env,
                &crate::global_hash::TEST_GLOBAL_HASHES,
                &repo_root,
                EnvironmentVariableMap::default(),
                &global_env_patterns,
            );
            hasher.set_external_deps_hash_cache(external_hashes.clone());
            let mut hashes = HashMap::new();
            for (package, id) in [("web", &task_id), ("other", &other_task_id)] {
                let context = graph
                    .package_task_context(&PackageName::from(package))
                    .unwrap();
                if deferred {
                    hasher
                        .insert_deferred_hash(id, &definition, &context)
                        .unwrap();
                } else {
                    let facts = hasher
                        .calculate_task_hash(
                            id,
                            &definition,
                            &context,
                            &[],
                            PackageTaskEventBuilder::new(
                                package,
                                "build",
                                turborepo_telemetry::Telemetry::default(),
                            ),
                        )
                        .unwrap();
                    hashes.insert(package, facts.hash);
                }
            }
            let tracker = hasher.task_hash_tracker();
            (
                hashes,
                tracker.framework(&task_id),
                tracker.env_vars(&task_id).unwrap(),
                tracker.env_vars(&other_task_id).unwrap(),
            )
        };

        let (first, framework, env_vars, other_env_vars) = calculate("preview", false);
        let (second, _, _, _) = calculate("production", false);
        let (_, _, deferred_env_vars, _) = calculate("preview", true);

        assert_eq!(framework.unwrap().as_str(), "nextjs");
        // The global exclusion still opts the package out of inference...
        assert!(env_vars.by_source.matching.is_empty());
        // ...but the variable the task declares stays in its hash, exactly as
        // it does in a package without a detected framework.
        for projection in [&env_vars, &other_env_vars, &deferred_env_vars] {
            assert_eq!(
                projection.all.to_hashable(),
                ["NEXT_PUBLIC_API_URL=preview"]
            );
            assert_eq!(
                projection.by_source.explicit.names(),
                ["NEXT_PUBLIC_API_URL"]
            );
        }
        assert_ne!(first["web"], second["web"]);
        assert_ne!(first["other"], second["other"]);
    }

    const FIXTURE_RUSTC_VERSION: &str = concat!(
        "rustc 1.96.0-nightly (f5eca4fcf 2026-04-09)\n",
        "binary: rustc\n",
        "commit-hash: f5eca4fcf\n",
        "host: x86_64-unknown-linux-gnu\n",
        "release: 1.96.0-nightly",
    );

    struct CargoFixtureContributor {
        repo_root: AbsoluteSystemPathBuf,
    }

    impl RepositoryContributor for CargoFixtureContributor {
        fn id(&self) -> ToolchainId {
            ToolchainId::RUST
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                let crate_name = "cargo-app".to_string();
                let workspace_name = "cargo-workspace".to_string();
                let compiler = ExternalPackageIdentity::new("rustc", FIXTURE_RUSTC_VERSION);
                let packages = vec![
                    DiscoveredPackage::package(
                        Some(crate_name.clone()),
                        self.repo_root
                            .join_components(&["crates", "app", "Cargo.toml"]),
                    )
                    .with_native_relationships(Vec::new()),
                    DiscoveredPackage::aggregate(
                        workspace_name.clone(),
                        self.repo_root.join_component("Cargo.toml"),
                    )
                    .with_native_relationships(vec![Relationship::internal(
                        crate_name.clone(),
                        DependencyKind::Production,
                    )]),
                ];
                let resolution = ExternalResolutionDomain::new(
                    cargo::RESOLUTION_DOMAIN.clone(),
                    ToolchainId::RUST,
                    AnchoredSystemPathBuf::default(),
                    [crate_name.clone(), workspace_name.clone()],
                    [AnchoredSystemPathBuf::try_from("Cargo.lock").unwrap()],
                    ExternalResolutionData::Resolved {
                        completeness: ResolutionCompleteness::Complete,
                        packages: vec![
                            PackageResolution::new(crate_name, [compiler.clone()]),
                            PackageResolution::new(workspace_name, [compiler]),
                        ],
                    },
                );
                Ok(DiscoveredPackages::new(
                    packages,
                    vec![WorkspaceRoot::new("cargo", self.repo_root.clone())],
                )
                .with_external_resolution(resolution))
            })
        }

        fn discover_package_scopes(
            &self,
        ) -> turborepo_repository::toolchain::DiscoverPackageScopesFuture<'_> {
            Box::pin(async move {
                let output = self.discover_packages().await?;
                Ok(
                    turborepo_repository::toolchain::DiscoveredPackageScopes::from_full_observation(
                        output.packages(),
                        output.workspace_roots(),
                    ),
                )
            })
        }
    }

    async fn cargo_graph(repo_root: &AbsoluteSystemPathBuf) -> PackageGraph {
        turborepo_javascript::graph_builder_optional(repo_root, None)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(CargoFixtureContributor {
                repo_root: repo_root.clone(),
            }))
            .build()
            .await
            .unwrap()
    }

    struct UvFixtureContributor {
        repo_root: AbsoluteSystemPathBuf,
    }

    impl RepositoryContributor for UvFixtureContributor {
        fn id(&self) -> ToolchainId {
            ToolchainId::PYTHON
        }

        fn discover_packages(&self) -> DiscoverPackagesFuture<'_> {
            Box::pin(async move {
                Ok(DiscoveredPackages::new(
                    vec![
                        DiscoveredPackage::package(
                            Some("py-app".to_string()),
                            self.repo_root.join_components(&[
                                "packages",
                                "py-app",
                                "pyproject.toml",
                            ]),
                        )
                        .with_native_relationships(Vec::new()),
                    ],
                    vec![WorkspaceRoot::new("uv", self.repo_root.clone())],
                ))
            })
        }

        fn discover_package_scopes(
            &self,
        ) -> turborepo_repository::toolchain::DiscoverPackageScopesFuture<'_> {
            Box::pin(async move {
                let output = self.discover_packages().await?;
                Ok(
                    turborepo_repository::toolchain::DiscoveredPackageScopes::from_full_observation(
                        output.packages(),
                        output.workspace_roots(),
                    ),
                )
            })
        }
    }

    fn task_hasher<'a>(
        task_id: &TaskId<'static>,
        config: HashConfig,
        env: &'a EnvironmentVariableMap,
        repository_root: &'a AbsoluteSystemPath,
    ) -> TaskHasher<'a> {
        let mut hashes = HashMap::new();
        hashes.insert(task_id.clone(), FileHashes::<OidHash>(Vec::new()).hash());
        TaskHasher::new(
            PackageInputsHashes {
                hashes,
                expanded_hashes: HashMap::new(),
            },
            config,
            env,
            &crate::global_hash::TEST_GLOBAL_HASHES,
            repository_root,
            EnvironmentVariableMap::default(),
            &[],
        )
    }

    fn context_hash(graph: &PackageGraph, package: PackageName, single_package: bool) -> String {
        let task_id = TaskId::new(package.as_str(), "build").into_owned();
        let definition = TaskDefinition::default();
        let env = EnvironmentVariableMap::default();
        let mut hasher = task_hasher(
            &task_id,
            test_hash_config(single_package),
            &env,
            graph.repo_root(),
        );
        if !single_package {
            hasher.precompute_external_deps_hashes(graph).unwrap();
        }
        hasher
            .calculate_task_hash(
                &task_id,
                &definition,
                &graph.package_task_context(&package).unwrap(),
                &[],
                PackageTaskEventBuilder::new(
                    package.as_str(),
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap()
            .hash
    }

    fn monorepo_context_hash(graph: &PackageGraph, package: PackageName) -> String {
        let task_id = TaskId::new(package.as_str(), "build").into_owned();
        let definition = TaskDefinition::default();
        let env = EnvironmentVariableMap::default();
        let mut hasher = task_hasher(&task_id, test_hash_config(false), &env, graph.repo_root());
        hasher.precompute_external_deps_hashes(graph).unwrap();
        hasher
            .calculate_task_hash(
                &task_id,
                &definition,
                &graph.package_task_context(&package).unwrap(),
                &[],
                PackageTaskEventBuilder::new(
                    package.as_str(),
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap()
            .hash
    }

    #[tokio::test]
    async fn uv_virtual_environment_hashes_but_python_selector_is_projected() {
        let tmp = tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let graph = turborepo_javascript::graph_builder_optional(&root, None)
            .with_package_jsons(Some(HashMap::new()))
            .with_contributor(Arc::new(UvFixtureContributor {
                repo_root: root.clone(),
            }))
            .build()
            .await
            .unwrap();
        let task_id = TaskId::new("py-app", "build").into_owned();
        let package = graph
            .package_task_context(&PackageName::from("py-app"))
            .unwrap();
        let definition = TaskDefinition {
            env: turborepo_uv::HASHED_ENV_VARS
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            pass_through_env: Some(
                ["UV_PYTHON", "HOME", "XDG_CONFIG_HOME"]
                    .map(str::to_string)
                    .to_vec(),
            ),
            ..Default::default()
        };
        let hash_with = |name: Option<(&str, &str)>| {
            let env = EnvironmentVariableMap::from(
                name.into_iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect::<HashMap<_, _>>(),
            );
            let hasher = task_hasher(&task_id, test_hash_config(true), &env, &root);
            let facts = hasher
                .calculate_task_hash(
                    &task_id,
                    &definition,
                    &package,
                    &[],
                    PackageTaskEventBuilder::new(
                        "py-app",
                        "build",
                        turborepo_telemetry::Telemetry::default(),
                    ),
                )
                .unwrap();
            (facts.hash, facts.env)
        };
        let baseline = hash_with(None).0;
        for (name, first, second) in [
            ("VIRTUAL_ENV", "/repo/envs/first", "/repo/envs/second"),
            (
                "UV_PROJECT_ENVIRONMENT",
                "/repo/envs/project-a",
                "/repo/envs/project-b",
            ),
        ] {
            let first_hash = hash_with(Some((name, first))).0;
            assert_ne!(first_hash, baseline, "{name}");
            assert_ne!(first_hash, hash_with(Some((name, second))).0, "{name}");
        }
        for (name, value) in [
            ("UV_PYTHON", "python3.13"),
            ("HOME", "/repo/home-a"),
            ("HOME", "/repo/home-b"),
            ("XDG_CONFIG_HOME", "/repo/config"),
        ] {
            let (hash, strict_env) = hash_with(Some((name, value)));
            assert_eq!(hash, baseline, "{name} must not hash its raw value");
            assert_eq!(strict_env.get(name).map(String::as_str), Some(value));
        }
    }

    #[tokio::test]
    async fn cargo_semantic_environment_changes_hash_without_hashing_locations() {
        let tmp = tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let graph = cargo_graph(&root).await;
        let task_id = TaskId::new("cargo-app", "build").into_owned();
        let context = graph
            .package_task_context(&PackageName::from("cargo-app"))
            .unwrap();
        let definition = TaskDefinition {
            env: turborepo_cargo::HASHED_ENV_VARS
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            pass_through_env: Some(vec!["RUSTUP_HOME".to_string()]),
            ..Default::default()
        };
        let hash_with = |name: Option<(&str, &str)>| {
            let env = EnvironmentVariableMap::from(
                name.into_iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect::<HashMap<_, _>>(),
            );
            let hasher = task_hasher(&task_id, test_hash_config(true), &env, &root);
            let facts = hasher
                .calculate_task_hash(
                    &task_id,
                    &definition,
                    &context,
                    &[],
                    PackageTaskEventBuilder::new(
                        "cargo-app",
                        "build",
                        turborepo_telemetry::Telemetry::default(),
                    ),
                )
                .unwrap();
            (facts.hash, facts.env, env)
        };
        let (baseline, _, _) = hash_with(None);
        for (name, value) in [
            ("CARGO_ENCODED_RUSTFLAGS", "--cfg\x1fturbo_env_hash_test"),
            ("RUSTDOCFLAGS", "--cfg turbo_env_hash_test"),
            ("CARGO_PROFILE_DEV_LTO", "true"),
            ("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", "clang"),
            ("CC_aarch64_unknown_linux_gnu", "clang"),
            ("TARGET_CFLAGS", "-DTURBO_ENV_HASH_TEST"),
            ("CROSS_COMPILE", "aarch64-linux-gnu-"),
            ("WASI_SYSROOT", "/opt/wasi-sysroot"),
            ("WASM_MUSL_SYSROOT", "/opt/wasm-musl-sysroot"),
            ("RUSTUP_TOOLCHAIN", "stable"),
        ] {
            assert_ne!(hash_with(Some((name, value))).0, baseline, "{name}");
        }
        for (name, value) in [
            ("CARGO_HTTP_TIMEOUT", "120"),
            ("CARGO_HOME", "/some/cargo-home"),
            ("CARGO_HOME", "/another/cargo-home"),
            ("CARGO_TARGET_DIR", "/some/target"),
            ("RUSTUP_HOME", "/some/rustup-home"),
        ] {
            let (hash, strict, env) = hash_with(Some((name, value)));
            assert_eq!(hash, baseline, "{name} is not hashed verbatim");
            assert_eq!(
                strict.get(name).map(String::as_str),
                (name == "RUSTUP_HOME").then_some(value)
            );
            let loose_config = HashConfig {
                single_package: true,
                env_mode: EnvMode::Loose,
                ..HashConfig::default()
            };
            let hasher = task_hasher(&task_id, loose_config, &env, &root);
            assert_eq!(
                hasher
                    .calculate_task_hash(
                        &task_id,
                        &definition,
                        &context,
                        &[],
                        PackageTaskEventBuilder::new(
                            "cargo-app",
                            "build",
                            turborepo_telemetry::Telemetry::default()
                        ),
                    )
                    .unwrap()
                    .env
                    .get(name)
                    .map(String::as_str),
                Some(value)
            );
        }
    }

    #[tokio::test]
    async fn scoped_log_paths_separate_equal_hash_inputs_and_invalidate_legacy_entries() {
        let tmp = tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let unshared = javascript_graph(&root).await;
        let legacy_hash = context_hash(&unshared, PackageName::Root, true);
        let shared = cargo_graph(&root).await;
        // Both contexts use the same directory, task name, empty file hash,
        // definition, and global hash. Ignore external resolution here to prove
        // that log identity alone distinguishes them.
        let root_hash = context_hash(&shared, PackageName::Root, true);
        let aggregate_hash = context_hash(&shared, PackageName::from("cargo-workspace"), true);
        assert_ne!(root_hash, aggregate_hash);
        assert_ne!(root_hash, legacy_hash);
        assert_ne!(aggregate_hash, legacy_hash);
        assert_eq!(
            context_hash(&unshared, PackageName::Root, true),
            legacy_hash
        );
    }

    #[tokio::test]
    async fn task_hash_uses_identity_bound_context_and_rejects_mismatch() {
        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = javascript_graph(&repo_root).await;
        let package_name = PackageName::from("app");
        let package_context = graph.package_task_context(&package_name).unwrap();
        assert_eq!(package_context.kind(), PackageTaskContextKind::Package);
        let task_id = TaskId::new("app", "build");
        let definition = TaskDefinition::default();
        let env = EnvironmentVariableMap::default();
        let hasher = task_hasher(&task_id, test_hash_config(true), &env, &repo_root);

        let package_facts = hasher
            .calculate_task_hash(
                &task_id,
                &definition,
                &package_context,
                &[],
                PackageTaskEventBuilder::new(
                    "app",
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap();
        assert!(!package_facts.hash.is_empty());
        assert_eq!(
            package_context.directory().to_unix().as_str(),
            "packages/app"
        );

        let mismatch = hasher
            .calculate_task_hash(
                &task_id,
                &definition,
                &graph.package_task_context(&PackageName::Root).unwrap(),
                &[],
                PackageTaskEventBuilder::new(
                    "app",
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap_err();
        assert!(matches!(mismatch, Error::TaskPackageMismatch { .. }));

        let error = task_hasher(&task_id, test_hash_config(false), &env, &repo_root)
            .calculate_task_hash(
                &task_id,
                &definition,
                &package_context,
                &[],
                PackageTaskEventBuilder::new(
                    "app",
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap_err();
        assert!(
            matches!(error, Error::MissingExternalDependencyHash(name) if name == package_name)
        );
    }

    #[tokio::test]
    async fn task_hash_uses_resolution_knowledge() {
        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = javascript_graph(&repo_root).await;
        let package = PackageName::from("app");
        let context = graph
            .package_task_context(&package)
            .expect("authoritative scope has a task context");

        let task_id = TaskId::new("app", "build");
        let definition = TaskDefinition::default();
        let env = EnvironmentVariableMap::default();
        let hasher = task_hasher(&task_id, test_hash_config(true), &env, &repo_root);
        let facts = hasher
            .calculate_task_hash(
                &task_id,
                &definition,
                &context,
                &[],
                PackageTaskEventBuilder::new(
                    "app",
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap();

        assert!(!facts.hash.is_empty());
        hasher
            .insert_deferred_hash(&task_id, &definition, &context)
            .unwrap();
        assert_eq!(
            compute_external_deps_hashes(&graph)
                .unwrap()
                .get(package.as_str())
                .map(String::as_str),
            Some("")
        );
    }

    #[tokio::test]
    async fn deferred_hash_rejects_context_from_another_repository() {
        let first_tmp = tempdir().unwrap();
        let first_root =
            AbsoluteSystemPathBuf::new(first_tmp.path().to_string_lossy().to_string()).unwrap();
        let first_graph = javascript_graph_at(&first_root, "packages").await;
        let second_tmp = tempdir().unwrap();
        let second_root =
            AbsoluteSystemPathBuf::new(second_tmp.path().to_string_lossy().to_string()).unwrap();
        let second_graph = javascript_graph_at(&second_root, "apps").await;
        let package = PackageName::from("app");
        let foreign_context = first_graph.package_task_context(&package).unwrap();
        assert_ne!(
            foreign_context.directory(),
            second_graph
                .package_task_context(&package)
                .unwrap()
                .directory()
        );

        let task_id = TaskId::new("app", "build");
        let definition = TaskDefinition::default();
        let env = EnvironmentVariableMap::default();
        let hasher = task_hasher(&task_id, test_hash_config(true), &env, &second_root);
        let regular_error = hasher
            .calculate_task_hash(
                &task_id,
                &definition,
                &foreign_context,
                &[],
                PackageTaskEventBuilder::new(
                    "app",
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap_err();
        assert!(matches!(
            regular_error,
            Error::ContextRepositoryRootMismatch { .. }
        ));

        let error = hasher
            .calculate_task_hash_with_deferred_inputs(
                TaskHashRequest {
                    task_id: &task_id,
                    task_definition: &definition,
                    package_context: &foreign_context,
                    dependency_set: &[],
                    telemetry: PackageTaskEventBuilder::new(
                        "app",
                        "build",
                        turborepo_telemetry::Telemetry::default(),
                    ),
                },
                DeferredHashInputs {
                    scm: &SCM::new(&second_root),
                    repo_root: &second_root,
                    dependency_output_hashes: None,
                    dependency_output_producers: &HashSet::new(),
                },
            )
            .unwrap_err();

        assert!(matches!(error, Error::ContextRepositoryRootMismatch { .. }));
    }

    #[tokio::test]
    async fn file_hashing_hashes_only_requested_graph_scopes() {
        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = javascript_graph(&repo_root).await;
        repo_root
            .join_components(&["packages", "app", "input.txt"])
            .create_with_contents("app")
            .unwrap();
        repo_root
            .join_components(&["packages", "other", "input.txt"])
            .create_with_contents("other")
            .unwrap();

        let task_id = TaskId::new("app", "build");
        let tasks = [TaskNode::Task(task_id.clone())];
        let definitions = HashMap::from([(task_id.clone(), TaskDefinition::default())]);
        let hashes = PackageInputsHashes::calculate_file_hashes(
            &SCM::new(&repo_root),
            tasks.iter(),
            &graph,
            &definitions,
            &repo_root,
            true,
        )
        .unwrap();
        let expanded = hashes.expanded_hashes.get(&task_id).unwrap();

        assert!(
            expanded
                .0
                .iter()
                .any(|(path, _)| path.as_str() == "input.txt")
        );
        assert!(
            expanded
                .0
                .iter()
                .all(|(path, _)| !path.as_str().contains("other"))
        );
        assert_eq!(hashes.hashes.len(), 1);

        let other_tmp = tempdir().unwrap();
        let other_root =
            AbsoluteSystemPathBuf::new(other_tmp.path().to_string_lossy().to_string()).unwrap();
        let error = PackageInputsHashes::calculate_file_hashes(
            &SCM::new(&other_root),
            tasks.iter(),
            &graph,
            &definitions,
            &other_root,
            false,
        )
        .unwrap_err();
        assert!(matches!(error, Error::ContextRepositoryRootMismatch { .. }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_hashing_supports_pure_cargo_root_turbo_namespace() {
        let tmp = tempdir().unwrap();
        // dunce: `cargo metadata` reports plain (non-verbatim) paths on
        // Windows, so the fixture root must be plain too.
        let repo_root = AbsoluteSystemPathBuf::new(
            dunce::canonicalize(tmp.path())
                .unwrap()
                .to_string_lossy()
                .to_string(),
        )
        .unwrap();
        let graph = cargo_graph(&repo_root).await;
        let baseline = context_hash(&graph, PackageName::Root, false);
        assert!(
            !graph
                .package_task_context(&PackageName::Root)
                .unwrap()
                .task_contract()
                .is_package_json_scope()
        );
        let task_id = TaskId::new("//", "build");
        let tasks = [TaskNode::Task(task_id.clone())];
        let definitions = HashMap::from([(task_id.clone(), TaskDefinition::default())]);

        let hashes = PackageInputsHashes::calculate_file_hashes(
            &SCM::new(&repo_root),
            tasks.iter(),
            &graph,
            &definitions,
            &repo_root,
            false,
        )
        .unwrap();

        assert!(hashes.hashes.contains_key(&task_id));
        let env = EnvironmentVariableMap::default();
        task_hasher(&task_id, test_hash_config(false), &env, &repo_root)
            .insert_deferred_hash(
                &task_id,
                definitions.get(&task_id).unwrap(),
                &graph.package_task_context(&PackageName::Root).unwrap(),
            )
            .unwrap();
        assert_eq!(context_hash(&graph, PackageName::Root, false), baseline);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_context_hash_compatibility_literals() {
        let js_tmp = tempdir().unwrap();
        let js_root =
            AbsoluteSystemPathBuf::new(js_tmp.path().to_string_lossy().to_string()).unwrap();
        let js_graph = javascript_graph(&js_root).await;

        let cargo_tmp = tempdir().unwrap();
        // dunce: `cargo metadata` reports plain (non-verbatim) paths on
        // Windows, so the fixture root must be plain too.
        let cargo_root = AbsoluteSystemPathBuf::new(
            dunce::canonicalize(cargo_tmp.path())
                .unwrap()
                .to_string_lossy()
                .to_string(),
        )
        .unwrap();
        let cargo_graph = cargo_graph(&cargo_root).await;
        let cargo_package = cargo_graph
            .package_scope_directories()
            .find_map(|(name, directory)| {
                (directory.to_unix().as_str() == "crates/app").then_some(name)
            })
            .expect("Cargo package context is discovered");
        let cargo_aggregate = cargo_graph
            .package_scope_directories()
            .find_map(|(name, _)| cargo_graph.is_aggregate_scope(&name).then_some(name))
            .expect("Cargo aggregate context is discovered");

        assert_eq!(
            context_hash(&js_graph, PackageName::Root, true),
            "f296efc7e9b4061a",
            "root JavaScript hash bytes changed"
        );
        assert_eq!(
            context_hash(&cargo_graph, PackageName::Root, true),
            "cfa6b9fc4e5d67b7",
            "pure Cargo root Turbo hash bytes changed"
        );
        assert_eq!(
            context_hash(&cargo_graph, cargo_package, true),
            "d4636fbf97ab13d4",
            "Cargo package hash bytes changed"
        );
        assert_eq!(
            context_hash(&cargo_graph, cargo_aggregate, true,),
            "2fdfb72d5f32ff50",
            "Cargo aggregate hash bytes changed"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn external_hash_precompute_preserves_compatibility_bytes() {
        let js_tmp = tempdir().unwrap();
        let js_root =
            AbsoluteSystemPathBuf::new(js_tmp.path().to_string_lossy().to_string()).unwrap();
        let js_graph = javascript_graph(&js_root).await;
        let js_cache = compute_external_deps_hashes(&js_graph).unwrap();
        assert_eq!(
            js_cache,
            HashMap::from([
                ("//".to_string(), String::new()),
                ("app".to_string(), String::new()),
                ("other".to_string(), String::new()),
            ])
        );

        let cargo_tmp = tempdir().unwrap();
        // dunce: `cargo metadata` reports plain (non-verbatim) paths on
        // Windows, so the fixture root must be plain too.
        let cargo_root = AbsoluteSystemPathBuf::new(
            dunce::canonicalize(cargo_tmp.path())
                .unwrap()
                .to_string_lossy()
                .to_string(),
        )
        .unwrap();
        let cargo_graph = cargo_graph(&cargo_root).await;
        let cargo_cache = compute_external_deps_hashes(&cargo_graph).unwrap();
        let external_hash = "bef1fc07e0fccabe";
        let app_task_hash = "24cf5aae0bca8de3";
        // The root and aggregate share a directory, so their log inclusions
        // intentionally invalidate the old shared-path task hashes.
        let workspace_task_hash = "97ed96a33f7e0058";
        assert_eq!(
            cargo_cache,
            HashMap::from([
                ("//".to_string(), String::new()),
                ("cargo-app".to_string(), external_hash.to_string()),
                ("cargo-workspace".to_string(), external_hash.to_string()),
            ])
        );

        for (graph, package, expected) in [
            (&js_graph, PackageName::Root, "f952e84c0fa1b4b7"),
            (&js_graph, PackageName::from("app"), "ba33476f1a197a76"),
            (&cargo_graph, PackageName::Root, "399d7918d1a47930"),
        ] {
            assert_eq!(monorepo_context_hash(graph, package), expected);
        }

        for (package, expected) in [
            ("cargo-app", app_task_hash),
            ("cargo-workspace", workspace_task_hash),
        ] {
            assert_eq!(
                monorepo_context_hash(&cargo_graph, PackageName::from(package)),
                expected
            );
        }
    }

    #[test]
    fn test_hash_tracker_is_send_and_sync() {
        // We need the tracker to implement these traits as multiple tasks will query
        // and write to it
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<TaskHashTracker>();
        assert_sync::<TaskHashTracker>();
    }

    #[test]
    fn test_task_hash_debug_env_vars_exclude_values() {
        let env_vars = EnvironmentVariableMap::from(HashMap::from([
            ("SECRET_TOKEN".to_string(), "super-secret-token".to_string()),
            ("PUBLIC_FLAG".to_string(), "true".to_string()),
        ]));

        let debug_env_vars = env_var_names_for_debug_log(&env_vars);

        assert_eq!(
            debug_env_vars,
            vec!["PUBLIC_FLAG".to_string(), "SECRET_TOKEN".to_string()]
        );

        let rendered_log_value = format!("{debug_env_vars:?}");
        assert!(!rendered_log_value.contains("super-secret-token"));
        assert!(!rendered_log_value.contains("true"));
    }

    #[test]
    fn test_hash_tracker_concurrent_reads() {
        let tracker = TaskHashTracker::new(HashMap::new());
        let task_id: TaskId<'static> = TaskId::new("pkg", "build");
        tracker.insert_hash(
            task_id.clone(),
            DetailedMap::default(),
            Arc::from("abc123"),
            None,
        );

        // Multiple concurrent reads should not deadlock or panic with RwLock
        std::thread::scope(|s| {
            for _ in 0..8 {
                let tracker = &tracker;
                let task_id = &task_id;
                s.spawn(move || {
                    for _ in 0..100 {
                        let h = tracker.hash(task_id);
                        assert_eq!(h.as_deref(), Some("abc123"));
                    }
                });
            }
        });
    }

    #[test]
    fn a_finished_task_records_its_cache_hit_and_expanded_outputs() {
        let tracker = TaskHashTracker::default();
        let task_id: TaskId<'static> = TaskId::new("pkg", "build");
        let outputs = vec![AnchoredSystemPathBuf::try_from("dist").unwrap()];

        tracker.record_cache(
            task_id.clone(),
            Some(CacheHitMetadata {
                source: turborepo_cache::CacheSource::Local,
                time_saved: 42,
                sha: None,
                dirty_hash: None,
            }),
            Some(outputs.clone()),
        );

        assert_eq!(
            tracker.cache_status(&task_id).map(|hit| hit.time_saved),
            Some(42)
        );
        assert_eq!(tracker.expanded_outputs(&task_id), Some(outputs));
    }

    #[test]
    fn a_task_that_hit_no_cache_records_nothing() {
        let tracker = TaskHashTracker::default();
        let task_id: TaskId<'static> = TaskId::new("pkg", "build");

        tracker.record_cache(task_id.clone(), None, None);

        assert!(tracker.cache_status(&task_id).is_none());
        assert!(tracker.expanded_outputs(&task_id).is_none());
    }

    #[test]
    fn versioned_package_filter_and_explicit_task_id_share_a_hash() {
        let package = PackageName::from("api/v10");
        let task_name = turborepo_task_id::TaskName::from("build");
        let filtered_task = TaskId::from_graph(&package, &task_name);
        let explicit_task = TaskId::try_from("api/v10#build").unwrap().into_owned();
        assert_eq!(filtered_task, explicit_task);

        let tracker = TaskHashTracker::default();
        tracker.insert_hash(
            filtered_task,
            DetailedMap::default(),
            Arc::from("versioned-task-hash"),
            None,
        );
        assert_eq!(
            tracker.hash(&explicit_task).as_deref(),
            Some("versioned-task-hash")
        );
    }

    #[test]
    fn test_hash_tracker_concurrent_read_write() {
        let tracker = TaskHashTracker::new(HashMap::new());

        // Pre-create owned task IDs to avoid lifetime issues with TaskId borrows
        let task_ids: Vec<TaskId<'static>> = (0..50)
            .map(|i| TaskId::new("pkg", &format!("task-{i}")).into_owned())
            .collect();

        // One writer, many readers — verifies RwLock allows concurrent reads
        // while writes are exclusive, without deadlock.
        std::thread::scope(|s| {
            let tracker = &tracker;
            let task_ids = &task_ids;

            s.spawn(move || {
                for (i, task_id) in task_ids.iter().enumerate() {
                    tracker.insert_hash(
                        task_id.clone(),
                        DetailedMap::default(),
                        Arc::from(format!("hash-{i}").as_str()),
                        None,
                    );
                }
            });

            for _ in 0..4 {
                s.spawn(move || {
                    for task_id in task_ids {
                        // May or may not find the hash depending on timing — that's fine,
                        // we're testing for absence of panics/deadlocks.
                        let _ = tracker.hash(task_id);
                        let _ = tracker.env_vars(task_id);
                        let _ = tracker.cache_status(task_id);
                    }
                });
            }
        });
    }

    #[test]
    fn test_expanded_inputs_returns_cloned_data() {
        use turborepo_types::HashTrackerInfo;

        let task_id: TaskId<'static> = TaskId::new("pkg", "build");
        // Sorted by key (the invariant FileHashes requires)
        let file_hashes = FileHashes(vec![
            (
                RelativeUnixPathBuf::new("package.json").unwrap(),
                OidHash::from_hex_str("def456def456def456def456def456def456def4"),
            ),
            (
                RelativeUnixPathBuf::new("src/index.ts").unwrap(),
                OidHash::from_hex_str("abc123abc123abc123abc123abc123abc123abc1"),
            ),
            (
                RelativeUnixPathBuf::new("src/utils/helper.ts").unwrap(),
                OidHash::from_hex_str("0123456789abcdef0123456789abcdef01234567"),
            ),
        ]);

        let mut input_hashes = HashMap::new();
        input_hashes.insert(task_id.clone(), Arc::new(file_hashes));
        let tracker = TaskHashTracker::new(input_hashes);

        // Via concrete method
        let arc_result = tracker.get_expanded_inputs(&task_id);
        assert!(arc_result.is_some());
        let arc_hashes = arc_result.unwrap();
        assert_eq!(arc_hashes.0.len(), 3);
        assert_eq!(arc_hashes.0[1].0.as_str(), "src/index.ts");
        assert_eq!(
            arc_hashes.0[1].1,
            "abc123abc123abc123abc123abc123abc123abc1"
        );

        // Via trait method — returns sorted Vec of (path, String)
        let trait_result: Option<Vec<(RelativeUnixPathBuf, String)>> =
            HashTrackerInfo::expanded_inputs(&tracker, &task_id);
        assert!(trait_result.is_some());
        let trait_hashes = trait_result.unwrap();
        assert_eq!(trait_hashes.len(), 3);
        assert_eq!(trait_hashes[0].0.as_str(), "package.json");
        assert_eq!(
            trait_hashes[0].1,
            "def456def456def456def456def456def456def4"
        );
        // Must be sorted by key
        assert!(
            trait_hashes.windows(2).all(|w| w[0].0 < w[1].0),
            "expanded_inputs should return sorted keys"
        );

        // Missing task returns None
        let missing = TaskId::new("other", "test");
        assert!(tracker.get_expanded_inputs(&missing).is_none());
        assert!(HashTrackerInfo::expanded_inputs(&tracker, &missing).is_none());
    }

    // Regression: expanded_inputs data must contain all entries and be sorted
    // by key. This captures the invariant that must hold when switching the
    // return type from BTreeMap to sorted Vec.
    #[test]
    fn test_expanded_inputs_sorted_and_complete() {
        use turborepo_types::HashTrackerInfo;

        let task_id: TaskId<'static> = TaskId::new("pkg", "build");
        // Sorted by key (FileHashes invariant)
        let file_hashes = FileHashes(vec![
            (
                RelativeUnixPathBuf::new("a/first.ts").unwrap(),
                OidHash::from_hex_str("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            ),
            (
                RelativeUnixPathBuf::new("a/second.ts").unwrap(),
                OidHash::from_hex_str("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            ),
            (
                RelativeUnixPathBuf::new("m/middle.ts").unwrap(),
                OidHash::from_hex_str("cccccccccccccccccccccccccccccccccccccccc"),
            ),
            (
                RelativeUnixPathBuf::new("z/last.ts").unwrap(),
                OidHash::from_hex_str("dddddddddddddddddddddddddddddddddddddddd"),
            ),
        ]);

        let mut input_hashes = HashMap::new();
        input_hashes.insert(task_id.clone(), Arc::new(file_hashes));
        let tracker = TaskHashTracker::new(input_hashes);

        let result = HashTrackerInfo::expanded_inputs(&tracker, &task_id).unwrap();
        assert_eq!(result.len(), 4, "all entries must be present");

        // Entries must be sorted by key
        assert!(
            result.windows(2).all(|w| w[0].0 < w[1].0),
            "expanded_inputs must return keys in sorted order"
        );

        // Verify specific values
        assert_eq!(result[0].0.as_str(), "a/first.ts");
        assert_eq!(result[0].1, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(result[3].0.as_str(), "z/last.ts");
        assert_eq!(result[3].1, "dddddddddddddddddddddddddddddddddddddddd");
    }

    /// The linear hash of a pre-sorted closure must be byte-identical to the
    /// legacy path, which collected a `HashSet` and sorted by
    /// `(key, version)` before hashing.

    #[test]
    fn test_tracker_pre_sized_hashmaps() {
        let mut input_hashes = HashMap::new();
        for i in 0..100 {
            let task_id = TaskId::new("pkg", &format!("task-{i}")).into_owned();
            input_hashes.insert(task_id, Arc::new(FileHashes(Vec::new())));
        }
        let tracker = TaskHashTracker::new(input_hashes);

        // Insert hashes and verify pre-sizing didn't break anything
        for i in 0..100 {
            let task_id = TaskId::new("pkg", &format!("task-{i}")).into_owned();
            tracker.insert_hash(
                task_id.clone(),
                DetailedMap::default(),
                Arc::from(format!("hash-{i}").as_str()),
                None,
            );
            assert_eq!(
                tracker.hash(&task_id).as_deref(),
                Some(format!("hash-{i}").as_str())
            );
        }
    }

    // Validates that sort+dedup produces the same result as the previous
    // HashSet→Vec→sort approach for dependency hash deduplication.
    #[test]
    fn test_sort_dedup_matches_hashset_behavior() {
        let inputs: Vec<Vec<&str>> = vec![
            vec!["abc", "def", "abc", "ghi", "def"],
            vec!["zzz", "aaa", "mmm"],
            vec!["same", "same", "same"],
            vec![],
            vec!["only-one"],
        ];

        for input in inputs {
            // New approach: sort + dedup
            let mut sort_dedup: Vec<String> = input.iter().map(|s| s.to_string()).collect();
            sort_dedup.sort_unstable();
            sort_dedup.dedup();

            // Old approach: HashSet → Vec → sort
            let hash_set: HashSet<String> = input.iter().map(|s| s.to_string()).collect();
            let mut hashset_sorted: Vec<String> = hash_set.into_iter().collect();
            hashset_sorted.sort();

            assert_eq!(
                sort_dedup, hashset_sorted,
                "sort+dedup and hashset+sort should produce identical results for: {input:?}"
            );
        }
    }

    /// When `needs_expanded_hashes` is false, `calculate_file_hashes` returns
    /// an empty `expanded_hashes` map. The tracker must gracefully return
    /// `None` for any task — not panic — even though the task's collapsed
    /// hash was computed.
    #[test]
    fn test_expanded_inputs_none_when_not_collected() {
        use turborepo_types::HashTrackerInfo;

        let task_id: TaskId<'static> = TaskId::new("pkg", "build");

        // Simulate needs_expanded_hashes=false: tracker has no expanded hashes
        let tracker = TaskHashTracker::new(HashMap::new());
        tracker.insert_hash(
            task_id.clone(),
            DetailedMap::default(),
            Arc::from("somehash"),
            None,
        );

        // The collapsed hash exists
        assert!(tracker.hash(&task_id).is_some());
        // But expanded inputs must return None, not panic
        assert!(tracker.get_expanded_inputs(&task_id).is_none());
        assert!(HashTrackerInfo::expanded_inputs(&tracker, &task_id).is_none());
    }

    #[tokio::test]
    async fn hash_config_controls_pass_through_args_and_env_mode_with_task_override() {
        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = javascript_graph(&repo_root).await;
        let task_id = TaskId::new("app", "build").into_owned();
        let context = graph
            .package_task_context(&PackageName::from("app"))
            .unwrap();
        let env = EnvironmentVariableMap::from(HashMap::from([(
            "UNDECLARED_VAR".to_string(),
            "secret-value".to_string(),
        )]));

        let hash_and_env = |config: HashConfig, definition: &TaskDefinition| {
            let hasher = task_hasher(&task_id, config, &env, &repo_root);
            let facts = hasher
                .calculate_task_hash(
                    &task_id,
                    definition,
                    &context,
                    &[],
                    PackageTaskEventBuilder::new(
                        "app",
                        "build",
                        turborepo_telemetry::Telemetry::default(),
                    ),
                )
                .unwrap();
            (facts.hash, facts.env)
        };

        let default_def = TaskDefinition::default();
        let strict_config = HashConfig {
            single_package: true,
            env_mode: EnvMode::Strict,
            ..HashConfig::default()
        };
        let loose_config = HashConfig {
            single_package: true,
            env_mode: EnvMode::Loose,
            ..HashConfig::default()
        };
        let with_args_config = HashConfig {
            single_package: true,
            env_mode: EnvMode::Strict,
            pass_through_args: vec!["--watch".to_string()],
            ..HashConfig::default()
        };

        let (strict_hash, strict_env) = hash_and_env(strict_config.clone(), &default_def);
        let (loose_hash, loose_env) = hash_and_env(loose_config.clone(), &default_def);
        let (args_hash, _) = hash_and_env(with_args_config, &default_def);

        assert_ne!(strict_hash, args_hash);
        assert_ne!(strict_hash, loose_hash);
        assert!(strict_env.get("UNDECLARED_VAR").is_none());
        assert_eq!(
            loose_env.get("UNDECLARED_VAR").map(String::as_str),
            Some("secret-value")
        );

        let loose_override_def = TaskDefinition {
            env_mode: Some(EnvMode::Loose),
            ..TaskDefinition::default()
        };
        let (override_loose_hash, override_loose_env) =
            hash_and_env(strict_config, &loose_override_def);
        assert_eq!(override_loose_hash, loose_hash);
        assert_eq!(
            override_loose_env.get("UNDECLARED_VAR").map(String::as_str),
            Some("secret-value")
        );

        let strict_override_def = TaskDefinition {
            env_mode: Some(EnvMode::Strict),
            ..TaskDefinition::default()
        };
        let (override_strict_hash, override_strict_env) =
            hash_and_env(loose_config, &strict_override_def);
        assert_eq!(override_strict_hash, strict_hash);
        assert!(override_strict_env.get("UNDECLARED_VAR").is_none());
    }

    #[tokio::test]
    async fn calculate_task_hash_and_deferred_hash_return_complete_task_facts() {
        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = nextjs_graph_at(&repo_root).await;
        let external_hashes = compute_external_deps_hashes(&graph).unwrap();

        let eager_id = TaskId::new("web", "build").into_owned();
        let deferred_id = TaskId::new("web", "codegen").into_owned();
        let plain_id = TaskId::new("other", "build").into_owned();

        let env = EnvironmentVariableMap::from(HashMap::from([
            ("EXPLICIT_VAR".to_string(), "explicit".to_string()),
            ("PASSTHROUGH_VAR".to_string(), "passthrough".to_string()),
            ("NEXT_PUBLIC_APP".to_string(), "public".to_string()),
            ("UNRELATED_VAR".to_string(), "hidden".to_string()),
        ]));

        let eager_def = TaskDefinition {
            env: vec!["EXPLICIT_VAR".to_string()],
            pass_through_env: Some(vec!["PASSTHROUGH_VAR".to_string()]),
            ..Default::default()
        };
        let deferred_def = TaskDefinition {
            env: vec!["EXPLICIT_VAR".to_string()],
            pass_through_env: Some(vec!["PASSTHROUGH_VAR".to_string()]),
            inputs: TaskInputs {
                jit_globs: vec!["src/**".to_string()],
                eager: false,
                ..TaskInputs::default()
            },
            ..Default::default()
        };

        let empty_files = Arc::new(FileHashes::<OidHash>(Vec::new()));
        let file_hash = empty_files.as_ref().hash();

        let make_hasher = |env_mode: EnvMode| {
            let mut hasher = TaskHasher::new(
                PackageInputsHashes {
                    hashes: HashMap::from([
                        (eager_id.clone(), file_hash.clone()),
                        (deferred_id.clone(), file_hash.clone()),
                        (plain_id.clone(), file_hash.clone()),
                    ]),
                    expanded_hashes: HashMap::from([(
                        deferred_id.clone(),
                        Arc::clone(&empty_files),
                    )]),
                },
                HashConfig {
                    framework_inference: true,
                    env_mode,
                    ..HashConfig::default()
                },
                &env,
                &crate::global_hash::TEST_GLOBAL_HASHES,
                &repo_root,
                EnvironmentVariableMap::default(),
                &[],
            );
            hasher.set_external_deps_hash_cache(external_hashes.clone());
            hasher
        };

        let web_context = graph
            .package_task_context(&PackageName::from("web"))
            .unwrap();
        let other_context = graph
            .package_task_context(&PackageName::from("other"))
            .unwrap();

        let strict_hasher = make_hasher(EnvMode::Strict);
        let strict_facts = strict_hasher
            .calculate_task_hash(
                &eager_id,
                &eager_def,
                &web_context,
                &[],
                PackageTaskEventBuilder::new(
                    "web",
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap();
        let strict_tracker = strict_hasher.task_hash_tracker();
        assert_eq!(
            strict_tracker.hash(&eager_id).as_deref(),
            Some(strict_facts.hash.as_str())
        );
        assert_eq!(
            strict_facts.framework.as_ref().map(|f| f.as_str()),
            Some("nextjs")
        );
        assert_eq!(strict_facts.framework, strict_tracker.framework(&eager_id));
        assert_eq!(
            strict_facts.env.get("EXPLICIT_VAR").map(String::as_str),
            Some("explicit")
        );
        assert_eq!(
            strict_facts.env.get("PASSTHROUGH_VAR").map(String::as_str),
            Some("passthrough")
        );
        assert_eq!(
            strict_facts.env.get("NEXT_PUBLIC_APP").map(String::as_str),
            Some("public")
        );
        assert!(strict_facts.env.get("UNRELATED_VAR").is_none());

        let plain_facts = strict_hasher
            .calculate_task_hash(
                &plain_id,
                &eager_def,
                &other_context,
                &[],
                PackageTaskEventBuilder::new(
                    "other",
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap();
        assert!(plain_facts.framework.is_none());
        assert!(strict_tracker.framework(&plain_id).is_none());

        let deferred_facts = strict_hasher
            .calculate_task_hash_with_deferred_inputs(
                TaskHashRequest {
                    task_id: &deferred_id,
                    task_definition: &deferred_def,
                    package_context: &web_context,
                    dependency_set: &[],
                    telemetry: PackageTaskEventBuilder::new(
                        "web",
                        "codegen",
                        turborepo_telemetry::Telemetry::default(),
                    ),
                },
                DeferredHashInputs {
                    scm: &SCM::new(&repo_root),
                    repo_root: &repo_root,
                    dependency_output_hashes: None,
                    dependency_output_producers: &HashSet::new(),
                },
            )
            .unwrap();
        assert_eq!(
            strict_tracker.hash(&deferred_id).as_deref(),
            Some(deferred_facts.hash.as_str())
        );
        assert_eq!(
            deferred_facts.framework.as_ref().map(|f| f.as_str()),
            Some("nextjs")
        );
        assert_eq!(deferred_facts.env, strict_facts.env);

        let loose_hasher = make_hasher(EnvMode::Loose);
        let loose_facts = loose_hasher
            .calculate_task_hash(
                &eager_id,
                &eager_def,
                &web_context,
                &[],
                PackageTaskEventBuilder::new(
                    "web",
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            )
            .unwrap();
        assert_eq!(loose_facts.framework, strict_facts.framework);
        assert_eq!(
            loose_facts.env.get("UNRELATED_VAR").map(String::as_str),
            Some("hidden")
        );
        assert_ne!(loose_facts.hash, strict_facts.hash);
    }

    #[tokio::test]
    async fn hash_plan_compute_and_resolve_surface_task_facts() {
        use turborepo_task_graph::{Building, TaskGraph};
        use turborepo_telemetry::events::generic::GenericEventBuilder;

        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = nextjs_graph_at(&repo_root).await;
        let external_hashes = compute_external_deps_hashes(&graph).unwrap();

        let eager_id = TaskId::new("web", "lint").into_owned();
        let deferred_id = TaskId::new("web", "codegen").into_owned();
        let dependent_id = TaskId::new("other", "build").into_owned();

        let eager_def = TaskDefinition {
            env: vec!["EXPLICIT_VAR".to_string()],
            pass_through_env: Some(vec!["PASSTHROUGH_VAR".to_string()]),
            ..Default::default()
        };
        let deferred_def = TaskDefinition {
            env: vec!["EXPLICIT_VAR".to_string()],
            inputs: TaskInputs {
                jit_globs: vec!["src/**".to_string()],
                eager: false,
                ..TaskInputs::default()
            },
            ..Default::default()
        };
        let dependent_def = TaskDefinition::default();

        let mut engine: TaskGraph<Building, TaskDefinition> = TaskGraph::new();
        engine.get_index(&eager_id);
        let deferred_idx = engine.get_index(&deferred_id);
        let dependent_idx = engine.get_index(&dependent_id);
        engine.add_definition(eager_id.clone(), eager_def);
        engine.add_definition(deferred_id.clone(), deferred_def);
        engine.add_definition(dependent_id.clone(), dependent_def);
        engine
            .task_graph_mut()
            .add_edge(dependent_idx, deferred_idx, ());
        let engine = engine.seal();

        let env = EnvironmentVariableMap::from(HashMap::from([
            ("EXPLICIT_VAR".to_string(), "explicit".to_string()),
            ("PASSTHROUGH_VAR".to_string(), "passthrough".to_string()),
            ("NEXT_PUBLIC_APP".to_string(), "public".to_string()),
            ("UNRELATED_VAR".to_string(), "hidden".to_string()),
        ]));
        let empty_files = Arc::new(FileHashes::<OidHash>(Vec::new()));
        let file_hash = empty_files.as_ref().hash();
        let mut hasher = TaskHasher::new(
            PackageInputsHashes {
                hashes: HashMap::from([
                    (eager_id.clone(), file_hash.clone()),
                    (deferred_id.clone(), file_hash.clone()),
                    (dependent_id.clone(), file_hash),
                ]),
                expanded_hashes: HashMap::from([(deferred_id.clone(), empty_files)]),
            },
            HashConfig {
                framework_inference: true,
                env_mode: EnvMode::Strict,
                ..HashConfig::default()
            },
            &env,
            &crate::global_hash::TEST_GLOBAL_HASHES,
            &repo_root,
            EnvironmentVariableMap::default(),
            &[],
        );
        hasher.set_external_deps_hash_cache(external_hashes);

        let scm = SCM::new(&repo_root);
        let plan = HashPlan::new(hasher, &graph, &scm, EnvMode::Strict);
        let telemetry = GenericEventBuilder::new(turborepo_telemetry::Telemetry::default());

        let mut computed = plan.compute(&engine, &telemetry, false).unwrap();

        let PrecomputedTask::Ready(eager_facts) = computed.take(&eager_id).unwrap() else {
            panic!("eager task must be ready after HashPlan::compute");
        };
        assert_eq!(
            eager_facts.framework.as_ref().map(|f| f.as_str()),
            Some("nextjs")
        );
        assert_eq!(
            eager_facts.env.get("EXPLICIT_VAR").map(String::as_str),
            Some("explicit")
        );
        assert_eq!(
            eager_facts.env.get("PASSTHROUGH_VAR").map(String::as_str),
            Some("passthrough")
        );
        assert_eq!(
            eager_facts.env.get("NEXT_PUBLIC_APP").map(String::as_str),
            Some("public")
        );
        assert!(eager_facts.env.get("UNRELATED_VAR").is_none());

        assert!(matches!(
            computed.take(&deferred_id),
            Some(PrecomputedTask::Deferred)
        ));
        assert!(matches!(
            computed.get(&dependent_id),
            Some(PrecomputedTask::Deferred)
        ));

        let resolved_facts = plan
            .resolve(
                &mut computed,
                &engine,
                &deferred_id,
                &telemetry,
                DependencyOutputHashes {
                    hashes: None,
                    producers: HashSet::new(),
                },
            )
            .unwrap();
        assert_eq!(
            resolved_facts.framework.as_ref().map(|f| f.as_str()),
            Some("nextjs")
        );
        assert_eq!(
            resolved_facts.env.get("EXPLICIT_VAR").map(String::as_str),
            Some("explicit")
        );
        assert_eq!(
            resolved_facts
                .env
                .get("NEXT_PUBLIC_APP")
                .map(String::as_str),
            Some("public")
        );
        assert!(resolved_facts.env.get("UNRELATED_VAR").is_none());

        let PrecomputedTask::Ready(dependent_facts) = computed.take(&dependent_id).unwrap() else {
            panic!("dependent task must be unblocked after deferred dependency resolves");
        };
        assert!(dependent_facts.framework.is_none());
        assert!(!dependent_facts.hash.is_empty());
    }
}
