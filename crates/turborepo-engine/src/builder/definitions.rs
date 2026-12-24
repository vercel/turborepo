use std::collections::{HashMap, HashSet};

use miette::{NamedSource, SourceSpan};
use rustc_hash::{FxHashMap, FxHashSet};
use turbopath::RelativeUnixPathBuf;
use turborepo_errors::Spanned;
use turborepo_repository::{
    native_tasks::{NativeTaskContract, NativeTaskExecution},
    package_graph::{PackageGraph, PackageName, PackageNode, PackageTaskContext, ROOT_PKG_NAME},
    toolchain::ToolchainId,
};
use turborepo_task_id::{TaskId, TaskName};
use turborepo_turbo_json::{
    HasConfigBeyondExtends, ProcessedCommand, ProcessedTaskDefinition, RawTaskDefinition,
    TurboJson, Validator,
};
use turborepo_types::{TaskArgs, TaskCommandOverride, TaskDefinition};
use wax::Program;

use super::{EngineBuilder, inheritance::resolve_extends};
use crate::{
    BuilderError, CyclicExtends, MissingPackageTaskError, MissingRootTaskInTurboJsonError,
    MissingTurboJsonExtends, TaskDefinitionFromProcessed, TaskDefinitionResult, TurboJsonLoader,
};

/// The outcome of a repo-wide task-definition probe.
pub(super) enum RepoTaskProbe {
    /// A loaded scope's catalogue or some package's config chain defines
    /// the task.
    Defined,
    /// No scope defines the task: every catalogue and config chain that
    /// could define it was read.
    NotFound,
    /// Task lookup reached an unloaded contributor. Load its metadata and
    /// retry.
    NeedsLoad,
}

impl<'a, L: TurboJsonLoader> EngineBuilder<'a, L> {
    // Helper methods used when building the engine
    /// Checks if there's a task definition somewhere in the repository,
    /// reporting when the verdict requires loading an inventory-only scope's
    /// authoritative catalogue first.
    ///
    /// A qualified name (`pkg#task`) can only be defined by its own scope's
    /// catalogue or by any package's config chain, so an inventory-only scope
    /// other than the named one decides nothing. An unqualified name may be
    /// defined by any scope's catalogue, so every inventory-only scope's
    /// owner is recorded. Config chains are read exactly regardless of
    /// loading.
    pub(super) fn probe_task_definition_in_repo(
        loader: &L,
        package_graph: &PackageGraph,
        task_name: &TaskName<'static>,
        unloaded_owners: &mut Vec<ToolchainId>,
    ) -> Result<RepoTaskProbe, BuilderError> {
        let qualified_target = task_name.package().map(PackageName::from);
        let mut visited = HashSet::new();
        let packages =
            std::iter::once(PackageName::Root).chain(package_graph.node_views().filter_map(
                |(node, _)| match node {
                    PackageNode::Workspace(package) if package != PackageName::Root => {
                        Some(package)
                    }
                    _ => None,
                },
            ));
        for package in packages {
            if let Some(owner) = package_graph.unloaded_scope_owner(&package) {
                if qualified_target
                    .as_ref()
                    .is_none_or(|target| target == &package)
                {
                    // This scope's catalogue is unread and may define the
                    // task; record the owner so the caller can load it and
                    // re-probe. Other loaded scopes are still checked below:
                    // an exact config-chain definition needs no loading.
                    unloaded_owners.push(owner.clone());
                }
                continue;
            }
            let task_id = task_name
                .task_id()
                .unwrap_or_else(|| TaskId::new(package.as_str(), task_name.task()));
            let selectors = if task_id.package() == package.as_str() {
                package_graph.package_selectors(&package)
            } else if let Some(target) = qualified_target.as_ref() {
                package_graph.package_selectors(target)
            } else {
                None
            };
            if Self::has_task_definition_or_registered(
                loader,
                package_graph,
                &package,
                task_name,
                &task_id,
                selectors
                    .as_ref()
                    .map(|(bare, qualified)| (*bare, qualified.as_str())),
                &mut visited,
            )? {
                return Ok(RepoTaskProbe::Defined);
            }
        }
        Ok(if unloaded_owners.is_empty() {
            RepoTaskProbe::NotFound
        } else {
            RepoTaskProbe::NeedsLoad
        })
    }

    /// Checks if there's a task definition somewhere in the repository.
    ///
    /// Over a graph that still carries inventory-only scopes, a verdict that
    /// would need their catalogues reports `false` rather than guessing; the
    /// engine builder uses [`Self::probe_task_definition_in_repo`], which
    /// defers to loading instead.
    pub fn has_task_definition_in_repo(
        loader: &L,
        package_graph: &PackageGraph,
        task_name: &TaskName<'static>,
    ) -> Result<bool, BuilderError> {
        let mut unloaded_owners = Vec::new();
        Ok(matches!(
            Self::probe_task_definition_in_repo(
                loader,
                package_graph,
                task_name,
                &mut unloaded_owners
            )?,
            RepoTaskProbe::Defined
        ))
    }

    /// Checks if there's a task definition in the current run
    pub fn has_task_definition_in_run(
        loader: &L,
        workspace: &PackageName,
        task_name: &TaskName<'static>,
        task_id: &TaskId,
    ) -> Result<bool, BuilderError> {
        let result = Self::has_task_definition_in_run_inner(
            loader,
            workspace,
            None,
            !task_name.is_package_task() || workspace.as_str() == task_id.package(),
            &TaskKeys::new(task_id, None),
            &mut HashSet::new(),
        )?;
        Ok(result.has_definition())
    }

    pub(super) fn has_task_definition_or_registered(
        loader: &L,
        package_graph: &PackageGraph,
        workspace: &PackageName,
        task_name: &TaskName<'static>,
        task_id: &TaskId,
        selectors: Option<(&str, &str)>,
        visited: &mut HashSet<PackageName>,
    ) -> Result<bool, BuilderError> {
        let owned_package;
        let package: &PackageName = if task_id.package() == workspace.as_str() {
            workspace
        } else {
            owned_package = PackageName::from(task_id.package());
            &owned_package
        };
        visited.clear();
        let result = Self::has_task_definition_in_run_inner(
            loader,
            workspace,
            Some(package_graph),
            !task_name.is_package_task() || workspace == package,
            &TaskKeys::new(task_id, selectors),
            visited,
        )?;
        if result.has_definition() || result.is_excluded() {
            return Ok(result.has_definition());
        }

        Ok(package_graph
            .package_task_context(package)
            .is_some_and(|context| context.native_tasks().registers(task_id.task())))
    }

    fn has_task_definition_in_run_inner(
        loader: &L,
        workspace: &PackageName,
        graph: Option<&PackageGraph>,
        check_base_task: bool,
        keys: &TaskKeys,
        visited: &mut HashSet<PackageName>,
    ) -> Result<TaskDefinitionResult, BuilderError> {
        // Avoid infinite loops from cyclic extends
        if visited.contains(workspace) {
            return Ok(TaskDefinitionResult::not_found());
        }
        visited.insert(workspace.clone());

        let turbo_json = loader.load(workspace).map_or_else(
            |err| {
                if err.is_no_turbo_json() && !matches!(workspace, PackageName::Root) {
                    Ok(None)
                } else {
                    Err(err)
                }
            },
            |turbo_json| Ok(Some(turbo_json)),
        )?;

        let Some(turbo_json) = turbo_json else {
            // If there was no turbo.json in the workspace, fallback to the root turbo.json
            return Self::has_task_definition_in_run_inner(
                loader,
                &PackageName::Root,
                graph,
                check_base_task,
                keys,
                visited,
            );
        };

        // A package-qualified request can inherit an unscoped task from
        // every config in its own chain, but not from unrelated repo probes.
        let check_base_task = check_base_task || matches!(workspace, PackageName::Root);
        if let Some((definition, _)) = keys.matches(turbo_json, check_base_task).next_back() {
            return Ok(if is_exclusion(definition) {
                TaskDefinitionResult::excluded()
            } else {
                TaskDefinitionResult::found()
            });
        }

        // Check the extends chain for the task definition
        // Track if any package in the chain excluded this task
        for extend in turbo_json.extends.as_inner().iter() {
            let extend_package = resolve_extends(graph, workspace, extend)?;
            let result = Self::has_task_definition_in_run_inner(
                loader,
                &extend_package,
                graph,
                check_base_task,
                keys,
                visited,
            )?;
            // If any package in the chain excluded this task, propagate that exclusion
            if result.is_excluded() {
                return Ok(TaskDefinitionResult::excluded());
            }
            if result.has_definition() {
                return Ok(TaskDefinitionResult::found());
            }
        }

        // This fallback only applies when there's no explicit `extends` field.
        // If `extends` is present (even if it only contains non-root packages),
        // we don't implicitly fall back to root since the validator ensures
        // the extends chain will eventually reach root.
        if turbo_json.extends.is_empty() && !matches!(workspace, PackageName::Root) {
            return Self::has_task_definition_in_run_inner(
                loader,
                &PackageName::Root,
                graph,
                check_base_task,
                keys,
                visited,
            );
        }

        Ok(TaskDefinitionResult::not_found())
    }
}

/// Per-package facts that every task in the package shares.
///
/// The turbo.json chain, the path back to the repository root, the package's
/// task selectors, and its toolchain context depend on the package alone.
/// Resolving them per task instead of per package walks the package directory
/// back to the root and rebuilds the same context once for every task in the
/// package, which on a 1,200-package repository is three times the work for
/// the same answer.
pub(super) struct PackageFacts<'a, 'b> {
    pub(super) package_name: PackageName,
    chain: Vec<&'b TurboJson>,
    path_to_root: RelativeUnixPathBuf,
    /// `(bare name, toolchain-qualified name)` for a package the toolchain
    /// knows by a different name than the graph does.
    selectors: Option<(String, String)>,
    package_context: Option<PackageTaskContext<'a>>,
}

/// Per-build state shared by every package's `PackageFacts` resolution: the
/// facts themselves, keyed by package name so lookups borrow the task id's
/// package string, and the set of turbo.json values whose validation has
/// already run this build.
pub(super) struct ChainCache<'a, 'b> {
    pub(super) facts: FxHashMap<String, PackageFacts<'a, 'b>>,
    validated: FxHashSet<(usize, bool)>,
}

impl<'a, 'b> Default for ChainCache<'a, 'b> {
    fn default() -> Self {
        Self {
            facts: FxHashMap::default(),
            validated: FxHashSet::default(),
        }
    }
}

impl<'a, 'b> PackageFacts<'a, 'b> {
    fn resolve<L: TurboJsonLoader>(
        builder: &EngineBuilder<'a, L>,
        turbo_json_loader: &'b L,
        package_name: PackageName,
        validated: &mut FxHashSet<(usize, bool)>,
    ) -> Result<Self, BuilderError> {
        let chain = builder.turbo_json_chain(turbo_json_loader, &package_name, validated)?;
        let path_to_root = builder.path_to_root_for_package(&package_name)?;
        let selectors = builder
            .package_graph
            .package_selectors(&package_name)
            .map(|(bare, qualified)| (bare.to_owned(), qualified));
        let graph: &'a PackageGraph = builder.package_graph;
        let package_context = graph.package_task_context(&package_name);
        Ok(Self {
            package_name,
            chain,
            path_to_root,
            selectors,
            package_context,
        })
    }
}

/// Memo key for resolved task definitions.
///
/// Two packages that resolve the same task through the same task definitions,
/// at the same depth, with the same toolchain facts produce identical
/// definitions. Keying by the matching definitions rather than the whole
/// turbo.json chain lets packages that extend a shared root hit the memo even
/// though each has its own (empty) package config in the chain.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct TaskDefMemoKey {
    matched: Vec<(usize, bool)>,
    excluded: bool,
    path_to_root: RelativeUnixPathBuf,
    native_execution: NativeTaskExecution,
    native_contract: Option<NativeTaskContract>,
    command_map_key: Option<String>,
    default_cache: Option<bool>,
    authored_task: bool,
    registered_task: bool,
}

impl<'a, L: TurboJsonLoader> EngineBuilder<'a, L> {
    /// Resolves the merged `TaskDefinition` for a task, caching the turbo.json
    /// chain per package. The chain only depends on the package name (not the
    /// task), so multiple tasks in the same package share the cached chain.
    pub(super) fn task_definition_cached<'b>(
        &self,
        turbo_json_loader: &'b L,
        task_id: &Spanned<TaskId>,
        task_name: &TaskName,
        chain_cache: &mut ChainCache<'a, 'b>,
        def_memo: &mut FxHashMap<TaskDefMemoKey, TaskDefinition>,
    ) -> Result<TaskDefinition, BuilderError> {
        let package_key = task_id.package();
        if !chain_cache.facts.contains_key(package_key) {
            let package_name = PackageName::from(package_key);
            let facts = PackageFacts::resolve(
                self,
                turbo_json_loader,
                package_name,
                &mut chain_cache.validated,
            )?;
            chain_cache.facts.insert(package_key.to_owned(), facts);
        }
        let facts = chain_cache
            .facts
            .get(package_key)
            .expect("package facts inserted above");
        let turbo_json_chain = facts.chain.as_slice();
        let path_to_root = &facts.path_to_root;
        let selectors = facts
            .selectors
            .as_ref()
            .map(|(bare, qualified)| (bare.as_str(), qualified.as_str()));
        let package_context = facts.package_context.as_ref();

        // Whether the package's toolchain defines a command for this task.
        // Tasks without one are phantom/transit tasks (they exist solely for
        // dependency ordering via `dependsOn: ["^task"]`) and must not hash
        // global input files — they don't execute, and including the files
        // would cause their hash to change and cascade into downstream
        // tasks that depend on them.
        let native_task =
            package_context.and_then(|context| context.native_tasks().get(task_id.task()));
        let native_contract = native_task.map(|task| task.contract().clone());
        let mut native_execution = native_task
            .map(|task| task.execution().clone())
            .unwrap_or(NativeTaskExecution::None);
        let keys = TaskKeys::new(task_id, selectors);
        let (matched_definitions, excluded, reset) =
            Self::matched_task_definitions(turbo_json_chain, &keys);
        if excluded {
            native_execution = NativeTaskExecution::None;
        }
        let defines_task = matches!(native_execution, NativeTaskExecution::Command(_));
        let registered_task =
            package_context.is_some_and(|context| context.native_tasks().registers(task_id.task()));
        let authored_task =
            package_context.is_some_and(|context| context.native_tasks().authors(task_id.task()));
        let default_cache = if package_context.is_some() {
            native_contract.as_ref().map_or_else(
                || {
                    package_context.and_then(|context| {
                        context
                            .task_contract()
                            .defaults_for_task(task_id.as_inner().task())
                            .cache
                    })
                },
                |contract| contract.defaults().cache,
            )
        } else {
            None
        };
        let derives_io = package_context.is_some_and(|context| {
            native_contract.as_ref().map_or_else(
                || {
                    context
                        .task_contract()
                        .derives_task_io(task_id.as_inner().task())
                },
                NativeTaskContract::derives_io,
            )
        });
        let memo_key = (!derives_io
            && !matches!(native_execution, NativeTaskExecution::Aggregate(_)))
        .then(|| TaskDefMemoKey {
            matched: matched_definitions
                .iter()
                .map(|(_, raw, scoped)| (*raw as *const RawTaskDefinition as usize, *scoped))
                .collect(),
            excluded,
            path_to_root: path_to_root.clone(),
            native_execution: native_execution.clone(),
            native_contract: native_contract.clone(),
            command_map_key: package_context
                .and_then(|context| context.task_contract().command_map_key())
                .map(str::to_owned),
            default_cache,
            authored_task,
            registered_task,
        });
        if let Some(key) = &memo_key
            && let Some(cached) = def_memo.get(key)
        {
            return Ok(cached.clone());
        }

        let chain_definitions = Self::resolve_task_definitions_from_chain(
            matched_definitions,
            task_id,
            task_name,
            self.is_single,
            self.should_validate_engine,
            registered_task,
            reset,
        )?;

        // Resolve the task's `command` override across all five precedence
        // levels. Scoped commands (root `pkg#task` keys, Package
        // Configurations) always win; a package-authored definition (a
        // package.json script) shadows unscoped defaults; unscoped defaults
        // fan out per toolchain; and `None` leaves the toolchain's own
        // resolution (level 5) in charge.
        let mut scoped_command = None;
        let mut unscoped_command = None;
        for (definition, scoped) in &chain_definitions {
            if let Some(command) = &definition.command {
                if *scoped {
                    scoped_command = Some(command.clone());
                } else {
                    unscoped_command = Some(command.clone());
                }
            }
        }
        let command_override = resolve_command_override(
            scoped_command,
            unscoped_command,
            package_context.map(|context| (context.task_contract(), authored_task)),
        );

        let mut processed_task_definition = ProcessedTaskDefinition::from_iter(
            chain_definitions
                .into_iter()
                .map(|(definition, _)| definition),
        );
        let had_explicit_cache = processed_task_definition.cache.is_some();
        if package_context.is_some() && processed_task_definition.cache.is_none() {
            processed_task_definition.cache = default_cache.map(Spanned::new);
        }
        let had_explicit_inputs = processed_task_definition.inputs.is_some();
        let had_explicit_outputs = processed_task_definition.outputs.is_some();
        let mut task_def =
            TaskDefinition::from_processed(processed_task_definition, &path_to_root)?;
        task_def.command = if excluded {
            Some(TaskCommandOverride::OptOut)
        } else {
            command_override
        };

        if task_def.command.is_none()
            && let NativeTaskExecution::Aggregate(dependencies) = &native_execution
        {
            let task_args = TaskArgs::new(&self.pass_through_args, &self.requested_tasks);
            if task_args.args_for_task(task_id.as_inner()).is_some() {
                let alternatives = dependencies
                    .iter()
                    .map(|dependency| format!("{}#{dependency}", task_id.package()))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(BuilderError::AggregatePassThrough {
                    task_id: task_id.to_string(),
                    alternatives,
                });
            }

            let mut seen: HashSet<TaskId<'static>> = task_def
                .task_dependencies
                .iter()
                .map(|dependency| {
                    dependency
                        .task_id()
                        .unwrap_or_else(|| TaskId::new(task_id.package(), dependency.task()))
                        .into_owned()
                })
                .collect();
            task_def.task_dependencies.extend(
                dependencies
                    .iter()
                    .filter(|dependency| {
                        seen.insert(TaskId::new(task_id.package(), dependency).into_owned())
                    })
                    .map(|dependency| {
                        Spanned::new(TaskName::from(dependency.clone()).into_owned())
                    }),
            );
        }

        // Whether this task will actually execute. A command override is
        // authoritative in both directions: an argv executes even where the
        // toolchain defines nothing, and an opt-out never executes even
        // where it does.
        let executes = match &task_def.command {
            Some(turborepo_types::TaskCommandOverride::Argv(_)) => true,
            Some(turborepo_types::TaskCommandOverride::OptOut) => false,
            None => defines_task,
        };

        if !self.global_deps.is_empty() && executes {
            crate::task_definition::prepend_global_inputs(
                &mut task_def.inputs,
                had_explicit_inputs,
                &self.global_deps,
                &path_to_root,
            );
        }

        // Apply derived hash wiring from foundational task-contract knowledge.
        // `$TURBO_DEFAULT$` on a derived task means "everything the toolchain
        // derives automatically", so explicit `inputs` can append without
        // forfeiting automatic invalidation; explicit inputs without
        // `$TURBO_DEFAULT$` take full control. Command overrides replace only
        // task execution and keep the native task's complete contract.
        if let Some(package_context) = package_context.filter(|_| derives_io) {
            let wants_automatic_inputs = !had_explicit_inputs || task_def.inputs.default;
            // Only assembled when the toolchain will actually use it:
            // `dependencies` walks the package's full transitive closure,
            // which is far too expensive to compute per task just to hand
            // to a toolchain that derives nothing (JavaScript).
            let package = PackageName::from(task_id.as_inner().package());
            let dependency_names = self
                .package_graph
                .hash_relationships()
                .dependency_inputs(&package)?;
            let dependencies: Vec<_> = dependency_names
                .iter()
                .map(|dependency| {
                    self.package_graph
                        .package_task_context(dependency)
                        .ok_or_else(|| {
                            turborepo_repository::package_graph::RelationshipProjectionError::UnknownPackage(
                                dependency.clone(),
                            )
                        })
                })
                .collect::<Result<_, _>>()?;
            let task_args = TaskArgs::new(&self.pass_through_args, &self.requested_tasks);
            let empty_environment = turborepo_repository::toolchain::TaskIOEnvironment::default();
            let context = turborepo_repository::toolchain::TaskIOContext {
                task_args: task_args.args_for_task(task_id.as_inner()),
                environment: package_context
                    .task_contract()
                    .environment_domain()
                    .and_then(|domain| self.environments.get(domain))
                    .unwrap_or(&empty_environment),
            };
            if let Some(mut derived) = package_context.task_contract().derived_task_io(
                package_context,
                task_id.as_inner().task(),
                path_to_root.as_str(),
                &dependencies,
                wants_automatic_inputs,
                &context,
            ) {
                validate_forbidden_outputs(task_id.as_inner(), &task_def, &derived)?;
                if task_io_env_exclusion_conflict(
                    &task_def.env,
                    &self.global_env,
                    context.environment,
                ) {
                    derived.outputs = turborepo_repository::toolchain::DerivedOutputs::Unavailable;
                }
                let cache_reason = (!had_explicit_cache
                    && (derived.input_safety
                        == turborepo_repository::toolchain::DerivedInputSafety::Untracked
                        || (!had_explicit_outputs
                            && derived.outputs
                                == turborepo_repository::toolchain::DerivedOutputs::Unavailable)))
                    .then(|| derived.cache_reason.clone())
                    .flatten();
                apply_derived_task_io(
                    &mut task_def,
                    derived,
                    package_context.task_contract().env_vars(),
                    had_explicit_outputs,
                    had_explicit_cache,
                );
                if let Some(reason) = cache_reason {
                    tracing::warn!(
                        "caching disabled for task {}: {reason}; set `cache` explicitly to \
                         override",
                        task_id.as_inner()
                    );
                }
            }
        }

        if let Some(key) = memo_key {
            def_memo.insert(key, task_def.clone());
        }

        Ok(task_def)
    }

    pub fn task_definition_chain(
        &self,
        turbo_json_loader: &L,
        task_id: &Spanned<TaskId>,
        task_name: &TaskName,
    ) -> Result<Vec<ProcessedTaskDefinition>, BuilderError> {
        let package_name = PackageName::from(task_id.package());
        let mut validated = FxHashSet::default();
        let turbo_json_chain =
            self.turbo_json_chain(turbo_json_loader, &package_name, &mut validated)?;
        let registered_task = self
            .package_graph
            .package_task_context(&package_name)
            .is_some_and(|context| context.native_tasks().registers(task_id.as_inner().task()));
        let selectors = self.package_graph.package_selectors(&package_name);
        let keys = TaskKeys::new(
            task_id,
            selectors
                .as_ref()
                .map(|(bare, qualified)| (*bare, qualified.as_str())),
        );
        let (matched_definitions, _, reset) =
            Self::matched_task_definitions(&turbo_json_chain, &keys);
        Ok(Self::resolve_task_definitions_from_chain(
            matched_definitions,
            task_id,
            task_name,
            self.is_single,
            self.should_validate_engine,
            registered_task,
            reset,
        )?
        .into_iter()
        .map(|(definition, _)| definition)
        .collect())
    }

    /// Walks a resolved turbo.json chain for a task and returns the raw task
    /// definitions that win, in application order, each tagged with whether
    /// it came from a package-scoped position: a `pkg#task` key in the root
    /// turbo.json, or any entry in a Package Configuration (the file scopes
    /// it). Also reports whether the task is excluded and whether an
    /// `extends: false` reset ended the walk.
    fn matched_task_definitions<'b, 'k>(
        turbo_json_chain: &'k [&'b TurboJson],
        keys: &'k TaskKeys<'k>,
    ) -> (
        Vec<(&'k TurboJson, &'k RawTaskDefinition, bool)>,
        bool,
        bool,
    )
    where
        'b: 'k,
    {
        let mut task_definitions = Vec::new();
        let mut excluded_candidate: Option<&'k RawTaskDefinition> = None;
        let mut reset = false;

        // Walk from most to least specific so an inheritance reset also
        // skips overridden definitions within the same file.
        for (index, config) in turbo_json_chain.iter().enumerate().rev() {
            let config: &'k TurboJson = *config;
            let matches = keys.matches(config, true);
            if excluded_candidate.is_none()
                && let Some((raw, _)) = matches.clone().next_back()
            {
                excluded_candidate = Some(raw);
            }
            for (raw, scoped) in matches.rev() {
                let is_reset = raw
                    .extends
                    .as_ref()
                    .is_some_and(|extends| !*extends.as_inner());
                if !is_reset || raw.has_config_beyond_extends() {
                    task_definitions.push((config, raw, index > 0 || scoped));
                }
                if is_reset {
                    reset = true;
                    break;
                }
            }
            if reset {
                break;
            }
        }
        let excluded = excluded_candidate.is_some_and(is_exclusion);
        (task_definitions, excluded, reset)
    }

    /// Resolves the matched definitions into per-file processed definitions.
    fn resolve_task_definitions_from_chain(
        matched_definitions: Vec<(&TurboJson, &RawTaskDefinition, bool)>,
        task_id: &Spanned<TaskId>,
        task_name: &TaskName,
        is_single: bool,
        should_validate_engine: bool,
        registered_task: bool,
        reset: bool,
    ) -> Result<Vec<(ProcessedTaskDefinition, bool)>, BuilderError> {
        // One definition per config at most; reserving avoids regrowing the
        // vector while copying `ProcessedTaskDefinition`s.
        let mut task_definitions = Vec::with_capacity(matched_definitions.len());
        for (config, raw, scoped) in matched_definitions {
            let definition = ProcessedTaskDefinition::from_raw(raw.clone(), &config.future_flags)?;
            task_definitions.push((definition, scoped));
        }
        task_definitions.reverse();

        if reset {
            return Ok(task_definitions);
        }

        if is_single {
            return match task_definitions.is_empty() && !registered_task {
                true => {
                    let (span, text) = task_id.span_and_text("turbo.json");
                    Err(BuilderError::MissingRootTaskInTurboJson(Box::new(
                        MissingRootTaskInTurboJsonError {
                            span,
                            text,
                            task_id: task_id.to_string(),
                        },
                    )))
                }
                false => Ok(task_definitions),
            };
        }

        if task_definitions.is_empty() && should_validate_engine && !registered_task {
            let (span, text) = task_id.span_and_text("turbo.json");
            return Err(BuilderError::MissingPackageTask(Box::new(
                MissingPackageTaskError {
                    span,
                    text,
                    task_id: task_id.to_string(),
                    task_name: task_name.to_string(),
                },
            )));
        }

        Ok(task_definitions)
    }

    /// Validates a loaded config once per build. Validation depends only on
    /// the config value (its own root-vs-package shape comes from its path),
    /// so every package sharing a root config checks it once.
    fn validate_config(
        validator: &Validator,
        package_name: &PackageName,
        turbo_json: &TurboJson,
        validated: &mut FxHashSet<(usize, bool)>,
    ) -> Result<(), BuilderError> {
        let root_schema = matches!(package_name, PackageName::Root) || turbo_json.is_root_config();
        let key = (turbo_json as *const TurboJson as usize, root_schema);
        if validated.contains(&key) {
            return Ok(());
        }
        let errors: Vec<_> = validator
            .validate_turbo_json(package_name, turbo_json)
            .into_iter()
            .map(turborepo_config::Error::from)
            .collect();
        if errors.is_empty() {
            validated.insert(key);
        }
        BuilderError::from_validation(errors)
    }

    // Provide the chain of turbo.json's to load to fully resolve all extends for a
    // package turbo.json.
    fn turbo_json_chain<'b>(
        &self,
        turbo_json_loader: &'b L,
        package_name: &PackageName,
        validated: &mut FxHashSet<(usize, bool)>,
    ) -> Result<Vec<&'b TurboJson>, BuilderError> {
        let validator = &self.validator;

        // Fast path for the common monorepo layout: a package config whose
        // only extends entry is the root, and a root that extends nothing.
        // The chain is then exactly [root, package]; skip the maps, sets and
        // path tracking the general walk builds.
        if !matches!(package_name, PackageName::Root)
            && let Ok(package_json) = turbo_json_loader.load(package_name)
        {
            let extends = package_json.extends.as_inner();
            if extends.len() == 1
                && extends[0] == ROOT_PKG_NAME
                && let Ok(root_json) = turbo_json_loader.load(&PackageName::Root)
                && root_json.extends.is_empty()
            {
                Self::validate_config(validator, package_name, package_json, validated)?;
                Self::validate_config(validator, &PackageName::Root, root_json, validated)?;
                return Ok(vec![root_json, package_json]);
            }
        }

        let mut configs: HashMap<PackageName, &'b TurboJson> = HashMap::new();
        let mut extends_by_package: HashMap<PackageName, Vec<PackageName>> = HashMap::new();

        enum ReadReq {
            // An inferred check we perform for each package to see if there is a package specific
            // turbo.json
            Infer(PackageName),
            // A specifically requested read from a package name being present in `extends`
            Request(Spanned<PackageName>),
        }

        impl ReadReq {
            fn package_name(&self) -> &PackageName {
                match self {
                    ReadReq::Infer(package_name) => package_name,
                    ReadReq::Request(package_name) => package_name.as_inner(),
                }
            }

            fn required(&self) -> Option<(Option<SourceSpan>, NamedSource<String>)> {
                match self {
                    ReadReq::Infer(_) => None,
                    ReadReq::Request(spanned) => Some(spanned.span_and_text("turbo.json")),
                }
            }
        }

        let mut read_stack = vec![(ReadReq::Infer(package_name.clone()), vec![])];
        let mut visited = std::collections::HashSet::new();

        while let Some((read_req, mut path)) = read_stack.pop() {
            let package_name = read_req.package_name();

            // Check for cycle by seeing if this package is already in the current path
            if let Some(cycle_index) = path.iter().position(|p: &PackageName| p == package_name) {
                // Found a cycle - build the cycle portion for error
                let mut cycle = path[cycle_index..]
                    .iter()
                    .map(|p| p.to_string())
                    .collect::<Vec<_>>();
                cycle.push(package_name.to_string());

                let (span, text) = read_req
                    .required()
                    .unwrap_or_else(|| (None, NamedSource::new("turbo.json", String::new())));

                return Err(BuilderError::CyclicExtends(Box::new(CyclicExtends {
                    cycle,
                    span,
                    text,
                })));
            }

            // Skip if we've already fully processed this package
            if visited.contains(package_name) {
                continue;
            }

            let turbo_json = turbo_json_loader
                .load(package_name)
                .map(Some)
                .or_else(|err| {
                    if let Some((span, text)) = read_req.required() {
                        if err.is_no_turbo_json() {
                            Err(BuilderError::MissingTurboJsonExtends(Box::new(
                                MissingTurboJsonExtends {
                                    package_name: read_req.package_name().to_string(),
                                    span,
                                    text,
                                },
                            )))
                        } else {
                            Err(err)
                        }
                    } else if err.is_no_turbo_json() {
                        Ok(None)
                    } else {
                        Err(err)
                    }
                })?;
            if let Some(turbo_json) = turbo_json {
                Self::validate_config(validator, package_name, turbo_json, validated)?;
                visited.insert(package_name.clone());

                // Add current package to path for cycle detection
                path.push(package_name.clone());

                let (extends, span) = turbo_json.extends.clone().split();
                let mut children = Vec::with_capacity(extends.len());
                for extend_package in extends {
                    children.push(resolve_extends(
                        Some(self.package_graph),
                        package_name,
                        &extend_package,
                    )?);
                }
                for child in children.iter().rev() {
                    read_stack.push((
                        ReadReq::Request(span.clone().to(child.clone())),
                        path.clone(),
                    ));
                }
                extends_by_package.insert(package_name.clone(), children);
                configs.insert(package_name.clone(), turbo_json);
            } else if configs.is_empty() {
                // If there is no package turbo.json extend from root by default
                read_stack.push((ReadReq::Infer(PackageName::Root), path));
            }
        }

        fn append_chain<'b>(
            package: &PackageName,
            deferred: &HashSet<PackageName>,
            visited: &mut HashSet<PackageName>,
            configs: &HashMap<PackageName, &'b TurboJson>,
            extends_by_package: &HashMap<PackageName, Vec<PackageName>>,
            chain: &mut Vec<&'b TurboJson>,
        ) {
            if visited.contains(package) {
                return;
            }
            let Some(turbo_json) = configs.get(package).copied() else {
                return;
            };
            visited.insert(package.clone());

            let extends = extends_by_package
                .get(package)
                .map(Vec::as_slice)
                .unwrap_or_default();
            for (index, child) in extends.iter().enumerate() {
                // A package listed later in this extends array is applied at
                // its own position, after this one.
                if deferred.contains(child) {
                    continue;
                }
                let mut child_deferred = deferred.clone();
                child_deferred.extend(extends[index + 1..].iter().cloned());
                append_chain(
                    child,
                    &child_deferred,
                    visited,
                    configs,
                    extends_by_package,
                    chain,
                );
            }
            chain.push(turbo_json);
        }

        let start = if configs.contains_key(package_name) {
            package_name.clone()
        } else {
            PackageName::Root
        };
        let mut chain = Vec::with_capacity(configs.len());
        append_chain(
            &start,
            &HashSet::new(),
            &mut HashSet::new(),
            &configs,
            &extends_by_package,
            &mut chain,
        );
        Ok(chain)
    }
}

/// Configuration keys are independent of which spelling the graph uses
/// for a package's internal ID.
struct TaskKeys<'a> {
    bare: TaskName<'a>,
    qualified: Option<TaskName<'a>>,
    base: TaskName<'a>,
}

impl<'a> TaskKeys<'a> {
    fn new(id: &'a TaskId, selectors: Option<(&'a str, &'a str)>) -> Self {
        let key = |package| TaskName::from(TaskId::new(package, id.task()));
        Self {
            bare: key(selectors.map_or(id.package(), |(bare, _)| bare)),
            qualified: selectors.map(|(_, qualified)| key(qualified)),
            base: id.as_non_workspace_task_name(),
        }
    }

    /// Scoped entries layer in increasing specificity. As before, an
    /// unscoped entry is a fallback, not a parent of a scoped entry.
    fn matches<'b>(
        &self,
        config: &'b TurboJson,
        check_base: bool,
    ) -> impl DoubleEndedIterator<Item = (&'b RawTaskDefinition, bool)> + Clone
    where
        'a: 'b,
    {
        let bare = config.tasks.get(&self.bare);
        let qualified = self
            .qualified
            .as_ref()
            .and_then(|key| config.tasks.get(key));
        let scoped = bare.is_some() || qualified.is_some();
        let first = if !scoped && check_base {
            config.tasks.get(&self.base)
        } else {
            bare
        };
        [first, qualified]
            .into_iter()
            .flatten()
            .map(move |entry| (entry.as_inner(), scoped))
    }
}

fn is_exclusion(definition: &RawTaskDefinition) -> bool {
    definition
        .extends
        .as_ref()
        .is_some_and(|extends| !*extends.as_inner())
        && !definition.has_config_beyond_extends()
}

/// Resolve a task's `command` override across the five precedence levels
/// (highest to lowest):
///
/// 1. `command` in a Package Configuration
/// 2. `command` on a package-scoped root key (`web#test`)
/// 3. a package-authored native definition — a package.json script
/// 4. `command` on an unscoped root task (argv, or per-toolchain map fanned out
///    to this package's toolchain)
/// 5. the toolchain's synthesized command (Cargo verb tables)
///
/// Levels 1–2 arrive merged as `scoped_command` (most specific already
/// won); level 4 as `unscoped_command`. `None` means levels 3/5 are in
/// charge: the toolchain resolves the command as it always has.
fn task_io_env_exclusion_conflict(
    task_env: &[String],
    global_env: &[String],
    environment: &turborepo_repository::toolchain::TaskIOEnvironment,
) -> bool {
    let exclusions: Vec<&str> = task_env
        .iter()
        .chain(global_env)
        .filter(|pattern| pattern.starts_with('!'))
        .map(String::as_str)
        .collect();
    if exclusions.is_empty() {
        return false;
    }
    let projected = turborepo_env::EnvironmentVariableMap::from(
        environment
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect::<HashMap<_, _>>(),
    );
    projected
        .wildcard_map_from_wildcards_unresolved(&exclusions)
        .map_or(true, |matches| !matches.exclusions.is_empty())
}

fn validate_forbidden_outputs(
    task_id: &TaskId,
    task_def: &TaskDefinition,
    derived: &turborepo_repository::toolchain::DerivedTaskIO,
) -> Result<(), BuilderError> {
    for output in &task_def.outputs.inclusions {
        let normalized = output.trim_start_matches("./");
        let Some(environment) = derived
            .forbidden_output_prefixes
            .iter()
            .find(|environment| {
                wax::Glob::new(normalized).is_ok_and(|glob| {
                    let probe = format!("{environment}/__turbo_venv_probe__");
                    glob.is_match(environment.as_str()) || glob.is_match(probe.as_str())
                })
            })
        else {
            continue;
        };
        return Err(BuilderError::PythonVirtualEnvironmentOutput {
            task_id: task_id.to_string(),
            environment: environment.clone(),
            output: output.clone(),
        });
    }
    Ok(())
}

fn apply_derived_task_io(
    task_def: &mut TaskDefinition,
    derived: turborepo_repository::toolchain::DerivedTaskIO,
    task_io_env_vars: &[&str],
    had_explicit_outputs: bool,
    had_explicit_cache: bool,
) {
    // Projected values must reach strict-mode execution, but they need not be
    // hashed verbatim. Contracts separately put semantic values in
    // `derived.env`; location-only settings can instead participate through
    // resolved input/output paths or toolchain identity.
    let pass_through_env = task_def.pass_through_env.get_or_insert_default();
    for var in task_io_env_vars {
        if derived.env.iter().any(|hashed| hashed == var) {
            continue;
        }
        if !pass_through_env.iter().any(|existing| existing == var) {
            pass_through_env.push((*var).to_string());
        }
    }
    pass_through_env.sort();
    task_def.inputs.derived_globs.extend(derived.input_globs);
    if let Some(default) = derived.package_default_inputs {
        task_def.inputs.default = default;
    }
    for var in derived.env {
        if !task_def.env.contains(&var) {
            task_def.env.push(var);
        }
    }
    task_def.env.sort();
    match derived.outputs {
        turborepo_repository::toolchain::DerivedOutputs::Resolved(outputs) => {
            task_def.outputs.inclusions.extend(outputs);
        }
        turborepo_repository::toolchain::DerivedOutputs::Unavailable
            if !had_explicit_outputs && !had_explicit_cache =>
        {
            task_def.cache = false;
        }
        turborepo_repository::toolchain::DerivedOutputs::Unavailable => {}
    }
    if derived.input_safety == turborepo_repository::toolchain::DerivedInputSafety::Untracked
        && !had_explicit_cache
    {
        task_def.cache = false;
    }
}

fn resolve_command_override(
    scoped_command: Option<ProcessedCommand>,
    unscoped_command: Option<ProcessedCommand>,
    package_contract: Option<(
        &turborepo_repository::task_contracts::ScopeTaskContract,
        bool,
    )>,
) -> Option<TaskCommandOverride> {
    // Levels 1–2: an explicit per-package command beats everything,
    // including the package's own script — the user targeted this package
    // by name.
    if let Some(command) = scoped_command {
        return match command {
            ProcessedCommand::OptOut(_) => Some(TaskCommandOverride::OptOut),
            ProcessedCommand::Argv(argv) => Some(TaskCommandOverride::Argv(argv.into_inner())),
            // The validator rejects the map form in scoped positions.
            ProcessedCommand::PerToolchain(_) => None,
        };
    }

    // Level 3: a package-authored definition shadows unscoped defaults —
    // lean into what the ecosystem does natively. Catalog-synthesized
    // fallbacks (Cargo verb tables) are authored by nobody and sit below
    // the defaults instead.
    if package_contract.is_some_and(|(_, authors)| authors) {
        return None;
    }

    // Level 4: unscoped defaults. The map form grants the task only to
    // packages of the listed toolchains.
    match unscoped_command? {
        ProcessedCommand::Argv(argv) => Some(TaskCommandOverride::Argv(argv.into_inner())),
        ProcessedCommand::PerToolchain(entries) => {
            let (contract, _) = package_contract?;
            contract
                .command_map_argv(&entries.into_inner())
                .map(TaskCommandOverride::Argv)
        }
        // The validator rejects unscoped opt-outs.
        ProcessedCommand::OptOut(_) => None,
    }
}

#[cfg(test)]
mod command_override_tests {
    use turborepo_errors::Spanned;
    use turborepo_repository::{task_contracts::ScopeTaskContract, toolchain::ToolchainId};
    use turborepo_types::TaskCommandOverride;

    use super::{ProcessedCommand, resolve_command_override};

    fn argv(items: &[&str]) -> ProcessedCommand {
        ProcessedCommand::Argv(Spanned::new(items.iter().map(|s| s.to_string()).collect()))
    }

    fn per_toolchain(entries: &[(&str, &[&str])]) -> ProcessedCommand {
        ProcessedCommand::PerToolchain(Spanned::new(
            entries
                .iter()
                .map(|(id, items)| {
                    (
                        id.to_string(),
                        items.iter().map(|s| s.to_string()).collect(),
                    )
                })
                .collect(),
        ))
    }

    #[test]
    fn test_precedence_levels() {
        let rust_contract = ScopeTaskContract::empty()
            .with_command_map_key(ToolchainId::RUST.into_command_map_key());
        let javascript_contract = ScopeTaskContract::javascript();
        let rust = (&rust_contract, false);
        let js_with_script = (&javascript_contract, true);
        let js_without_script = (&javascript_contract, false);

        // Levels 1–2: a scoped command beats everything, including an
        // authored script and any unscoped default.
        assert_eq!(
            resolve_command_override(
                Some(argv(&["vitest"])),
                Some(argv(&["ignored"])),
                Some(js_with_script),
            ),
            Some(TaskCommandOverride::Argv(vec!["vitest".to_string()])),
        );
        // A scoped opt-out silences even an authored script.
        assert_eq!(
            resolve_command_override(
                Some(ProcessedCommand::OptOut(Spanned::new(()))),
                None,
                Some(js_with_script),
            ),
            Some(TaskCommandOverride::OptOut),
        );

        // Level 3: a package-authored definition shadows the unscoped
        // default…
        assert_eq!(
            resolve_command_override(None, Some(argv(&["from-default"])), Some(js_with_script),),
            None,
        );
        // …but a script-less package takes the default (level 4).
        assert_eq!(
            resolve_command_override(None, Some(argv(&["from-default"])), Some(js_without_script),),
            Some(TaskCommandOverride::Argv(vec!["from-default".to_string()])),
        );

        // Level 4 map form: fans out to the matching toolchain only. The
        // Cargo verb table (level 5) never shadows it — verb tables are
        // authored by nobody.
        let map = per_toolchain(&[("rust", &["cargo", "nextest", "run"])]);
        assert_eq!(
            resolve_command_override(None, Some(map.clone()), Some(rust)),
            Some(TaskCommandOverride::Argv(vec![
                "cargo".to_string(),
                "nextest".to_string(),
                "run".to_string(),
            ])),
        );
        assert_eq!(
            resolve_command_override(None, Some(map), Some(js_without_script)),
            None,
            "a toolchain without a map key is untouched",
        );

        // Level 5: nothing configured → the toolchain resolves as usual.
        assert_eq!(resolve_command_override(None, None, Some(rust)), None,);
    }
}

#[cfg(test)]
mod derived_io_tests {
    use turborepo_repository::toolchain::{DerivedInputSafety, DerivedOutputs, DerivedTaskIO};
    use turborepo_task_id::TaskId;
    use turborepo_types::TaskDefinition;

    use super::{apply_derived_task_io, validate_forbidden_outputs};

    #[test]
    fn derived_inputs_preserve_authored_provenance() {
        let mut task = TaskDefinition::default();
        task.inputs.globs.push("../lib/schema.json".into());
        apply_derived_task_io(
            &mut task,
            DerivedTaskIO {
                input_globs: vec!["../lib/**".into(), "!../lib/node_modules/**".into()],
                ..Default::default()
            },
            &[],
            false,
            false,
        );
        assert_eq!(task.inputs.globs, ["../lib/schema.json"]);
        assert_eq!(
            task.inputs.derived_globs,
            ["../lib/**", "!../lib/node_modules/**"]
        );
    }

    #[test]
    fn unavailable_outputs_disable_only_implicit_caching() {
        let unavailable = || DerivedTaskIO {
            outputs: DerivedOutputs::Unavailable,
            ..Default::default()
        };

        let mut implicit = TaskDefinition::default();
        apply_derived_task_io(&mut implicit, unavailable(), &[], false, false);
        assert!(!implicit.cache);

        let mut explicit_outputs = TaskDefinition::default();
        explicit_outputs
            .outputs
            .inclusions
            .push("configured/**".to_string());
        apply_derived_task_io(&mut explicit_outputs, unavailable(), &[], true, false);
        assert!(explicit_outputs.cache);
        assert_eq!(explicit_outputs.outputs.inclusions, ["configured/**"]);

        for cache in [true, false] {
            let mut explicit_cache = TaskDefinition {
                cache,
                ..Default::default()
            };
            apply_derived_task_io(&mut explicit_cache, unavailable(), &[], false, true);
            assert_eq!(explicit_cache.cache, cache);
        }
    }

    #[test]
    fn untracked_inputs_require_explicit_cache_authority() {
        let untracked = || DerivedTaskIO {
            input_safety: DerivedInputSafety::Untracked,
            cache_reason: Some("automatic inputs are incomplete".to_string()),
            outputs: DerivedOutputs::Resolved(vec!["automatic/**".to_string()]),
            ..Default::default()
        };

        for had_explicit_outputs in [false, true] {
            let mut implicit_cache = TaskDefinition::default();
            apply_derived_task_io(
                &mut implicit_cache,
                untracked(),
                &[],
                had_explicit_outputs,
                false,
            );
            assert!(!implicit_cache.cache);
        }

        for cache in [true, false] {
            let mut explicit_cache = TaskDefinition {
                cache,
                ..Default::default()
            };
            apply_derived_task_io(&mut explicit_cache, untracked(), &[], true, true);
            assert_eq!(explicit_cache.cache, cache);
        }
    }

    #[test]
    fn virtual_environment_outputs_are_rejected() {
        let task_id = TaskId::new("py-app", "build");
        let derived = DerivedTaskIO {
            forbidden_output_prefixes: vec!["../../.venv".to_string()],
            ..Default::default()
        };
        for output in ["../../.venv/**", "../../**"] {
            let mut task = TaskDefinition::default();
            task.outputs.inclusions.push(output.to_string());
            assert!(validate_forbidden_outputs(&task_id, &task, &derived).is_err());
        }

        let mut task = TaskDefinition::default();
        task.outputs.inclusions.push("dist/**".to_string());
        assert!(validate_forbidden_outputs(&task_id, &task, &derived).is_ok());
    }

    #[test]
    fn resolved_outputs_and_hash_environment_are_applied() {
        let mut task = TaskDefinition::default();
        apply_derived_task_io(
            &mut task,
            DerivedTaskIO {
                env: vec!["DERIVED_ENV".to_string()],
                outputs: DerivedOutputs::Resolved(vec!["dist/file".to_string()]),
                ..Default::default()
            },
            &["DERIVED_ENV", "LAYOUT_*"],
            false,
            false,
        );

        assert_eq!(task.outputs.inclusions, ["dist/file"]);
        assert_eq!(task.env, ["DERIVED_ENV"]);
        assert_eq!(task.pass_through_env, Some(vec!["LAYOUT_*".to_string()]));
        assert!(task.cache);
    }
}
