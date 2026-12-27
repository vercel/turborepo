use std::collections::{HashMap, HashSet};

use turborepo_repository::{
    native_tasks::{NativeTaskContract, NativeTaskExecution},
    package_graph::{PackageGraph, PackageName, PackageNode},
    task_contracts::VariantInputExclusions,
    toolchain::ToolchainId,
};
use turborepo_spanned::Spanned;
use turborepo_task_id::{TaskId, TaskName};
use turborepo_turbo_json::{
    ConfigResolver, Inheritable, ProcessedCommand, TaskConfig, TaskKeys, TaskLookup, TurboJson,
    Validator, task_is_excluded,
};
use turborepo_types::{TaskArgs, TaskCommandOverride, TaskDefinition};

use super::EngineBuilder;
use crate::{
    BuilderError, MissingPackageTaskError, MissingRootTaskInTurboJsonError, TurboJsonLoader,
    loader::ChainLoaderAdapter,
};

/// Only propagate settings that describe each invocation independently.
/// Shared outputs, ordering, overrides and execution controls keep the
/// original command intact.
fn can_distribute(config: &TaskConfig) -> bool {
    let mut remainder = config.clone();
    remainder.tags = None;
    remainder.inputs = None;
    remainder.description = None;
    remainder.env = None;
    remainder.pass_through_env = None;
    remainder == TaskConfig::default()
}

/// Memo key for resolved task definitions: the turbo.json chain (by
/// address; loader-owned for the duration of a build), the task name, and
/// the package-dependent inputs that survive resolution: path to the repo
/// root, native execution, and task-local contract facts. An unscoped
/// per-toolchain `command` map resolves against the package's own
/// toolchain, so that toolchain's `command` key is one of those facts. See
/// `task_definition_cached`.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct TaskDefMemoKey {
    chain: Vec<usize>,
    task_name: TaskName<'static>,
    path_to_root: turbopath::RelativeUnixPathBuf,
    native_execution: NativeTaskExecution,
    native_contract: Option<NativeTaskContract>,
    command_map_key: Option<String>,
    authored_task: bool,
    registered_task: bool,
}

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
            if Self::has_task_definition_or_registered(
                loader,
                package_graph,
                &package,
                task_name,
                &task_id,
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
        let resolver = ConfigResolver::new(ChainLoaderAdapter(loader), Validator::new());
        let lookup = resolver.lookup(workspace, task_name, task_id)?;
        Ok(lookup.is_defined())
    }

    pub(super) fn has_task_definition_or_registered(
        loader: &L,
        package_graph: &PackageGraph,
        workspace: &PackageName,
        task_name: &TaskName<'static>,
        task_id: &TaskId,
    ) -> Result<bool, BuilderError> {
        let package = PackageName::from(task_id.package());
        let resolver = ConfigResolver::new(ChainLoaderAdapter(loader), Validator::new())
            .with_package_graph(package_graph);
        let lookup = resolver.lookup(workspace, task_name, task_id)?;
        if lookup != TaskLookup::NotFound {
            return Ok(lookup.is_defined());
        }

        Ok(package_graph
            .package_task_context(&package)
            .is_some_and(|context| context.native_tasks().registers(task_id.task())))
    }

    /// Resolves the merged `TaskDefinition` for a task, caching the turbo.json
    /// chain per package. The chain only depends on the package name (not the
    /// task), so multiple tasks in the same package share the cached chain.
    pub(super) fn task_definition_cached<'b, 'g>(
        &self,
        chains: &ConfigResolver<'b, 'g, ChainLoaderAdapter<'b, L>>,
        task_id: &Spanned<TaskId>,
        task_name: &TaskName,
        def_memo: &mut HashMap<TaskDefMemoKey, TaskDefinition>,
        variant_inputs: &mut HashMap<PackageName, VariantInputExclusions>,
    ) -> Result<TaskDefinition, BuilderError> {
        let package_name = PackageName::from(task_id.package());
        let turbo_json_chain = chains.chain(&package_name)?;

        let path_to_root = self.path_to_root(task_id.as_inner())?;
        let package_context = self.package_graph.package_task_context(&package_name);
        // Whether the package's toolchain defines a command for this task.
        // Tasks without one are phantom/transit tasks (they exist solely for
        // dependency ordering via `dependsOn: ["^task"]`) and must not hash
        // global input files — they don't execute, and including the files
        // would cause their hash to change and cascade into downstream
        // tasks that depend on them.
        let native_task = package_context
            .as_ref()
            .and_then(|context| context.native_tasks().get(task_id.task()));
        let native_contract = native_task.map(|task| task.contract().clone());
        let mut native_execution = native_task
            .map(|task| task.execution().clone())
            .unwrap_or(NativeTaskExecution::None);
        let selectors = self.package_graph.package_selectors(&package_name);
        let keys = TaskKeys::new(task_id, selectors);
        let excluded = turbo_json_chain
            .iter()
            .rev()
            .find_map(|config| keys.matches(config, true).next_back())
            .is_some_and(|(definition, _)| task_is_excluded(definition));
        if excluded {
            native_execution = NativeTaskExecution::None;
        }
        let defines_task = matches!(native_execution, NativeTaskExecution::Command(_));
        let registered_task = package_context
            .as_ref()
            .is_some_and(|context| context.native_tasks().registers(task_id.task()));
        let authored_task = package_context
            .as_ref()
            .is_some_and(|context| context.native_tasks().authors(task_id.task()));

        // Most tasks resolve to an identical definition: the same turbo.json
        // chain and task name, differing only by the package's depth (for
        // `$TURBO_ROOT$`/global-input anchoring) and whether the package's
        // toolchain's execution for the task, and task-local contract facts.
        // Skip the memo for either package selector and for toolchains
        // deriving per-package hash wiring (e.g. Cargo crate closures).
        let keep_command = self
            .unexpanded_tasks
            .is_some_and(|tasks| tasks.contains(task_id.as_inner()));
        let memo_key = {
            let package_scoped = turbo_json_chain
                .iter()
                .any(|config| keys.matches(config, false).next().is_some());
            let memoizable_contract = package_context.as_ref().is_none_or(|context| {
                !native_contract.as_ref().map_or_else(
                    || {
                        context
                            .task_contract()
                            .derives_task_io(task_id.as_inner().task())
                    },
                    NativeTaskContract::derives_io,
                )
            });
            (!keep_command && !package_scoped && memoizable_contract).then(|| TaskDefMemoKey {
                chain: turbo_json_chain
                    .iter()
                    .map(|turbo_json| *turbo_json as *const TurboJson as usize)
                    .collect(),
                task_name: task_name.clone().into_owned(),
                path_to_root: path_to_root.clone(),
                native_execution: native_execution.clone(),
                native_contract: native_contract.clone(),
                command_map_key: package_context
                    .as_ref()
                    .and_then(|context| context.task_contract().command_map_key())
                    .map(str::to_owned),
                authored_task,
                registered_task,
            })
        };
        if let Some(key) = &memo_key
            && let Some(cached) = def_memo.get(key)
        {
            return Ok(cached.clone());
        }

        let chain_definitions = Self::resolve_task_definitions_from_chain(
            &turbo_json_chain,
            task_id,
            task_name,
            &keys,
            self.is_single,
            self.should_validate_engine,
            registered_task,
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
            package_context
                .as_ref()
                .map(|context| (context.task_contract(), authored_task)),
        );

        let mut processed_task_definition = TaskConfig::from_iter(
            chain_definitions
                .into_iter()
                .map(|(definition, _)| definition),
        );
        // Resolve the same defaults when running a variant directly (e.g. on
        // a separate CI worker) as when reaching it through the aggregate.
        if let NativeTaskExecution::Command(command) = &native_execution
            && let Some(parent) = command.expansion_parent.as_deref()
        {
            let parent_id = Spanned::new(TaskId::new(task_id.package(), parent));
            let parent_keys = TaskKeys::new(
                &parent_id,
                self.package_graph.package_selectors(&package_name),
            );
            let definitions = Self::resolve_task_definitions_from_chain(
                &turbo_json_chain,
                &parent_id,
                &TaskName::from(parent),
                &parent_keys,
                self.is_single,
                self.should_validate_engine,
                true,
            )?;
            let mut defaults =
                TaskConfig::from_iter(definitions.into_iter().map(|(config, _)| config));
            if let Some(batch) = command.batch_parent() {
                let batch_id = Spanned::new(TaskId::new(task_id.package(), batch));
                let batch_keys = TaskKeys::new(
                    &batch_id,
                    self.package_graph.package_selectors(&package_name),
                );
                let definitions = Self::resolve_task_definitions_from_chain(
                    &turbo_json_chain,
                    &batch_id,
                    &TaskName::from(batch),
                    &batch_keys,
                    self.is_single,
                    self.should_validate_engine,
                    true,
                )?;
                let batch_defaults =
                    TaskConfig::from_iter(definitions.into_iter().map(|(config, _)| config));
                defaults.merge(batch_defaults);
            }
            if let Some(depends_on) = defaults.depends_on.as_mut() {
                let child = task_id.task();
                let package = task_id.package();
                depends_on.value.retain(|entry| {
                    let dependency = entry.task();
                    !(!entry.is_topological()
                        && dependency.task() == child
                        && dependency.package().is_none_or(|pkg| pkg == package))
                });
            }
            // Direct aliases inherit the batch's inputs and environment,
            // but only expansion children should be selected by its tags.
            let direct_child = package_context
                .as_ref()
                .and_then(|context| context.native_tasks().get(parent))
                .and_then(|task| task.command())
                .and_then(|command| command.expansion())
                .is_some_and(|children| children.iter().any(|name| name == task_id.task()));
            if !direct_child {
                defaults.tags = None;
            }
            defaults.merge(processed_task_definition);
            processed_task_definition = defaults;
        }
        // An expanded command is an alternative to executing the original,
        // not extra work. Keep that command if its configuration or arguments
        // would be lost by moving execution to independently resolved tasks.
        let task_args = TaskArgs::new(&self.pass_through_args, &self.requested_tasks);
        let pass_through = task_args.args_for_task(task_id.as_inner());
        let can_expand = !self.tasks_only
            && !keep_command
            && pass_through.is_none()
            && matches!(&native_execution, NativeTaskExecution::Command(command) if command.expansion().is_some())
            && can_distribute(&processed_task_definition);
        // A batch combines several named target tasks into one Cargo
        // invocation. If any member has its own configuration (dependencies,
        // environment, opt-out), run the named members separately so those
        // settings are not lost inside the batch. Direct --only or
        // pass-through invocations keep the batch command because dependencies
        // are filtered out or arguments cannot be distributed.
        let mut fallback_members = None;
        let mut member_depends = Vec::new();
        if !self.tasks_only
            && !keep_command
            && pass_through.is_none()
            && let NativeTaskExecution::Command(command) = &native_execution
            && !command.batch_members().is_empty()
        {
            for member in command.batch_members() {
                let member_id = Spanned::new(TaskId::new(task_id.package(), member.as_str()));
                let member_keys = TaskKeys::new(
                    &member_id,
                    self.package_graph.package_selectors(&package_name),
                );
                let definitions = Self::resolve_task_definitions_from_chain(
                    &turbo_json_chain,
                    &member_id,
                    &TaskName::from(member.as_str()),
                    &member_keys,
                    self.is_single,
                    self.should_validate_engine,
                    true,
                )?;
                if !definitions.is_empty() {
                    let config = TaskConfig::from_iter(definitions.into_iter().map(|(c, _)| c));
                    if let Some(depends_on) = config.depends_on {
                        member_depends.extend(depends_on.value);
                    }
                    fallback_members = Some(command.batch_members().to_vec());
                }
            }
        }
        if fallback_members.is_some() && !can_distribute(&processed_task_definition) {
            fallback_members = None;
            if !member_depends.is_empty() {
                if let Some(depends_on) = processed_task_definition.depends_on.as_mut() {
                    depends_on.value.extend(member_depends);
                } else {
                    processed_task_definition.depends_on = Some(Inheritable {
                        value: member_depends,
                        extends: false,
                    });
                }
            }
        }
        let had_explicit_cache = processed_task_definition.cache.is_some();
        if let Some(context) = package_context.as_ref() {
            let defaults = native_contract
                .as_ref()
                .map(|contract| contract.defaults().clone())
                .unwrap_or_else(|| {
                    context
                        .task_contract()
                        .defaults_for_task(task_id.as_inner().task())
                });
            if processed_task_definition.cache.is_none() {
                processed_task_definition.cache = defaults.cache.map(Spanned::new);
            }
        }
        let had_explicit_inputs = processed_task_definition.inputs.is_some();
        let had_explicit_outputs = processed_task_definition.outputs.is_some();
        let mut task_def = processed_task_definition.resolve(&path_to_root)?;
        task_def.command = if excluded {
            Some(TaskCommandOverride::OptOut)
        } else {
            command_override
        };

        let dependencies = match (&task_def.command, &native_execution) {
            (None, NativeTaskExecution::Aggregate(dependencies)) => Some(dependencies.as_ref()),
            (None, NativeTaskExecution::Command(command)) => {
                if let Some(members) = fallback_members.as_deref() {
                    Some(members)
                } else if can_expand {
                    command.expansion()
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(dependencies) = dependencies {
            if defines_task {
                task_def.command = Some(TaskCommandOverride::Aggregate);
            }
            if pass_through.is_some() {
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
            Some(TaskCommandOverride::OptOut | TaskCommandOverride::Aggregate) => false,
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
        if let Some(package_context) = package_context.as_ref().filter(|context| {
            native_contract.as_ref().map_or_else(
                || {
                    context
                        .task_contract()
                        .derives_task_io(task_id.as_inner().task())
                },
                NativeTaskContract::derives_io,
            )
        }) {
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
            let empty_environment = turborepo_repository::toolchain::TaskIOEnvironment::default();
            let context = turborepo_repository::toolchain::TaskIOContext {
                task_args: pass_through,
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
                // A replacement command can read more than the inferred variant.
                if wants_automatic_inputs
                    && pass_through.is_none()
                    && task_def.command.is_none()
                    && matches!(&native_execution, NativeTaskExecution::Command(command) if command.expansion_parent.is_some())
                {
                    let exclusions = variant_inputs.entry(package).or_insert_with(|| {
                        package_context
                            .task_contract()
                            .variant_input_exclusions(package_context)
                    });
                    if let Some(globs) = exclusions.get(task_id.task()) {
                        derived.input_globs.extend_from_slice(globs);
                    }
                }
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
    ) -> Result<Vec<TaskConfig>, BuilderError> {
        let package_name = PackageName::from(task_id.package());
        let turbo_json_chain = self.turbo_json_chain(turbo_json_loader, &package_name)?;
        let registered_task = self
            .package_graph
            .package_task_context(&package_name)
            .is_some_and(|context| context.native_tasks().registers(task_id.as_inner().task()));
        let selectors = self.package_graph.package_selectors(&package_name);
        let keys = TaskKeys::new(task_id, selectors);
        Ok(Self::resolve_task_definitions_from_chain(
            &turbo_json_chain,
            task_id,
            task_name,
            &keys,
            self.is_single,
            self.should_validate_engine,
            registered_task,
        )?
        .into_iter()
        .map(|(definition, _)| definition)
        .collect())
    }

    /// Given a resolved turbo.json chain for a package, extract the task
    /// definitions for a specific task by walking the chain and handling
    /// `extends: false`.
    /// Resolve the chain into per-file processed definitions, each tagged
    /// with whether it came from a package-scoped position: a `pkg#task`
    /// key in the root turbo.json, or any entry in a Package Configuration
    /// (the file scopes it). The tag drives `command` precedence (see
    /// [`resolve_command_override`]).
    fn resolve_task_definitions_from_chain(
        turbo_json_chain: &[&TurboJson],
        task_id: &Spanned<TaskId>,
        task_name: &TaskName,
        keys: &TaskKeys,
        is_single: bool,
        should_validate_engine: bool,
        registered_task: bool,
    ) -> Result<Vec<(TaskConfig, bool)>, BuilderError> {
        let mut task_definitions = Vec::new();

        // Walk from most to least specific so an inheritance reset also
        // skips overridden definitions within the same file.
        for (index, config) in turbo_json_chain.iter().enumerate().rev() {
            for (raw, scoped) in keys.matches(config, true).rev() {
                let definition = TaskConfig::from_raw(raw.clone(), &config.future_flags)?;
                let reset = raw
                    .extends
                    .as_ref()
                    .is_some_and(|extends| !*extends.as_inner());
                if !task_is_excluded(raw) {
                    task_definitions.push((definition, index > 0 || scoped));
                }
                if reset {
                    task_definitions.reverse();
                    return Ok(task_definitions);
                }
            }
        }
        task_definitions.reverse();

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

    fn config_resolver<'b>(
        &self,
        turbo_json_loader: &'b L,
    ) -> ConfigResolver<'b, 'a, ChainLoaderAdapter<'b, L>> {
        ConfigResolver::new(
            ChainLoaderAdapter(turbo_json_loader),
            self.validator.clone(),
        )
        .with_package_graph(self.package_graph)
    }

    // Provide the chain of turbo.json's to load to fully resolve all extends for a
    // package turbo.json.
    fn turbo_json_chain<'b>(
        &self,
        turbo_json_loader: &'b L,
        package_name: &PackageName,
    ) -> Result<Vec<&'b TurboJson>, BuilderError> {
        let chains = self.config_resolver(turbo_json_loader);
        Ok(chains.chain(package_name)?)
    }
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
                globwalk::PatternSet::new(&[normalized], &[] as &[&str])
                    .exact_matcher()
                    .is_ok_and(|matcher| {
                        let probe = format!("{environment}/__turbo_venv_probe__");
                        matcher.is_match(environment.as_str()) || matcher.is_match(probe.as_str())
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
    use turborepo_repository::{task_contracts::ScopeTaskContract, toolchain::ToolchainId};
    use turborepo_spanned::Spanned;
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
        for output in ["../../.venv/**", "../../**", "../../.venv/**/**"] {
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
