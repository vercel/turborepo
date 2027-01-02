//! Cross-file resolution of exported Rust root helpers (such as
//! `workspace_root() -> Result<PathBuf>`).
//!
//! When a Rust module exports a function whose body computes a workspace or
//! manifest root from `CARGO_MANIFEST_DIR` (or `CARGO_WORKSPACE_DIR`), that
//! module's own `Names` fact records an open directory location at the root.
//! Without cross-file tracing, every test linking that helper appears to read
//! the entire repository tree (including unrelated files such as `LICENSE`).
//!
//! This pass traces each exported root helper across same-crate modules,
//! `pub use` re-exports, and dependent workspace crates using the graph's
//! dependency edges, attributing each consumer's proven finite reads (concrete
//! files, bounded subtrees, directory scans, symlink targets, and spawned Cargo
//! build inputs) directly to the consumer. A producer's own root-level location
//! entry is suppressed only when every reachable consumer in the workspace was
//! readable and completely traced; any unknown, dynamic, escaping, or
//! unreadable use stays conservative.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    sync::Arc,
};

use turborepo_trace_core::{
    Fact,
    names::{self as facts, RootHelpers},
};
use turborepo_trace_graph::{Engine, GraphView, NodeId, PackageId, RefKind};
use turborepo_trace_lang_rust::root_reads::{
    ExternalHelper, RootUse, UseBindings, extract_use_bindings, trace_external_root_uses,
};
use turborepo_trace_store::Graph;

use crate::names::{FileNames, Keys, ancestor};

const MAX_SOURCE_BYTES: u64 = 2 << 20;
const MAX_WORKLIST: usize = 64;
const MAX_SYMLINK_SCAN: usize = 20_000;
/// Aliases of one helper (or of its module) followed inside one consumer.
const MAX_ALIASES: usize = 64;
/// Cumulative bytes of consumer attributions across the workspace. One use can
/// fan out to every symlink in a directory or every input of a Cargo build.
const MAX_ATTRIBUTION_BYTES: usize = 64 << 20;

/// Shadow toggle for cross-file root-read narrowing
/// (`TURBO_TRACE_DEBUG_ROOT_READS=0` disables it so before/after shadow
/// comparisons can run against the same graph).
pub(crate) fn enabled() -> bool {
    turborepo_trace_core::debug::var_os("ROOT_READS").is_none_or(|v| v != "0")
}

fn trace_enabled() -> bool {
    turborepo_trace_core::debug::var_os("ROOT_READS").is_some_and(|v| v == "trace")
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WorkItem {
    origin_pkg: PackageId,
    exported_name: String,
    mod_hint: Option<String>,
    base_rel: String,
    from_node: NodeId,
}

#[derive(Clone, Debug)]
enum ResolvedTarget {
    /// Exact repo-relative file path.
    File { path: String, line: u32 },
    /// Repo-relative directory subtree (matches modifications, additions,
    /// deletions, and source-byte reads anywhere below `dir`).
    Subtree { dir: String, line: u32 },
}

#[derive(Clone, Debug)]
struct ConsumerAttribution {
    node: NodeId,
    test_only: bool,
    target: ResolvedTarget,
}

struct WorkspaceIndex {
    pkg_rs_nodes: HashMap<PackageId, Vec<NodeId>>,
    pkg_dependents: HashMap<PackageId, HashSet<PackageId>>,
    cargo_build_deps: HashMap<PackageId, HashSet<PackageId>>,
    pkg_crate_idents: HashMap<PackageId, Vec<String>>,
    manifest_nodes: Vec<String>,
    pkg_external_embeds: HashMap<PackageId, HashSet<String>>,
}

impl WorkspaceIndex {
    fn build<V: GraphView>(g: &Graph, engine: &Engine<'_, V>, root: &Path) -> Self {
        let mut pkg_rs_nodes: HashMap<PackageId, Vec<NodeId>> = HashMap::new();
        let mut pkg_dependents: HashMap<PackageId, HashSet<PackageId>> = HashMap::new();
        let mut cargo_build_deps: HashMap<PackageId, HashSet<PackageId>> = HashMap::new();
        let mut manifest_nodes: Vec<String> = Vec::new();
        let mut pkg_external_embeds: HashMap<PackageId, HashSet<String>> = HashMap::new();

        for i in 0..g.node_count() {
            let n = NodeId(i);
            if g.is_external(n) {
                continue;
            }
            let path = g.path(n);
            if (path == "Cargo.toml" || path.ends_with("/Cargo.toml"))
                && !path.contains('*')
                && !path.starts_with("members:")
                && !path.starts_with("task:")
            {
                manifest_nodes.push(path.to_owned());
            }
            if g.lang(n) != Some("rust") || !path.ends_with(".rs") {
                continue;
            }
            let pkg = g.package(n);
            pkg_rs_nodes.entry(pkg).or_default().push(n);
            let node_is_test_target = is_test_dir_path(path);

            let (targets, attrs) = engine.forward().neighbors(n);
            for (&target, &attr) in targets.iter().zip(attrs) {
                let target_node = NodeId(target);
                if g.is_external(target_node) {
                    continue;
                }
                if matches!(
                    attr.kind(),
                    RefKind::Package
                        | RefKind::Import
                        | RefKind::Mod
                        | RefKind::Embed
                        | RefKind::Manifest
                ) {
                    let target_pkg = g.package(target_node);
                    if target_pkg != pkg {
                        pkg_dependents.entry(target_pkg).or_default().insert(pkg);
                        if !node_is_test_target
                            && !attr.is_test()
                            && matches!(attr.kind(), RefKind::Package | RefKind::Manifest)
                            && g.lang(target_node) == Some("rust")
                        {
                            cargo_build_deps.entry(pkg).or_default().insert(target_pkg);
                        }
                    }
                }
                if !node_is_test_target
                    && !attr.is_test()
                    && matches!(
                        attr.kind(),
                        RefKind::Embed | RefKind::FsRead | RefKind::Asset
                    )
                {
                    let tpath = g.path(target_node);
                    if tpath.contains('*')
                        || tpath.starts_with("task:")
                        || tpath.starts_with("members:")
                    {
                        continue;
                    }
                    let pkg_root = g.package_info(pkg).root.trim_matches('/');
                    let inside_pkg = pkg_root.is_empty()
                        || tpath == pkg_root
                        || tpath
                            .strip_prefix(pkg_root)
                            .is_some_and(|rest| rest.starts_with('/'));
                    if !inside_pkg {
                        pkg_external_embeds
                            .entry(pkg)
                            .or_default()
                            .insert(tpath.to_owned());
                    }
                }
            }
        }

        let mut pkg_crate_idents: HashMap<PackageId, Vec<String>> = HashMap::new();
        for &pkg in pkg_rs_nodes.keys() {
            let info = g.package_info(pkg);
            let mut idents = Vec::new();
            let default_ident = cargo_pkg_name(info.name).replace('-', "_");
            if !default_ident.is_empty() {
                idents.push(default_ident);
            }
            let manifest_path = if info.root.trim_matches('/').is_empty() {
                root.join("Cargo.toml")
            } else {
                root.join(info.root.trim_matches('/')).join("Cargo.toml")
            };
            if let Some(lib_name) = read_lib_crate_name(&manifest_path) {
                let ident = lib_name.replace('-', "_");
                if !ident.is_empty() && !idents.contains(&ident) {
                    idents.push(ident);
                }
            }
            pkg_crate_idents.insert(pkg, idents);
        }

        Self {
            pkg_rs_nodes,
            pkg_dependents,
            cargo_build_deps,
            pkg_crate_idents,
            manifest_nodes,
            pkg_external_embeds,
        }
    }

    fn transitive_cargo_build_deps(&self, seeds: &[PackageId]) -> HashSet<PackageId> {
        let mut seen: HashSet<PackageId> = seeds.iter().copied().collect();
        let mut queue: VecDeque<PackageId> = seeds.iter().copied().collect();
        while let Some(pkg) = queue.pop_front() {
            if let Some(deps) = self.cargo_build_deps.get(&pkg) {
                for &dep in deps {
                    if seen.insert(dep) {
                        queue.push_back(dep);
                    }
                }
            }
        }
        seen
    }
}

/// Resolve exported Rust root helpers across the workspace and update
/// `per_file`, `tests`, and `source_dirs` in place.
pub(crate) fn resolve<V: GraphView>(
    g: &Graph,
    engine: &Engine<'_, V>,
    root: &Path,
    keys: &Keys<'_>,
    per_file: &mut Vec<FileNames>,
    tests: &mut Vec<(String, FileNames)>,
    source_dirs: &mut HashSet<String>,
) {
    if !enabled() {
        return;
    }
    let producer_facts = g.map_facts(facts::ROOT_HELPERS_TAG, &|n, raw| {
        RootHelpers::decode(raw).map(|h| (n, h))
    });
    if producer_facts.is_empty() {
        return;
    }

    let ws = WorkspaceIndex::build(g, engine, root);
    let canon_root = std::fs::canonicalize(root).ok();
    let mut source_cache: HashMap<NodeId, Option<Arc<Vec<u8>>>> = HashMap::new();
    let mut use_cache: HashMap<NodeId, UseBindings> = HashMap::new();
    let mut rename_cache: HashMap<(PackageId, String), Vec<String>> = HashMap::new();
    let mut symlink_cache: HashMap<String, SymlinkScan> = HashMap::new();

    let mut per_file_index: HashMap<NodeId, usize> = per_file
        .iter()
        .enumerate()
        .map(|(i, f)| (f.node, i))
        .collect();
    let mut tests_index: HashMap<NodeId, usize> = tests
        .iter()
        .enumerate()
        .map(|(i, (_, f))| (f.node, i))
        .collect();

    let trace = trace_enabled();
    let mut attribution_bytes = 0usize;
    let mut covered_all = false;
    for (producer, helpers) in producer_facts {
        let Some(producer_crate_dir) = crate::rustnames::crate_dir(g, producer) else {
            if trace {
                turborepo_stdio::stderrln!("root-reads: skip {} (no crate_dir)", g.path(producer));
            }
            continue;
        };
        let producer_pkg = g.package(producer);
        let producer_mod = module_hint(g.path(producer));

        for helper in &helpers.helpers {
            let base_rel = turborepo_trace_graph::join_rel(&producer_crate_dir, &helper.rel);
            if climbs_above_repo(&base_rel) {
                if trace {
                    turborepo_stdio::stderrln!(
                        "root-reads: skip {}:{} {} (climbs above repo: {})",
                        g.path(producer),
                        helper.line,
                        helper.name,
                        base_rel
                    );
                }
                continue;
            }
            // If the producer file had unrelated `.parent()` climbs that raised
            // `base_rel` to a different ancestor, keep the producer conservative.
            let producer_ups = if helper.test_only {
                tests_index.get(&producer).map_or(0, |&i| tests[i].1.ups)
            } else {
                per_file_index
                    .get(&producer)
                    .map_or(0, |&i| per_file[i].ups)
            };
            if producer_ups > 0 && ancestor(&base_rel, producer_ups) != base_rel {
                if trace {
                    turborepo_stdio::stderrln!(
                        "root-reads: skip {}:{} {} (producer_ups={producer_ups} raises {base_rel})",
                        g.path(producer),
                        helper.line,
                        helper.name
                    );
                }
                continue;
            }

            let initial = WorkItem {
                origin_pkg: producer_pkg,
                exported_name: helper.name.to_string(),
                mod_hint: producer_mod.clone(),
                base_rel: base_rel.clone(),
                from_node: producer,
            };

            let mut exhausted = attribution_bytes > MAX_ATTRIBUTION_BYTES;
            let traced = if exhausted {
                None
            } else {
                trace_helper_worklist(
                    g,
                    root,
                    canon_root.as_deref(),
                    &ws,
                    initial,
                    &mut source_cache,
                    &mut use_cache,
                    &mut rename_cache,
                    &mut symlink_cache,
                    &mut attribution_bytes,
                    &mut exhausted,
                )
            };
            // A budget cut tracing short. Any consumer, visited or not, may
            // have inputs outside the producer's root (such as the path
            // dependencies of a spawned Cargo build), so cover the whole
            // repository for every Rust file.
            if exhausted && !covered_all {
                covered_all = true;
                for &node in ws.pkg_rs_nodes.values().flatten() {
                    for test_only in [false, true] {
                        apply_attribution(
                            g,
                            keys,
                            ConsumerAttribution {
                                node,
                                test_only,
                                target: ResolvedTarget::Subtree {
                                    dir: String::new(),
                                    line: 1,
                                },
                            },
                            per_file,
                            &mut per_file_index,
                            tests,
                            &mut tests_index,
                            source_dirs,
                        );
                    }
                }
            }
            let Some(attributions) = traced else {
                if trace {
                    turborepo_stdio::stderrln!(
                        "root-reads: conservative {}:{} {} (worklist incomplete)",
                        g.path(producer),
                        helper.line,
                        helper.name
                    );
                }
                // Incomplete / unreadable consumer or worklist cap hit: keep
                // producer's own root-level location intact.
                continue;
            };

            if trace {
                turborepo_stdio::stderrln!(
                    "root-reads: resolved {}:{} {} -> base={:?} ({} attrs)",
                    g.path(producer),
                    helper.line,
                    helper.name,
                    base_rel,
                    attributions.len()
                );
                for attr in &attributions {
                    turborepo_stdio::stderrln!(
                        "  attr {} (test={}): {:?}",
                        g.path(attr.node),
                        attr.test_only,
                        attr.target
                    );
                }
            }

            // Apply all consumer attributions first, then suppress the
            // producer's root-level location entry for this helper.
            for attr in attributions {
                apply_attribution(
                    g,
                    keys,
                    attr,
                    per_file,
                    &mut per_file_index,
                    tests,
                    &mut tests_index,
                    source_dirs,
                );
            }

            if helper.test_only {
                if let Some(&idx) = tests_index.get(&producer) {
                    suppress_producer_entry(&mut tests[idx].1, &base_rel, helper.line);
                }
            } else if let Some(&idx) = per_file_index.get(&producer) {
                suppress_producer_entry(&mut per_file[idx], &base_rel, helper.line);
            }
        }
    }
}

fn suppress_producer_entry(f: &mut FileNames, base_rel: &str, helper_line: u32) {
    f.locations
        .retain(|(dir, line, _)| !(dir == base_rel && *line == helper_line));
    f.paths
        .retain(|(path, line, _)| !(path == base_rel && *line == helper_line));
}

#[allow(clippy::too_many_arguments)]
fn apply_attribution(
    g: &Graph,
    keys: &Keys<'_>,
    attr: ConsumerAttribution,
    per_file: &mut Vec<FileNames>,
    per_file_index: &mut HashMap<NodeId, usize>,
    tests: &mut Vec<(String, FileNames)>,
    tests_index: &mut HashMap<NodeId, usize>,
    source_dirs: &mut HashSet<String>,
) {
    let target_file: &mut FileNames = if attr.test_only {
        if let Some(&idx) = tests_index.get(&attr.node) {
            &mut tests[idx].1
        } else {
            let dir = crate::rustnames::crate_dir(g, attr.node).unwrap_or_default();
            let idx = tests.len();
            tests.push((dir, FileNames::empty(attr.node)));
            tests_index.insert(attr.node, idx);
            &mut tests[idx].1
        }
    } else if let Some(&idx) = per_file_index.get(&attr.node) {
        &mut per_file[idx]
    } else {
        let idx = per_file.len();
        per_file.push(FileNames::empty(attr.node));
        per_file_index.insert(attr.node, idx);
        &mut per_file[idx]
    };

    match attr.target {
        ResolvedTarget::File { path, line } => {
            let path = path.trim_matches('/');
            if path.is_empty() {
                return;
            }
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            if keys
                .files
                .get(parent)
                .is_some_and(|fs| fs.iter().any(|f| f.0 == name))
            {
                push_unique_entry(&mut target_file.paths, path.to_owned(), line);
            }
        }
        ResolvedTarget::Subtree { dir, line } => {
            let dir = dir.trim_matches('/');
            source_dirs.insert(dir.to_owned());
            if keys.dirs.contains(dir) {
                push_unique_entry(&mut target_file.locations, dir.to_owned(), line);
            }
            if !dir.is_empty() {
                let (parent, name) = dir.rsplit_once('/').unwrap_or(("", dir));
                if keys
                    .files
                    .get(parent)
                    .is_some_and(|fs| fs.iter().any(|f| f.0 == name))
                {
                    push_unique_entry(&mut target_file.paths, dir.to_owned(), line);
                }
            }
        }
    }
}

fn push_unique_entry(list: &mut Vec<(String, u32, bool)>, path: String, line: u32) {
    if !list.iter().any(|(p, l, _)| p == &path && *l == line) {
        list.push((path, line, false));
    }
}

#[allow(clippy::too_many_arguments)]
fn trace_helper_worklist(
    g: &Graph,
    root: &Path,
    canon_root: Option<&Path>,
    ws: &WorkspaceIndex,
    initial: WorkItem,
    source_cache: &mut HashMap<NodeId, Option<Arc<Vec<u8>>>>,
    use_cache: &mut HashMap<NodeId, UseBindings>,
    rename_cache: &mut HashMap<(PackageId, String), Vec<String>>,
    symlink_cache: &mut HashMap<String, SymlinkScan>,
    attribution_bytes: &mut usize,
    exhausted: &mut bool,
) -> Option<Vec<ConsumerAttribution>> {
    let mut visited: HashSet<WorkItem> = HashSet::new();
    let mut queue: VecDeque<WorkItem> = VecDeque::with_capacity(4);
    visited.insert(initial.clone());
    queue.push_back(initial);

    let mut attributions: Vec<ConsumerAttribution> = Vec::new();
    let mut charged = 0usize;

    while let Some(item) = queue.pop_front() {
        let origin_pkg_name = cargo_pkg_name(g.package_info(item.origin_pkg).name);
        let origin_idents: Vec<String> = ws
            .pkg_crate_idents
            .get(&item.origin_pkg)
            .cloned()
            .unwrap_or_default();

        let mut candidate_pkgs: Vec<PackageId> = vec![item.origin_pkg];
        if let Some(deps) = ws.pkg_dependents.get(&item.origin_pkg) {
            candidate_pkgs.extend(deps.iter().copied());
        }
        if trace_enabled() {
            let dep_names: Vec<_> = candidate_pkgs
                .iter()
                .map(|&p| format!("{}({})", g.package_info(p).name, g.package_info(p).root))
                .collect();
            turborepo_stdio::stderrln!(
                "  worklist item: origin={} name={} idents={:?} mod={:?} from={} candidates={:?}",
                origin_pkg_name,
                item.exported_name,
                origin_idents,
                item.mod_hint,
                g.path(item.from_node),
                dep_names
            );
        }

        for pkg in candidate_pkgs {
            let same_pkg = pkg == item.origin_pkg;
            let Some(nodes) = ws.pkg_rs_nodes.get(&pkg) else {
                continue;
            };

            let mut crate_roots: Vec<String> = origin_idents.clone();
            if !same_pkg {
                let renames = dep_renames(g, root, pkg, origin_pkg_name, rename_cache);
                for alias in renames {
                    if !crate_roots.contains(&alias) {
                        crate_roots.push(alias);
                    }
                }
            }

            for &consumer in nodes {
                if consumer == item.from_node {
                    continue;
                }
                let Some(src) = read_source_cached(root, g.path(consumer), consumer, source_cache)
                else {
                    if trace_enabled() {
                        turborepo_stdio::stderrln!(
                            "root-reads: unreadable consumer {} for {}",
                            g.path(consumer),
                            item.exported_name
                        );
                    }
                    return None;
                };
                let uses = use_cache
                    .entry(consumer)
                    .or_insert_with(|| extract_use_bindings(&src));
                if uses.incomplete {
                    if trace_enabled() {
                        turborepo_stdio::stderrln!(
                            "root-reads: incomplete use bindings in {} for {}",
                            g.path(consumer),
                            item.exported_name
                        );
                    }
                    return None;
                }

                // Propagate `pub use` re-exports to dependent packages.
                for u in uses.bindings.iter().filter(|u| u.is_pub) {
                    let matches_origin = use_targets_origin(
                        &u.path,
                        same_pkg,
                        &crate_roots,
                        item.mod_hint.as_deref(),
                    );
                    if !matches_origin {
                        continue;
                    }
                    if u.is_glob {
                        let next = WorkItem {
                            origin_pkg: pkg,
                            exported_name: item.exported_name.clone(),
                            mod_hint: module_hint(g.path(consumer)),
                            base_rel: item.base_rel.clone(),
                            from_node: consumer,
                        };
                        if visited.insert(next.clone()) {
                            if visited.len() > MAX_WORKLIST {
                                return None;
                            }
                            queue.push_back(next);
                        }
                    } else if u.imported == item.exported_name {
                        let next = WorkItem {
                            origin_pkg: pkg,
                            exported_name: u.local.clone(),
                            mod_hint: module_hint(g.path(consumer)),
                            base_rel: item.base_rel.clone(),
                            from_node: consumer,
                        };
                        if visited.insert(next.clone()) {
                            if visited.len() > MAX_WORKLIST {
                                return None;
                            }
                            queue.push_back(next);
                        }
                    } else if item.mod_hint.as_deref().is_some_and(|m| u.imported == m) {
                        let next = WorkItem {
                            origin_pkg: pkg,
                            exported_name: item.exported_name.clone(),
                            mod_hint: Some(u.local.clone()),
                            base_rel: item.base_rel.clone(),
                            from_node: consumer,
                        };
                        if visited.insert(next.clone()) {
                            if visited.len() > MAX_WORKLIST {
                                return None;
                            }
                            queue.push_back(next);
                        }
                    }
                }

                let mentions_name = contains_bytes(&src, item.exported_name.as_bytes());
                if !mentions_name {
                    continue;
                }

                // Build `ExternalHelper` matchers for this consumer file.
                let mut bare_names: Vec<String> = Vec::new();
                let mut qual_roots: Vec<String> = Vec::new();
                if same_pkg {
                    for kw in ["crate", "self", "super"] {
                        qual_roots.push(kw.to_owned());
                    }
                    if let Some(m) = &item.mod_hint {
                        qual_roots.push(m.clone());
                    }
                }
                for root_ident in &crate_roots {
                    if !qual_roots.contains(root_ident) {
                        qual_roots.push(root_ident.clone());
                    }
                }
                for u in &uses.bindings {
                    if u.is_glob
                        && use_targets_origin(
                            &u.path,
                            same_pkg,
                            &crate_roots,
                            item.mod_hint.as_deref(),
                        )
                    {
                        if !bare_names.contains(&item.exported_name) {
                            bare_names.push(item.exported_name.clone());
                        }
                        continue;
                    }
                    if u.imported == item.exported_name
                        && use_targets_origin(
                            &u.path,
                            same_pkg,
                            &crate_roots,
                            item.mod_hint.as_deref(),
                        )
                        && !bare_names.contains(&u.local)
                    {
                        if bare_names.len() >= MAX_ALIASES {
                            *exhausted = true;
                            return None;
                        }
                        bare_names.push(u.local.clone());
                    }
                    if let Some(m) = &item.mod_hint
                        && u.imported == *m
                        && use_targets_origin(&u.path, same_pkg, &crate_roots, None)
                        && !qual_roots.contains(&u.local)
                    {
                        if qual_roots.len() >= MAX_ALIASES {
                            *exhausted = true;
                            return None;
                        }
                        qual_roots.push(u.local.clone());
                    }
                    if u.path.is_empty()
                        && crate_roots.iter().any(|c| c == &u.imported)
                        && !qual_roots.contains(&u.local)
                    {
                        if qual_roots.len() >= MAX_ALIASES {
                            *exhausted = true;
                            return None;
                        }
                        qual_roots.push(u.local.clone());
                    }
                }

                let qual_refs: Vec<&str> = qual_roots.iter().map(String::as_str).collect();
                let mut helpers: Vec<ExternalHelper<'_>> = Vec::new();
                if bare_names.is_empty() {
                    helpers.push(ExternalHelper {
                        bare: None,
                        qualified_roots: &qual_refs,
                        fn_name: &item.exported_name,
                        rel: &item.base_rel,
                    });
                } else {
                    for bare in &bare_names {
                        helpers.push(ExternalHelper {
                            bare: Some(bare.as_str()),
                            qualified_roots: &qual_refs,
                            fn_name: &item.exported_name,
                            rel: &item.base_rel,
                        });
                    }
                }

                let consumer_is_test = is_test_dir_path(g.path(consumer));
                let traced = trace_external_root_uses(&src, consumer_is_test, &helpers);
                if trace_enabled() {
                    turborepo_stdio::stderrln!(
                        "    consumer {} bare={:?} qual={:?} unmatched={} uses={:?}",
                        g.path(consumer),
                        bare_names,
                        qual_roots,
                        traced.has_unmatched_mention,
                        traced.uses
                    );
                }

                if traced.exhausted {
                    *exhausted = true;
                    return None;
                }

                if traced.has_unmatched_mention {
                    attributions.push(ConsumerAttribution {
                        node: consumer,
                        test_only: consumer_is_test,
                        target: ResolvedTarget::Subtree {
                            dir: item.base_rel.clone(),
                            line: 1,
                        },
                    });
                }

                for u in traced.uses {
                    charge_attributions(&attributions, &mut charged, attribution_bytes, exhausted)?;
                    match u {
                        RootUse::Path {
                            rel,
                            line,
                            test_only,
                            dir_read,
                            terminal_fs,
                        } => {
                            attribute_path_use(
                                root,
                                canon_root,
                                consumer,
                                &item.base_rel,
                                &rel,
                                line,
                                test_only,
                                dir_read,
                                terminal_fs,
                                symlink_cache,
                                &mut attributions,
                            );
                        }
                        RootUse::SpawnedCargo {
                            root_rel,
                            package,
                            line,
                            test_only,
                        } => {
                            attribute_spawned_cargo(
                                g,
                                ws,
                                consumer,
                                &root_rel,
                                package.as_deref(),
                                line,
                                test_only,
                                &mut attributions,
                            );
                        }
                        RootUse::ReexportedHelper {
                            name,
                            rel,
                            line,
                            test_only,
                        } => {
                            if climbs_above_repo(&rel) {
                                attributions.push(ConsumerAttribution {
                                    node: consumer,
                                    test_only,
                                    target: ResolvedTarget::Subtree {
                                        dir: item.base_rel.clone(),
                                        line,
                                    },
                                });
                            } else {
                                let next = WorkItem {
                                    origin_pkg: pkg,
                                    exported_name: name.to_string(),
                                    mod_hint: module_hint(g.path(consumer)),
                                    base_rel: rel.to_string(),
                                    from_node: consumer,
                                };
                                if visited.insert(next.clone()) {
                                    if visited.len() > MAX_WORKLIST {
                                        return None;
                                    }
                                    queue.push_back(next);
                                }
                            }
                        }
                        RootUse::Unbounded { line, test_only } => {
                            attributions.push(ConsumerAttribution {
                                node: consumer,
                                test_only,
                                target: ResolvedTarget::Subtree {
                                    dir: item.base_rel.clone(),
                                    line,
                                },
                            });
                        }
                    }
                }
                charge_attributions(&attributions, &mut charged, attribution_bytes, exhausted)?;
            }
        }
    }

    Some(attributions)
}

/// Charge attributions not yet counted against [`MAX_ATTRIBUTION_BYTES`].
fn charge_attributions(
    attributions: &[ConsumerAttribution],
    charged: &mut usize,
    total: &mut usize,
    exhausted: &mut bool,
) -> Option<()> {
    for attr in attributions.get(*charged..).unwrap_or_default() {
        let (ResolvedTarget::File { path, .. } | ResolvedTarget::Subtree { dir: path, .. }) =
            &attr.target;
        *total = total
            .saturating_add(path.len())
            .saturating_add(std::mem::size_of::<ConsumerAttribution>());
    }
    *charged = attributions.len();
    if *total > MAX_ATTRIBUTION_BYTES {
        *exhausted = true;
        return None;
    }
    Some(())
}

#[allow(clippy::too_many_arguments)]
fn attribute_path_use(
    root: &Path,
    canon_root: Option<&Path>,
    consumer: NodeId,
    base_rel: &str,
    rel: &str,
    line: u32,
    test_only: bool,
    dir_read: bool,
    terminal_fs: bool,
    symlink_cache: &mut HashMap<String, SymlinkScan>,
    out: &mut Vec<ConsumerAttribution>,
) {
    let rel = rel.trim_matches('/');
    if rel.is_empty() || climbs_above_repo(rel) {
        out.push(ConsumerAttribution {
            node: consumer,
            test_only,
            target: ResolvedTarget::Subtree {
                dir: base_rel.to_owned(),
                line,
            },
        });
        return;
    }

    let abs = root.join(rel);

    // Check whether any component along `rel` (or `rel` itself) is a symlink.
    if path_has_symlink_component(root, rel) {
        match resolve_repo_symlink(canon_root, &abs) {
            Some((canon_rel, is_dir)) => {
                if is_dir || dir_read {
                    out.push(ConsumerAttribution {
                        node: consumer,
                        test_only,
                        target: ResolvedTarget::Subtree {
                            dir: canon_rel,
                            line,
                        },
                    });
                } else {
                    out.push(ConsumerAttribution {
                        node: consumer,
                        test_only,
                        target: ResolvedTarget::File {
                            path: canon_rel,
                            line,
                        },
                    });
                }
            }
            None => {
                // Broken or escaping symlink: stay conservative at `base_rel`.
                out.push(ConsumerAttribution {
                    node: consumer,
                    test_only,
                    target: ResolvedTarget::Subtree {
                        dir: base_rel.to_owned(),
                        line,
                    },
                });
                return;
            }
        }
    }

    let meta = std::fs::metadata(&abs).ok();
    let is_regular_file = meta.as_ref().is_some_and(|m| m.is_file());
    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());

    if is_regular_file && !dir_read && terminal_fs {
        out.push(ConsumerAttribution {
            node: consumer,
            test_only,
            target: ResolvedTarget::File {
                path: rel.to_owned(),
                line,
            },
        });
        return;
    }

    // For directories, non-terminal paths, or paths that do not yet exist on
    // disk, emit a subtree entry (covers file edits, additions, deletions, and
    // source-byte reads under `rel`).
    out.push(ConsumerAttribution {
        node: consumer,
        test_only,
        target: ResolvedTarget::Subtree {
            dir: rel.to_owned(),
            line,
        },
    });

    if is_dir {
        let scan = symlink_cache
            .entry(rel.to_owned())
            .or_insert_with(|| scan_dir_symlinks(root, canon_root, rel))
            .clone();
        match scan {
            SymlinkScan::Resolved(aliases) => {
                for (alias_rel, alias_is_dir) in aliases {
                    out.push(ConsumerAttribution {
                        node: consumer,
                        test_only,
                        target: if alias_is_dir {
                            ResolvedTarget::Subtree {
                                dir: alias_rel,
                                line,
                            }
                        } else {
                            ResolvedTarget::File {
                                path: alias_rel,
                                line,
                            }
                        },
                    });
                }
            }
            SymlinkScan::Conservative => {
                out.push(ConsumerAttribution {
                    node: consumer,
                    test_only,
                    target: ResolvedTarget::Subtree {
                        dir: base_rel.to_owned(),
                        line,
                    },
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn attribute_spawned_cargo(
    g: &Graph,
    ws: &WorkspaceIndex,
    consumer: NodeId,
    root_rel: &str,
    package: Option<&str>,
    line: u32,
    test_only: bool,
    out: &mut Vec<ConsumerAttribution>,
) {
    let root_rel = root_rel.trim_matches('/');
    if climbs_above_repo(root_rel) {
        out.push(ConsumerAttribution {
            node: consumer,
            test_only,
            target: ResolvedTarget::Subtree {
                dir: String::new(),
                line,
            },
        });
        return;
    }

    let Some(pkg_name) = package else {
        // Unscoped `cargo build` / `cargo test`: stay conservative at `root_rel`.
        out.push(ConsumerAttribution {
            node: consumer,
            test_only,
            target: ResolvedTarget::Subtree {
                dir: root_rel.to_owned(),
                line,
            },
        });
        return;
    };

    let matching_pkgs: Vec<PackageId> = (0..g.package_count())
        .map(PackageId)
        .filter(|&p| {
            let info = g.package_info(p);
            cargo_pkg_name(info.name) == pkg_name
                && path_is_under(info.root.trim_matches('/'), root_rel)
        })
        .collect();

    if matching_pkgs.is_empty() {
        out.push(ConsumerAttribution {
            node: consumer,
            test_only,
            target: ResolvedTarget::Subtree {
                dir: root_rel.to_owned(),
                line,
            },
        });
        return;
    }

    // Workspace-level Cargo inputs read on every `cargo` invocation.
    for name in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain",
        "rust-toolchain.toml",
    ] {
        let p = turborepo_trace_graph::join_rel(root_rel, name);
        out.push(ConsumerAttribution {
            node: consumer,
            test_only,
            target: ResolvedTarget::File { path: p, line },
        });
    }
    out.push(ConsumerAttribution {
        node: consumer,
        test_only,
        target: ResolvedTarget::Subtree {
            dir: turborepo_trace_graph::join_rel(root_rel, ".cargo"),
            line,
        },
    });

    // Cargo loads all workspace member manifests before building a package.
    for manifest in &ws.manifest_nodes {
        if path_is_under(manifest, root_rel) {
            out.push(ConsumerAttribution {
                node: consumer,
                test_only,
                target: ResolvedTarget::File {
                    path: manifest.clone(),
                    line,
                },
            });
        }
    }

    // Transitive workspace crates compiled for `pkg_name`, plus any non-crate
    // files embedded/read by those crates.
    let closure = ws.transitive_cargo_build_deps(&matching_pkgs);
    for dep_pkg in closure {
        let dep_root = g.package_info(dep_pkg).root.trim_matches('/');
        if dep_root.is_empty() {
            if let Some(rs_nodes) = ws.pkg_rs_nodes.get(&dep_pkg) {
                for &rs_node in rs_nodes {
                    out.push(ConsumerAttribution {
                        node: consumer,
                        test_only,
                        target: ResolvedTarget::File {
                            path: g.path(rs_node).to_owned(),
                            line,
                        },
                    });
                }
            }
        } else {
            out.push(ConsumerAttribution {
                node: consumer,
                test_only,
                target: ResolvedTarget::Subtree {
                    dir: dep_root.to_owned(),
                    line,
                },
            });
        }
        if let Some(embeds) = ws.pkg_external_embeds.get(&dep_pkg) {
            for embed in embeds {
                out.push(ConsumerAttribution {
                    node: consumer,
                    test_only,
                    target: ResolvedTarget::File {
                        path: embed.clone(),
                        line,
                    },
                });
            }
        }
    }
}

#[derive(Clone)]
enum SymlinkScan {
    /// Additional repo-relative targets outside `rel` reached via symlinks
    /// inside `rel` (`(rel_path, is_dir)`).
    Resolved(Vec<(String, bool)>),
    /// Could not safely scan or resolve every symlink; fall back conservative.
    Conservative,
}

fn path_has_symlink_component(root: &Path, rel: &str) -> bool {
    let mut cur = root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        cur.push(seg);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

fn resolve_repo_symlink(canon_root: Option<&Path>, abs: &Path) -> Option<(String, bool)> {
    let canon_root = canon_root?;
    let target = std::fs::canonicalize(abs).ok()?;
    let rel = target.strip_prefix(canon_root).ok()?;
    let rel_str = rel.to_str()?.replace('\\', "/");
    let rel_str = rel_str.trim_matches('/').to_owned();
    let is_dir = target.is_dir();
    Some((rel_str, is_dir))
}

fn scan_dir_symlinks(root: &Path, canon_root: Option<&Path>, rel: &str) -> SymlinkScan {
    let start = root.join(rel);
    let mut stack = vec![start];
    let mut seen = 0usize;
    let mut aliases: Vec<(String, bool)> = Vec::new();
    let mut alias_set: HashSet<String> = HashSet::new();

    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return SymlinkScan::Conservative;
        };
        for entry in rd {
            let Ok(entry) = entry else {
                return SymlinkScan::Conservative;
            };
            seen += 1;
            if seen > MAX_SYMLINK_SCAN {
                return SymlinkScan::Conservative;
            }
            let Ok(ft) = entry.file_type() else {
                return SymlinkScan::Conservative;
            };
            if ft.is_symlink() {
                let Some((target_rel, is_dir)) = resolve_repo_symlink(canon_root, &entry.path())
                else {
                    return SymlinkScan::Conservative;
                };
                if !path_is_under(&target_rel, rel) && alias_set.insert(target_rel.clone()) {
                    aliases.push((target_rel, is_dir));
                }
            } else if ft.is_dir() {
                let name = entry.file_name();
                if name != ".git" && name != "target" && name != "node_modules" {
                    stack.push(entry.path());
                }
            }
        }
    }

    SymlinkScan::Resolved(aliases)
}

fn read_source_cached(
    root: &Path,
    path: &str,
    node: NodeId,
    cache: &mut HashMap<NodeId, Option<Arc<Vec<u8>>>>,
) -> Option<Arc<Vec<u8>>> {
    if let Some(cached) = cache.get(&node) {
        return cached.clone();
    }
    let abs = root.join(path);
    let data = std::fs::metadata(&abs)
        .ok()
        .filter(|m| m.is_file() && m.len() <= MAX_SOURCE_BYTES)
        .and_then(|_| std::fs::read(&abs).ok())
        .map(Arc::new);
    cache.insert(node, data.clone());
    data
}

fn use_targets_origin(
    segments: &[String],
    same_pkg: bool,
    crate_roots: &[String],
    mod_hint: Option<&str>,
) -> bool {
    let Some(first) = segments.first().map(String::as_str) else {
        return false;
    };
    if crate_roots.iter().any(|c| c == first) {
        return true;
    }
    if same_pkg {
        if matches!(first, "crate" | "self" | "super") {
            return true;
        }
        if mod_hint.is_some_and(|m| first == m) {
            return true;
        }
    }
    false
}

fn dep_renames(
    g: &Graph,
    root: &Path,
    pkg: PackageId,
    origin_pkg_name: &str,
    cache: &mut HashMap<(PackageId, String), Vec<String>>,
) -> Vec<String> {
    let key = (pkg, origin_pkg_name.to_owned());
    if let Some(found) = cache.get(&key) {
        return found.clone();
    }
    let info = g.package_info(pkg);
    let manifest_path = if info.root.trim_matches('/').is_empty() {
        root.join("Cargo.toml")
    } else {
        root.join(info.root.trim_matches('/')).join("Cargo.toml")
    };
    let found = read_dep_renames(&manifest_path, origin_pkg_name);
    cache.insert(key, found.clone());
    found
}

fn read_lib_crate_name(manifest: &Path) -> Option<String> {
    let text = std::fs::read_to_string(manifest).ok()?;
    let mut in_lib = false;
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_lib = line == "[lib]";
            continue;
        }
        if in_lib
            && let Some(rest) = line.strip_prefix("name")
            && let Some(rhs) = rest.trim_start().strip_prefix('=')
            && let Some(val) = unquote_toml_string(rhs.trim())
        {
            return Some(val);
        }
    }
    None
}

fn read_dep_renames(manifest: &Path, target_pkg: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(manifest) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut in_deps = false;
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_deps = line.contains("dependencies");
            continue;
        }
        if !in_deps || !line.contains("package") || !line.contains(target_pkg) {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let alias = lhs.trim().trim_matches('"').trim_matches('\'');
        if alias.is_empty() {
            continue;
        }
        if rhs.contains(&format!("\"{target_pkg}\"")) || rhs.contains(&format!("'{target_pkg}'")) {
            let ident = alias.replace('-', "_");
            if !out.contains(&ident) {
                out.push(ident);
            }
        }
    }
    out
}

fn unquote_toml_string(s: &str) -> Option<String> {
    let inner = s
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')))?;
    Some(inner.to_owned())
}

fn module_hint(path: &str) -> Option<String> {
    let file = path.rsplit('/').next()?;
    if file == "lib.rs" || file == "main.rs" {
        return None;
    }
    if file == "mod.rs" {
        let parent = path.rsplit_once('/')?.0;
        let dir = parent.rsplit('/').next()?;
        return (!dir.is_empty()).then(|| dir.to_owned());
    }
    file.strip_suffix(".rs")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_test_dir_path(path: &str) -> bool {
    path.split('/')
        .any(|seg| matches!(seg, "tests" | "benches"))
}

fn climbs_above_repo(rel: &str) -> bool {
    rel == ".." || rel.starts_with("../")
}

fn path_is_under(path: &str, dir: &str) -> bool {
    let path = path.trim_matches('/');
    let dir = dir.trim_matches('/');
    if dir.is_empty() {
        return true;
    }
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn cargo_pkg_name(raw: &str) -> &str {
    raw.strip_prefix("crates:")
        .or_else(|| raw.strip_prefix("cargo:"))
        .unwrap_or(raw)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}
