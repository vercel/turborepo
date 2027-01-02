#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::OnceLock,
};

use proptest::{prelude::*, test_runner::Config as ProptestConfig};
use serde_json::{Map as JsonMap, Value as JsonValue, json};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, RelativeUnixPath};
use turborepo_lockfiles::{
    BunLockfile, Lockfile, NpmLockfile, PnpmLockfile, all_transitive_closures_sorted,
    diff::ViewTarget, view,
};
use turborepo_repository::{
    package_graph::PackageName, package_json::PackageJson, package_manager::JsPackageManager,
    test_support::StaticPackageDiscovery,
};
use turborepo_style::ColorConfig;
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_turbo_json::FutureFlags;

use crate::{DEFAULT_OUTPUT_DIR, Prune, PruneInput, prune};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum InternalEdgeKind {
    Prod,
    Dev,
    Optional,
    RequiredPeer,
    OptionalPeer,
}

#[derive(Debug, Clone)]
struct GeneratedWorkspace {
    path: String,
    name: String,
    internal_edges: BTreeMap<usize, InternalEdgeKind>,
    direct_externals: Vec<usize>,
}

#[derive(Debug, Clone)]
struct GeneratedExternal {
    name: String,
    version: String,
    deps: Vec<usize>,
}

#[derive(Debug, Clone)]
struct GeneratedMonorepo {
    workspaces: Vec<GeneratedWorkspace>,
    root_internal_edges: BTreeMap<usize, InternalEdgeKind>,
    externals: Vec<GeneratedExternal>,
    root_externals: Vec<usize>,
    scope: Vec<usize>,
    production: bool,
    docker: bool,
}

#[derive(Debug, Clone)]
struct IndependentPruneExpectation {
    kept_workspaces: BTreeSet<usize>,
    unrelated_workspaces: BTreeSet<usize>,
    root_externals: BTreeSet<usize>,
    per_workspace_externals: BTreeMap<usize, BTreeSet<usize>>,
    total_externals: BTreeSet<usize>,
}

const WORKSPACE_SLOTS: [(&str, &str); 6] = [
    ("apps/web", "web"),
    ("packages/ui", "@repo/ui"),
    ("packages/utils", "utils"),
    ("apps/docs", "@repo/docs"),
    ("packages/core", "core"),
    ("packages/tooling", "@repo/tooling"),
];

const EXTERNAL_SLOTS: [(&str, &str); 6] = [
    ("alpha", "1.0.0"),
    ("@scope/beta", "1.0.0"),
    ("gamma", "1.2.0"),
    ("delta", "2.1.0"),
    ("@scope/epsilon", "3.0.0"),
    ("zeta", "4.0.0"),
];

fn arb_edge_kind() -> impl Strategy<Value = InternalEdgeKind> {
    prop_oneof![
        Just(InternalEdgeKind::Prod),
        Just(InternalEdgeKind::Dev),
        Just(InternalEdgeKind::Optional),
        Just(InternalEdgeKind::RequiredPeer),
        Just(InternalEdgeKind::OptionalPeer),
    ]
}

fn arb_monorepo(max_workspaces: usize) -> impl Strategy<Value = GeneratedMonorepo> {
    (2usize..=max_workspaces, 3usize..=EXTERNAL_SLOTS.len()).prop_flat_map(
        |(ws_count, ext_count)| {
            let ws_edges = prop::collection::vec(
                prop::collection::vec((0..ws_count, arb_edge_kind()), 0..=3),
                ws_count..=ws_count,
            );
            let root_edges = prop::collection::vec((0..ws_count, arb_edge_kind()), 0..=2);
            let ws_exts = prop::collection::vec(
                prop::collection::vec(0..ext_count, 0..=3),
                ws_count..=ws_count,
            );
            let ext_deps = prop::collection::vec(
                prop::collection::vec(0..ext_count, 0..=2),
                ext_count..=ext_count,
            );
            let root_exts = prop::collection::vec(0..ext_count, 0..=2);
            let scope_mask = prop::collection::vec(any::<bool>(), ws_count..=ws_count);

            (
                Just(ws_count),
                Just(ext_count),
                ws_edges,
                root_edges,
                ws_exts,
                ext_deps,
                root_exts,
                scope_mask,
                any::<bool>(),
                any::<bool>(),
            )
                .prop_map(
                    |(
                        ws_count,
                        ext_count,
                        ws_edges,
                        root_edges,
                        ws_exts,
                        ext_deps,
                        root_exts,
                        scope_mask,
                        production,
                        docker,
                    )| {
                        let mut externals: Vec<GeneratedExternal> = (0..ext_count)
                            .map(|idx| {
                                let (name, version) = EXTERNAL_SLOTS[idx];
                                GeneratedExternal {
                                    name: name.to_string(),
                                    version: version.to_string(),
                                    deps: Vec::new(),
                                }
                            })
                            .collect();

                        for (idx, raw) in ext_deps.into_iter().enumerate() {
                            let mut seen = BTreeSet::new();
                            seen.insert(idx);
                            let mut deps = Vec::new();
                            for target in raw {
                                if seen.insert(target) {
                                    deps.push(target);
                                }
                            }
                            externals[idx].deps = deps;
                        }

                        let mut root_seen = BTreeSet::new();
                        let mut root_externals = Vec::new();
                        for ext in root_exts {
                            if root_seen.insert(ext) {
                                root_externals.push(ext);
                            }
                        }

                        let mut root_internal_edges = BTreeMap::new();
                        for (target, kind) in root_edges {
                            // Avoid peer deps on root to keep root manifest valid
                            // across npm/pnpm, while exercising prod/dev/optional
                            // root workspace dependencies.
                            let kind = match kind {
                                InternalEdgeKind::RequiredPeer | InternalEdgeKind::OptionalPeer => {
                                    InternalEdgeKind::Dev
                                }
                                other => other,
                            };
                            root_internal_edges.entry(target).or_insert(kind);
                        }

                        let mut workspaces = Vec::with_capacity(ws_count);
                        for idx in 0..ws_count {
                            let (path, name) = WORKSPACE_SLOTS[idx];
                            let mut internal_edges = BTreeMap::new();
                            for (target, kind) in &ws_edges[idx] {
                                if *target != idx {
                                    internal_edges.entry(*target).or_insert(*kind);
                                }
                            }
                            let mut ext_seen = BTreeSet::new();
                            let mut direct_externals = Vec::new();
                            for &ext in &ws_exts[idx] {
                                if ext_seen.insert(ext) {
                                    direct_externals.push(ext);
                                }
                            }
                            workspaces.push(GeneratedWorkspace {
                                path: path.to_string(),
                                name: name.to_string(),
                                internal_edges,
                                direct_externals,
                            });
                        }

                        let mut scope: Vec<usize> = scope_mask
                            .into_iter()
                            .enumerate()
                            .filter_map(|(idx, keep)| keep.then_some(idx))
                            .collect();
                        if scope.is_empty() {
                            scope.push(0);
                        }

                        GeneratedMonorepo {
                            workspaces,
                            root_internal_edges,
                            externals,
                            root_externals,
                            scope,
                            production,
                            docker,
                        }
                    },
                )
        },
    )
}

/// Independent reachability oracle over `GeneratedMonorepo`:
/// - Workspace closure starts from `scope` and the repository root, following
///   `dependencies`, `optionalDependencies`, non-optional `peerDependencies`,
///   and (when `!production`) `devDependencies`.
/// - External closure is BFS over external dependencies seeded from root and
///   each kept workspace's direct external dependencies.
fn compute_independent_expectation(repo: &GeneratedMonorepo) -> IndependentPruneExpectation {
    let follows = |kind: InternalEdgeKind| match kind {
        InternalEdgeKind::Prod | InternalEdgeKind::Optional | InternalEdgeKind::RequiredPeer => {
            true
        }
        InternalEdgeKind::Dev => !repo.production,
        InternalEdgeKind::OptionalPeer => false,
    };

    let mut kept_workspaces = BTreeSet::new();
    let mut queue = VecDeque::with_capacity(repo.workspaces.len());

    for &ws in &repo.scope {
        if kept_workspaces.insert(ws) {
            queue.push_back(ws);
        }
    }
    for (&target, &kind) in &repo.root_internal_edges {
        if follows(kind) && kept_workspaces.insert(target) {
            queue.push_back(target);
        }
    }

    while let Some(ws) = queue.pop_front() {
        for (&target, &kind) in &repo.workspaces[ws].internal_edges {
            if follows(kind) && kept_workspaces.insert(target) {
                queue.push_back(target);
            }
        }
    }

    let unrelated_workspaces: BTreeSet<usize> = (0..repo.workspaces.len())
        .filter(|idx| !kept_workspaces.contains(idx))
        .collect();

    let bfs_externals = |seeds: &[usize]| -> BTreeSet<usize> {
        let mut visited = BTreeSet::new();
        let mut q = VecDeque::with_capacity(repo.externals.len());
        for &seed in seeds {
            if visited.insert(seed) {
                q.push_back(seed);
            }
        }
        while let Some(ext) = q.pop_front() {
            for &dep in &repo.externals[ext].deps {
                if visited.insert(dep) {
                    q.push_back(dep);
                }
            }
        }
        visited
    };

    let root_externals = bfs_externals(&repo.root_externals);
    let mut per_workspace_externals = BTreeMap::new();
    let mut total_externals = root_externals.clone();
    for &ws in &kept_workspaces {
        let closure = bfs_externals(&repo.workspaces[ws].direct_externals);
        total_externals.extend(&closure);
        per_workspace_externals.insert(ws, closure);
    }

    IndependentPruneExpectation {
        kept_workspaces,
        unrelated_workspaces,
        root_externals,
        per_workspace_externals,
        total_externals,
    }
}

fn external_name_versions(
    repo: &GeneratedMonorepo,
    indices: &BTreeSet<usize>,
) -> BTreeSet<(String, String)> {
    indices
        .iter()
        .map(|&idx| {
            let ext = &repo.externals[idx];
            (ext.name.clone(), ext.version.clone())
        })
        .collect()
}

fn build_package_json_value(
    name: &str,
    repo: &GeneratedMonorepo,
    internal_edges: &BTreeMap<usize, InternalEdgeKind>,
    direct_externals: &[usize],
    workspace_spec: &str,
    extra_fields: impl FnOnce(&mut JsonMap<String, JsonValue>),
) -> JsonValue {
    let mut obj = JsonMap::new();
    obj.insert("name".into(), json!(name));
    obj.insert("version".into(), json!("0.0.0"));
    extra_fields(&mut obj);

    let mut deps = JsonMap::new();
    let mut dev_deps = JsonMap::new();
    let mut opt_deps = JsonMap::new();
    let mut peer_deps = JsonMap::new();
    let mut peer_meta = JsonMap::new();

    for &ext_idx in direct_externals {
        let ext = &repo.externals[ext_idx];
        deps.insert(ext.name.clone(), json!(format!("^{}", ext.version)));
    }

    for (&target_idx, &kind) in internal_edges {
        let target_name = &repo.workspaces[target_idx].name;
        match kind {
            InternalEdgeKind::Prod => {
                deps.insert(target_name.clone(), json!(workspace_spec));
            }
            InternalEdgeKind::Dev => {
                dev_deps.insert(target_name.clone(), json!(workspace_spec));
            }
            InternalEdgeKind::Optional => {
                opt_deps.insert(target_name.clone(), json!(workspace_spec));
            }
            InternalEdgeKind::RequiredPeer => {
                peer_deps.insert(target_name.clone(), json!("*"));
            }
            InternalEdgeKind::OptionalPeer => {
                peer_deps.insert(target_name.clone(), json!("*"));
                peer_meta.insert(target_name.clone(), json!({ "optional": true }));
            }
        }
    }

    if !deps.is_empty() {
        obj.insert("dependencies".into(), JsonValue::Object(deps));
    }
    if !dev_deps.is_empty() {
        obj.insert("devDependencies".into(), JsonValue::Object(dev_deps));
    }
    if !opt_deps.is_empty() {
        obj.insert("optionalDependencies".into(), JsonValue::Object(opt_deps));
    }
    if !peer_deps.is_empty() {
        obj.insert("peerDependencies".into(), JsonValue::Object(peer_deps));
    }
    if !peer_meta.is_empty() {
        obj.insert("peerDependenciesMeta".into(), JsonValue::Object(peer_meta));
    }

    JsonValue::Object(obj)
}

fn join_rel(base: &AbsoluteSystemPath, rel: &str) -> AbsoluteSystemPathBuf {
    base.join_unix_path(RelativeUnixPath::new(rel).unwrap())
}

fn check_in_memory_workspace_closure(
    rt: &tokio::runtime::Runtime,
    repo: &GeneratedMonorepo,
) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(repo);
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();

    let root_pkg_val = build_package_json_value(
        "repo",
        repo,
        &repo.root_internal_edges,
        &[],
        "workspace:*",
        |obj| {
            obj.insert("packageManager".into(), json!("npm@10.5.0"));
        },
    );
    let root_pkg = PackageJson::from_value(root_pkg_val).unwrap();

    let mut package_jsons = HashMap::new();
    for ws in &repo.workspaces {
        let ws_val = build_package_json_value(
            &ws.name,
            repo,
            &ws.internal_edges,
            &[],
            "workspace:*",
            |_| {},
        );
        let pkg_path = join_rel(&root, &ws.path).join_component("package.json");
        package_jsons.insert(pkg_path, PackageJson::from_value(ws_val).unwrap());
    }

    let package_graph = rt
        .block_on(
            turborepo_javascript::graph_builder(&root, root_pkg)
                .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
                .with_package_jsons(Some(package_jsons))
                .build(),
        )
        .map_err(|e| TestCaseError::fail(format!("package graph build failed: {e}")))?;

    let scope: Vec<PackageName> = repo
        .scope
        .iter()
        .map(|&idx| PackageName::from(repo.workspaces[idx].name.as_str()))
        .collect();
    let out_directory = root.join_component("out");
    let prune = Prune {
        package_graph,
        root: root.clone(),
        out_directory: out_directory.clone(),
        full_directory: out_directory,
        docker: false,
        production: repo.production,
        scope,
        use_gitignore: false,
        root_config: None,
        copy_plan: OnceLock::new(),
    };

    let actual: BTreeSet<PackageName> = prune
        .internal_dependencies(&[])
        .map_err(|e| TestCaseError::fail(format!("internal_dependencies failed: {e}")))?
        .into_iter()
        .collect();

    let mut expected: BTreeSet<PackageName> = BTreeSet::new();
    expected.insert(PackageName::Root);
    for &idx in &expect.kept_workspaces {
        expected.insert(PackageName::from(repo.workspaces[idx].name.as_str()));
    }

    prop_assert_eq!(actual, expected, "workspace closure mismatch");
    Ok(())
}

fn render_pnpm_v9_lockfile(repo: &GeneratedMonorepo) -> String {
    let mut out = String::from("lockfileVersion: '9.0'\n\nimporters:\n");

    let write_section = |out: &mut String,
                         section: &str,
                         exts: &[usize],
                         ws_targets: &[(usize, bool)],
                         from_root: bool| {
        if exts.is_empty() && ws_targets.is_empty() {
            return;
        }
        out.push_str(&format!("    {section}:\n"));
        for &ext_idx in exts {
            let ext = &repo.externals[ext_idx];
            out.push_str(&format!(
                "      '{}':\n        specifier: ^{}\n        version: {}\n",
                ext.name, ext.version, ext.version
            ));
        }
        for &(target_idx, _is_peer) in ws_targets {
            let target = &repo.workspaces[target_idx];
            let rel = if from_root {
                target.path.clone()
            } else {
                format!("../../{}", target.path)
            };
            out.push_str(&format!(
                "      '{}':\n        specifier: workspace:*\n        version: link:{rel}\n",
                target.name
            ));
        }
    };

    let collect_edges = |edges: &BTreeMap<usize, InternalEdgeKind>| {
        let mut prod = Vec::new();
        let mut dev = Vec::new();
        let mut opt = Vec::new();
        for (&target, &kind) in edges {
            match kind {
                InternalEdgeKind::Prod => prod.push((target, false)),
                InternalEdgeKind::Dev => dev.push((target, false)),
                InternalEdgeKind::Optional => opt.push((target, false)),
                InternalEdgeKind::RequiredPeer | InternalEdgeKind::OptionalPeer => {}
            }
        }
        (prod, dev, opt)
    };

    let (root_prod, root_dev, root_opt) = collect_edges(&repo.root_internal_edges);
    if repo.root_externals.is_empty()
        && root_prod.is_empty()
        && root_dev.is_empty()
        && root_opt.is_empty()
    {
        out.push_str("  .: {}\n");
    } else {
        out.push_str("  .:\n");
        write_section(
            &mut out,
            "dependencies",
            &repo.root_externals,
            &root_prod,
            true,
        );
        write_section(&mut out, "devDependencies", &[], &root_dev, true);
        write_section(&mut out, "optionalDependencies", &[], &root_opt, true);
    }

    for ws in &repo.workspaces {
        let (ws_prod, ws_dev, ws_opt) = collect_edges(&ws.internal_edges);
        if ws.direct_externals.is_empty()
            && ws_prod.is_empty()
            && ws_dev.is_empty()
            && ws_opt.is_empty()
        {
            out.push_str(&format!("  {}: {{}}\n", ws.path));
        } else {
            out.push_str(&format!("  {}:\n", ws.path));
            write_section(
                &mut out,
                "dependencies",
                &ws.direct_externals,
                &ws_prod,
                false,
            );
            write_section(&mut out, "devDependencies", &[], &ws_dev, false);
            write_section(&mut out, "optionalDependencies", &[], &ws_opt, false);
        }
    }

    out.push_str("\npackages:\n");
    for ext in &repo.externals {
        out.push_str(&format!(
            "  '{}@{}':\n    resolution: {{integrity: sha512-{}-{}}}\n",
            ext.name,
            ext.version,
            ext.name.replace(['@', '/'], "_"),
            ext.version
        ));
    }

    out.push_str("\nsnapshots:\n");
    for ext in &repo.externals {
        if ext.deps.is_empty() {
            out.push_str(&format!("  '{}@{}': {{}}\n", ext.name, ext.version));
        } else {
            out.push_str(&format!(
                "  '{}@{}':\n    dependencies:\n",
                ext.name, ext.version
            ));
            for &dep_idx in &ext.deps {
                let dep = &repo.externals[dep_idx];
                out.push_str(&format!("      '{}': {}\n", dep.name, dep.version));
            }
        }
    }

    out
}

fn render_npm_v3_lockfile(repo: &GeneratedMonorepo) -> String {
    let mut packages = JsonMap::new();

    let root_pkg_val = build_package_json_value(
        "repo",
        repo,
        &repo.root_internal_edges,
        &repo.root_externals,
        "*",
        |obj| {
            obj.insert(
                "workspaces".into(),
                json!(
                    repo.workspaces
                        .iter()
                        .map(|w| w.path.clone())
                        .collect::<Vec<_>>()
                ),
            );
        },
    );
    packages.insert(String::new(), root_pkg_val);

    for ext in &repo.externals {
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
                let dep = &repo.externals[dep_idx];
                deps.insert(dep.name.clone(), json!(format!("^{}", dep.version)));
            }
            entry.insert("dependencies".into(), JsonValue::Object(deps));
        }
        packages.insert(
            format!("node_modules/{}", ext.name),
            JsonValue::Object(entry),
        );
    }

    for ws in &repo.workspaces {
        let ws_val = build_package_json_value(
            &ws.name,
            repo,
            &ws.internal_edges,
            &ws.direct_externals,
            "*",
            |_| {},
        );
        packages.insert(ws.path.clone(), ws_val);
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
        "lockfileVersion": 3,
        "requires": true,
        "packages": packages,
    }))
    .unwrap()
}

fn build_workspace_declarations(
    repo: &GeneratedMonorepo,
    kept_workspaces: &BTreeSet<usize>,
) -> HashMap<String, BTreeMap<String, String>> {
    let mut map = HashMap::new();
    let mut root_deps = BTreeMap::new();
    for &ext_idx in &repo.root_externals {
        let ext = &repo.externals[ext_idx];
        root_deps.insert(ext.name.clone(), format!("^{}", ext.version));
    }
    map.insert(String::new(), root_deps);

    for &ws_idx in kept_workspaces {
        let ws = &repo.workspaces[ws_idx];
        let mut ws_deps = BTreeMap::new();
        for &ext_idx in &ws.direct_externals {
            let ext = &repo.externals[ext_idx];
            ws_deps.insert(ext.name.clone(), format!("^{}", ext.version));
        }
        map.insert(ws.path.clone(), ws_deps);
    }
    map
}

fn assert_materialized_workspace_layout(
    repo: &GeneratedMonorepo,
    expect: &IndependentPruneExpectation,
    out_dir: &AbsoluteSystemPathBuf,
    label: &str,
) -> Result<(), TestCaseError> {
    let full_dir = if repo.docker {
        out_dir.join_component("full")
    } else {
        out_dir.clone()
    };

    prop_assert!(
        full_dir.join_component("package.json").exists(),
        "{}: missing pruned root package.json",
        label
    );

    for &kept_idx in &expect.kept_workspaces {
        let ws = &repo.workspaces[kept_idx];
        let full_ws = join_rel(&full_dir, &ws.path);
        prop_assert!(
            full_ws.join_component("package.json").exists(),
            "{}: missing kept workspace package.json for {}",
            label,
            ws.path
        );
        prop_assert!(
            full_ws.join_component("index.js").exists(),
            "{}: missing kept workspace source file for {}",
            label,
            ws.path
        );
        if repo.docker {
            let json_ws = join_rel(&out_dir.join_component("json"), &ws.path);
            prop_assert!(
                json_ws.join_component("package.json").exists(),
                "{}: docker json missing kept workspace package.json for {}",
                label,
                ws.path
            );
            prop_assert!(
                !json_ws.join_component("index.js").exists(),
                "{}: docker json unexpectedly copied source file for {}",
                label,
                ws.path
            );
        }
    }

    for &unrel_idx in &expect.unrelated_workspaces {
        let ws = &repo.workspaces[unrel_idx];
        let full_ws = join_rel(&full_dir, &ws.path);
        prop_assert!(
            !full_ws.exists(),
            "{}: unrelated workspace {} leaked into output",
            label,
            ws.path
        );
        if repo.docker {
            let json_ws = join_rel(&out_dir.join_component("json"), &ws.path);
            prop_assert!(
                !json_ws.exists(),
                "{}: unrelated workspace {} leaked into docker json",
                label,
                ws.path
            );
        }
    }

    Ok(())
}

fn assert_reparsed_lockfile_closure<L: Lockfile>(
    reparsed: &L,
    repo: &GeneratedMonorepo,
    expect: &IndependentPruneExpectation,
    allow_pruned_dev_importer_links: bool,
    label: &str,
) -> Result<(), TestCaseError> {
    for &ext_idx in &repo.root_externals {
        let ext = &repo.externals[ext_idx];
        let spec = format!("^{}", ext.version);
        let resolved = reparsed
            .resolve_package("", &ext.name, &spec)
            .map_err(|e| TestCaseError::fail(format!("{label}: root resolve failed: {e}")))?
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
        let ws = &repo.workspaces[ws_idx];
        for &ext_idx in &ws.direct_externals {
            let ext = &repo.externals[ext_idx];
            let spec = format!("^{}", ext.version);
            let resolved = reparsed
                .resolve_package(&ws.path, &ext.name, &spec)
                .map_err(|e| {
                    TestCaseError::fail(format!(
                        "{label}: workspace {} resolve failed: {e}",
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

    let declarations = build_workspace_declarations(repo, &expect.kept_workspaces);
    let post_closures = all_transitive_closures_sorted(reparsed, declarations, false)
        .map_err(|e| TestCaseError::fail(format!("{label}: post-prune closure failed: {e}")))?;

    let closure_name_versions = |ws_path: &str| -> BTreeSet<(String, String)> {
        let Some(pkgs) = post_closures.get(ws_path) else {
            return BTreeSet::new();
        };
        pkgs.iter()
            .map(|pkg| {
                let ident = reparsed.human_name(pkg).unwrap_or_else(|| pkg.key.clone());
                let (name, version) = ident.rsplit_once('@').unwrap_or((&ident, &pkg.version));
                (name.to_string(), version.to_string())
            })
            .collect()
    };

    prop_assert_eq!(
        closure_name_versions(""),
        external_name_versions(repo, &expect.root_externals),
        "{}: root external closure mismatch",
        label
    );
    for &ws_idx in &expect.kept_workspaces {
        let ws = &repo.workspaces[ws_idx];
        prop_assert_eq!(
            closure_name_versions(&ws.path),
            external_name_versions(repo, &expect.per_workspace_externals[&ws_idx]),
            "{}: workspace {} external closure mismatch",
            label,
            ws.path
        );
    }

    let v =
        view(reparsed).map_err(|e| TestCaseError::fail(format!("{label}: view failed: {e}")))?;
    let pkg_ids: BTreeSet<&str> = v.packages().iter().map(|p| p.id.as_str()).collect();
    let importer_paths: BTreeSet<String> = v.importers().iter().map(|i| i.path.clone()).collect();

    for pkg in v.packages() {
        for dep in &pkg.dependencies {
            if let ViewTarget::Package(target) = &dep.target {
                prop_assert!(
                    pkg_ids.contains(target.as_str()),
                    "{}: dangling package edge {} -> {}",
                    label,
                    pkg.id,
                    target
                );
            }
        }
    }
    for imp in v.importers() {
        for dep in &imp.dependencies {
            match &dep.target {
                ViewTarget::Package(target) => {
                    prop_assert!(
                        pkg_ids.contains(target.as_str()),
                        "{}: dangling importer package edge {} -> {}",
                        label,
                        imp.path,
                        target
                    );
                }
                ViewTarget::Importer(target) => {
                    if !allow_pruned_dev_importer_links {
                        prop_assert!(
                            importer_paths.contains(target),
                            "{}: dangling importer link {} -> {}",
                            label,
                            imp.path,
                            target
                        );
                    }
                }
                ViewTarget::Unresolved(_) => {}
            }
        }
    }

    let mut expected_importers = BTreeSet::new();
    expected_importers.insert(".".to_string());
    for &ws_idx in &expect.kept_workspaces {
        expected_importers.insert(repo.workspaces[ws_idx].path.clone());
    }
    prop_assert_eq!(
        importer_paths,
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
        actual_packages,
        external_name_versions(repo, &expect.total_externals),
        "{}: reparsed external packages mismatch",
        label
    );

    Ok(())
}

fn check_e2e_pnpm_prune(
    rt: &tokio::runtime::Runtime,
    repo: &GeneratedMonorepo,
) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(repo);
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();

    let root_pkg = build_package_json_value(
        "repo",
        repo,
        &repo.root_internal_edges,
        &repo.root_externals,
        "workspace:*",
        |obj| {
            obj.insert("private".into(), json!(true));
            obj.insert("packageManager".into(), json!("pnpm@9.0.0"));
        },
    );
    root.join_component("package.json")
        .create_with_contents(serde_json::to_string_pretty(&root_pkg).unwrap())
        .unwrap();
    root.join_component("pnpm-workspace.yaml")
        .create_with_contents("packages:\n  - 'apps/*'\n  - 'packages/*'\n")
        .unwrap();
    root.join_component("turbo.json")
        .create_with_contents(r#"{"tasks":{"build":{}}}"#)
        .unwrap();
    root.join_component("pnpm-lock.yaml")
        .create_with_contents(render_pnpm_v9_lockfile(repo))
        .unwrap();

    for ws in &repo.workspaces {
        let ws_dir = join_rel(&root, &ws.path);
        ws_dir.create_dir_all().unwrap();
        let ws_pkg = build_package_json_value(
            &ws.name,
            repo,
            &ws.internal_edges,
            &ws.direct_externals,
            "workspace:*",
            |_| {},
        );
        ws_dir
            .join_component("package.json")
            .create_with_contents(serde_json::to_string_pretty(&ws_pkg).unwrap())
            .unwrap();
        ws_dir
            .join_component("index.js")
            .create_with_contents(format!("export const pkg = {:?};\n", ws.name))
            .unwrap();
    }

    let input = PruneInput {
        repo_root: root.clone(),
        scope: repo
            .scope
            .iter()
            .map(|&idx| repo.workspaces[idx].name.clone())
            .collect(),
        docker: repo.docker,
        output_dir: DEFAULT_OUTPUT_DIR.to_string(),
        use_gitignore: false,
        production: repo.production,
        allow_missing_package_manager: false,
        probe_env: Default::default(),
        future_flags: FutureFlags::default(),
        color_config: ColorConfig::new(true),
        root_turbo_json_path: root.join_component("turbo.json"),
        root_config: None,
    };

    rt.block_on(prune(
        input,
        CommandEventBuilder::new("prune", turborepo_telemetry::Telemetry::default()),
    ))
    .map_err(|e| TestCaseError::fail(format!("pnpm prune failed: {e}")))?;

    let out_dir = root.join_component(DEFAULT_OUTPUT_DIR);
    assert_materialized_workspace_layout(repo, &expect, &out_dir, "pnpm-e2e")?;

    let lock_bytes = out_dir.join_component("pnpm-lock.yaml").read().unwrap();
    if repo.docker {
        let json_lock_bytes = out_dir
            .join_components(&["json", "pnpm-lock.yaml"])
            .read()
            .unwrap();
        prop_assert_eq!(
            &lock_bytes,
            &json_lock_bytes,
            "pnpm docker json/pnpm-lock.yaml differs from out/pnpm-lock.yaml"
        );
    }

    let reparsed = PnpmLockfile::from_bytes(&lock_bytes).map_err(|e| {
        TestCaseError::fail(format!(
            "pnpm reparsed lockfile invalid: {e}\n{}",
            String::from_utf8_lossy(&lock_bytes)
        ))
    })?;
    assert_reparsed_lockfile_closure(&reparsed, repo, &expect, repo.production, "pnpm-e2e")?;
    Ok(())
}

fn render_bun_lockfile(repo: &GeneratedMonorepo) -> String {
    let mut workspaces = JsonMap::new();
    let mut packages = JsonMap::new();

    let mut root_ws = JsonMap::new();
    root_ws.insert("name".into(), json!("repo"));
    let mut root_deps = JsonMap::new();
    let mut root_dev = JsonMap::new();
    let mut root_opt = JsonMap::new();
    for &ext_idx in &repo.root_externals {
        let ext = &repo.externals[ext_idx];
        root_deps.insert(ext.name.clone(), json!(format!("^{}", ext.version)));
    }
    for (&target_idx, &kind) in &repo.root_internal_edges {
        let target_name = &repo.workspaces[target_idx].name;
        match kind {
            InternalEdgeKind::Prod => {
                root_deps.insert(target_name.clone(), json!("workspace:*"));
            }
            InternalEdgeKind::Dev => {
                root_dev.insert(target_name.clone(), json!("workspace:*"));
            }
            InternalEdgeKind::Optional => {
                root_opt.insert(target_name.clone(), json!("workspace:*"));
            }
            InternalEdgeKind::RequiredPeer | InternalEdgeKind::OptionalPeer => {}
        }
    }
    if !root_deps.is_empty() {
        root_ws.insert("dependencies".into(), JsonValue::Object(root_deps));
    }
    if !root_dev.is_empty() {
        root_ws.insert("devDependencies".into(), JsonValue::Object(root_dev));
    }
    if !root_opt.is_empty() {
        root_ws.insert("optionalDependencies".into(), JsonValue::Object(root_opt));
    }
    workspaces.insert(String::new(), JsonValue::Object(root_ws));

    for ext in &repo.externals {
        let mut meta = JsonMap::new();
        if !ext.deps.is_empty() {
            let mut deps = JsonMap::new();
            for &dep_idx in &ext.deps {
                let dep = &repo.externals[dep_idx];
                deps.insert(dep.name.clone(), json!(format!("^{}", dep.version)));
            }
            meta.insert("dependencies".into(), JsonValue::Object(deps));
        }
        packages.insert(
            ext.name.clone(),
            json!([
                format!("{}@{}", ext.name, ext.version),
                "",
                meta,
                format!(
                    "sha512-{}-{}",
                    ext.name.replace(['@', '/'], "_"),
                    ext.version
                )
            ]),
        );
    }

    for ws in &repo.workspaces {
        let mut ws_obj = JsonMap::new();
        ws_obj.insert("name".into(), json!(ws.name));
        let mut deps = JsonMap::new();
        let mut dev_deps = JsonMap::new();
        let mut opt_deps = JsonMap::new();
        let mut peer_deps = JsonMap::new();
        let mut opt_peers = Vec::new();
        for &ext_idx in &ws.direct_externals {
            let ext = &repo.externals[ext_idx];
            deps.insert(ext.name.clone(), json!(format!("^{}", ext.version)));
        }
        for (&target_idx, &kind) in &ws.internal_edges {
            let target_name = &repo.workspaces[target_idx].name;
            match kind {
                InternalEdgeKind::Prod => {
                    deps.insert(target_name.clone(), json!("workspace:*"));
                }
                InternalEdgeKind::Dev => {
                    dev_deps.insert(target_name.clone(), json!("workspace:*"));
                }
                InternalEdgeKind::Optional => {
                    opt_deps.insert(target_name.clone(), json!("workspace:*"));
                }
                InternalEdgeKind::RequiredPeer => {
                    peer_deps.insert(target_name.clone(), json!("*"));
                }
                InternalEdgeKind::OptionalPeer => {
                    peer_deps.insert(target_name.clone(), json!("*"));
                    opt_peers.push(target_name.clone());
                }
            }
        }
        if !deps.is_empty() {
            ws_obj.insert("dependencies".into(), JsonValue::Object(deps));
        }
        if !dev_deps.is_empty() {
            ws_obj.insert("devDependencies".into(), JsonValue::Object(dev_deps));
        }
        if !opt_deps.is_empty() {
            ws_obj.insert("optionalDependencies".into(), JsonValue::Object(opt_deps));
        }
        if !peer_deps.is_empty() {
            ws_obj.insert("peerDependencies".into(), JsonValue::Object(peer_deps));
        }
        if !opt_peers.is_empty() {
            ws_obj.insert("optionalPeers".into(), json!(opt_peers));
        }
        workspaces.insert(ws.path.clone(), JsonValue::Object(ws_obj));
    }

    serde_json::to_string_pretty(&json!({
        "lockfileVersion": 1,
        "workspaces": workspaces,
        "packages": packages,
    }))
    .unwrap()
}

fn check_e2e_bun_prune(
    rt: &tokio::runtime::Runtime,
    repo: &GeneratedMonorepo,
) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(repo);
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();

    let root_pkg = build_package_json_value(
        "repo",
        repo,
        &repo.root_internal_edges,
        &repo.root_externals,
        "workspace:*",
        |obj| {
            obj.insert("private".into(), json!(true));
            obj.insert("packageManager".into(), json!("bun@1.2.0"));
            obj.insert(
                "workspaces".into(),
                json!(
                    repo.workspaces
                        .iter()
                        .map(|w| w.path.clone())
                        .collect::<Vec<_>>()
                ),
            );
        },
    );
    root.join_component("package.json")
        .create_with_contents(serde_json::to_string_pretty(&root_pkg).unwrap())
        .unwrap();
    root.join_component("turbo.json")
        .create_with_contents(r#"{"tasks":{"build":{}}}"#)
        .unwrap();
    root.join_component("bun.lock")
        .create_with_contents(render_bun_lockfile(repo))
        .unwrap();

    for ws in &repo.workspaces {
        let ws_dir = join_rel(&root, &ws.path);
        ws_dir.create_dir_all().unwrap();
        let ws_pkg = build_package_json_value(
            &ws.name,
            repo,
            &ws.internal_edges,
            &ws.direct_externals,
            "workspace:*",
            |_| {},
        );
        ws_dir
            .join_component("package.json")
            .create_with_contents(serde_json::to_string_pretty(&ws_pkg).unwrap())
            .unwrap();
        ws_dir
            .join_component("index.js")
            .create_with_contents(format!("export const pkg = {:?};\n", ws.name))
            .unwrap();
    }

    let input = PruneInput {
        repo_root: root.clone(),
        scope: repo
            .scope
            .iter()
            .map(|&idx| repo.workspaces[idx].name.clone())
            .collect(),
        docker: repo.docker,
        output_dir: DEFAULT_OUTPUT_DIR.to_string(),
        use_gitignore: false,
        production: repo.production,
        allow_missing_package_manager: false,
        probe_env: Default::default(),
        future_flags: FutureFlags::default(),
        color_config: ColorConfig::new(true),
        root_turbo_json_path: root.join_component("turbo.json"),
        root_config: None,
    };

    rt.block_on(prune(
        input,
        CommandEventBuilder::new("prune", turborepo_telemetry::Telemetry::default()),
    ))
    .map_err(|e| TestCaseError::fail(format!("bun prune failed: {e}")))?;

    let out_dir = root.join_component(DEFAULT_OUTPUT_DIR);
    assert_materialized_workspace_layout(repo, &expect, &out_dir, "bun-e2e")?;

    // Bun requires every workspace named in `devDependencies` to exist on
    // frozen install, so under `--production` excluded workspaces must be
    // stripped from root and kept workspace `package.json` `devDependencies`.
    let full_dir = if repo.docker {
        out_dir.join_component("full")
    } else {
        out_dir.clone()
    };
    if repo.production {
        let excluded_names: BTreeSet<&str> = expect
            .unrelated_workspaces
            .iter()
            .map(|&idx| repo.workspaces[idx].name.as_str())
            .collect();
        let mut manifests = vec![full_dir.join_component("package.json")];
        for &ws_idx in &expect.kept_workspaces {
            manifests.push(
                join_rel(&full_dir, &repo.workspaces[ws_idx].path).join_component("package.json"),
            );
        }
        for manifest_path in manifests {
            let contents = manifest_path.read_to_string().unwrap();
            let parsed: JsonValue = serde_json::from_str(&contents).unwrap();
            if let Some(dev_deps) = parsed.get("devDependencies").and_then(JsonValue::as_object) {
                for dep_name in dev_deps.keys() {
                    prop_assert!(
                        !excluded_names.contains(dep_name.as_str()),
                        "bun --production left excluded workspace {} in {} devDependencies",
                        dep_name,
                        manifest_path
                    );
                }
            }
        }
    }

    let lock_bytes = out_dir.join_component("bun.lock").read().unwrap();
    if repo.docker {
        let json_lock_bytes = out_dir
            .join_components(&["json", "bun.lock"])
            .read()
            .unwrap();
        prop_assert_eq!(
            &lock_bytes,
            &json_lock_bytes,
            "bun docker json/bun.lock differs from out/bun.lock"
        );
    }

    let reparsed = BunLockfile::from_bytes(&lock_bytes).map_err(|e| {
        TestCaseError::fail(format!(
            "bun reparsed lockfile invalid: {e}\n{}",
            String::from_utf8_lossy(&lock_bytes)
        ))
    })?;
    assert_reparsed_lockfile_closure(&reparsed, repo, &expect, repo.production, "bun-e2e")?;
    Ok(())
}

fn check_e2e_npm_prune(
    rt: &tokio::runtime::Runtime,
    repo: &GeneratedMonorepo,
) -> Result<(), TestCaseError> {
    let expect = compute_independent_expectation(repo);
    let tempdir = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();

    let root_pkg = build_package_json_value(
        "repo",
        repo,
        &repo.root_internal_edges,
        &repo.root_externals,
        "*",
        |obj| {
            obj.insert("private".into(), json!(true));
            obj.insert("packageManager".into(), json!("npm@10.5.0"));
            obj.insert(
                "workspaces".into(),
                json!(
                    repo.workspaces
                        .iter()
                        .map(|w| w.path.clone())
                        .collect::<Vec<_>>()
                ),
            );
        },
    );
    root.join_component("package.json")
        .create_with_contents(serde_json::to_string_pretty(&root_pkg).unwrap())
        .unwrap();
    root.join_component("turbo.json")
        .create_with_contents(r#"{"tasks":{"build":{}}}"#)
        .unwrap();
    root.join_component("package-lock.json")
        .create_with_contents(render_npm_v3_lockfile(repo))
        .unwrap();

    for ws in &repo.workspaces {
        let ws_dir = join_rel(&root, &ws.path);
        ws_dir.create_dir_all().unwrap();
        let ws_pkg = build_package_json_value(
            &ws.name,
            repo,
            &ws.internal_edges,
            &ws.direct_externals,
            "*",
            |_| {},
        );
        ws_dir
            .join_component("package.json")
            .create_with_contents(serde_json::to_string_pretty(&ws_pkg).unwrap())
            .unwrap();
        ws_dir
            .join_component("index.js")
            .create_with_contents(format!("export const pkg = {:?};\n", ws.name))
            .unwrap();
    }

    let input = PruneInput {
        repo_root: root.clone(),
        scope: repo
            .scope
            .iter()
            .map(|&idx| repo.workspaces[idx].name.clone())
            .collect(),
        docker: repo.docker,
        output_dir: DEFAULT_OUTPUT_DIR.to_string(),
        use_gitignore: false,
        production: repo.production,
        allow_missing_package_manager: false,
        probe_env: Default::default(),
        future_flags: FutureFlags::default(),
        color_config: ColorConfig::new(true),
        root_turbo_json_path: root.join_component("turbo.json"),
        root_config: None,
    };

    rt.block_on(prune(
        input,
        CommandEventBuilder::new("prune", turborepo_telemetry::Telemetry::default()),
    ))
    .map_err(|e| TestCaseError::fail(format!("npm prune failed: {e}")))?;

    let out_dir = root.join_component(DEFAULT_OUTPUT_DIR);
    assert_materialized_workspace_layout(repo, &expect, &out_dir, "npm-e2e")?;

    let full_dir = if repo.docker {
        out_dir.join_component("full")
    } else {
        out_dir.clone()
    };
    let pruned_root: JsonValue = serde_json::from_str(
        &full_dir
            .join_component("package.json")
            .read_to_string()
            .unwrap(),
    )
    .unwrap();
    let actual_workspaces: BTreeSet<String> = pruned_root
        .get("workspaces")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| {
            TestCaseError::fail("npm pruned root package.json missing workspaces array")
        })?
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let expected_workspaces: BTreeSet<String> = expect
        .kept_workspaces
        .iter()
        .map(|&idx| repo.workspaces[idx].path.clone())
        .collect();
    prop_assert_eq!(
        actual_workspaces,
        expected_workspaces,
        "npm pruned root package.json workspaces mismatch"
    );

    let lock_bytes = out_dir.join_component("package-lock.json").read().unwrap();
    if repo.docker {
        let json_lock_bytes = out_dir
            .join_components(&["json", "package-lock.json"])
            .read()
            .unwrap();
        prop_assert_eq!(
            &lock_bytes,
            &json_lock_bytes,
            "npm docker json/package-lock.json differs from out/package-lock.json"
        );
    }

    let reparsed = NpmLockfile::load(&lock_bytes).map_err(|e| {
        TestCaseError::fail(format!(
            "npm reparsed lockfile invalid: {e}\n{}",
            String::from_utf8_lossy(&lock_bytes)
        ))
    })?;
    assert_reparsed_lockfile_closure(&reparsed, repo, &expect, repo.production, "npm-e2e")?;
    Ok(())
}

const DEFAULT_GRAPH_CASES: u32 = 48;
const EXTENDED_GRAPH_CASES: u32 = 256;
const DEFAULT_E2E_CASES: u32 = 16;
const EXTENDED_E2E_CASES: u32 = 64;

fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: DEFAULT_GRAPH_CASES,
        ..ProptestConfig::default()
    })]

    #[test]
    fn workspace_internal_dependencies_preserve_closure_across_modes(
        repo in arb_monorepo(6),
    ) {
        let rt = test_runtime();
        check_in_memory_workspace_closure(&rt, &repo)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: DEFAULT_E2E_CASES,
        ..ProptestConfig::default()
    })]

    #[test]
    fn pnpm_prune_materializes_selected_workspace_and_lockfile_closure(
        repo in arb_monorepo(5),
    ) {
        let rt = test_runtime();
        check_e2e_pnpm_prune(&rt, &repo)?;
    }

    #[test]
    fn npm_prune_materializes_selected_workspace_and_lockfile_closure(
        repo in arb_monorepo(5),
    ) {
        let rt = test_runtime();
        check_e2e_npm_prune(&rt, &repo)?;
    }

    #[test]
    fn bun_prune_materializes_selected_workspace_and_lockfile_closure(
        repo in arb_monorepo(5),
    ) {
        let rt = test_runtime();
        check_e2e_bun_prune(&rt, &repo)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: EXTENDED_GRAPH_CASES,
        ..ProptestConfig::default()
    })]

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_workspace_internal_dependencies_closure(repo in arb_monorepo(6)) {
        let rt = test_runtime();
        check_in_memory_workspace_closure(&rt, &repo)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: EXTENDED_E2E_CASES,
        ..ProptestConfig::default()
    })]

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_pnpm_prune_materialized_closure(repo in arb_monorepo(5)) {
        let rt = test_runtime();
        check_e2e_pnpm_prune(&rt, &repo)?;
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_npm_prune_materialized_closure(repo in arb_monorepo(5)) {
        let rt = test_runtime();
        check_e2e_npm_prune(&rt, &repo)?;
    }

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_bun_prune_materialized_closure(repo in arb_monorepo(5)) {
        let rt = test_runtime();
        check_e2e_bun_prune(&rt, &repo)?;
    }
}
