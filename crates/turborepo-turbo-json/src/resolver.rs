//! Cached resolution of `extends` chains for `turbo.json` configurations.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
};

use miette::{Diagnostic, NamedSource, SourceSpan};
use thiserror::Error;
use turborepo_spanned::Spanned;
use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_task_id::{TaskId, TaskName};

use crate::{
    Error as TurboJsonError, HasConfigBeyondExtends, RawTaskDefinition, TaskConfig, TurboJson,
    Validator,
};

/// Loads `turbo.json` configurations for packages while walking an `extends`
/// chain.
///
/// Returning `Ok(None)` means the package has no `turbo.json`. Loader errors
/// are kept in the caller's error type and returned through [`ChainError`].
pub trait ChainLoader<'a> {
    type Error: std::error::Error + Send + Sync + 'static;

    fn load(&self, package: &PackageName) -> Result<Option<&'a TurboJson>, Self::Error>;
}

/// Errors raised while resolving an `extends` chain.
#[derive(Debug, Error, Diagnostic)]
pub enum ChainError<E>
where
    E: std::error::Error + Send + Sync + 'static,
{
    #[error(transparent)]
    Load(E),
    #[error(transparent)]
    #[diagnostic(transparent)]
    CyclicExtends(Box<CyclicExtends>),
    #[error(transparent)]
    #[diagnostic(transparent)]
    MissingTurboJsonExtends(Box<MissingTurboJsonExtends>),
    #[error("Could not find a root turbo.json.")]
    MissingRootTurboJson,
    #[error(transparent)]
    #[diagnostic(transparent)]
    AmbiguousExtends(Box<AmbiguousExtends>),
    #[error("Invalid turbo.json configuration")]
    Validation {
        #[related]
        errors: Vec<TurboJsonError>,
    },
    #[error(transparent)]
    #[diagnostic(transparent)]
    TaskNotInExtendsChain(Box<TurboJsonError>),
}

#[derive(Debug, Error, Diagnostic)]
#[error("Cannot extend from '{package_name}' without a package 'turbo.json'.")]
pub struct MissingTurboJsonExtends {
    pub package_name: String,
    #[label("Extended from here")]
    pub span: Option<SourceSpan>,
    #[source_code]
    pub text: NamedSource<String>,
}

#[derive(Debug, Error, Diagnostic)]
#[error("Cyclic \"extends\" detected: {}", cycle.join(" -> "))]
pub struct CyclicExtends {
    pub cycle: Vec<String>,
    #[label("Cycle detected here")]
    pub span: Option<SourceSpan>,
    #[source_code]
    pub text: NamedSource<String>,
}

#[derive(Debug, Error, Diagnostic)]
#[error(
    "Package `{workspace}` extends `{selector}`, which matches multiple toolchains. Specify one \
     of: {choices}"
)]
pub struct AmbiguousExtends {
    pub workspace: PackageName,
    pub selector: String,
    pub choices: String,
}

/// Unlike task selectors, an `extends` entry names one configuration. Resolve
/// each hop relative to its declaring workspace, not the original task owner.
pub fn resolve_extends(
    graph: Option<&PackageGraph>,
    workspace: &PackageName,
    selector: &str,
) -> Result<PackageName, AmbiguousExtends> {
    let Some(graph) = graph else {
        return Ok(PackageName::from(selector));
    };
    let matches = graph.resolve_package_selector(selector);
    match matches.as_slice() {
        // Preserve the authored name for the loader's missing-config diagnostic.
        [] => Ok(PackageName::from(selector)),
        [only] => Ok(only.clone()),
        _ => {
            let owner = graph.package_toolchain(workspace);
            matches
                .iter()
                .find(|candidate| graph.package_toolchain(candidate) == owner)
                .cloned()
                .ok_or_else(|| AmbiguousExtends {
                    workspace: workspace.clone(),
                    selector: selector.to_owned(),
                    choices: matches
                        .iter()
                        .map(PackageName::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                })
        }
    }
}

/// How a task name resolves through a package's `turbo.json` chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskLookup {
    Defined,
    Excluded,
    NotFound,
}

impl TaskLookup {
    pub fn is_defined(self) -> bool {
        matches!(self, Self::Defined)
    }

    pub fn is_excluded(self) -> bool {
        matches!(self, Self::Excluded)
    }
}

/// Resolves and caches the ordered `turbo.json` chain for each package.
///
/// The chain holds each configuration once, ordered from the root to the
/// requested package. A cycle is always an error.
pub struct ConfigResolver<'a, 'g, L: ChainLoader<'a>> {
    loader: L,
    validator: Validator,
    package_graph: Option<&'g PackageGraph>,
    chains: RefCell<HashMap<PackageName, Vec<(PackageName, &'a TurboJson)>>>,
}

impl<'a, 'g, L: ChainLoader<'a>> ConfigResolver<'a, 'g, L> {
    pub fn new(loader: L, validator: Validator) -> Self {
        Self {
            loader,
            validator,
            package_graph: None,
            chains: RefCell::new(HashMap::new()),
        }
    }

    pub fn with_package_graph(mut self, graph: &'g PackageGraph) -> Self {
        self.package_graph = Some(graph);
        self
    }

    /// Returns the configuration chain for `package_name`, from the root to
    /// that package.
    pub fn chain(
        &self,
        package_name: &PackageName,
    ) -> Result<Vec<&'a TurboJson>, ChainError<L::Error>> {
        Ok(self
            .chain_with_packages(package_name)?
            .into_iter()
            .map(|(_, turbo_json)| turbo_json)
            .collect())
    }

    fn chain_with_packages(
        &self,
        package_name: &PackageName,
    ) -> Result<Vec<(PackageName, &'a TurboJson)>, ChainError<L::Error>> {
        let cached = self.chains.borrow().get(package_name).cloned();
        if let Some(chain) = cached {
            return Ok(chain);
        }

        let chain = self.build_chain(package_name, true)?;
        self.chains
            .borrow_mut()
            .insert(package_name.clone(), chain.clone());
        Ok(chain)
    }

    /// Reports whether one task resolves in `workspace`'s configuration chain.
    pub fn lookup(
        &self,
        workspace: &PackageName,
        task_name: &TaskName<'_>,
        task_id: &TaskId<'_>,
    ) -> Result<TaskLookup, ChainError<L::Error>> {
        let package = PackageName::from(task_id.package());
        let selectors = self
            .package_graph
            .and_then(|graph| graph.package_selectors(&package));
        let keys = TaskKeys::new(task_id, selectors);
        let check_base = !task_name.is_package_task() || workspace.as_str() == task_id.package();
        for (config_package, config) in self.chain_with_packages(workspace)?.into_iter().rev() {
            let check_base = check_base || matches!(config_package, PackageName::Root);
            if let Some((definition, _)) = keys.matches(config, check_base).next_back() {
                return Ok(if task_is_excluded(definition) {
                    TaskLookup::Excluded
                } else {
                    TaskLookup::Defined
                });
            }
        }
        Ok(TaskLookup::NotFound)
    }

    /// Lists the tasks runnable by `package_name`, applying the exclusions in
    /// its configuration chain. Tasks registered by the caller's toolchain are
    /// included and accepted by `extends: false` validation.
    pub fn task_names(
        &self,
        package_name: &PackageName,
        implicit_tasks: &HashSet<TaskName<'static>>,
    ) -> Result<HashSet<TaskName<'static>>, ChainError<L::Error>> {
        self.task_names_with_validation(package_name, implicit_tasks, true)
    }

    /// Lists tasks without validating the configuration chain for callers
    /// that explicitly skip engine validation.
    pub fn task_names_unvalidated(
        &self,
        package_name: &PackageName,
        implicit_tasks: &HashSet<TaskName<'static>>,
    ) -> Result<HashSet<TaskName<'static>>, ChainError<L::Error>> {
        self.task_names_with_validation(package_name, implicit_tasks, false)
    }

    fn task_names_with_validation(
        &self,
        package_name: &PackageName,
        implicit_tasks: &HashSet<TaskName<'static>>,
        validate: bool,
    ) -> Result<HashSet<TaskName<'static>>, ChainError<L::Error>> {
        let mut tasks: HashSet<TaskName<'static>> = implicit_tasks.clone();
        let mut defined: HashSet<TaskName<'static>> = implicit_tasks.clone();
        for (config_package, config) in self.build_chain(package_name, validate)? {
            let is_requested = &config_package == package_name;
            for (task_name, entry) in config.tasks.iter() {
                let definition = entry.as_inner();
                let extends_false = definition
                    .extends
                    .as_ref()
                    .is_some_and(|extends| !*extends.as_inner());
                if extends_false {
                    if is_requested
                        && !defined.contains(task_name)
                        && !implicit_tasks.contains(task_name)
                    {
                        let Some(extends) = definition.extends.as_ref() else {
                            continue;
                        };
                        let (span, text) = extends.span_and_text("turbo.json");
                        let available: HashSet<_> = defined
                            .iter()
                            .filter(|task| !implicit_tasks.contains(*task))
                            .cloned()
                            .collect();
                        return Err(ChainError::TaskNotInExtendsChain(Box::new(
                            TurboJsonError::TaskNotInExtendsChain {
                                task_name: task_name.to_string(),
                                extends_chain: format_extends_chain(config, &available),
                                span,
                                text,
                            },
                        )));
                    }
                    if task_is_excluded(definition) {
                        tasks.remove(task_name);
                    } else {
                        tasks.insert(task_name.clone());
                        defined.insert(task_name.clone());
                    }
                } else {
                    tasks.insert(task_name.clone());
                    defined.insert(task_name.clone());
                }
            }
        }
        Ok(tasks)
    }

    fn build_chain(
        &self,
        package_name: &PackageName,
        validate: bool,
    ) -> Result<Vec<(PackageName, &'a TurboJson)>, ChainError<L::Error>> {
        let mut configs: HashMap<PackageName, &'a TurboJson> = HashMap::new();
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
        let mut visited = HashSet::new();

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

                return Err(ChainError::CyclicExtends(Box::new(CyclicExtends {
                    cycle,
                    span,
                    text,
                })));
            }

            // Skip if we've already fully processed this package
            if visited.contains(package_name) {
                continue;
            }

            let turbo_json = match self.loader.load(package_name) {
                Ok(turbo_json) => turbo_json,
                Err(err) => return Err(ChainError::Load(err)),
            };
            let Some(turbo_json) = turbo_json else {
                if let Some((span, text)) = read_req.required() {
                    return Err(ChainError::MissingTurboJsonExtends(Box::new(
                        MissingTurboJsonExtends {
                            package_name: read_req.package_name().to_string(),
                            span,
                            text,
                        },
                    )));
                }
                if matches!(package_name, PackageName::Root) {
                    return Err(ChainError::MissingRootTurboJson);
                }
                if configs.is_empty() {
                    // If there is no package turbo.json extend from root by default
                    read_stack.push((ReadReq::Infer(PackageName::Root), path));
                }
                continue;
            };

            if validate {
                let errors = self.validator.validate_turbo_json(package_name, turbo_json);
                if !errors.is_empty() {
                    return Err(ChainError::Validation { errors });
                }
            }
            visited.insert(package_name.clone());

            // Add current package to path for cycle detection
            path.push(package_name.clone());

            let (extends, span) = turbo_json.extends.clone().split();
            let mut children = Vec::with_capacity(extends.len());
            for extend_package in extends {
                children.push(
                    resolve_extends(self.package_graph, package_name, &extend_package)
                        .map_err(|err| ChainError::AmbiguousExtends(Box::new(err)))?,
                );
            }
            for child in children.iter().rev() {
                read_stack.push((
                    ReadReq::Request(span.clone().to(child.clone())),
                    path.clone(),
                ));
            }
            extends_by_package.insert(package_name.clone(), children);
            configs.insert(package_name.clone(), turbo_json);
        }

        fn append_chain<'a>(
            package: &PackageName,
            deferred: &HashSet<PackageName>,
            visited: &mut HashSet<PackageName>,
            configs: &HashMap<PackageName, &'a TurboJson>,
            extends_by_package: &HashMap<PackageName, Vec<PackageName>>,
            chain: &mut Vec<(PackageName, &'a TurboJson)>,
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
            chain.push((package.clone(), turbo_json));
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

/// Configuration keys are independent of which spelling the graph uses for a
/// package's internal ID.
pub struct TaskKeys {
    bare: TaskName<'static>,
    qualified: Option<TaskName<'static>>,
    base: TaskName<'static>,
}

impl TaskKeys {
    pub fn new(task_id: &TaskId<'_>, selectors: Option<(&str, String)>) -> Self {
        let task = task_id.task();
        let bare_package = selectors
            .as_ref()
            .map_or(task_id.package(), |(bare, _)| *bare);
        let bare = TaskName::from(TaskId::new(bare_package, task)).into_owned();
        let qualified = selectors
            .map(|(_, qualified)| TaskName::from(TaskId::new(&qualified, task)).into_owned());
        Self {
            bare,
            qualified,
            base: task_id.as_non_workspace_task_name().into_owned(),
        }
    }

    /// Returns the task definitions this config declares for the task, from
    /// least to most specific, tagged with whether the key is package-scoped.
    ///
    /// An unscoped bare task name is a fallback, not a parent of a
    /// package-scoped key.
    pub fn matches<'b>(
        &self,
        config: &'b TurboJson,
        check_base: bool,
    ) -> impl DoubleEndedIterator<Item = (&'b RawTaskDefinition, bool)> {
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

/// Looks up the definition a single `turbo.json` declares for `task_id`,
/// using the same key order as [`ConfigResolver::lookup`].
pub fn task_definition(
    config: &TurboJson,
    task_id: &TaskId<'_>,
) -> Result<Option<TaskConfig>, TurboJsonError> {
    let keys = TaskKeys::new(task_id, None);
    keys.matches(config, true)
        .next_back()
        .map(|(definition, _)| TaskConfig::from_raw(definition.clone(), &config.future_flags))
        .transpose()
}

/// Reports whether a task definition is a bare `extends: false` exclusion.
pub fn task_is_excluded(definition: &RawTaskDefinition) -> bool {
    definition
        .extends
        .as_ref()
        .is_some_and(|extends| !*extends.as_inner())
        && !definition.has_config_beyond_extends()
}

fn format_extends_chain(
    turbo_json: &TurboJson,
    available_tasks: &HashSet<TaskName<'static>>,
) -> String {
    let mut result = String::new();
    result.push_str("The extends chain includes:\n");

    let extends = turbo_json.extends.as_inner();
    if extends.is_empty() {
        result.push_str("  → // (root)\n");
    } else {
        for extend in extends {
            result.push_str(&format!("  → {}\n", extend));
        }
    }

    result.push_str("\nTasks available from extends chain:\n");
    if available_tasks.is_empty() {
        result.push_str("  (none)\n");
    } else {
        let mut sorted_tasks: Vec<_> = available_tasks.iter().collect();
        sorted_tasks.sort();
        for task in sorted_tasks {
            result.push_str(&format!("  • {}\n", task));
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::HashMap};

    use serde_json::json;

    use super::*;
    use crate::{RawPackageTurboJson, RawRootTurboJson, RawTurboJson};

    fn turbo_json(path: &str, value: serde_json::Value) -> TurboJson {
        let is_package = value.as_object().unwrap().contains_key("extends");
        let json_text = serde_json::to_string(&value).unwrap();
        let raw: RawTurboJson = if is_package {
            RawPackageTurboJson::parse(&json_text, path).unwrap().into()
        } else {
            RawRootTurboJson::parse(&json_text, path)
                .unwrap()
                .try_into()
                .unwrap()
        };
        TurboJson::try_from(raw).unwrap()
    }

    struct TestLoader {
        configs: HashMap<PackageName, TurboJson>,
        loads: RefCell<Vec<PackageName>>,
    }

    impl TestLoader {
        fn new(configs: Vec<(&str, serde_json::Value)>) -> Self {
            let configs = configs
                .into_iter()
                .map(|(name, value)| {
                    let path = if name == "//" {
                        "turbo.json".to_string()
                    } else {
                        format!("packages/{name}/turbo.json")
                    };
                    (PackageName::from(name), turbo_json(&path, value))
                })
                .collect();
            Self {
                configs,
                loads: RefCell::new(Vec::new()),
            }
        }
    }

    impl<'a> ChainLoader<'a> for &'a TestLoader {
        type Error = crate::Error;

        fn load(&self, package: &PackageName) -> Result<Option<&'a TurboJson>, Self::Error> {
            let loader: &'a TestLoader = self;
            loader.loads.borrow_mut().push(package.clone());
            Ok(loader.configs.get(package))
        }
    }

    fn chain_paths(chain: &[&TurboJson]) -> Vec<String> {
        chain
            .iter()
            .map(|config| config.path().unwrap().to_string())
            .collect()
    }

    #[test]
    fn test_chain_inheritance_and_precedence() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {"build": {"cache": true}}})),
            (
                "base1",
                json!({"extends": ["//"], "tasks": {"build": {"cache": true}}}),
            ),
            (
                "base2",
                json!({"extends": ["//"], "tasks": {"build": {"cache": false}}}),
            ),
            (
                "app",
                json!({"extends": ["//", "base1", "base2"], "tasks": {}}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        let chain = resolver
            .chain(&PackageName::from("app"))
            .expect("valid extends chain");
        assert_eq!(
            chain_paths(&chain),
            vec![
                "turbo.json",
                "packages/base1/turbo.json",
                "packages/base2/turbo.json",
                "packages/app/turbo.json",
            ]
        );
    }

    #[test]
    fn test_chain_orders_nested_presets_after_explicit_extends() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {}})),
            (
                "preset-a",
                json!({"extends": ["//", "preset-b"], "tasks": {}}),
            ),
            ("preset-b", json!({"extends": ["//"], "tasks": {}})),
            (
                "app",
                json!({"extends": ["//", "preset-a", "preset-b"], "tasks": {}}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        let chain = resolver
            .chain(&PackageName::from("app"))
            .expect("valid extends chain");
        assert_eq!(
            chain_paths(&chain),
            vec![
                "turbo.json",
                "packages/preset-a/turbo.json",
                "packages/preset-b/turbo.json",
                "packages/app/turbo.json",
            ]
        );
    }

    #[test]
    fn test_chain_caches_resolved_package() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {}})),
            ("app", json!({"extends": ["//"], "tasks": {}})),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        let first = resolver
            .chain(&PackageName::from("app"))
            .expect("valid extends chain");
        let loads_after_first = loader.loads.borrow().len();
        let second = resolver
            .chain(&PackageName::from("app"))
            .expect("cached chain");

        assert_eq!(chain_paths(&first), chain_paths(&second));
        assert_eq!(loader.loads.borrow().len(), loads_after_first);
    }

    #[test]
    fn test_chain_falls_back_to_root_without_package_config() {
        let loader = TestLoader::new(vec![("//", json!({"tasks": {"build": {}}}))]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        let chain = resolver
            .chain(&PackageName::from("app"))
            .expect("root fallback");
        assert_eq!(chain_paths(&chain), vec!["turbo.json"]);
    }

    #[test]
    fn test_chain_rejects_invalid_extends_value() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {}})),
            ("app", json!({"extends": [], "tasks": {}})),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        let err = resolver
            .chain(&PackageName::from("app"))
            .expect_err("empty extends must fail validation");
        match err {
            ChainError::Validation { errors } => {
                assert!(
                    matches!(errors.as_slice(), [TurboJsonError::NoExtends { .. }]),
                    "expected NoExtends diagnostic, got {errors:?}"
                );
            }
            other => panic!("expected validation error, got {other:?}"),
        }
    }

    #[test]
    fn test_chain_reports_missing_extends_target() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {}})),
            (
                "app",
                json!({"extends": ["//", "missing-config"], "tasks": {}}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        let err = resolver
            .chain(&PackageName::from("app"))
            .expect_err("missing extends target must fail");
        match err {
            ChainError::MissingTurboJsonExtends(err) => {
                assert_eq!(err.package_name, "missing-config");
                assert!(
                    err.to_string().contains("missing-config"),
                    "diagnostic should name the missing package: {err}"
                );
                assert!(err.span.is_some(), "diagnostic should point at extends");
            }
            other => panic!("expected missing extends error, got {other:?}"),
        }
    }

    #[test]
    fn test_chain_reports_cycle() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {}})),
            (
                "pkg-a",
                json!({"extends": ["//", "pkg-b"], "tasks": {"task-a": {}}}),
            ),
            (
                "pkg-b",
                json!({"extends": ["//", "pkg-a"], "tasks": {"task-b": {}}}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        let err = resolver
            .chain(&PackageName::from("pkg-a"))
            .expect_err("cycle must fail");
        match err {
            ChainError::CyclicExtends(err) => {
                assert_eq!(err.cycle, vec!["pkg-a", "pkg-b", "pkg-a"]);
                assert!(
                    err.to_string().contains("pkg-a -> pkg-b -> pkg-a"),
                    "diagnostic should show the cycle: {err}"
                );
                assert!(err.span.is_some(), "diagnostic should point at extends");
            }
            other => panic!("expected cycle error, got {other:?}"),
        }
    }

    fn lookup_task<'a, 'g>(
        resolver: &ConfigResolver<'a, 'g, &'a TestLoader>,
        workspace: &str,
        task_id: &str,
    ) -> Result<TaskLookup, ChainError<crate::Error>> {
        let task_name = TaskName::from(task_id).into_owned();
        let task_id = TaskId::try_from(task_id).unwrap();
        resolver.lookup(&PackageName::from(workspace), &task_name, &task_id)
    }

    #[test]
    fn test_lookup_reports_defined_excluded_or_not_found() {
        let loader = TestLoader::new(vec![
            (
                "//",
                json!({"tasks": {"build": {"cache": true}, "lint": {}}}),
            ),
            (
                "app",
                json!({"extends": ["//"], "tasks": {"lint": {"extends": false}}}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        assert_eq!(
            lookup_task(&resolver, "app", "app#build").unwrap(),
            TaskLookup::Defined
        );
        assert_eq!(
            lookup_task(&resolver, "app", "app#lint").unwrap(),
            TaskLookup::Excluded
        );
        assert_eq!(
            lookup_task(&resolver, "app", "app#missing").unwrap(),
            TaskLookup::NotFound
        );
    }

    #[test]
    fn test_lookup_extends_false_with_config_is_defined() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {"build": {"cache": true}}})),
            (
                "app",
                json!({"extends": ["//"], "tasks": {
                    "build": {"extends": false, "cache": false}
                }}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        assert_eq!(
            lookup_task(&resolver, "app", "app#build").unwrap(),
            TaskLookup::Defined
        );
    }

    #[test]
    fn test_lookup_rejects_invalid_extends() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {}})),
            ("app", json!({"extends": [], "tasks": {}})),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        let err = lookup_task(&resolver, "app", "app#build").expect_err("invalid extends");
        assert!(matches!(err, ChainError::Validation { .. }), "got {err:?}");
    }

    #[test]
    fn test_lookup_prefers_package_config_exclusion_over_root_scoped_key() {
        let loader = TestLoader::new(vec![
            (
                "//",
                json!({"tasks": {
                    "build": {"cache": true},
                    "web#build": {"cache": false}
                }}),
            ),
            (
                "web",
                json!({"extends": ["//"], "tasks": {"build": {"extends": false}}}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        assert_eq!(
            lookup_task(&resolver, "web", "web#build").unwrap(),
            TaskLookup::Excluded,
            "the package configuration's exclusion wins over root's web#build key"
        );
        assert_eq!(
            lookup_task(&resolver, "app", "app#build").unwrap(),
            TaskLookup::Defined,
            "another package's bare task name still defines the task"
        );
    }

    #[test]
    fn test_task_definition_uses_shared_key_order_and_reports_invalid_values() {
        let root = turbo_json(
            "turbo.json",
            json!({"tasks": {
                "build": {"cache": true},
                "web#build": {"cache": false}
            }}),
        );

        let web = TaskId::try_from("web#build").unwrap();
        let definition = task_definition(&root, &web)
            .unwrap()
            .expect("package-qualified key resolves");
        assert_eq!(definition.cache.map(|cache| *cache.as_inner()), Some(false));

        let app = TaskId::try_from("app#build").unwrap();
        let definition = task_definition(&root, &app)
            .unwrap()
            .expect("bare task name resolves for any package");
        assert_eq!(definition.cache.map(|cache| *cache.as_inner()), Some(true));

        let missing = TaskId::try_from("app#missing").unwrap();
        assert!(task_definition(&root, &missing).unwrap().is_none());

        let scoped_only = turbo_json(
            "turbo.json",
            json!({"tasks": {"web#build": {"cache": false}}}),
        );
        assert!(
            task_definition(&scoped_only, &app).unwrap().is_none(),
            "a key for another package does not define this task"
        );

        let invalid_command = turbo_json(
            "turbo.json",
            json!({"tasks": {"build": {"command": ["echo", "hi"]}}}),
        );
        let err = task_definition(&invalid_command, &app).expect_err("command requires flag");
        assert!(
            err.to_string()
                .contains("futureFlags.experimentalTaskCommand"),
            "diagnostic: {err}"
        );
    }

    #[test]
    fn test_task_names_and_lookup_use_extends_order_precedence() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {"build": {"cache": true}}})),
            (
                "base-excludes",
                json!({"extends": ["//"], "tasks": {"build": {"extends": false}}}),
            ),
            (
                "base-defines",
                json!({"extends": ["//"], "tasks": {"build": {"cache": false}}}),
            ),
            (
                "app",
                json!({"extends": ["//", "base-excludes", "base-defines"], "tasks": {}}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());

        assert_eq!(
            lookup_task(&resolver, "app", "app#build").unwrap(),
            TaskLookup::Defined,
            "a later extends entry re-defines the task"
        );
        let names = resolver
            .task_names(&PackageName::from("app"), &HashSet::new())
            .unwrap();
        assert!(
            names.contains(&TaskName::from("build")),
            "a later extends entry re-adds the task for listing too"
        );
    }

    #[test]
    fn test_task_names_requires_extends_false_target_in_chain() {
        let loader = TestLoader::new(vec![
            ("//", json!({"tasks": {"build": {}}})),
            (
                "app",
                json!({"extends": ["//"], "tasks": {"missing": {"extends": false}}}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());
        let err = resolver
            .task_names(&PackageName::from("app"), &HashSet::new())
            .expect_err("extends: false on an unknown task must fail");
        let message = err.to_string();
        assert!(
            message.contains("missing"),
            "diagnostic should name the task: {message}"
        );
        match err {
            ChainError::TaskNotInExtendsChain(error) => {
                assert!(
                    matches!(*error, TurboJsonError::TaskNotInExtendsChain { .. }),
                    "unexpected diagnostic: {error:?}"
                );
            }
            other => panic!("expected TaskNotInExtendsChain, got {other:?}"),
        }
    }

    #[test]
    fn test_task_names_inherits_and_excludes_tasks() {
        let loader = TestLoader::new(vec![
            (
                "//",
                json!({"tasks": {"build": {}, "lint": {}, "test": {}}}),
            ),
            (
                "app",
                json!({"extends": ["//"], "tasks": {
                    "lint": {"extends": false},
                    "test": {"extends": false, "cache": false},
                    "local": {}
                }}),
            ),
        ]);
        let resolver = ConfigResolver::new(&loader, Validator::new());
        let names = resolver
            .task_names(&PackageName::from("app"), &HashSet::new())
            .unwrap();

        let mut names: Vec<_> = names.iter().map(ToString::to_string).collect();
        names.sort();
        assert_eq!(names, vec!["build", "local", "test"]);
    }

    #[test]
    fn test_chain_reports_missing_root() {
        let loader = TestLoader::new(vec![]);
        let resolver = ConfigResolver::new(&loader, Validator::new());
        let workspace = PackageName::from("app");

        let err = resolver
            .chain(&workspace)
            .expect_err("missing root must fail");
        assert!(
            matches!(err, ChainError::MissingRootTurboJson),
            "got {err:?}"
        );

        let err = resolver
            .task_names(&workspace, &HashSet::new())
            .expect_err("missing root must fail");
        assert!(
            matches!(err, ChainError::MissingRootTurboJson),
            "got {err:?}"
        );

        let task_name = TaskName::from("build").into_owned();
        let task_id = TaskId::try_from("app#build").unwrap();
        let err = resolver
            .lookup(&workspace, &task_name, &task_id)
            .expect_err("missing root must fail");
        assert!(
            matches!(err, ChainError::MissingRootTurboJson),
            "got {err:?}"
        );
    }

    #[test]
    fn test_chain_reports_missing_root_when_extends_requests_it() {
        let loader = TestLoader::new(vec![("app", json!({"extends": ["//"], "tasks": {}}))]);
        let resolver = ConfigResolver::new(&loader, Validator::new());
        let err = resolver
            .chain(&PackageName::from("app"))
            .expect_err("missing root requested by extends must fail");
        match err {
            ChainError::MissingTurboJsonExtends(err) => assert_eq!(err.package_name, "//"),
            other => panic!("expected MissingTurboJsonExtends, got {other:?}"),
        }
    }
}
