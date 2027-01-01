#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use proptest::{prelude::*, test_runner::Config as ProptestConfig};
use serde_json::{Map as JsonMap, Value as JsonValue, json};

use crate::{
    BerryLockfile, BunLockfile, Lockfile, NpmLockfile, PnpmLockfile, UvPackageKey, VltLockfile,
    Yarn1Lockfile, all_transitive_closures_sorted, cargo_external_closures, cargo_prune_lock,
    diff::ViewTarget, uv_package_keys, uv_prune_lock, view,
};

#[derive(Debug, Clone)]
struct WorkspaceSpec {
    path: String,
    name: String,
    direct_externals: Vec<usize>,
    workspace_deps: Vec<usize>,
}

#[derive(Debug, Clone)]
struct ExternalSpec {
    name: String,
    version: String,
    is_secondary_version: bool,
    deps: Vec<usize>,
}

#[derive(Debug, Clone)]
struct GeneratedGraph {
    workspaces: Vec<WorkspaceSpec>,
    externals: Vec<ExternalSpec>,
    root_externals: Vec<usize>,
    selected: Vec<usize>,
}

#[derive(Debug, Clone)]
struct IndependentExpectation {
    kept_workspaces: BTreeSet<usize>,
    unrelated_workspaces: BTreeSet<usize>,
    per_workspace_externals: BTreeMap<usize, BTreeSet<usize>>,
    root_closure: BTreeSet<usize>,
    total_externals_with_root: BTreeSet<usize>,
    unrelated_externals_with_root: BTreeSet<usize>,
}

const WORKSPACE_TEMPLATES: [(&str, &str); 5] = [
    ("apps/web", "web"),
    ("packages/ui", "@repo/ui"),
    ("packages/utils", "utils"),
    ("apps/docs", "@repo/docs"),
    ("packages/core", "core"),
];

/// Base external slots: indices 0..5 are hoisted primary versions (including
/// scoped packages); indices 5..7 are secondary versions of slots 0 and 1 so
/// multi-version resolution, npm rehoisting, bun dealiasing, and Cargo version
/// disambiguation are exercised in every generated run.
const EXTERNAL_TEMPLATES: [(&str, &str, bool); 7] = [
    ("alpha", "1.0.0", false),
    ("@scope/beta", "1.0.0", false),
    ("gamma", "1.2.0", false),
    ("delta", "2.1.0", false),
    ("@scope/epsilon", "3.0.0", false),
    ("alpha", "2.0.0", true),
    ("@scope/beta", "2.0.0", true),
];

fn arb_generated_graph() -> impl Strategy<Value = GeneratedGraph> {
    (2usize..=5, 3usize..=7).prop_flat_map(|(ws_count, ext_count)| {
        let ws_direct_exts = prop::collection::vec(
            prop::collection::vec(0..ext_count, 0..=3),
            ws_count..=ws_count,
        );
        let ws_internal_deps = prop::collection::vec(
            prop::collection::vec(0..ws_count, 0..=2),
            ws_count..=ws_count,
        );
        let ext_deps = prop::collection::vec(
            prop::collection::vec(0..ext_count, 0..=3),
            ext_count..=ext_count,
        );
        let root_exts = prop::collection::vec(0..ext_count, 0..=2);
        let selected_mask = prop::collection::vec(any::<bool>(), ws_count..=ws_count);

        (
            Just(ws_count),
            Just(ext_count),
            ws_direct_exts,
            ws_internal_deps,
            ext_deps,
            root_exts,
            selected_mask,
        )
            .prop_map(
                |(
                    ws_count,
                    ext_count,
                    ws_direct_exts,
                    ws_internal_deps,
                    ext_deps,
                    root_exts,
                    selected_mask,
                )| {
                    let mut externals: Vec<ExternalSpec> = (0..ext_count)
                        .map(|idx| {
                            let (name, version, is_secondary) = EXTERNAL_TEMPLATES[idx];
                            ExternalSpec {
                                name: name.to_string(),
                                version: version.to_string(),
                                is_secondary_version: is_secondary,
                                deps: Vec::new(),
                            }
                        })
                        .collect();

                    // Hoisted primary externals (indices < 5) may form
                    // arbitrary chains, diamonds, and cycles; secondary
                    // versions only point at primary versions so tree-based
                    // formats (npm, bun) always have a finite nested layout.
                    for (idx, raw_deps) in ext_deps.into_iter().enumerate() {
                        let self_name = externals[idx].name.clone();
                        let mut seen_names = BTreeSet::new();
                        seen_names.insert(self_name);
                        let mut clean = Vec::new();
                        for dep in raw_deps {
                            if dep == idx {
                                continue;
                            }
                            if externals[dep].is_secondary_version {
                                continue;
                            }
                            if seen_names.insert(externals[dep].name.clone()) {
                                clean.push(dep);
                            }
                        }
                        externals[idx].deps = clean;
                    }

                    let mut root_seen = BTreeSet::new();
                    let mut root_externals = Vec::new();
                    for ext in root_exts {
                        // Keep root on primary versions so nested workspace
                        // conflicts remain unambiguous in npm/bun hoisting.
                        if externals[ext].is_secondary_version {
                            continue;
                        }
                        if root_seen.insert(externals[ext].name.clone()) {
                            root_externals.push(ext);
                        }
                    }

                    let mut workspaces = Vec::with_capacity(ws_count);
                    for idx in 0..ws_count {
                        let (path, name) = WORKSPACE_TEMPLATES[idx];
                        let mut seen_ext_names = BTreeSet::new();
                        let mut direct_externals = Vec::new();
                        for ext in &ws_direct_exts[idx] {
                            if seen_ext_names.insert(externals[*ext].name.clone()) {
                                direct_externals.push(*ext);
                            }
                        }

                        let mut seen_ws = BTreeSet::new();
                        let mut workspace_deps = Vec::new();
                        for target in &ws_internal_deps[idx] {
                            if *target != idx && seen_ws.insert(*target) {
                                workspace_deps.push(*target);
                            }
                        }

                        workspaces.push(WorkspaceSpec {
                            path: path.to_string(),
                            name: name.to_string(),
                            direct_externals,
                            workspace_deps,
                        });
                    }

                    let mut selected: Vec<usize> = selected_mask
                        .into_iter()
                        .enumerate()
                        .filter_map(|(idx, keep)| keep.then_some(idx))
                        .collect();
                    if selected.is_empty() {
                        selected.push(0);
                    }

                    GeneratedGraph {
                        workspaces,
                        externals,
                        root_externals,
                        selected,
                    }
                },
            )
    })
}

/// Independent reachability oracle computed purely on `GeneratedGraph` without
/// touching any production lockfile code.
fn compute_independent_expectation(graph: &GeneratedGraph) -> IndependentExpectation {
    let mut kept_workspaces = BTreeSet::new();
    let mut queue = VecDeque::with_capacity(graph.workspaces.len());
    for &ws in &graph.selected {
        if kept_workspaces.insert(ws) {
            queue.push_back(ws);
        }
    }
    while let Some(ws) = queue.pop_front() {
        for &dep in &graph.workspaces[ws].workspace_deps {
            if kept_workspaces.insert(dep) {
                queue.push_back(dep);
            }
        }
    }

    let unrelated_workspaces: BTreeSet<usize> = (0..graph.workspaces.len())
        .filter(|idx| !kept_workspaces.contains(idx))
        .collect();

    let bfs_externals = |seeds: &[usize]| -> BTreeSet<usize> {
        let mut visited = BTreeSet::new();
        let mut q = VecDeque::with_capacity(graph.externals.len());
        for &seed in seeds {
            if visited.insert(seed) {
                q.push_back(seed);
            }
        }
        while let Some(ext) = q.pop_front() {
            for &dep in &graph.externals[ext].deps {
                if visited.insert(dep) {
                    q.push_back(dep);
                }
            }
        }
        visited
    };

    let root_closure = bfs_externals(&graph.root_externals);
    let mut per_workspace_externals = BTreeMap::new();
    let mut total_externals_with_root = root_closure.clone();
    for &ws in &kept_workspaces {
        let closure = bfs_externals(&graph.workspaces[ws].direct_externals);
        total_externals_with_root.extend(&closure);
        per_workspace_externals.insert(ws, closure);
    }

    let unrelated_externals_with_root: BTreeSet<usize> = (0..graph.externals.len())
        .filter(|idx| !total_externals_with_root.contains(idx))
        .collect();

    IndependentExpectation {
        kept_workspaces,
        unrelated_workspaces,
        per_workspace_externals,
        root_closure,
        total_externals_with_root,
        unrelated_externals_with_root,
    }
}

fn name_version_set(
    graph: &GeneratedGraph,
    indices: &BTreeSet<usize>,
) -> BTreeSet<(String, String)> {
    indices
        .iter()
        .map(|&idx| {
            let ext = &graph.externals[idx];
            (ext.name.clone(), ext.version.clone())
        })
        .collect()
}

fn workspace_declarations(
    graph: &GeneratedGraph,
    kept_workspaces: &BTreeSet<usize>,
    include_root: bool,
    spec_for: impl Fn(&ExternalSpec) -> String,
) -> HashMap<String, BTreeMap<String, String>> {
    let mut map = HashMap::new();
    if include_root {
        let root_deps: BTreeMap<String, String> = graph
            .root_externals
            .iter()
            .map(|&idx| {
                let ext = &graph.externals[idx];
                (ext.name.clone(), spec_for(ext))
            })
            .collect();
        map.insert(String::new(), root_deps);
    }
    for &ws in kept_workspaces {
        let deps: BTreeMap<String, String> = graph.workspaces[ws]
            .direct_externals
            .iter()
            .map(|&idx| {
                let ext = &graph.externals[idx];
                (ext.name.clone(), spec_for(ext))
            })
            .collect();
        map.insert(graph.workspaces[ws].path.clone(), deps);
    }
    map
}

fn assert_view_integrity(
    reparsed: &dyn Lockfile,
    expected_importers: &BTreeSet<String>,
    expected_packages: &BTreeSet<(String, String)>,
    label: &str,
) -> Result<(), TestCaseError> {
    let v =
        view(reparsed).map_err(|e| TestCaseError::fail(format!("{label}: view failed: {e}")))?;

    let package_ids: BTreeSet<&str> = v.packages().iter().map(|p| p.id.as_str()).collect();
    let importer_paths: BTreeSet<String> = v.importers().iter().map(|i| i.path.clone()).collect();

    for pkg in v.packages() {
        for dep in &pkg.dependencies {
            match &dep.target {
                ViewTarget::Package(target) => {
                    prop_assert!(
                        package_ids.contains(target.as_str()),
                        "{label}: dangling package edge {} -> {target}",
                        pkg.id
                    );
                }
                ViewTarget::Importer(target) => {
                    prop_assert!(
                        importer_paths.contains(target),
                        "{label}: dangling package->importer edge {} -> {target}",
                        pkg.id
                    );
                }
                ViewTarget::Unresolved(_) => {}
            }
        }
    }

    for imp in v.importers() {
        for dep in &imp.dependencies {
            match &dep.target {
                ViewTarget::Package(target) => {
                    prop_assert!(
                        package_ids.contains(target.as_str()),
                        "{label}: dangling importer edge {} -> {target}",
                        imp.path
                    );
                }
                ViewTarget::Importer(target) => {
                    prop_assert!(
                        importer_paths.contains(target),
                        "{label}: dangling importer->importer edge {} -> {target}",
                        imp.path
                    );
                }
                ViewTarget::Unresolved(_) => {}
            }
        }
    }

    prop_assert_eq!(
        &importer_paths,
        expected_importers,
        "{}: reparsed importers mismatch",
        label
    );

    let actual_packages: BTreeSet<(String, String)> = v
        .packages()
        .iter()
        .map(|p| (p.name.clone(), p.version.clone()))
        .collect();
    prop_assert_eq!(
        &actual_packages,
        expected_packages,
        "{}: reparsed packages mismatch",
        label
    );
    Ok(())
}

/// Shared contract verifier for JS `Lockfile` implementations:
/// 1. Compute external package keys from the parsed lockfile.
/// 2. Prune via `subgraph` + `encode`.
/// 3. Reparse the serialized pruned bytes from scratch.
/// 4. Assert every direct and transitive resolution matches the independent BFS
///    oracle, closures are stable across reparse, and unrelated workspaces /
///    externals are excluded subject to format rules.
#[allow(clippy::too_many_arguments)]
fn verify_js_lockfile_prune<L, F>(
    label: &str,
    graph: &GeneratedGraph,
    expect: &IndependentExpectation,
    original: &L,
    reparse: F,
    spec_for: impl Fn(&ExternalSpec) -> String,
    include_root_in_importers: bool,
    include_kept_workspace_file_packages_in_view: bool,
) -> Result<(L, Vec<u8>), TestCaseError>
where
    L: Lockfile,
    F: Fn(&[u8]) -> Result<L, crate::Error>,
{
    let kept_ws_paths: Vec<String> = expect
        .kept_workspaces
        .iter()
        .map(|&idx| graph.workspaces[idx].path.clone())
        .collect();

    let declarations = workspace_declarations(graph, &expect.kept_workspaces, true, &spec_for);
    let pre_closures = all_transitive_closures_sorted(original, declarations.clone(), false)
        .map_err(|e| TestCaseError::fail(format!("{label}: pre-prune closure failed: {e}")))?;

    let mut package_keys: BTreeSet<String> = BTreeSet::new();
    for closure in pre_closures.values() {
        for pkg in closure {
            package_keys.insert(pkg.key.clone());
        }
    }
    let package_keys: Vec<String> = package_keys.into_iter().collect();

    let pruned = original
        .subgraph(&kept_ws_paths, &package_keys)
        .map_err(|e| TestCaseError::fail(format!("{label}: subgraph failed: {e}")))?;
    let encoded = pruned
        .encode()
        .map_err(|e| TestCaseError::fail(format!("{label}: encode failed: {e}")))?;
    let reparsed = reparse(&encoded).map_err(|e| {
        TestCaseError::fail(format!(
            "{label}: reparse failed: {e}\n--- encoded ---\n{}",
            String::from_utf8_lossy(&encoded)
        ))
    })?;

    for &ext_idx in &graph.root_externals {
        let ext = &graph.externals[ext_idx];
        let spec = spec_for(ext);
        let resolved = reparsed
            .resolve_package("", &ext.name, &spec)
            .map_err(|e| TestCaseError::fail(format!("{label}: root resolve_package failed: {e}")))?
            .ok_or_else(|| {
                TestCaseError::fail(format!(
                    "{label}: root missing direct resolution for {}@{spec}",
                    ext.name
                ))
            })?;
        prop_assert_eq!(
            &resolved.version,
            &ext.version,
            "{}: root direct version mismatch for {}",
            label,
            ext.name
        );
    }

    for &ws_idx in &expect.kept_workspaces {
        let ws = &graph.workspaces[ws_idx];
        for &ext_idx in &ws.direct_externals {
            let ext = &graph.externals[ext_idx];
            let spec = spec_for(ext);
            let resolved = reparsed
                .resolve_package(&ws.path, &ext.name, &spec)
                .map_err(|e| {
                    TestCaseError::fail(format!(
                        "{label}: workspace {} resolve_package failed: {e}",
                        ws.path
                    ))
                })?
                .ok_or_else(|| {
                    TestCaseError::fail(format!(
                        "{label}: workspace {} missing direct resolution for {}@{spec}",
                        ws.path, ext.name
                    ))
                })?;
            prop_assert_eq!(
                &resolved.version,
                &ext.version,
                "{}: workspace {} direct version mismatch for {}",
                label,
                ws.path,
                ext.name
            );
        }
    }

    let post_closures = all_transitive_closures_sorted(&reparsed, declarations, false)
        .map_err(|e| TestCaseError::fail(format!("{label}: post-prune closure failed: {e}")))?;

    let closure_name_versions = |lock: &L, ws_path: &str| -> BTreeSet<(String, String)> {
        let Some(pkgs) = post_closures.get(ws_path) else {
            return BTreeSet::new();
        };
        pkgs.iter()
            .map(|pkg| {
                let ident = lock.human_name(pkg).unwrap_or_else(|| pkg.key.clone());
                let (name, version) = ident.rsplit_once('@').unwrap_or((&ident, &pkg.version));
                (name.to_string(), version.to_string())
            })
            .collect()
    };

    prop_assert_eq!(
        closure_name_versions(&reparsed, ""),
        name_version_set(graph, &expect.root_closure),
        "{}: root transitive closure mismatch",
        label
    );
    for &ws_idx in &expect.kept_workspaces {
        let ws = &graph.workspaces[ws_idx];
        let expected_ws_closure = name_version_set(graph, &expect.per_workspace_externals[&ws_idx]);
        prop_assert_eq!(
            closure_name_versions(&reparsed, &ws.path),
            expected_ws_closure,
            "{}: workspace {} transitive closure mismatch",
            label,
            ws.path
        );
    }

    let mut expected_importers: BTreeSet<String> = BTreeSet::new();
    if include_root_in_importers {
        expected_importers.insert(".".to_string());
        for path in &kept_ws_paths {
            expected_importers.insert(path.clone());
        }
    }
    let mut expected_packages = name_version_set(graph, &expect.total_externals_with_root);
    if include_kept_workspace_file_packages_in_view {
        for &ws_idx in &expect.kept_workspaces {
            expected_packages.insert((graph.workspaces[ws_idx].name.clone(), "0.0.0".to_string()));
        }
    }
    assert_view_integrity(&reparsed, &expected_importers, &expected_packages, label)?;

    Ok((reparsed, encoded))
}

#[derive(Debug, Clone, Copy)]
enum PnpmVersion {
    V54,
    V6,
    V9,
}

fn render_pnpm(graph: &GeneratedGraph, version: PnpmVersion) -> String {
    let header = match version {
        PnpmVersion::V54 => "lockfileVersion: 5.4\n",
        PnpmVersion::V6 => "lockfileVersion: '6.0'\n",
        PnpmVersion::V9 => "lockfileVersion: '9.0'\n",
    };
    let mut out = String::from(header);
    out.push_str("importers:\n");

    let write_importer =
        |out: &mut String, importer_key: &str, ext_deps: &[usize], ws_deps: &[usize]| {
            out.push_str(&format!("  '{importer_key}':\n"));
            if ext_deps.is_empty() && ws_deps.is_empty() {
                return;
            }
            match version {
                PnpmVersion::V54 => {
                    out.push_str("    specifiers:\n");
                    for &ext_idx in ext_deps {
                        let ext = &graph.externals[ext_idx];
                        out.push_str(&format!("      '{}': '^{}'\n", ext.name, ext.version));
                    }
                    for &ws_idx in ws_deps {
                        let dep_ws = &graph.workspaces[ws_idx];
                        out.push_str(&format!("      '{}': 'workspace:*'\n", dep_ws.name));
                    }
                    out.push_str("    dependencies:\n");
                    for &ext_idx in ext_deps {
                        let ext = &graph.externals[ext_idx];
                        out.push_str(&format!("      '{}': {}\n", ext.name, ext.version));
                    }
                    for &ws_idx in ws_deps {
                        let dep_ws = &graph.workspaces[ws_idx];
                        let rel = relative_link_path(importer_key, &dep_ws.path);
                        out.push_str(&format!("      '{}': 'link:{rel}'\n", dep_ws.name));
                    }
                }
                PnpmVersion::V6 | PnpmVersion::V9 => {
                    out.push_str("    dependencies:\n");
                    for &ext_idx in ext_deps {
                        let ext = &graph.externals[ext_idx];
                        out.push_str(&format!(
                            "      '{}':\n        specifier: '^{}'\n        version: {}\n",
                            ext.name, ext.version, ext.version
                        ));
                    }
                    for &ws_idx in ws_deps {
                        let dep_ws = &graph.workspaces[ws_idx];
                        let rel = relative_link_path(importer_key, &dep_ws.path);
                        out.push_str(&format!(
                            "      '{}':\n        specifier: 'workspace:*'\n        version: \
                             'link:{rel}'\n",
                            dep_ws.name
                        ));
                    }
                }
            }
        };

    if graph.root_externals.is_empty() {
        out.push_str("  .: {}\n");
    } else {
        write_importer(&mut out, ".", &graph.root_externals, &[]);
    }

    for ws in &graph.workspaces {
        // Leave workspaces with no dependencies out of the original importers
        // table to exercise pnpm's empty-importer backfill during subgraph.
        if ws.direct_externals.is_empty() && ws.workspace_deps.is_empty() {
            continue;
        }
        write_importer(&mut out, &ws.path, &ws.direct_externals, &ws.workspace_deps);
    }

    out.push_str("packages:\n");
    for ext in &graph.externals {
        let pkg_key = match version {
            PnpmVersion::V54 => format!("/{}/{}", ext.name, ext.version),
            PnpmVersion::V6 => format!("/{}@{}", ext.name, ext.version),
            PnpmVersion::V9 => format!("{}@{}", ext.name, ext.version),
        };
        out.push_str(&format!(
            "  '{pkg_key}':\n    resolution: {{integrity: sha512-{}-{}}}\n",
            ext.name.replace(['@', '/'], "_"),
            ext.version
        ));
        if !matches!(version, PnpmVersion::V9) && !ext.deps.is_empty() {
            out.push_str("    dependencies:\n");
            for &dep_idx in &ext.deps {
                let dep = &graph.externals[dep_idx];
                out.push_str(&format!("      '{}': {}\n", dep.name, dep.version));
            }
        }
    }

    if matches!(version, PnpmVersion::V9) {
        out.push_str("snapshots:\n");
        for ext in &graph.externals {
            let snap_key = format!("{}@{}", ext.name, ext.version);
            if ext.deps.is_empty() {
                out.push_str(&format!("  '{snap_key}': {{}}\n"));
            } else {
                out.push_str(&format!("  '{snap_key}':\n    dependencies:\n"));
                for &dep_idx in &ext.deps {
                    let dep = &graph.externals[dep_idx];
                    out.push_str(&format!("      '{}': {}\n", dep.name, dep.version));
                }
            }
        }
    }

    out
}

fn relative_link_path(from_dir: &str, to_dir: &str) -> String {
    if from_dir == "." || from_dir.is_empty() {
        return to_dir.to_string();
    }
    let depth = from_dir.split('/').count();
    let mut prefix = String::new();
    for _ in 0..depth {
        prefix.push_str("../");
    }
    format!("{prefix}{to_dir}")
}

fn check_pnpm_case(graph: &GeneratedGraph, version: PnpmVersion) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(graph);
    let rendered = render_pnpm(graph, version);
    let original = PnpmLockfile::from_bytes(rendered.as_bytes()).map_err(|e| {
        TestCaseError::fail(format!(
            "pnpm {version:?} initial parse failed: {e}\n{rendered}"
        ))
    })?;

    let (_, encoded) = verify_js_lockfile_prune(
        &format!("pnpm-{version:?}"),
        graph,
        &expect,
        &original,
        PnpmLockfile::from_bytes,
        |ext| format!("^{}", ext.version),
        true,
        false,
    )?;

    let doc: serde_yaml_ng::Value = serde_yaml_ng::from_slice(&encoded)
        .map_err(|e| TestCaseError::fail(format!("pnpm {version:?} raw yaml parse failed: {e}")))?;
    let importers = doc
        .get("importers")
        .and_then(|v| v.as_mapping())
        .ok_or_else(|| TestCaseError::fail("pnpm pruned yaml missing importers mapping"))?;
    for &unrel_ws in &expect.unrelated_workspaces {
        let path = &graph.workspaces[unrel_ws].path;
        prop_assert!(
            !importers.contains_key(serde_yaml_ng::Value::String(path.clone())),
            "pnpm {version:?} leaked unrelated workspace {path}"
        );
    }
    for &kept_ws in &expect.kept_workspaces {
        let path = &graph.workspaces[kept_ws].path;
        prop_assert!(
            importers.contains_key(serde_yaml_ng::Value::String(path.clone())),
            "pnpm {version:?} missing kept workspace {path} (including empty backfill)"
        );
    }
    if let Some(packages) = doc.get("packages").and_then(|v| v.as_mapping()) {
        for &unrel_ext in &expect.unrelated_externals_with_root {
            let ext = &graph.externals[unrel_ext];
            let pkg_key = match version {
                PnpmVersion::V54 => format!("/{}/{}", ext.name, ext.version),
                PnpmVersion::V6 => format!("/{}@{}", ext.name, ext.version),
                PnpmVersion::V9 => format!("{}@{}", ext.name, ext.version),
            };
            prop_assert!(
                !packages.contains_key(serde_yaml_ng::Value::String(pkg_key.clone())),
                "pnpm {version:?} leaked unrelated package {pkg_key}"
            );
        }
    }
    Ok(())
}

fn npm_pkg_entry(graph: &GeneratedGraph, ext: &ExternalSpec) -> JsonMap<String, JsonValue> {
    let mut entry = JsonMap::new();
    entry.insert("version".into(), json!(ext.version));
    entry.insert(
        "resolved".into(),
        json!(format!(
            "https://registry.npmjs.org/{}/-/{}-{}.tgz",
            ext.name,
            ext.name.rsplit('/').next().unwrap_or(&ext.name),
            ext.version
        )),
    );
    entry.insert(
        "integrity".into(),
        json!(format!(
            "sha512-{}-{}",
            ext.name.replace(['@', '/'], "_"),
            ext.version
        )),
    );
    if !ext.deps.is_empty() {
        let mut deps = JsonMap::new();
        for &dep_idx in &ext.deps {
            let dep = &graph.externals[dep_idx];
            deps.insert(dep.name.clone(), json!(format!("^{}", dep.version)));
        }
        entry.insert("dependencies".into(), JsonValue::Object(deps));
    }
    entry
}

fn insert_npm_unshadowed_deps(
    graph: &GeneratedGraph,
    parent_path: &str,
    ext: &ExternalSpec,
    shadowed: &HashMap<&str, &str>,
    packages: &mut JsonMap<String, JsonValue>,
) {
    for &dep_idx in &ext.deps {
        let dep = &graph.externals[dep_idx];
        if let Some(&shadow_ver) = shadowed.get(dep.name.as_str())
            && shadow_ver != dep.version
        {
            let nested_path = format!("{parent_path}/node_modules/{}", dep.name);
            packages.insert(
                nested_path.clone(),
                JsonValue::Object(npm_pkg_entry(graph, dep)),
            );
            // Once `dep` is nested here, it un-shadows `dep.name` for its own
            // subtree, so remove it from `shadowed` (also bounding recursion
            // on cycles).
            let mut next_shadowed = shadowed.clone();
            next_shadowed.remove(dep.name.as_str());
            if !next_shadowed.is_empty() {
                insert_npm_unshadowed_deps(graph, &nested_path, dep, &next_shadowed, packages);
            }
        }
    }
}

fn render_npm(graph: &GeneratedGraph, lockfile_version: u64) -> String {
    let mut packages = JsonMap::new();

    let mut root_deps = JsonMap::new();
    for &ext_idx in &graph.root_externals {
        let ext = &graph.externals[ext_idx];
        root_deps.insert(ext.name.clone(), json!(format!("^{}", ext.version)));
    }
    let mut root_entry = JsonMap::new();
    root_entry.insert("name".into(), json!("repo"));
    root_entry.insert("version".into(), json!("0.0.0"));
    root_entry.insert(
        "workspaces".into(),
        json!(
            graph
                .workspaces
                .iter()
                .map(|w| w.path.clone())
                .collect::<Vec<_>>()
        ),
    );
    if !root_deps.is_empty() {
        root_entry.insert("dependencies".into(), JsonValue::Object(root_deps));
    }
    packages.insert(String::new(), JsonValue::Object(root_entry));

    // Hoisted primary versions at `node_modules/<name>`.
    for ext in &graph.externals {
        if ext.is_secondary_version {
            continue;
        }
        packages.insert(
            format!("node_modules/{}", ext.name),
            JsonValue::Object(npm_pkg_entry(graph, ext)),
        );
    }

    // Workspaces, workspace symlinks, and nested secondary external versions.
    for ws in &graph.workspaces {
        let mut ws_deps = JsonMap::new();
        let mut shadowed: HashMap<&str, &str> = HashMap::new();
        for &ext_idx in &ws.direct_externals {
            let ext = &graph.externals[ext_idx];
            if ext.is_secondary_version {
                shadowed.insert(ext.name.as_str(), ext.version.as_str());
            }
        }
        for &ext_idx in &ws.direct_externals {
            let ext = &graph.externals[ext_idx];
            ws_deps.insert(ext.name.clone(), json!(format!("^{}", ext.version)));
            if ext.is_secondary_version {
                let nested_path = format!("{}/node_modules/{}", ws.path, ext.name);
                packages.insert(
                    nested_path.clone(),
                    JsonValue::Object(npm_pkg_entry(graph, ext)),
                );
                insert_npm_unshadowed_deps(graph, &nested_path, ext, &shadowed, &mut packages);
            }
        }
        for &dep_ws_idx in &ws.workspace_deps {
            let dep_ws = &graph.workspaces[dep_ws_idx];
            ws_deps.insert(dep_ws.name.clone(), json!("*"));
        }

        let mut ws_entry = JsonMap::new();
        ws_entry.insert("name".into(), json!(ws.name));
        ws_entry.insert("version".into(), json!("0.0.0"));
        if !ws_deps.is_empty() {
            ws_entry.insert("dependencies".into(), JsonValue::Object(ws_deps));
        }
        packages.insert(ws.path.clone(), JsonValue::Object(ws_entry));

        packages.insert(
            format!("node_modules/{}", ws.name),
            json!({
                "resolved": ws.path,
                "link": true
            }),
        );
    }

    serde_json::to_string_pretty(&json!({
        "name": "repo",
        "version": "0.0.0",
        "lockfileVersion": lockfile_version,
        "requires": true,
        "packages": packages,
    }))
    .unwrap()
}

fn check_npm_case(graph: &GeneratedGraph, lockfile_version: u64) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(graph);
    let rendered = render_npm(graph, lockfile_version);
    let original = NpmLockfile::load(rendered.as_bytes()).map_err(|e| {
        TestCaseError::fail(format!(
            "npm v{lockfile_version} initial parse failed: {e}\n{rendered}"
        ))
    })?;

    let (_, encoded) = verify_js_lockfile_prune(
        &format!("npm-v{lockfile_version}"),
        graph,
        &expect,
        &original,
        NpmLockfile::load,
        |ext| format!("^{}", ext.version),
        true,
        false,
    )?;

    let doc: JsonValue = serde_json::from_slice(&encoded)
        .map_err(|e| TestCaseError::fail(format!("npm raw json parse failed: {e}")))?;
    let packages = doc["packages"]
        .as_object()
        .ok_or_else(|| TestCaseError::fail("npm pruned json missing packages object"))?;
    for &unrel_ws in &expect.unrelated_workspaces {
        let ws = &graph.workspaces[unrel_ws];
        prop_assert!(
            !packages.contains_key(&ws.path),
            "npm leaked unrelated workspace entry {}",
            ws.path
        );
        prop_assert!(
            !packages.contains_key(&format!("node_modules/{}", ws.name)),
            "npm leaked unrelated workspace link node_modules/{}",
            ws.name
        );
    }
    let expected_versions = name_version_set(graph, &expect.total_externals_with_root);
    for (key, value) in packages {
        if key.is_empty()
            || value.get("link").and_then(JsonValue::as_bool) == Some(true)
            || graph.workspaces.iter().any(|w| w.path == *key)
        {
            continue;
        }
        let pkg_name = key
            .rsplit_once("node_modules/")
            .map(|(_, rest)| rest)
            .unwrap_or(key);
        let version = value
            .get("version")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        prop_assert!(
            expected_versions.contains(&(pkg_name.to_string(), version.to_string())),
            "npm leaked unrelated external entry {key} ({pkg_name}@{version})"
        );
    }
    Ok(())
}

fn render_yarn1(graph: &GeneratedGraph) -> String {
    let mut out = String::from(
        "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n# yarn lockfile v1\n\n",
    );

    for ext in &graph.externals {
        out.push_str(&format!("\"{}@^{}\":\n", ext.name, ext.version));
        out.push_str(&format!("  version \"{}\"\n", ext.version));
        out.push_str(&format!(
            "  resolved \"https://registry.yarnpkg.com/{}/-/{}-{}.tgz\"\n",
            ext.name,
            ext.name.rsplit('/').next().unwrap_or(&ext.name),
            ext.version
        ));
        out.push_str(&format!(
            "  integrity sha512-{}-{}\n",
            ext.name.replace(['@', '/'], "_"),
            ext.version
        ));
        if !ext.deps.is_empty() {
            out.push_str("  dependencies:\n");
            for &dep_idx in &ext.deps {
                let dep = &graph.externals[dep_idx];
                out.push_str(&format!("    \"{}\" \"^{}\"\n", dep.name, dep.version));
            }
        }
        out.push('\n');
    }

    // Add `file:` workspace entries to verify yarn1's workspace `file:`
    // retention and exclusion rules.
    for ws in &graph.workspaces {
        out.push_str(&format!("\"{}@file:{}\":\n", ws.name, ws.path));
        out.push_str("  version \"0.0.0\"\n\n");
    }

    out
}

fn check_yarn1_case(graph: &GeneratedGraph) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(graph);
    let rendered = render_yarn1(graph);
    let original = Yarn1Lockfile::from_bytes(rendered.as_bytes())
        .map_err(|e| TestCaseError::fail(format!("yarn1 initial parse failed: {e}\n{rendered}")))?;

    let (_, encoded) = verify_js_lockfile_prune(
        "yarn1",
        graph,
        &expect,
        &original,
        Yarn1Lockfile::from_bytes,
        |ext| format!("^{}", ext.version),
        false,
        true,
    )?;

    // Independent text check: kept workspace `file:` entries are retained and
    // unrelated workspace `file:` entries + unrelated externals are absent.
    let encoded_str = String::from_utf8(encoded)
        .map_err(|e| TestCaseError::fail(format!("yarn1 encoded output not utf8: {e}")))?;
    for &kept_ws in &expect.kept_workspaces {
        let ws = &graph.workspaces[kept_ws];
        let needle = format!("{}@file:{}", ws.name, ws.path);
        prop_assert!(
            encoded_str.contains(&needle),
            "yarn1 missing kept workspace file entry {needle}"
        );
    }
    for &unrel_ws in &expect.unrelated_workspaces {
        let ws = &graph.workspaces[unrel_ws];
        let needle = format!("@file:{}", ws.path);
        prop_assert!(
            !encoded_str.contains(&needle),
            "yarn1 leaked unrelated workspace file entry {needle}"
        );
    }
    for &unrel_ext in &expect.unrelated_externals_with_root {
        let ext = &graph.externals[unrel_ext];
        let needle = format!("{}@^{}", ext.name, ext.version);
        prop_assert!(
            !encoded_str.contains(&needle),
            "yarn1 leaked unrelated external entry {needle}"
        );
    }
    Ok(())
}

fn render_berry(graph: &GeneratedGraph) -> String {
    let mut out = String::from("__metadata:\n  version: 8\n  cacheKey: 10\n\n");

    out.push_str("\"root@workspace:.\":\n");
    out.push_str("  version: 0.0.0-use.local\n");
    out.push_str("  resolution: \"root@workspace:.\"\n");
    if !graph.root_externals.is_empty() {
        out.push_str("  dependencies:\n");
        for &ext_idx in &graph.root_externals {
            let ext = &graph.externals[ext_idx];
            out.push_str(&format!("    \"{}\": \"npm:^{}\"\n", ext.name, ext.version));
        }
    }
    out.push_str("  languageName: unknown\n");
    out.push_str("  linkType: soft\n\n");

    let referenced_workspaces: BTreeSet<usize> = graph
        .workspaces
        .iter()
        .flat_map(|ws| ws.workspace_deps.iter().copied())
        .collect();

    for (ws_idx, ws) in graph.workspaces.iter().enumerate() {
        if referenced_workspaces.contains(&ws_idx) {
            out.push_str(&format!(
                "\"{}@workspace:*, {}@workspace:{}\":\n",
                ws.name, ws.name, ws.path
            ));
        } else {
            out.push_str(&format!("\"{}@workspace:{}\":\n", ws.name, ws.path));
        }
        out.push_str("  version: 0.0.0-use.local\n");
        out.push_str(&format!(
            "  resolution: \"{}@workspace:{}\"\n",
            ws.name, ws.path
        ));
        if !ws.direct_externals.is_empty() || !ws.workspace_deps.is_empty() {
            out.push_str("  dependencies:\n");
            for &ext_idx in &ws.direct_externals {
                let ext = &graph.externals[ext_idx];
                out.push_str(&format!("    \"{}\": \"npm:^{}\"\n", ext.name, ext.version));
            }
            for &dep_ws_idx in &ws.workspace_deps {
                let dep_ws = &graph.workspaces[dep_ws_idx];
                out.push_str(&format!("    \"{}\": \"workspace:*\"\n", dep_ws.name));
            }
        }
        out.push_str("  languageName: unknown\n");
        out.push_str("  linkType: soft\n\n");
    }

    for ext in &graph.externals {
        out.push_str(&format!("\"{}@npm:^{}\":\n", ext.name, ext.version));
        out.push_str(&format!("  version: {}\n", ext.version));
        out.push_str(&format!(
            "  resolution: \"{}@npm:{}\"\n",
            ext.name, ext.version
        ));
        if !ext.deps.is_empty() {
            out.push_str("  dependencies:\n");
            for &dep_idx in &ext.deps {
                let dep = &graph.externals[dep_idx];
                out.push_str(&format!("    \"{}\": \"npm:^{}\"\n", dep.name, dep.version));
            }
        }
        out.push_str(&format!(
            "  checksum: deadbeef{:04}\n",
            ext.name.len() + ext.version.len()
        ));
        out.push_str("  languageName: node\n");
        out.push_str("  linkType: hard\n\n");
    }

    out
}

fn check_berry_case(graph: &GeneratedGraph) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(graph);
    let rendered = render_berry(graph);
    let original = BerryLockfile::load(rendered.as_bytes(), None)
        .map_err(|e| TestCaseError::fail(format!("berry initial parse failed: {e}\n{rendered}")))?;

    let (_, encoded) = verify_js_lockfile_prune(
        "berry",
        graph,
        &expect,
        &original,
        |bytes| BerryLockfile::load(bytes, None),
        |ext| format!("^{}", ext.version),
        true,
        false,
    )?;

    let encoded_str = String::from_utf8(encoded)
        .map_err(|e| TestCaseError::fail(format!("berry encoded output not utf8: {e}")))?;
    for &unrel_ws in &expect.unrelated_workspaces {
        let ws = &graph.workspaces[unrel_ws];
        let needle = format!("@workspace:{}", ws.path);
        prop_assert!(
            !encoded_str.contains(&needle),
            "berry leaked unrelated workspace {needle}"
        );
    }
    for &unrel_ext in &expect.unrelated_externals_with_root {
        let ext = &graph.externals[unrel_ext];
        let needle = format!("{}@npm:{}", ext.name, ext.version);
        prop_assert!(
            !encoded_str.contains(&needle),
            "berry leaked unrelated external {needle}"
        );
    }
    Ok(())
}

fn bun_pkg_entry(graph: &GeneratedGraph, ext: &ExternalSpec) -> JsonValue {
    let mut meta = JsonMap::new();
    if !ext.deps.is_empty() {
        let mut deps = JsonMap::new();
        for &dep_idx in &ext.deps {
            let dep = &graph.externals[dep_idx];
            deps.insert(dep.name.clone(), json!(format!("^{}", dep.version)));
        }
        meta.insert("dependencies".into(), JsonValue::Object(deps));
    }
    json!([
        format!("{}@{}", ext.name, ext.version),
        "",
        meta,
        format!(
            "sha512-{}-{}",
            ext.name.replace(['@', '/'], "_"),
            ext.version
        )
    ])
}

fn insert_bun_unshadowed_deps(
    graph: &GeneratedGraph,
    parent_key: &str,
    ext: &ExternalSpec,
    shadowed: &BTreeSet<&str>,
    packages: &mut JsonMap<String, JsonValue>,
) {
    if shadowed.is_empty() {
        return;
    }
    for &dep_idx in &ext.deps {
        let dep = &graph.externals[dep_idx];
        if !dep.is_secondary_version && shadowed.contains(dep.name.as_str()) {
            let nested_key = format!("{parent_key}/{}", dep.name);
            packages.insert(nested_key.clone(), bun_pkg_entry(graph, dep));
            let mut next_shadowed = shadowed.clone();
            next_shadowed.remove(dep.name.as_str());
            insert_bun_unshadowed_deps(graph, &nested_key, dep, &next_shadowed, packages);
        }
    }
}

fn render_bun(graph: &GeneratedGraph) -> String {
    let mut workspaces = JsonMap::new();
    let mut root_deps = JsonMap::new();
    for &ext_idx in &graph.root_externals {
        let ext = &graph.externals[ext_idx];
        root_deps.insert(ext.name.clone(), json!(format!("^{}", ext.version)));
    }
    let mut root_ws = JsonMap::new();
    root_ws.insert("name".into(), json!("repo"));
    if !root_deps.is_empty() {
        root_ws.insert("dependencies".into(), JsonValue::Object(root_deps));
    }
    workspaces.insert(String::new(), JsonValue::Object(root_ws));

    let mut packages = JsonMap::new();

    for ext in &graph.externals {
        if ext.is_secondary_version {
            continue;
        }
        packages.insert(ext.name.clone(), bun_pkg_entry(graph, ext));
    }

    for ws in &graph.workspaces {
        let shadowed: BTreeSet<&str> = ws
            .direct_externals
            .iter()
            .map(|&idx| &graph.externals[idx])
            .filter(|ext| ext.is_secondary_version)
            .map(|ext| ext.name.as_str())
            .collect();
        let mut ws_deps = JsonMap::new();
        for &ext_idx in &ws.direct_externals {
            let ext = &graph.externals[ext_idx];
            ws_deps.insert(ext.name.clone(), json!(format!("^{}", ext.version)));
            if ext.is_secondary_version {
                let nested_key = format!("{}/{}", ws.name, ext.name);
                packages.insert(nested_key.clone(), bun_pkg_entry(graph, ext));
                insert_bun_unshadowed_deps(graph, &nested_key, ext, &shadowed, &mut packages);
            }
        }
        for &dep_ws_idx in &ws.workspace_deps {
            let dep_ws = &graph.workspaces[dep_ws_idx];
            ws_deps.insert(dep_ws.name.clone(), json!("workspace:*"));
        }
        let mut ws_obj = JsonMap::new();
        ws_obj.insert("name".into(), json!(ws.name));
        if !ws_deps.is_empty() {
            ws_obj.insert("dependencies".into(), JsonValue::Object(ws_deps));
        }
        workspaces.insert(ws.path.clone(), JsonValue::Object(ws_obj));
    }

    serde_json::to_string_pretty(&json!({
        "lockfileVersion": 1,
        "workspaces": workspaces,
        "trustedDependencies": ["esbuild"],
        "catalog": {
            "shared-cat": "^1.0.0"
        },
        "packages": packages,
    }))
    .unwrap()
}

fn check_bun_case(graph: &GeneratedGraph) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(graph);
    let rendered = render_bun(graph);
    let original = BunLockfile::from_bytes(rendered.as_bytes())
        .map_err(|e| TestCaseError::fail(format!("bun initial parse failed: {e}\n{rendered}")))?;

    let (_, encoded) = verify_js_lockfile_prune(
        "bun",
        graph,
        &expect,
        &original,
        BunLockfile::from_bytes,
        |ext| format!("^{}", ext.version),
        true,
        false,
    )?;

    // Bun writes JSONC with trailing commas; verify via serde_json after
    // stripping trailing commas or parsing via BunLockfile + inspecting
    // raw text for unrelated workspace paths & preserved format metadata.
    let encoded_str = String::from_utf8(encoded)
        .map_err(|e| TestCaseError::fail(format!("bun encoded output not utf8: {e}")))?;
    // Per Bun format rules, trustedDependencies and catalog are preserved.
    prop_assert!(
        encoded_str.contains("\"trustedDependencies\""),
        "bun dropped trustedDependencies"
    );
    prop_assert!(encoded_str.contains("\"catalog\""), "bun dropped catalog");
    for &unrel_ws in &expect.unrelated_workspaces {
        let ws = &graph.workspaces[unrel_ws];
        prop_assert!(
            !encoded_str.contains(&format!("\"{}\":", ws.path)),
            "bun leaked unrelated workspace {}",
            ws.path
        );
    }
    for &unrel_ext in &expect.unrelated_externals_with_root {
        let ext = &graph.externals[unrel_ext];
        prop_assert!(
            !encoded_str.contains(&format!("\"{}@{}\"", ext.name, ext.version)),
            "bun leaked unrelated external {}@{}",
            ext.name,
            ext.version
        );
    }
    Ok(())
}

fn vlt_encode_part(part: &str) -> String {
    part.replace('/', "+")
}

fn vlt_node_id(ext: &ExternalSpec) -> String {
    format!("~npm~{}@{}", vlt_encode_part(&ext.name), ext.version)
}

fn vlt_ws_id(path: &str) -> String {
    format!("workspace~{}", vlt_encode_part(path))
}

fn render_vlt(graph: &GeneratedGraph) -> String {
    let mut nodes = JsonMap::new();
    let mut edges = JsonMap::new();

    for ext in &graph.externals {
        nodes.insert(vlt_node_id(ext), json!([0, ext.name]));
    }

    for &ext_idx in &graph.root_externals {
        let ext = &graph.externals[ext_idx];
        edges.insert(
            format!("file~_d {}", ext.name),
            json!(format!("prod ^{} {}", ext.version, vlt_node_id(ext))),
        );
    }

    for ws in &graph.workspaces {
        let ws_id = vlt_ws_id(&ws.path);
        for &ext_idx in &ws.direct_externals {
            let ext = &graph.externals[ext_idx];
            edges.insert(
                format!("{ws_id} {}", ext.name),
                json!(format!("prod ^{} {}", ext.version, vlt_node_id(ext))),
            );
        }
        for &dep_ws_idx in &ws.workspace_deps {
            let dep_ws = &graph.workspaces[dep_ws_idx];
            edges.insert(
                format!("{ws_id} {}", dep_ws.name),
                json!(format!("prod workspace:* {}", vlt_ws_id(&dep_ws.path))),
            );
        }
    }

    for ext in &graph.externals {
        let from_id = vlt_node_id(ext);
        for &dep_idx in &ext.deps {
            let dep = &graph.externals[dep_idx];
            edges.insert(
                format!("{from_id} {}", dep.name),
                json!(format!("prod ^{} {}", dep.version, vlt_node_id(dep))),
            );
        }
    }

    serde_json::to_string_pretty(&json!({
        "lockfileVersion": 1,
        "options": {},
        "nodes": nodes,
        "edges": edges,
    }))
    .unwrap()
}

fn check_vlt_case(graph: &GeneratedGraph) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(graph);
    let rendered = render_vlt(graph);
    let original = VltLockfile::load(rendered.as_bytes())
        .map_err(|e| TestCaseError::fail(format!("vlt initial parse failed: {e}\n{rendered}")))?;

    // vlt only records importers that have at least one outgoing edge in
    // `edges`, so check importers directly via the raw JSON + view integrity.
    let kept_ws_paths: Vec<String> = expect
        .kept_workspaces
        .iter()
        .map(|&idx| graph.workspaces[idx].path.clone())
        .collect();
    let declarations = workspace_declarations(graph, &expect.kept_workspaces, true, |ext| {
        format!("^{}", ext.version)
    });
    let pre_closures = all_transitive_closures_sorted(&original, declarations.clone(), false)
        .map_err(|e| TestCaseError::fail(format!("vlt pre-prune closure failed: {e}")))?;
    let mut package_keys: BTreeSet<String> = BTreeSet::new();
    for closure in pre_closures.values() {
        for pkg in closure {
            package_keys.insert(pkg.key.clone());
        }
    }
    let package_keys: Vec<String> = package_keys.into_iter().collect();

    let pruned = original
        .subgraph(&kept_ws_paths, &package_keys)
        .map_err(|e| TestCaseError::fail(format!("vlt subgraph failed: {e}")))?;
    let encoded = pruned
        .encode()
        .map_err(|e| TestCaseError::fail(format!("vlt encode failed: {e}")))?;
    let reparsed = VltLockfile::load(&encoded)
        .map_err(|e| TestCaseError::fail(format!("vlt reparse failed: {e}")))?;

    // Verify direct & transitive closures on reparsed lockfile.
    let post_closures = all_transitive_closures_sorted(&reparsed, declarations, false)
        .map_err(|e| TestCaseError::fail(format!("vlt post-prune closure failed: {e}")))?;
    let closure_nv = |ws_path: &str| -> BTreeSet<(String, String)> {
        post_closures
            .get(ws_path)
            .into_iter()
            .flatten()
            .map(|pkg| {
                let human = reparsed
                    .human_name(pkg)
                    .unwrap_or_else(|| format!("{}@{}", pkg.key, pkg.version));
                let (n, v) = human.rsplit_once('@').unwrap_or((&human, &pkg.version));
                (n.to_string(), v.to_string())
            })
            .collect()
    };

    prop_assert_eq!(
        closure_nv(""),
        name_version_set(graph, &expect.root_closure),
        "vlt root closure mismatch"
    );
    for &ws_idx in &expect.kept_workspaces {
        let ws = &graph.workspaces[ws_idx];
        prop_assert_eq!(
            closure_nv(&ws.path),
            name_version_set(graph, &expect.per_workspace_externals[&ws_idx]),
            "vlt workspace {} closure mismatch",
            ws.path
        );
    }

    // Independent JSON verification of nodes and edges.
    let doc: JsonValue = serde_json::from_slice(&encoded)
        .map_err(|e| TestCaseError::fail(format!("vlt raw json parse failed: {e}")))?;
    let nodes = doc["nodes"]
        .as_object()
        .ok_or_else(|| TestCaseError::fail("vlt pruned json missing nodes"))?;
    let edges = doc["edges"]
        .as_object()
        .ok_or_else(|| TestCaseError::fail("vlt pruned json missing edges"))?;

    let expected_node_ids: BTreeSet<String> = expect
        .total_externals_with_root
        .iter()
        .map(|&idx| vlt_node_id(&graph.externals[idx]))
        .collect();
    let actual_node_ids: BTreeSet<String> = nodes.keys().cloned().collect();
    prop_assert_eq!(
        actual_node_ids,
        expected_node_ids,
        "vlt pruned nodes mismatch"
    );

    for &unrel_ws in &expect.unrelated_workspaces {
        let ws_id = vlt_ws_id(&graph.workspaces[unrel_ws].path);
        for (edge_key, edge_val) in edges {
            let val_str = edge_val.as_str().unwrap_or_default();
            prop_assert!(
                !edge_key.starts_with(&format!("{ws_id} "))
                    && !val_str.ends_with(&format!(" {ws_id}")),
                "vlt leaked edge involving unrelated workspace {ws_id}: {edge_key} => {val_str}"
            );
        }
    }

    // View integrity: zero dangling edges and exact package set.
    let v = view(&reparsed).map_err(|e| TestCaseError::fail(format!("vlt view failed: {e}")))?;
    let pkg_ids: BTreeSet<&str> = v.packages().iter().map(|p| p.id.as_str()).collect();
    for pkg in v.packages() {
        for dep in &pkg.dependencies {
            if let ViewTarget::Package(target) = &dep.target {
                prop_assert!(
                    pkg_ids.contains(target.as_str()),
                    "vlt dangling package edge {} -> {target}",
                    pkg.id
                );
            }
        }
    }
    let actual_view_pkgs: BTreeSet<(String, String)> = v
        .packages()
        .iter()
        .map(|p| (p.name.clone(), p.version.clone()))
        .collect();
    prop_assert_eq!(
        actual_view_pkgs,
        name_version_set(graph, &expect.total_externals_with_root),
        "vlt view packages mismatch"
    );

    Ok(())
}

fn cargo_crate_name(raw: &str) -> String {
    raw.trim_start_matches('@').replace('/', "-")
}

fn render_cargo_lock(graph: &GeneratedGraph) -> String {
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for ext in &graph.externals {
        *name_counts.entry(cargo_crate_name(&ext.name)).or_default() += 1;
    }

    let format_dep = |name: &str, version: &str| -> String {
        let cname = cargo_crate_name(name);
        if name_counts.get(&cname).copied().unwrap_or(0) > 1 {
            format!("{cname} {version}")
        } else {
            cname
        }
    };

    let mut out = String::from("version = 4\n\n");

    for ws in &graph.workspaces {
        let cname = cargo_crate_name(&ws.name);
        out.push_str(&format!(
            "[[package]]\nname = \"{cname}\"\nversion = \"0.1.0\"\n"
        ));
        let mut deps: Vec<String> = ws
            .workspace_deps
            .iter()
            .map(|&idx| cargo_crate_name(&graph.workspaces[idx].name))
            .chain(ws.direct_externals.iter().map(|&idx| {
                let ext = &graph.externals[idx];
                format_dep(&ext.name, &ext.version)
            }))
            .collect();
        deps.sort();
        if !deps.is_empty() {
            out.push_str("dependencies = [\n");
            for dep in deps {
                out.push_str(&format!(" \"{dep}\",\n"));
            }
            out.push_str("]\n");
        }
        out.push('\n');
    }

    for ext in &graph.externals {
        let cname = cargo_crate_name(&ext.name);
        out.push_str(&format!(
            "[[package]]\nname = \"{cname}\"\nversion = \"{}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"deadbeef\"\n",
            ext.version
        ));
        if !ext.deps.is_empty() {
            let mut deps: Vec<String> = ext
                .deps
                .iter()
                .map(|&idx| {
                    let dep = &graph.externals[idx];
                    format_dep(&dep.name, &dep.version)
                })
                .collect();
            deps.sort();
            out.push_str("dependencies = [\n");
            for dep in deps {
                out.push_str(&format!(" \"{dep}\",\n"));
            }
            out.push_str("]\n");
        }
        out.push('\n');
    }

    out
}

fn check_cargo_case(graph: &GeneratedGraph) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(graph);
    let rendered = render_cargo_lock(graph);
    let roots: Vec<String> = graph
        .selected
        .iter()
        .map(|&idx| cargo_crate_name(&graph.workspaces[idx].name))
        .collect();

    let pruned = cargo_prune_lock(&rendered, &roots)
        .map_err(|e| TestCaseError::fail(format!("cargo_prune_lock failed: {e}\n{rendered}")))?;

    let mut expected_members: Vec<String> = expect
        .kept_workspaces
        .iter()
        .map(|&idx| cargo_crate_name(&graph.workspaces[idx].name))
        .collect();
    expected_members.sort();
    prop_assert_eq!(&pruned.members, &expected_members, "cargo members mismatch");

    // Cargo.lock has no root importer; external closure is union of kept
    // workspace closures only.
    let mut expected_ext_indices: BTreeSet<usize> = BTreeSet::new();
    for closure in expect.per_workspace_externals.values() {
        expected_ext_indices.extend(closure.iter().copied());
    }

    // Independent TOML reparse: verify exact retained [[package]] set and
    // relative entry order preservation.
    let doc: toml::Value = toml::from_str(&pruned.lockfile)
        .map_err(|e| TestCaseError::fail(format!("cargo pruned toml reparse failed: {e}")))?;
    let packages = doc
        .get("package")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| TestCaseError::fail("cargo pruned toml missing [[package]]"))?;

    let mut expected_order: Vec<(String, String)> = Vec::new();
    for (idx, ws) in graph.workspaces.iter().enumerate() {
        if expect.kept_workspaces.contains(&idx) {
            expected_order.push((cargo_crate_name(&ws.name), "0.1.0".to_string()));
        }
    }
    for (idx, ext) in graph.externals.iter().enumerate() {
        if expected_ext_indices.contains(&idx) {
            expected_order.push((cargo_crate_name(&ext.name), ext.version.clone()));
        }
    }

    let actual_order: Vec<(String, String)> = packages
        .iter()
        .map(|pkg| {
            (
                pkg["name"].as_str().unwrap().to_string(),
                pkg["version"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    prop_assert_eq!(
        actual_order,
        expected_order,
        "cargo pruned [[package]] set or relative order mismatch"
    );

    // Verify per-member external closure on the reparsed pruned Cargo.lock.
    let reparsed_closures = cargo_external_closures(&pruned.lockfile, &pruned.members)
        .map_err(|e| TestCaseError::fail(format!("cargo_external_closures failed: {e}")))?;
    for &ws_idx in &expect.kept_workspaces {
        let cname = cargo_crate_name(&graph.workspaces[ws_idx].name);
        // Workspace transitive closure in Cargo includes externals reachable
        // through transitive workspace dependencies.
        let mut ws_reachable = BTreeSet::new();
        let mut q = VecDeque::from([ws_idx]);
        ws_reachable.insert(ws_idx);
        while let Some(cur) = q.pop_front() {
            for &dep in &graph.workspaces[cur].workspace_deps {
                if ws_reachable.insert(dep) {
                    q.push_back(dep);
                }
            }
        }
        let mut expected_ws_ext: BTreeSet<(String, String)> = BTreeSet::new();
        for w in ws_reachable {
            for &ext_idx in &expect.per_workspace_externals[&w] {
                let ext = &graph.externals[ext_idx];
                expected_ws_ext.insert((cargo_crate_name(&ext.name), ext.version.clone()));
            }
        }
        let actual_ws_ext: BTreeSet<(String, String)> = reparsed_closures[&cname]
            .iter()
            .map(|p| {
                let version = p.version.split(' ').next().unwrap_or(&p.version);
                (p.key.clone(), version.to_string())
            })
            .collect();
        prop_assert_eq!(
            actual_ws_ext,
            expected_ws_ext,
            "cargo reparsed external closure mismatch for {}",
            cname
        );
    }
    Ok(())
}

fn render_uv_lock(graph: &GeneratedGraph) -> String {
    let members: Vec<String> = graph
        .workspaces
        .iter()
        .map(|w| format!("\"{}\"", cargo_crate_name(&w.name)))
        .collect();
    let mut out = format!(
        "version = 1\nrevision = 3\n\n[manifest]\nmembers = [{}]\n\n",
        members.join(", ")
    );

    for ws in &graph.workspaces {
        let cname = cargo_crate_name(&ws.name);
        out.push_str(&format!(
            "[[package]]\nname = \"{cname}\"\nversion = \"0.1.0\"\nsource = {{ editable = \"{}\" \
             }}\n",
            ws.path
        ));
        if !ws.workspace_deps.is_empty() || !ws.direct_externals.is_empty() {
            let deps: Vec<String> = ws
                .workspace_deps
                .iter()
                .map(|&idx| {
                    format!(
                        "{{ name = \"{}\" }}",
                        cargo_crate_name(&graph.workspaces[idx].name)
                    )
                })
                .chain(ws.direct_externals.iter().map(|&idx| {
                    let ext = &graph.externals[idx];
                    format!(
                        "{{ name = \"{}\", version = \"{}\" }}",
                        cargo_crate_name(&ext.name),
                        ext.version
                    )
                }))
                .collect();
            out.push_str(&format!("dependencies = [{}]\n", deps.join(", ")));
        }
        out.push('\n');
    }

    for (idx, ext) in graph.externals.iter().enumerate() {
        let cname = cargo_crate_name(&ext.name);
        // Emit two forks for index 0 to exercise uv's multi-fork retention rule.
        let fork_count = if idx == 0 { 2 } else { 1 };
        for fork in 0..fork_count {
            out.push_str(&format!(
                "[[package]]\nname = \"{cname}\"\nversion = \"{}\"\nsource = {{ registry = \"https://pypi.org/simple\", fork = {fork} }}\n\n",
                ext.version
            ));
        }
    }

    out
}

fn check_uv_case(graph: &GeneratedGraph) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(graph);
    let rendered = render_uv_lock(graph);

    let kept_members: std::collections::HashSet<String> = expect
        .kept_workspaces
        .iter()
        .map(|&idx| cargo_crate_name(&graph.workspaces[idx].name))
        .collect();

    let mut expected_ext_indices: BTreeSet<usize> = BTreeSet::new();
    for closure in expect.per_workspace_externals.values() {
        expected_ext_indices.extend(closure.iter().copied());
    }

    let mut kept_keys: std::collections::HashSet<UvPackageKey> = kept_members
        .iter()
        .map(|name| UvPackageKey {
            name: name.clone(),
            version: Some("0.1.0".to_string()),
        })
        .collect();
    for &idx in &expected_ext_indices {
        let ext = &graph.externals[idx];
        kept_keys.insert(UvPackageKey {
            name: cargo_crate_name(&ext.name),
            version: Some(ext.version.clone()),
        });
    }

    let pruned = uv_prune_lock(&rendered, &kept_keys, &kept_members)
        .map_err(|e| TestCaseError::fail(format!("uv_prune_lock failed: {e}\n{rendered}")))?;

    // Independent TOML reparse: check [manifest].members, exact retained forks,
    // and zero unrelated packages.
    let doc: toml::Value = toml::from_str(&pruned.lockfile)
        .map_err(|e| TestCaseError::fail(format!("uv pruned toml reparse failed: {e}")))?;
    let actual_members: std::collections::HashSet<String> = doc["manifest"]["members"]
        .as_array()
        .ok_or_else(|| TestCaseError::fail("uv pruned toml missing manifest.members"))?
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    prop_assert_eq!(actual_members, kept_members, "uv manifest.members mismatch");

    let reparsed_keys = uv_package_keys(&pruned.lockfile)
        .map_err(|e| TestCaseError::fail(format!("uv_package_keys failed: {e}")))?;
    prop_assert_eq!(
        reparsed_keys,
        kept_keys,
        "uv reparsed package keys mismatch"
    );

    let expected_table_count = expect.kept_workspaces.len()
        + expected_ext_indices
            .iter()
            .map(|&idx| if idx == 0 { 2 } else { 1 })
            .sum::<usize>();
    let actual_table_count = doc["package"]
        .as_array()
        .ok_or_else(|| TestCaseError::fail("uv pruned toml missing [[package]]"))?
        .len();
    prop_assert_eq!(
        actual_table_count,
        expected_table_count,
        "uv fork count mismatch"
    );

    Ok(())
}

const DEFAULT_CASES: u32 = 32;
const EXTENDED_CASES: u32 = 256;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: DEFAULT_CASES,
        ..ProptestConfig::default()
    })]

    #[test]
    fn pnpm_v54_v6_v9_subgraph_preserves_closure_and_excludes_unrelated(
        graph in arb_generated_graph(),
        version_idx in 0usize..3,
    ) {
        let version = match version_idx {
            0 => PnpmVersion::V54,
            1 => PnpmVersion::V6,
            _ => PnpmVersion::V9,
        };
        check_pnpm_case(&graph, version)?;
    }

    #[test]
    fn npm_v2_v3_subgraph_preserves_closure_and_excludes_unrelated(
        graph in arb_generated_graph(),
        lockfile_version in 2u64..=3,
    ) {
        check_npm_case(&graph, lockfile_version)?;
    }

    #[test]
    fn yarn1_subgraph_preserves_closure_and_excludes_unrelated(
        graph in arb_generated_graph(),
    ) {
        check_yarn1_case(&graph)?;
    }

    #[test]
    fn berry_subgraph_preserves_closure_and_excludes_unrelated(
        graph in arb_generated_graph(),
    ) {
        check_berry_case(&graph)?;
    }

    #[test]
    fn bun_subgraph_preserves_closure_and_excludes_unrelated(
        graph in arb_generated_graph(),
    ) {
        check_bun_case(&graph)?;
    }

    #[test]
    fn vlt_subgraph_preserves_closure_and_excludes_unrelated(
        graph in arb_generated_graph(),
    ) {
        check_vlt_case(&graph)?;
    }

    #[test]
    fn cargo_lock_prune_preserves_closure_and_excludes_unrelated(
        graph in arb_generated_graph(),
    ) {
        check_cargo_case(&graph)?;
    }

    #[test]
    fn uv_lock_prune_preserves_closure_and_excludes_unrelated(
        graph in arb_generated_graph(),
    ) {
        check_uv_case(&graph)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: EXTENDED_CASES,
        ..ProptestConfig::default()
    })]

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_pnpm_v54_v6_v9_subgraph_closure(
        graph in arb_generated_graph(),
        version_idx in 0usize..3,
    ) {
        let version = match version_idx {
            0 => PnpmVersion::V54,
            1 => PnpmVersion::V6,
            _ => PnpmVersion::V9,
        };
        check_pnpm_case(&graph, version)?;
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_npm_v2_v3_subgraph_closure(
        graph in arb_generated_graph(),
        lockfile_version in 2u64..=3,
    ) {
        check_npm_case(&graph, lockfile_version)?;
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_yarn1_subgraph_closure(graph in arb_generated_graph()) {
        check_yarn1_case(&graph)?;
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_berry_subgraph_closure(graph in arb_generated_graph()) {
        check_berry_case(&graph)?;
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_bun_subgraph_closure(graph in arb_generated_graph()) {
        check_bun_case(&graph)?;
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_vlt_subgraph_closure(graph in arb_generated_graph()) {
        check_vlt_case(&graph)?;
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_cargo_lock_prune_closure(graph in arb_generated_graph()) {
        check_cargo_case(&graph)?;
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_uv_lock_prune_closure(graph in arb_generated_graph()) {
        check_uv_case(&graph)?;
    }
}
