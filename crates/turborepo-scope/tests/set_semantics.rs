#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
#![allow(clippy::disallowed_methods)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    sync::{Arc, Mutex, OnceLock},
};

use proptest::{prelude::*, test_runner::FileFailurePersistence};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_javascript::graph_builder;
use turborepo_repository::{
    change_mapper::PackageInclusionReason,
    discovery::{DiscoveryResponse, WorkspaceData},
    package_graph::{PackageGraph, PackageName},
    package_json::PackageJson,
    package_manager::JsPackageManager,
};
use turborepo_scope::{
    GitChangeDetector, GitRange, ResolutionError, Selection, parse_target_selectors,
    resolve_packages_with_change_detector,
};
use turborepo_spanned::Spanned;
use turborepo_types::{FilterMode, ScopeOpts};

#[derive(Clone, Debug, PartialEq, Eq)]
struct GraphSpec {
    n: usize,
    /// `(dependent, dependency)` package index pairs.
    edges: Vec<(usize, usize)>,
}

impl GraphSpec {
    fn root(&self) -> usize {
        self.n
    }

    fn node_name(&self, node: usize) -> PackageName {
        if node == self.n {
            PackageName::Root
        } else {
            PackageName::from(format!("p{node}"))
        }
    }

    fn dependency_closure(&self, seeds: &[usize]) -> BTreeSet<usize> {
        let mut seen = BTreeSet::new();
        let mut stack = seeds.to_vec();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            for &(dependent, dependency) in &self.edges {
                if dependent == node && !seen.contains(&dependency) {
                    stack.push(dependency);
                }
            }
        }
        seen
    }

    fn dependents_closure(&self, seeds: &[usize]) -> BTreeSet<usize> {
        let mut seen = BTreeSet::new();
        let mut stack = seeds.to_vec();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            for &(dependent, dependency) in &self.edges {
                if dependency == node && !seen.contains(&dependent) {
                    stack.push(dependent);
                }
            }
        }
        seen
    }

    fn transitive_dependencies(&self, node: usize) -> BTreeSet<usize> {
        self.dependency_closure(&[node])
            .into_iter()
            .filter(|candidate| *candidate != node)
            .collect()
    }

    fn transitive_dependents(&self, node: usize) -> BTreeSet<usize> {
        self.dependents_closure(&[node])
            .into_iter()
            .filter(|candidate| *candidate != node)
            .collect()
    }
}

#[derive(Clone, Debug)]
enum Target {
    Exact(usize),
    Root,
    PrefixGlob,
    AllGlob,
    MissingGlob,
}

impl Target {
    fn pattern(&self) -> String {
        match self {
            Self::Exact(index) => format!("p{index}"),
            Self::Root => "//".to_string(),
            Self::PrefixGlob => "p*".to_string(),
            Self::AllGlob => "*".to_string(),
            Self::MissingGlob => "no_match*".to_string(),
        }
    }

    fn matches_root(&self) -> bool {
        matches!(self, Self::Root | Self::AllGlob)
    }

    fn matches(&self, graph: &GraphSpec, node: usize) -> bool {
        match self {
            Self::Exact(index) => node == *index,
            Self::Root => node == graph.root(),
            Self::PrefixGlob => node < graph.n,
            Self::AllGlob => true,
            Self::MissingGlob => false,
        }
    }
}

#[derive(Clone, Debug)]
struct SelectorSpec {
    target: Target,
    dependencies: bool,
    dependents: bool,
    exclude_self: bool,
    exclude: bool,
}

impl SelectorSpec {
    fn pattern(&self) -> String {
        let target = self.target.pattern();
        let body = match (self.dependencies, self.dependents, self.exclude_self) {
            (false, false, _) => target,
            (true, false, false) => format!("{target}..."),
            (true, false, true) => format!("{target}^..."),
            (false, true, false) => format!("...{target}"),
            (false, true, true) => format!("...^{target}"),
            (true, true, false) => format!("...{target}..."),
            (true, true, true) => format!("...^{target}..."),
        };
        if self.exclude {
            format!("!{body}")
        } else {
            body
        }
    }
}

#[derive(Clone, Debug)]
struct Case {
    graph: GraphSpec,
    selectors: Vec<SelectorSpec>,
    affected: Option<Vec<usize>>,
}

fn evaluate_selector(graph: &GraphSpec, selector: &SelectorSpec) -> BTreeSet<usize> {
    let mut selected = BTreeSet::new();
    for node in 0..=graph.root() {
        if !selector.target.matches(graph, node) {
            continue;
        }

        if selector.dependencies {
            selected.extend(graph.transitive_dependencies(node));
        }

        if selector.dependents {
            let dependents = graph.transitive_dependents(node);
            if selector.dependencies && !dependents.is_empty() {
                let seeds: Vec<_> = dependents.iter().copied().collect();
                selected.extend(graph.dependency_closure(&seeds));
            }
            selected.extend(dependents);
        }

        let includes_self = (!selector.dependencies && !selector.dependents)
            || ((selector.dependencies || selector.dependents) && !selector.exclude_self);
        if includes_self {
            selected.insert(node);
        }
    }
    selected
}

fn evaluate_selector_union<'a>(
    graph: &GraphSpec,
    selectors: impl IntoIterator<Item = &'a SelectorSpec>,
) -> BTreeSet<usize> {
    selectors
        .into_iter()
        .flat_map(|selector| evaluate_selector(graph, selector))
        .collect()
}

fn evaluate_filter_graph(graph: &GraphSpec, selectors: &[SelectorSpec]) -> BTreeSet<usize> {
    let include_selectors: Vec<_> = selectors.iter().filter(|s| !s.exclude).collect();
    let exclude_selectors: Vec<_> = selectors.iter().filter(|s| s.exclude).collect();

    let mut included: BTreeSet<usize> = if include_selectors.is_empty() {
        (0..graph.n).collect()
    } else {
        include_selectors
            .into_iter()
            .flat_map(|selector| evaluate_selector(graph, selector))
            .collect()
    };

    let excluded = evaluate_selector_union(graph, exclude_selectors);
    included.retain(|node| !excluded.contains(node));
    included
}

fn expected_resolution(case: &Case) -> (BTreeSet<usize>, FilterMode) {
    let graph = &case.graph;
    let Some(changed) = &case.affected else {
        if case.selectors.is_empty() {
            return ((0..graph.n).collect(), FilterMode::AllPackages);
        }
        let mode = if case.selectors.iter().all(|selector| selector.exclude) {
            FilterMode::ExcludeOnly {
                root_excluded: case
                    .selectors
                    .iter()
                    .any(|selector| selector.target.matches_root()),
            }
        } else {
            FilterMode::ExplicitSelection
        };
        return (evaluate_filter_graph(graph, &case.selectors), mode);
    };

    let mut affected = BTreeSet::new();
    for &node in changed {
        affected.insert(node);
        affected.extend(graph.transitive_dependents(node));
    }

    let include_selectors: Vec<_> = case
        .selectors
        .iter()
        .filter(|s| !s.exclude)
        .cloned()
        .collect();
    let exclude_selectors: Vec<_> = case
        .selectors
        .iter()
        .filter(|s| s.exclude)
        .cloned()
        .collect();

    let mut included: BTreeSet<usize> = if include_selectors.is_empty() {
        affected
    } else {
        let filter_set = evaluate_selector_union(graph, &include_selectors);
        affected
            .into_iter()
            .filter(|node| filter_set.contains(node))
            .collect()
    };

    if !exclude_selectors.is_empty() {
        let excluded = evaluate_selector_union(graph, &exclude_selectors);
        included.retain(|node| !excluded.contains(node));
    }

    (included, FilterMode::ExplicitSelection)
}

struct FixedDetector {
    changed: BTreeSet<PackageName>,
    calls: Arc<Mutex<Vec<GitRange>>>,
}

impl GitChangeDetector for FixedDetector {
    fn changed_packages(
        &self,
        range: &GitRange,
    ) -> Result<HashMap<PackageName, PackageInclusionReason>, ResolutionError> {
        self.calls.lock().unwrap().push(range.clone());
        Ok(self
            .changed
            .iter()
            .cloned()
            .map(|name| {
                (
                    name,
                    PackageInclusionReason::IncludedByFilter {
                        filters: Vec::new(),
                    },
                )
            })
            .collect())
    }
}

async fn build_graph(spec: &GraphSpec, root: &AbsoluteSystemPath) -> PackageGraph {
    let mut workspaces = Vec::with_capacity(spec.n);
    let mut manifests = HashMap::new();
    for index in 0..spec.n {
        let name = format!("p{index}");
        let path = root.join_components(&["packages", &name, "package.json"]);
        workspaces.push(WorkspaceData::new(path.clone(), None).unwrap());
        let mut dependencies = BTreeMap::new();
        for &(dependent, dependency) in &spec.edges {
            if dependent == index {
                dependencies.insert(format!("p{dependency}"), "*".to_string());
            }
        }
        manifests.insert(
            path,
            PackageJson {
                name: Some(Spanned::new(name)),
                dependencies: (!dependencies.is_empty()).then_some(dependencies),
                ..Default::default()
            },
        );
    }

    let response = DiscoveryResponse {
        package_manager: JsPackageManager::npm(),
        workspaces,
    };
    graph_builder(root, PackageJson::default())
        .with_package_discovery(move || {
            let response = response.clone();
            async move { Ok(response) }
        })
        .with_package_json_loader(move |path: &AbsoluteSystemPath| {
            manifests.get(path).cloned().ok_or_else(|| {
                turborepo_repository::package_json::Error::Io {
                    operation: "manifest_loader",
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "missing in-memory manifest",
                    ),
                }
            })
        })
        .without_external_dependencies()
        .build()
        .await
        .unwrap()
}

fn resolve_case(
    root: &AbsoluteSystemPath,
    graph: &PackageGraph,
    patterns: &[String],
    affected: Option<&[usize]>,
    spec: &GraphSpec,
) -> Result<(BTreeSet<PackageName>, FilterMode, usize), String> {
    let selectors = parse_target_selectors(patterns).expect("generated selector parses");
    let opts = ScopeOpts {
        filter_patterns: patterns.to_vec(),
        affected_range: affected.map(|_| (Some("base".to_string()), Some("HEAD".to_string()))),
        ..Default::default()
    };
    let selection = Selection::from_scope_opts(&opts, selectors);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let changed = affected
        .unwrap_or(&[])
        .iter()
        .map(|&node| spec.node_name(node))
        .collect();
    let (selected, mode) = resolve_packages_with_change_detector(
        &selection,
        root,
        graph,
        FixedDetector {
            changed,
            calls: calls.clone(),
        },
    )
    .map_err(|error| error.to_string())?;
    let call_count = calls.lock().unwrap().len();
    Ok((selected.into_keys().collect(), mode, call_count))
}

async fn check_case(root: &AbsoluteSystemPath, case: &Case) -> Result<(), String> {
    let graph = build_graph(&case.graph, root).await;
    let patterns: Vec<String> = case.selectors.iter().map(SelectorSpec::pattern).collect();
    let (actual, mode, calls) = resolve_case(
        root,
        &graph,
        &patterns,
        case.affected.as_deref(),
        &case.graph,
    )
    .map_err(|error| format!("unexpected resolution error: {error}"))?;
    let (expected, expected_mode) = expected_resolution(case);
    let expected: BTreeSet<PackageName> = expected
        .into_iter()
        .map(|node| case.graph.node_name(node))
        .collect();
    if actual != expected || mode != expected_mode {
        return Err(format!(
            "patterns {patterns:?}, affected {:?}\n  expected {expected:?} / {expected_mode:?}\n  \
             actual   {actual:?} / {mode:?}",
            case.affected
        ));
    }
    let expected_calls = usize::from(case.affected.is_some());
    if calls != expected_calls {
        return Err(format!(
            "patterns {patterns:?}: expected {expected_calls} detector calls, got {calls}"
        ));
    }

    if patterns.len() > 1 {
        let reversed: Vec<String> = patterns.iter().rev().cloned().collect();
        let (reversed_actual, reversed_mode, _) = resolve_case(
            root,
            &graph,
            &reversed,
            case.affected.as_deref(),
            &case.graph,
        )
        .map_err(|error| format!("unexpected reversal error: {error}"))?;
        if reversed_actual != actual || reversed_mode != mode {
            return Err(format!(
                "pattern order changed selection: {patterns:?} -> {actual:?}, reversed -> \
                 {reversed_actual:?}"
            ));
        }
    }
    Ok(())
}

fn block_on<F: Future>(future: F) -> F::Output {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        })
        .block_on(future)
}

fn target_strategy(packages: usize) -> impl Strategy<Value = Target> {
    prop_oneof![
        3 => (0..packages).prop_map(Target::Exact),
        1 => Just(Target::Root),
        1 => Just(Target::PrefixGlob),
        1 => Just(Target::AllGlob),
        1 => Just(Target::MissingGlob),
    ]
}

fn selector_strategy(packages: usize) -> impl Strategy<Value = SelectorSpec> {
    (
        target_strategy(packages),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        prop::bool::weighted(1.0 / 3.0),
    )
        .prop_map(
            |(target, dependencies, dependents, exclude_self, exclude)| SelectorSpec {
                target,
                dependencies,
                dependents,
                exclude_self: exclude_self && (dependencies || dependents),
                exclude,
            },
        )
}

fn graph_strategy() -> impl Strategy<Value = GraphSpec> {
    (1usize..=5).prop_flat_map(|n| {
        let candidates: Vec<(usize, usize)> = (0..n)
            .flat_map(|dependent| {
                (0..n)
                    .filter(move |dependency| *dependency != dependent)
                    .map(move |dependency| (dependent, dependency))
            })
            .collect();
        let max_edges = (2 * n).min(candidates.len());
        prop::sample::subsequence(candidates, 0..=max_edges).prop_map(move |mut edges| {
            edges.sort_unstable();
            GraphSpec { n, edges }
        })
    })
}

fn case_strategy() -> impl Strategy<Value = Case> {
    graph_strategy().prop_flat_map(|graph| {
        let packages = graph.n;
        let nodes = (0..=packages).collect::<Vec<_>>();
        (
            Just(graph),
            prop::collection::vec(selector_strategy(packages), 0..=3),
            prop::option::weighted(0.75, prop::sample::subsequence(nodes, 0..=2)),
        )
            .prop_map(|(graph, selectors, affected)| Case {
                graph,
                selectors,
                affected,
            })
    })
}

#[tokio::test]
async fn explicit_filter_sets_and_order_sensitive_exclusions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let graph = GraphSpec {
        n: 6,
        edges: vec![(0, 1), (0, 2), (1, 3), (4, 0)],
    };
    let built = build_graph(&graph, &root).await;

    for (patterns, expected) in [
        (&["p0..."][..], &["p0", "p1", "p2", "p3"][..]),
        (&["p0^..."][..], &["p1", "p2", "p3"][..]),
        (&["...p0"][..], &["p0", "p4"][..]),
        (&["...^p0"][..], &["p4"][..]),
        (&["...p0..."][..], &["p0", "p1", "p2", "p3", "p4"][..]),
        (&["...^p0..."][..], &["p0", "p1", "p2", "p3", "p4"][..]),
        (&["p0...", "!p1"][..], &["p0", "p2", "p3"][..]),
        (&["!p1", "p0..."][..], &["p0", "p2", "p3"][..]),
    ] {
        let patterns: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
        let (selected, mode, _) = resolve_case(&root, &built, &patterns, None, &graph).unwrap();
        assert_eq!(mode, FilterMode::ExplicitSelection, "{patterns:?}");
        assert_eq!(
            selected,
            expected
                .iter()
                .map(|name| PackageName::from(*name))
                .collect(),
            "{patterns:?}"
        );
    }

    for (left, right, expected_left, expected_right) in [
        (vec!["p1", "!p2"], vec!["p2", "!p1"], vec!["p1"], vec!["p2"]),
        (vec!["p1", "!p1"], vec!["!p1", "p1"], vec![], vec![]),
        (vec!["!p3", "p2"], vec!["p2", "!p3"], vec!["p2"], vec!["p2"]),
        (vec!["!p1", "p2"], vec!["p2", "!p1"], vec!["p2"], vec!["p2"]),
        (
            vec!["p0...", "!p1"],
            vec!["!p1", "p0..."],
            vec!["p0", "p2", "p3"],
            vec!["p0", "p2", "p3"],
        ),
    ] {
        let left: Vec<String> = left.into_iter().map(str::to_string).collect();
        let right: Vec<String> = right.into_iter().map(str::to_string).collect();
        let (left_selected, _, _) = resolve_case(&root, &built, &left, None, &graph).unwrap();
        let (right_selected, _, _) = resolve_case(&root, &built, &right, None, &graph).unwrap();
        assert_eq!(
            left_selected,
            expected_left
                .iter()
                .map(|name| PackageName::from(*name))
                .collect(),
            "{left:?}"
        );
        assert_eq!(
            right_selected,
            expected_right
                .iter()
                .map(|name| PackageName::from(*name))
                .collect(),
            "{right:?}"
        );
    }
}

#[tokio::test]
async fn explicit_exclude_only_and_root_cases() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let graph = GraphSpec {
        n: 3,
        edges: vec![(0, 1), (1, 2)],
    };
    let built = build_graph(&graph, &root).await;

    let (selected, mode, calls) =
        resolve_case(&root, &built, &["!p1".to_string()], None, &graph).unwrap();
    assert_eq!(
        mode,
        FilterMode::ExcludeOnly {
            root_excluded: false
        }
    );
    assert_eq!(selected, ["p0", "p2"].map(PackageName::from).into());
    assert_eq!(calls, 0);

    for pattern in ["!//", "!{.}", "!*"] {
        let (selected, mode, calls) =
            resolve_case(&root, &built, &[pattern.to_string()], None, &graph).unwrap();
        assert_eq!(
            mode,
            FilterMode::ExcludeOnly {
                root_excluded: true
            },
            "{pattern}"
        );
        assert_eq!(calls, 0);
        let expected: BTreeSet<PackageName> = if pattern == "!*" {
            BTreeSet::new()
        } else {
            ["p0", "p1", "p2"].map(PackageName::from).into()
        };
        assert_eq!(selected, expected, "{pattern}");
    }

    for (pattern, expected) in [
        ("//", vec![PackageName::Root]),
        ("{.}", vec![PackageName::Root]),
        (
            "*",
            vec![
                PackageName::Root,
                PackageName::from("p0"),
                PackageName::from("p1"),
                PackageName::from("p2"),
            ],
        ),
    ] {
        let (selected, mode, _) =
            resolve_case(&root, &built, &[pattern.to_string()], None, &graph).unwrap();
        assert_eq!(mode, FilterMode::ExplicitSelection, "{pattern}");
        assert_eq!(selected, expected.into_iter().collect(), "{pattern}");
    }

    for patterns in [
        vec!["//", "!//"],
        vec!["!//", "//"],
        vec!["p*", "!//", "!p2"],
    ] {
        let patterns: Vec<String> = patterns.into_iter().map(str::to_string).collect();
        let expected = if patterns.contains(&"p*".to_string()) {
            ["p0", "p1"].map(PackageName::from).into()
        } else {
            BTreeSet::new()
        };
        let (selected, mode, _) = resolve_case(&root, &built, &patterns, None, &graph).unwrap();
        assert_eq!(mode, FilterMode::ExplicitSelection, "{patterns:?}");
        assert_eq!(selected, expected, "{patterns:?}");
    }

    let cycle = GraphSpec {
        n: 2,
        edges: vec![(0, 1), (1, 0)],
    };
    let cycle_graph = build_graph(&cycle, &root).await;
    let (selected, _, _) =
        resolve_case(&root, &cycle_graph, &["p0...".to_string()], None, &cycle).unwrap();
    assert_eq!(selected, ["p0", "p1"].map(PackageName::from).into());
    let (selected, _, _) = resolve_case(
        &root,
        &cycle_graph,
        &["...^p0...".to_string()],
        None,
        &cycle,
    )
    .unwrap();
    assert_eq!(selected, ["p0", "p1"].map(PackageName::from).into());
}

#[tokio::test]
async fn explicit_affected_intersection_and_directions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let graph = GraphSpec {
        n: 6,
        edges: vec![(0, 1), (0, 2), (1, 3), (4, 0)],
    };
    let built = build_graph(&graph, &root).await;
    let affected = [1usize];

    let cases: &[(&[&str], &[&str])] = &[
        (&[], &["p0", "p1", "p4"]),
        (&["p1..."], &["p1"]),
        (&["...p1"], &["p0", "p1", "p4"]),
        (&["p0..."], &["p0", "p1"]),
        (&["!p0"], &["p1", "p4"]),
        (&["!p4..."], &[]),
        (&["p0", "p1"], &["p0", "p1"]),
        (&["!p1", "p1"], &[]),
        (&["p1", "!p1"], &[]),
    ];
    for (patterns, expected) in cases {
        let patterns: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
        let (selected, mode, calls) =
            resolve_case(&root, &built, &patterns, Some(&affected), &graph).unwrap();
        assert_eq!(mode, FilterMode::ExplicitSelection, "{patterns:?}");
        assert_eq!(calls, 1, "{patterns:?}");
        assert_eq!(
            selected,
            expected
                .iter()
                .map(|name| PackageName::from(*name))
                .collect(),
            "{patterns:?}"
        );
    }

    let (selected, mode, calls) =
        resolve_case(&root, &built, &["p*".to_string()], Some(&[5]), &graph).unwrap();
    assert_eq!(mode, FilterMode::ExplicitSelection);
    assert_eq!(calls, 1);
    assert_eq!(selected, BTreeSet::from([PackageName::from("p5")]));

    let (selected, _, _) = resolve_case(
        &root,
        &built,
        &["//".to_string()],
        Some(&[graph.root()]),
        &graph,
    )
    .unwrap();
    assert_eq!(selected, BTreeSet::from([PackageName::Root]));
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn generated_cases_match_independent_set_algebra(case in case_strategy()) {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        if let Err(failure) = block_on(check_case(&root, &case)) {
            prop_assert!(false, "scope set invariant failed\n{failure}\ncase: {case:#?}");
        }
    }
}
