//! Foundational task-contract knowledge.
//!
//! Ecosystems contribute immutable observations about derived I/O defaults,
//! environment patterns, and whether a scope participates in contract-derived
//! hash wiring. Core composes these with turbo.json into effective contracts.
//!
//! JavaScript packages contribute empty contract observations: turbo.json is
//! the whole story. Native ecosystems contribute immutable [`TaskContract`]
//! implementations.

use std::{any::Any, borrow::Cow, collections::BTreeMap, fmt::Debug, sync::Arc};

pub use crate::native_tasks::TaskEntrypoint;
use crate::toolchain::{TaskDefaults, ToolchainId};

/// Variants in the same batch share one list of excluded file globs.
pub type VariantInputExclusions = BTreeMap<String, Arc<[String]>>;

/// Groups scopes whose preferred entrypoints compete with one another.
/// Deliberately independent from ecosystem provenance.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TaskEntrypointDomain(Cow<'static, str>);

impl TaskEntrypointDomain {
    pub fn new(value: impl Into<Cow<'static, str>>) -> Self {
        Self(value.into())
    }
}

/// Groups scopes that share one declared startup-environment projection.
/// Deliberately independent from ecosystem provenance.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskEnvironmentDomain(Cow<'static, str>);

impl TaskEnvironmentDomain {
    pub fn new(value: impl Into<Cow<'static, str>>) -> Self {
        Self(value.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEnvironmentRequirement {
    domain: TaskEnvironmentDomain,
    vars: Vec<&'static str>,
}

impl TaskEnvironmentRequirement {
    pub fn new(domain: TaskEnvironmentDomain, vars: Vec<&'static str>) -> Self {
        Self { domain, vars }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrunePackageMode {
    NativeCopy,
    NativeDomain(crate::prune_knowledge::PruneDomainId),
}

/// Whether this scope's source directory participates in dependent automatic
/// input derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencySourceInputs {
    /// The producer did not classify participation. Consumers must fail closed.
    Unknown,
    /// Include this scope's source directory in dependent input closures.
    Include,
    /// Authoritatively exclude this scope from dependent source inputs.
    Exclude,
}

#[doc(hidden)]
pub trait TaskContractEq {
    fn as_any(&self) -> &dyn Any;
    fn eq_contract(&self, other: &dyn TaskContract) -> bool;
}

impl<T: PartialEq + Eq + 'static> TaskContractEq for T {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn eq_contract(&self, other: &dyn TaskContract) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| self == other)
    }
}

/// Disposable compiler state, separate from the task's declared outputs.
/// The toolchain identifies compatible builds and limits what may be saved.
pub struct BuildState {
    pub key: String,
    pub directory: turbopath::AbsoluteSystemPathBuf,
    pub files: fn(&std::path::Path, BuildStateSource) -> std::io::Result<Vec<std::path::PathBuf>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BuildStateSource {
    BuildDirectory,
    CacheArchive,
}

/// Ecosystem-owned dynamic task-contract logic attached to a scope.
///
/// Implementations hold immutable observations captured at repository
/// construction and derive per-task hash wiring without core naming any
/// ecosystem.
pub trait TaskContract: TaskContractEq + Debug + Send + Sync + 'static {
    /// Called only for an inferred command that must actually run.
    fn build_state(&self, _task: &str, _command: &std::process::Command) -> Option<BuildState> {
        None
    }

    /// Classifies whether this scope's source directory participates in
    /// dependent automatic input derivation. Defaults to fail-closed
    /// [`DependencySourceInputs::Unknown`].
    fn dependency_source_inputs(&self) -> DependencySourceInputs {
        DependencySourceInputs::Unknown
    }

    /// Package-relative artifacts to omit from automatic dependency source
    /// inputs.
    fn source_input_exclusions(&self) -> &[String] {
        &[]
    }

    /// Whether this contract derives task I/O for `task` even without a
    /// per-task [`crate::native_tasks::NativeTaskContract`].
    fn derives_task_io(&self, _task: &str) -> bool {
        false
    }

    /// Source exclusions specific to inferred variants. Computed once per
    /// scope and plan, not stored in repository knowledge across watch runs.
    fn variant_input_exclusions(
        &self,
        _package: &crate::package_graph::PackageTaskContext<'_>,
        _environment: &crate::toolchain::TaskIOEnvironment,
    ) -> VariantInputExclusions {
        BTreeMap::new()
    }

    /// Derives task-specific hash wiring for `task`.
    fn derived_task_io(
        &self,
        package: &crate::package_graph::PackageTaskContext<'_>,
        task: &str,
        path_to_root: &str,
        dependencies: &[crate::package_graph::PackageTaskContext<'_>],
        wants_automatic_inputs: bool,
        context: &crate::toolchain::TaskIOContext<'_>,
    ) -> Option<crate::toolchain::DerivedTaskIO>;
}

impl PartialEq for dyn TaskContract {
    fn eq(&self, other: &Self) -> bool {
        self.eq_contract(other)
    }
}

impl Eq for dyn TaskContract {}

/// Per-scope task-contract observation produced at repository construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeTaskContract {
    /// Whether this scope participates in derived task I/O composition.
    ///
    /// JavaScript is always `false`; native ecosystems contribute immutable
    /// derivation contracts.
    derives_io: bool,
    defaults: TaskDefaults,
    /// Startup environment patterns this scope needs for derived I/O.
    environment: Option<TaskEnvironmentRequirement>,
    /// Ecosystem provenance when the observation came from a known producer.
    toolchain: Option<ToolchainId>,
    /// Whether this scope is a JavaScript package defined by an authoritative
    /// `package.json` manifest.
    package_json: bool,
    /// The `command` map key this scope's tasks resolve, if any.
    ///
    /// A key is a canonical toolchain id, stored as a string so a new
    /// ecosystem adds no core variant. Scope provenance and this key stay
    /// independent, so setting it is an explicit part of a scope's contract.
    command_map_key: Option<Cow<'static, str>>,
    entrypoint_domain: Option<TaskEntrypointDomain>,
    prune_package_mode: Option<PrunePackageMode>,
    dependency_source_inputs: DependencySourceInputs,
    dynamic: Option<Arc<dyn TaskContract>>,
    static_defaults: BTreeMap<String, TaskDefaults>,
    static_io: BTreeMap<String, crate::toolchain::DerivedTaskIO>,
    static_entrypoints: BTreeMap<String, TaskEntrypoint>,
}

impl ScopeTaskContract {
    /// JavaScript packages: no derived I/O, no env patterns, no defaults.
    pub fn javascript() -> Self {
        Self {
            derives_io: false,
            defaults: TaskDefaults::default(),
            environment: None,
            toolchain: Some(ToolchainId::JAVASCRIPT),
            package_json: true,
            command_map_key: Some(ToolchainId::JAVASCRIPT.into_command_map_key()),
            entrypoint_domain: None,
            prune_package_mode: Some(PrunePackageMode::NativeDomain(
                crate::package_graph::PRUNE_DOMAIN.clone(),
            )),
            dependency_source_inputs: DependencySourceInputs::Exclude,
            dynamic: None,
            static_defaults: BTreeMap::new(),
            static_io: BTreeMap::new(),
            static_entrypoints: BTreeMap::new(),
        }
    }

    /// Scope with no toolchain-derived contract (pure-native root, etc.).
    pub fn empty() -> Self {
        Self {
            derives_io: false,
            defaults: TaskDefaults::default(),
            environment: None,
            toolchain: None,
            package_json: false,
            command_map_key: None,
            entrypoint_domain: None,
            prune_package_mode: None,
            dependency_source_inputs: DependencySourceInputs::Unknown,
            dynamic: None,
            static_defaults: BTreeMap::new(),
            static_io: BTreeMap::new(),
            static_entrypoints: BTreeMap::new(),
        }
    }

    /// Dynamic derived contract backed by an ecosystem's [`TaskContract`].
    ///
    /// Declares no `command` map key: an ecosystem that resolves per-toolchain
    /// `command` defaults names its key with [`Self::with_command_map_key`].
    pub fn dynamic(
        toolchain: ToolchainId,
        environment: Option<TaskEnvironmentRequirement>,
        contract: Arc<dyn TaskContract>,
    ) -> Self {
        let dependency_source_inputs = contract.dependency_source_inputs();
        Self {
            derives_io: true,
            defaults: TaskDefaults::default(),
            environment,
            toolchain: Some(toolchain),
            package_json: false,
            command_map_key: None,
            entrypoint_domain: None,
            prune_package_mode: Some(PrunePackageMode::NativeCopy),
            dependency_source_inputs,
            dynamic: Some(contract),
            static_defaults: BTreeMap::new(),
            static_io: BTreeMap::new(),
            static_entrypoints: BTreeMap::new(),
        }
    }

    /// Retain the toolchain contract until the executor knows whether the
    /// exact task cache missed, without retaining the package graph.
    pub fn execution_contract(&self) -> Option<Arc<dyn TaskContract>> {
        self.dynamic.clone()
    }

    /// Returns the underlying dynamic contract when it has concrete type `T`.
    pub fn contract<T: TaskContract + 'static>(&self) -> Option<&T> {
        self.dynamic.as_deref()?.as_any().downcast_ref::<T>()
    }

    /// Static derived contract for simple native producers and tests.
    ///
    /// Declares no `command` map key.
    pub fn derived(
        toolchain: ToolchainId,
        environment: Option<TaskEnvironmentRequirement>,
        defaults: BTreeMap<String, TaskDefaults>,
        io: BTreeMap<String, crate::toolchain::DerivedTaskIO>,
    ) -> Self {
        Self {
            derives_io: true,
            defaults: TaskDefaults::default(),
            environment,
            toolchain: Some(toolchain),
            package_json: false,
            command_map_key: None,
            entrypoint_domain: None,
            prune_package_mode: Some(PrunePackageMode::NativeCopy),
            dependency_source_inputs: DependencySourceInputs::Unknown,
            dynamic: None,
            static_defaults: defaults,
            static_io: io,
            static_entrypoints: BTreeMap::new(),
        }
    }

    pub fn derives_io(&self) -> bool {
        self.derives_io
    }

    pub fn defaults(&self) -> &TaskDefaults {
        &self.defaults
    }

    pub fn env_vars(&self) -> &[&'static str] {
        self.environment
            .as_ref()
            .map_or(&[], |requirement| requirement.vars.as_slice())
    }

    pub fn environment_domain(&self) -> Option<&TaskEnvironmentDomain> {
        self.environment
            .as_ref()
            .map(|requirement| &requirement.domain)
    }

    pub fn prune_package_mode(&self) -> Option<&PrunePackageMode> {
        self.prune_package_mode.as_ref()
    }

    pub fn with_prune_package_mode(mut self, mode: PrunePackageMode) -> Self {
        self.prune_package_mode = Some(mode);
        self
    }

    /// Classifies whether this scope's source directory may participate in a
    /// dependent task's derived input closure.
    pub fn dependency_source_inputs(&self) -> DependencySourceInputs {
        self.dependency_source_inputs
    }

    /// Package-relative artifacts to omit from automatic dependency source
    /// inputs.
    pub fn source_input_exclusions(&self) -> &[String] {
        self.dynamic
            .as_deref()
            .map_or(&[], TaskContract::source_input_exclusions)
    }

    /// Explicitly classifies dependency source input participation.
    pub fn with_dependency_source_inputs(mut self, participation: DependencySourceInputs) -> Self {
        self.dependency_source_inputs = participation;
        self
    }

    pub fn toolchain(&self) -> Option<&ToolchainId> {
        self.toolchain.as_ref()
    }

    /// Whether this scope is a JavaScript package defined by a `package.json`
    /// manifest. Contributor provenance does not decide this: the scope's
    /// contract does.
    pub fn is_package_json_scope(&self) -> bool {
        self.package_json
    }

    /// Declares this scope's authoritative definition as a `package.json`
    /// manifest without changing its toolchain provenance.
    pub fn with_package_json_scope(mut self) -> Self {
        self.package_json = true;
        self
    }

    /// Clears the package.json-scope declaration when the scope is an
    /// execution-only aggregate rather than a real package.
    pub(crate) fn without_package_json_scope(mut self) -> Self {
        self.package_json = false;
        self
    }

    /// Declares the `command` map key this scope's tasks resolve.
    pub fn with_command_map_key(mut self, key: impl Into<Cow<'static, str>>) -> Self {
        self.command_map_key = Some(key.into());
        self
    }

    pub fn with_entrypoint_domain(mut self, domain: TaskEntrypointDomain) -> Self {
        self.entrypoint_domain = Some(domain);
        self
    }

    /// The `command` map key this scope resolves, if any.
    pub fn command_map_key(&self) -> Option<&str> {
        self.command_map_key.as_deref()
    }

    /// The argv this scope resolves from a per-toolchain `command` map.
    ///
    /// Entries arrive with their keys already canonicalized, so the scope's
    /// key matches exactly one of them or none.
    pub fn command_map_argv(&self, entries: &[(String, Vec<String>)]) -> Option<Vec<String>> {
        let key = self.command_map_key()?;
        entries
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .map(|(_, argv)| argv.clone())
    }

    pub fn defaults_for_task(&self, task: &str) -> TaskDefaults {
        self.static_defaults
            .get(task)
            .cloned()
            .unwrap_or_else(|| self.defaults.clone())
    }

    pub fn derives_task_io(&self, task: &str) -> bool {
        self.static_io.contains_key(task)
            || self
                .dynamic
                .as_deref()
                .is_some_and(|contract| contract.derives_task_io(task))
    }

    pub fn variant_input_exclusions(
        &self,
        package: &crate::package_graph::PackageTaskContext<'_>,
        environment: &crate::toolchain::TaskIOEnvironment,
    ) -> VariantInputExclusions {
        self.dynamic
            .as_deref()
            .map(|contract| contract.variant_input_exclusions(package, environment))
            .unwrap_or_default()
    }

    pub fn derived_task_io(
        &self,
        package: &crate::package_graph::PackageTaskContext<'_>,
        task: &str,
        path_to_root: &str,
        dependencies: &[crate::package_graph::PackageTaskContext<'_>],
        wants_automatic_inputs: bool,
        context: &crate::toolchain::TaskIOContext<'_>,
    ) -> Option<crate::toolchain::DerivedTaskIO> {
        if let Some(io) = self.static_io.get(task) {
            return Some(io.clone());
        }
        self.dynamic.as_deref()?.derived_task_io(
            package,
            task,
            path_to_root,
            dependencies,
            wants_automatic_inputs,
            context,
        )
    }

    pub fn task_entrypoint(&self, task: &str) -> Option<TaskEntrypoint> {
        self.static_entrypoints.get(task).copied()
    }

    pub fn task_entrypoint_domain(&self) -> Option<&TaskEntrypointDomain> {
        self.entrypoint_domain.as_ref()
    }
}

/// Immutable catalog of per-scope task-contract observations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskContractKnowledge {
    by_scope: BTreeMap<String, ScopeTaskContract>,
    /// Root `package.json` `engines` captured at observation time for global
    /// hashing. Empty when there is no root JavaScript package.json.
    root_engines: BTreeMap<String, String>,
}

impl TaskContractKnowledge {
    pub fn build(
        observations: impl IntoIterator<Item = (String, ScopeTaskContract)>,
    ) -> Result<Self, TaskContractError> {
        Self::build_with_engines(observations, BTreeMap::new())
    }

    pub fn build_with_engines(
        observations: impl IntoIterator<Item = (String, ScopeTaskContract)>,
        root_engines: BTreeMap<String, String>,
    ) -> Result<Self, TaskContractError> {
        let mut by_scope = BTreeMap::new();
        for (scope, contract) in observations {
            if by_scope.insert(scope.clone(), contract).is_some() {
                return Err(TaskContractError::DuplicateScope { scope });
            }
        }
        Ok(Self {
            by_scope,
            root_engines,
        })
    }

    pub fn for_scope(&self, scope: &str) -> ScopeTaskContract {
        self.by_scope
            .get(scope)
            .cloned()
            .unwrap_or_else(ScopeTaskContract::empty)
    }

    pub fn root_engines(&self) -> &BTreeMap<String, String> {
        &self.root_engines
    }

    pub fn scopes(&self) -> impl Iterator<Item = (&str, &ScopeTaskContract)> {
        self.by_scope
            .iter()
            .map(|(scope, contract)| (scope.as_str(), contract))
    }

    pub fn env_vars_by_domain(&self) -> BTreeMap<TaskEnvironmentDomain, Vec<&'static str>> {
        let mut patterns = BTreeMap::<TaskEnvironmentDomain, Vec<&'static str>>::new();
        for contract in self.by_scope.values() {
            let Some(requirement) = contract.environment.as_ref() else {
                continue;
            };
            patterns
                .entry(requirement.domain.clone())
                .or_default()
                .extend(requirement.vars.iter().copied());
        }
        for values in patterns.values_mut() {
            values.sort_unstable();
            values.dedup();
        }
        patterns
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskContractError {
    #[error("duplicate task-contract observation for scope {scope}")]
    DuplicateScope { scope: String },
    #[error("scope task contract belongs to {contract}, not {toolchain}")]
    ToolchainMismatch {
        contract: ToolchainId,
        toolchain: ToolchainId,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_contract_is_empty() {
        let contract = ScopeTaskContract::javascript();
        assert!(!contract.derives_io());
        assert_eq!(contract.defaults().cache, None);
        assert!(contract.env_vars().is_empty());
        assert_eq!(contract.toolchain(), Some(&ToolchainId::JAVASCRIPT));
        assert!(contract.is_package_json_scope());
        assert_eq!(contract.command_map_key(), Some("javascript"));
        assert_eq!(
            contract.command_map_argv(&[("javascript".into(), vec!["node".into()])]),
            Some(vec!["node".into()])
        );
    }

    #[test]
    fn package_json_scope_is_declared_on_the_contract_not_provenance() {
        let custom_toolchain = ToolchainId::new("custom");
        let custom = ScopeTaskContract::derived(
            custom_toolchain.clone(),
            None,
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .with_package_json_scope();
        assert!(custom.is_package_json_scope());
        assert_eq!(custom.toolchain(), Some(&custom_toolchain));
        assert!(
            !ScopeTaskContract::derived(custom_toolchain, None, BTreeMap::new(), BTreeMap::new())
                .is_package_json_scope()
        );
        assert!(!ScopeTaskContract::empty().is_package_json_scope());
        assert!(
            !ScopeTaskContract::dynamic(
                ToolchainId::RUST,
                None,
                Arc::new(StubTaskContract {
                    tag: "rust",
                    participation: DependencySourceInputs::Unknown,
                    exclusions: Vec::new(),
                }),
            )
            .is_package_json_scope()
        );
    }

    #[test]
    fn command_map_behavior_is_independent_of_provenance() {
        let contract = ScopeTaskContract::derived(
            ToolchainId::new("custom-rust-producer"),
            None,
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .with_command_map_key(ToolchainId::RUST.into_command_map_key());

        assert_eq!(contract.command_map_key(), Some("rust"));
        assert_eq!(
            contract.command_map_argv(&[
                ("javascript".into(), vec!["node".into()]),
                ("rust".into(), vec!["cargo".into()]),
            ]),
            Some(vec!["cargo".into()])
        );
    }

    #[test]
    fn command_map_key_matches_canonical_keys_only() {
        let entries = [
            ("javascript".to_string(), vec!["node".to_string()]),
            ("rust".to_string(), vec!["cargo".to_string()]),
        ];

        // Provenance does not imply a key: a scope that names no key resolves
        // no per-toolchain command, whichever toolchain it came from.
        assert_eq!(
            ScopeTaskContract::derived(ToolchainId::RUST, None, BTreeMap::new(), BTreeMap::new(),)
                .command_map_argv(&entries),
            None
        );

        // turbo.json canonicalizes `command` map keys before a contract sees
        // them, so an alias the contract stores itself matches nothing.
        assert_eq!(
            ScopeTaskContract::empty()
                .with_command_map_key("cargo")
                .command_map_argv(&entries),
            None
        );
        assert_eq!(
            ScopeTaskContract::empty()
                .with_command_map_key("rust")
                .command_map_argv(&entries),
            Some(vec!["cargo".to_string()])
        );
    }

    #[test]
    fn dependency_source_inputs_are_independent_of_provenance() {
        let contract = ScopeTaskContract::derived(
            ToolchainId::new("custom-cargo-producer"),
            None,
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .with_dependency_source_inputs(DependencySourceInputs::Include);

        assert_eq!(
            contract.dependency_source_inputs(),
            DependencySourceInputs::Include
        );
        assert_eq!(
            ScopeTaskContract::javascript().dependency_source_inputs(),
            DependencySourceInputs::Exclude
        );
        assert_eq!(
            ScopeTaskContract::empty().dependency_source_inputs(),
            DependencySourceInputs::Unknown
        );
        let excluded = ScopeTaskContract::derived(
            ToolchainId::new("custom-aggregate"),
            None,
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .with_dependency_source_inputs(DependencySourceInputs::Exclude);
        assert_eq!(
            excluded.dependency_source_inputs(),
            DependencySourceInputs::Exclude
        );
    }

    #[test]
    fn knowledge_indexes_by_scope() {
        let knowledge = TaskContractKnowledge::build([
            ("web".into(), ScopeTaskContract::javascript()),
            ("//".into(), ScopeTaskContract::javascript()),
        ])
        .unwrap();
        assert!(!knowledge.for_scope("web").derives_io());
        assert!(!knowledge.for_scope("missing").derives_io());
        assert_eq!(knowledge.scopes().count(), 2);
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct StubTaskContract {
        tag: &'static str,
        participation: DependencySourceInputs,
        exclusions: Vec<String>,
    }

    impl TaskContract for StubTaskContract {
        fn dependency_source_inputs(&self) -> DependencySourceInputs {
            self.participation
        }

        fn source_input_exclusions(&self) -> &[String] {
            &self.exclusions
        }

        fn derives_task_io(&self, task: &str) -> bool {
            task == "build"
        }

        fn derived_task_io(
            &self,
            _package: &crate::package_graph::PackageTaskContext<'_>,
            task: &str,
            path_to_root: &str,
            dependencies: &[crate::package_graph::PackageTaskContext<'_>],
            wants_automatic_inputs: bool,
            _context: &crate::toolchain::TaskIOContext<'_>,
        ) -> Option<crate::toolchain::DerivedTaskIO> {
            if task != "build" {
                return None;
            }
            let mut input_globs = vec![if path_to_root.is_empty() {
                "gleam.toml".to_string()
            } else {
                format!("{path_to_root}/gleam.toml")
            }];
            if wants_automatic_inputs {
                for dependency in dependencies {
                    if dependency.task_contract().dependency_source_inputs()
                        == DependencySourceInputs::Include
                    {
                        let directory = if path_to_root.is_empty() {
                            dependency.directory().to_unix().to_string()
                        } else {
                            format!("{path_to_root}/{}", dependency.directory().to_unix())
                        };
                        input_globs.extend(crate::toolchain::directory_source_globs(&directory));
                        input_globs.extend(
                            dependency
                                .task_contract()
                                .source_input_exclusions()
                                .iter()
                                .map(|entry| format!("!{directory}/{entry}")),
                        );
                    }
                }
            }
            Some(crate::toolchain::DerivedTaskIO {
                input_globs,
                package_default_inputs: Some(true),
                env: vec!["GLEAM_ENV".to_string()],
                ..Default::default()
            })
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct OtherTaskContract(&'static str);

    impl TaskContract for OtherTaskContract {
        fn derived_task_io(
            &self,
            _package: &crate::package_graph::PackageTaskContext<'_>,
            _task: &str,
            _path_to_root: &str,
            _dependencies: &[crate::package_graph::PackageTaskContext<'_>],
            _wants_automatic_inputs: bool,
            _context: &crate::toolchain::TaskIOContext<'_>,
        ) -> Option<crate::toolchain::DerivedTaskIO> {
            None
        }
    }

    #[test]
    fn dynamic_task_contracts_compare_by_type_and_value() {
        let first = ScopeTaskContract::dynamic(
            ToolchainId::new("gleam"),
            None,
            Arc::new(StubTaskContract {
                tag: "a",
                participation: DependencySourceInputs::Include,
                exclusions: vec!["build".to_string()],
            }),
        );
        let equal = ScopeTaskContract::dynamic(
            ToolchainId::new("gleam"),
            None,
            Arc::new(StubTaskContract {
                tag: "a",
                participation: DependencySourceInputs::Include,
                exclusions: vec!["build".to_string()],
            }),
        );
        let different_value = ScopeTaskContract::dynamic(
            ToolchainId::new("gleam"),
            None,
            Arc::new(StubTaskContract {
                tag: "b",
                participation: DependencySourceInputs::Include,
                exclusions: vec!["build".to_string()],
            }),
        );
        let different_type = ScopeTaskContract::dynamic(
            ToolchainId::new("gleam"),
            None,
            Arc::new(OtherTaskContract("a")),
        );

        assert_eq!(first, equal);
        assert_ne!(first, different_value);
        assert_ne!(first, different_type);
        assert_eq!(
            first.contract::<StubTaskContract>().map(|c| c.tag),
            Some("a")
        );
        assert_eq!(first.contract::<OtherTaskContract>(), None);
        assert_eq!(
            ScopeTaskContract::empty().contract::<StubTaskContract>(),
            None
        );
        assert_eq!(first.source_input_exclusions(), &["build".to_string()]);
        assert_eq!(
            first.dependency_source_inputs(),
            DependencySourceInputs::Include
        );
        assert!(first.derives_task_io("build"));
        assert!(!first.derives_task_io("test"));
    }

    #[tokio::test]
    async fn fourth_ecosystem_task_contract_works_through_package_graph() {
        use std::collections::HashSet;

        use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

        use crate::{
            change_mapper::{
                ChangeMapper, GlobalDepsPackageChangeMapper, LockfileContents, PackageChanges,
            },
            package_graph::{PackageGraphBuilder, PackageName, PackageNode},
            package_json::DependencyKind,
            relationships::Relationship,
            toolchain::{
                DiscoveredPackage, DiscoveredPackageScopes, DiscoveredPackages,
                RepositoryContributor, TaskIOContext, TaskIOEnvironment, WorkspaceRoot,
            },
        };

        struct GleamContributor {
            root: AbsoluteSystemPathBuf,
        }

        impl RepositoryContributor for GleamContributor {
            fn id(&self) -> ToolchainId {
                ToolchainId::new("gleam")
            }

            fn discover_packages(
                &self,
            ) -> Result<crate::toolchain::DiscoveredPackages, crate::toolchain::Error> {
                let env = TaskEnvironmentRequirement::new(
                    TaskEnvironmentDomain::new("gleam-task-io"),
                    vec!["GLEAM_ENV"],
                );
                let app_contract = ScopeTaskContract::dynamic(
                    ToolchainId::new("gleam"),
                    Some(env.clone()),
                    Arc::new(StubTaskContract {
                        tag: "app",
                        participation: DependencySourceInputs::Include,
                        exclusions: Vec::new(),
                    }),
                )
                .with_entrypoint_domain(TaskEntrypointDomain::new("gleam"));
                let lib_contract = ScopeTaskContract::dynamic(
                    ToolchainId::new("gleam"),
                    Some(env),
                    Arc::new(StubTaskContract {
                        tag: "lib",
                        participation: DependencySourceInputs::Include,
                        exclusions: vec!["build".to_string()],
                    }),
                )
                .with_entrypoint_domain(TaskEntrypointDomain::new("gleam"));

                let app = DiscoveredPackage::package(
                    Some("gleam-app".to_string()),
                    self.root.join_components(&["apps", "app", "gleam.toml"]),
                )
                .with_native_relationships(vec![Relationship::internal(
                    "gleam-lib",
                    DependencyKind::Production,
                )])
                .with_task_contract(app_contract);
                let lib = DiscoveredPackage::package(
                    Some("gleam-lib".to_string()),
                    self.root
                        .join_components(&["packages", "lib", "gleam.toml"]),
                )
                .with_native_relationships(Vec::new())
                .with_task_contract(lib_contract);

                Ok(DiscoveredPackages::new(
                    vec![app, lib],
                    vec![WorkspaceRoot::new("gleam", self.root.clone())],
                ))
            }

            fn discover_package_scopes(
                &self,
            ) -> Result<crate::toolchain::DiscoveredPackageScopes, crate::toolchain::Error>
            {
                let discovered = self.discover_packages()?;
                Ok(DiscoveredPackageScopes::from_full_observation(
                    discovered.packages(),
                    discovered.workspace_roots(),
                ))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        for relative in [
            "apps/app/gleam.toml",
            "apps/app/src/app.gleam",
            "packages/lib/gleam.toml",
            "packages/lib/src/lib.gleam",
            "docs/readme.txt",
        ] {
            let file = root.join_components(&relative.split('/').collect::<Vec<_>>());
            file.parent().unwrap().create_dir_all().unwrap();
            file.create_with_contents("").unwrap();
        }

        let graph = PackageGraphBuilder::new_optional(&root, None)
            .with_contributor(Arc::new(GleamContributor { root: root.clone() }))
            .build()
            .await
            .unwrap();

        let members: HashSet<String> = graph
            .package_task_contexts()
            .map(|context| context.package().as_str().to_string())
            .collect();
        assert!(members.contains("gleam-app"));
        assert!(members.contains("gleam-lib"));

        let app_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from("gleam-app")))
            .unwrap();
        assert!(app_deps.contains(&PackageNode::Workspace(PackageName::from("gleam-lib"))));
        let lib_deps = graph
            .immediate_dependencies(&PackageNode::Workspace(PackageName::from("gleam-lib")))
            .unwrap();
        assert!(!lib_deps.contains(&PackageNode::Workspace(PackageName::from("gleam-app"))));

        let app_ctx = graph
            .package_task_context(&PackageName::from("gleam-app"))
            .unwrap();
        let lib_ctx = graph
            .package_task_context(&PackageName::from("gleam-lib"))
            .unwrap();
        let environment = TaskIOEnvironment::default();
        let io_context = TaskIOContext {
            task_args: None,
            environment: &environment,
        };
        let io = app_ctx
            .task_contract()
            .derived_task_io(&app_ctx, "build", "../..", &[lib_ctx], true, &io_context)
            .expect("custom fourth ecosystem derives build I/O");
        assert!(io.input_globs.contains(&"../../gleam.toml".to_string()));
        assert!(
            io.input_globs
                .contains(&"../../packages/lib/**".to_string())
        );
        assert!(
            io.input_globs
                .contains(&"!../../packages/lib/build".to_string())
        );
        assert_eq!(io.env, vec!["GLEAM_ENV".to_string()]);
        assert_eq!(
            graph
                .task_io_env_vars_by_domain()
                .get(&TaskEnvironmentDomain::new("gleam-task-io")),
            Some(&vec!["GLEAM_ENV"])
        );

        let detector =
            GlobalDepsPackageChangeMapper::new(&graph, std::iter::empty::<&str>()).unwrap();
        let mapper = ChangeMapper::new(&graph, Vec::new(), detector);

        let changed = mapper
            .changed_packages(
                HashSet::from([AnchoredSystemPathBuf::try_from(
                    ["packages", "lib", "src", "lib.gleam"].join(std::path::MAIN_SEPARATOR_STR),
                )
                .unwrap()]),
                LockfileContents::Unchanged,
            )
            .unwrap();
        let PackageChanges::Some(changed_packages) = changed else {
            panic!("expected scoped package changes, got {changed:?}");
        };
        let changed_names: HashSet<&str> = changed_packages
            .keys()
            .map(|package| package.name.as_str())
            .collect();
        assert_eq!(changed_names, HashSet::from(["gleam-lib"]));
        let dependents = graph.ancestors(&PackageNode::Workspace(PackageName::from("gleam-lib")));
        assert!(dependents.contains(&&PackageNode::Workspace(PackageName::from("gleam-app"))));

        let app_only = mapper
            .changed_packages(
                HashSet::from([AnchoredSystemPathBuf::try_from(
                    ["apps", "app", "src", "app.gleam"].join(std::path::MAIN_SEPARATOR_STR),
                )
                .unwrap()]),
                LockfileContents::Unchanged,
            )
            .unwrap();
        let PackageChanges::Some(app_only_packages) = app_only else {
            panic!("expected scoped package changes, got {app_only:?}");
        };
        let app_only_names: HashSet<&str> = app_only_packages
            .keys()
            .map(|package| package.name.as_str())
            .collect();
        assert_eq!(app_only_names, HashSet::from(["gleam-app"]));

        let unchanged = mapper
            .changed_packages(HashSet::new(), LockfileContents::Unchanged)
            .unwrap();
        assert_eq!(
            unchanged,
            PackageChanges::Some(std::collections::HashMap::new())
        );
    }
}
