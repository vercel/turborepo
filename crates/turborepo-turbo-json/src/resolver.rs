//! Cached resolution of `extends` chains for `turbo.json` configurations.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
};

use miette::{Diagnostic, NamedSource, SourceSpan};
use thiserror::Error;
use turborepo_errors::Spanned;
use turborepo_repository::package_graph::{PackageGraph, PackageName};

use crate::{Error as TurboJsonError, TurboJson, Validator};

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
    #[error(transparent)]
    #[diagnostic(transparent)]
    AmbiguousExtends(Box<AmbiguousExtends>),
    #[error("Invalid turbo.json configuration")]
    Validation {
        #[related]
        errors: Vec<TurboJsonError>,
    },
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

/// Resolves and caches the ordered `turbo.json` chain for each package.
///
/// The chain holds each configuration once, ordered from the root to the
/// requested package. A cycle is always an error.
pub struct ConfigResolver<'a, 'g, L: ChainLoader<'a>> {
    loader: L,
    validator: Validator,
    package_graph: Option<&'g PackageGraph>,
    chains: RefCell<HashMap<PackageName, Vec<&'a TurboJson>>>,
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
        let cached = self.chains.borrow().get(package_name).cloned();
        if let Some(chain) = cached {
            return Ok(chain);
        }

        let chain = self.build_chain(package_name)?;
        self.chains
            .borrow_mut()
            .insert(package_name.clone(), chain.clone());
        Ok(chain)
    }

    fn build_chain(
        &self,
        package_name: &PackageName,
    ) -> Result<Vec<&'a TurboJson>, ChainError<L::Error>> {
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
                if configs.is_empty() {
                    // If there is no package turbo.json extend from root by default
                    read_stack.push((ReadReq::Infer(PackageName::Root), path));
                }
                continue;
            };

            let errors = self.validator.validate_turbo_json(package_name, turbo_json);
            if !errors.is_empty() {
                return Err(ChainError::Validation { errors });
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
            chain: &mut Vec<&'a TurboJson>,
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
}
