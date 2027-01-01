//! Function analysis refines Cargo test targets already selected by trace.
//!
//! Each target is analyzed over its own proven-complete dependency and module
//! closure rather than one workspace-wide pool, so an opaque or incomplete
//! target fails open without forcing disjoint targets to fall back. Shared
//! Cargo invocation filters (`skip_exact` and `harness_names`) are emitted only
//! when every harness sharing that invocation is proven complete, because
//! `cargo test -- --exact --skip=<name>` applies across every harness in the
//! invocation.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
};

use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
use turborepo_scm::GitBase;
use turborepo_trace_graph::{Change, ChangeKind, ChangeSet, GraphView, NodeId, RefKind};
use turborepo_trace_lang_rust::functions::{Index, Selection, TargetOutcome, standard_harness};
use turborepo_trace_store::Graph;

use crate::{
    api::{Reason, cargo::TestPlan},
    selection::{Document, Run},
};

struct TargetRecord<'a> {
    eligible_reason: bool,
    required_paths: BTreeSet<&'a str>,
}

/// Precomputed forward reachability over the trace graph and Cargo unit graph.
/// Because `refine` caps modified files at 128, each node's reachable modified
/// set fits in a single `u128` bitmask built in one O(V + E) reverse pass.
struct Reachability<'a> {
    modified: Vec<&'a str>,
    index_by_path: HashMap<&'a str, u32>,
    incomplete: HashSet<NodeId>,
    masks: HashMap<NodeId, u128>,
}

impl<'a> Reachability<'a> {
    fn build(
        graph: &Graph,
        plan: Option<&TestPlan>,
        seeds: impl IntoIterator<Item = NodeId>,
        modified: BTreeSet<&'a str>,
    ) -> Option<Self> {
        let modified: Vec<&'a str> = modified.into_iter().collect();
        debug_assert!(modified.len() <= 128);
        let mut index_by_path = HashMap::with_capacity(modified.len());
        let mut modified_nodes = Vec::with_capacity(modified.len());
        for (bit, &path) in modified.iter().enumerate() {
            let id = graph.node_by_path(path)?;
            index_by_path.insert(path, bit as u32);
            modified_nodes.push((bit as u32, id));
        }

        let mut visited = HashSet::new();
        let mut pending = Vec::new();
        for seed in seeds {
            if !graph.is_external(seed) && visited.insert(seed) {
                pending.push(seed);
            }
        }

        let mut rev: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        let mut incomplete_seeds = Vec::new();
        while let Some(id) = pending.pop() {
            for edge in graph.out_edges(id) {
                match edge.to {
                    Some(to) => {
                        if !graph.is_external(to) {
                            rev.entry(to).or_default().push(id);
                            if visited.insert(to) {
                                pending.push(to);
                            }
                        }
                    }
                    None if matches!(edge.kind(), RefKind::Package | RefKind::Mod) => {
                        incomplete_seeds.push(id);
                    }
                    None => {}
                }
            }
            if let Some(plan) = plan
                && let Some(deps) = plan.deps(graph.path(id))
            {
                for (dep_path, _) in deps {
                    match graph.node_by_path(dep_path) {
                        Some(to) => {
                            if !graph.is_external(to) {
                                rev.entry(to).or_default().push(id);
                                if visited.insert(to) {
                                    pending.push(to);
                                }
                            }
                        }
                        None => incomplete_seeds.push(id),
                    }
                }
            }
        }

        let mut incomplete = HashSet::new();
        let mut stack = Vec::new();
        for seed in incomplete_seeds {
            if incomplete.insert(seed) {
                stack.push(seed);
            }
        }
        while let Some(id) = stack.pop() {
            for &pred in rev.get(&id).into_iter().flatten() {
                if incomplete.insert(pred) {
                    stack.push(pred);
                }
            }
        }

        let mut masks: HashMap<NodeId, u128> = HashMap::new();
        for (bit, mod_id) in modified_nodes {
            if !visited.contains(&mod_id) {
                continue;
            }
            let flag = 1u128 << bit;
            let mut work = vec![mod_id];
            *masks.entry(mod_id).or_default() |= flag;
            while let Some(id) = work.pop() {
                for &pred in rev.get(&id).into_iter().flatten() {
                    let entry = masks.entry(pred).or_default();
                    if (*entry & flag) == 0 {
                        *entry |= flag;
                        work.push(pred);
                    }
                }
            }
        }

        Some(Self {
            modified,
            index_by_path,
            incomplete,
            masks,
        })
    }

    fn mask(&self, node: NodeId) -> Option<u128> {
        if self.incomplete.contains(&node) {
            return None;
        }
        Some(self.masks.get(&node).copied().unwrap_or(0))
    }

    fn bit(&self, path: &str) -> Option<u128> {
        self.index_by_path.get(path).map(|&bit| 1u128 << bit)
    }

    fn paths_for_mask(&self, mut mask: u128) -> Vec<&'a str> {
        let mut out = Vec::with_capacity(mask.count_ones() as usize);
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            out.push(self.modified[bit]);
            mask &= mask - 1;
        }
        out
    }
}

struct ClosureContext<'a> {
    root: &'a Path,
    graph: &'a Graph,
    base: &'a GitBase,
    changes: &'a [Change],
    inputs: &'a ChangeSet,
    plan: Option<&'a TestPlan>,
    reach: Reachability<'a>,
    seed_nodes: &'a HashSet<NodeId>,
    links: &'a [String],
    read_base: &'a dyn Fn(&str) -> Option<Vec<u8>>,
    manifest_ok: RefCell<HashMap<String, bool>>,
    worktree_files: RefCell<HashMap<&'a str, Option<String>>>,
    base_files: RefCell<HashMap<&'a str, Option<String>>>,
}

impl<'a> ClosureContext<'a> {
    fn crate_manifest_ok(&self, dir: &str) -> bool {
        if let Some(&ok) = self.manifest_ok.borrow().get(dir) {
            return ok;
        }
        let package = self.root.join(dir);
        let ok = read_regular_file_bounded(package.join("Cargo.toml"), MAX_CONFIG_FILE_BYTES)
            .ok()
            .zip(package.join("build.rs").try_exists().ok())
            .is_some_and(|(manifest, has_build_rs)| standard_harness(&manifest) && !has_build_rs);
        self.manifest_ok.borrow_mut().insert(dir.to_owned(), ok);
        ok
    }

    fn read_worktree_file(&self, path: &'a str, budget: &mut u64) -> Option<String> {
        if let Some(cached) = self.worktree_files.borrow().get(path) {
            let text = cached.as_ref()?;
            let len = text.len() as u64;
            if len > *budget {
                return None;
            }
            *budget -= len;
            return Some(text.clone());
        }
        let loaded = read_regular_file_bounded(self.root.join(path), MAX_CONFIG_FILE_BYTES).ok();
        let result = loaded.as_ref().and_then(|text| {
            let len = text.len() as u64;
            if len > *budget {
                return None;
            }
            *budget -= len;
            Some(text.clone())
        });
        self.worktree_files.borrow_mut().insert(path, loaded);
        result
    }

    fn read_base_file(&self, path: &'a str) -> Option<String> {
        if let Some(cached) = self.base_files.borrow().get(path) {
            return cached.clone();
        }
        let loaded = (self.read_base)(path).and_then(|bytes| String::from_utf8(bytes).ok());
        self.base_files.borrow_mut().insert(path, loaded.clone());
        loaded
    }
}

pub(super) fn refine(
    root: &Path,
    graph: &Graph,
    base: &GitBase,
    changes: &[Change],
    inputs: &ChangeSet,
    plan: Option<&TestPlan>,
    doc: &Document,
) -> Option<Selection> {
    if doc.run == Run::All || changes.is_empty() || changes.len() > 128 {
        return None;
    }
    let mut modified = BTreeSet::new();
    for change in changes {
        if change.kind != ChangeKind::Modified || !change.path.ends_with(".rs") {
            return None;
        }
        if !inputs.text_edit(graph, change) {
            // A modified Rust file missing from the trace graph makes modified
            // reachability incomplete across the workspace.
            graph.node_by_path(change.path.as_str())?;
            modified.insert(change.path.as_str());
        }
    }
    if modified.is_empty() {
        return None;
    }

    let mut selected: BTreeMap<&str, TargetRecord<'_>> = BTreeMap::new();
    for test in doc.packages.iter().flat_map(|p| &p.selected) {
        if !test.frameworks.iter().any(|f| f == "cargo-test") {
            continue;
        }
        let record = selected
            .entry(test.path.as_str())
            .or_insert_with(|| TargetRecord {
                eligible_reason: true,
                required_paths: BTreeSet::new(),
            });
        match &test.reason {
            Reason::TestChanged => {
                record.required_paths.insert(test.path.as_str());
            }
            Reason::FileChanged { file_path } => {
                record.required_paths.insert(file_path.as_str());
            }
            _ => {
                record.eligible_reason = false;
            }
        }
    }
    if selected.is_empty() {
        return None;
    }

    let seed_nodes: HashSet<NodeId> = inputs
        .seeds
        .iter()
        .filter(|(n, _)| graph.lang(*n) != Some("task-members"))
        .map(|(n, _)| *n)
        .collect();

    let selected_paths: BTreeSet<&str> = selected.keys().copied().collect();
    let invocation_harnesses = plan.and_then(|p| p.harnesses(&selected_paths));

    let mut targets_to_analyze = selected_paths;
    if let Some(harnesses) = &invocation_harnesses {
        targets_to_analyze.extend(harnesses.iter().copied());
    }

    let seed_target_ids: Vec<NodeId> = targets_to_analyze
        .iter()
        .filter_map(|path| graph.node_by_path(path))
        .collect();
    let reach = Reachability::build(graph, plan, seed_target_ids, modified)?;

    let read_base = base.reader()?;
    let links = base.links_at_base();
    let cx = ClosureContext {
        root,
        graph,
        base,
        changes,
        inputs,
        plan,
        reach,
        seed_nodes: &seed_nodes,
        links: &links,
        read_base: &read_base,
        manifest_ok: RefCell::new(HashMap::new()),
        worktree_files: RefCell::new(HashMap::new()),
        base_files: RefCell::new(HashMap::new()),
    };

    let mut selected_functions = BTreeMap::new();
    let mut all_harnesses_complete = plan.is_some() && invocation_harnesses.is_some();
    let mut any_docs = false;
    let mut invocation_harness_names = BTreeSet::new();
    let mut invocation_live = BTreeSet::new();
    let mut invocation_skip_candidates = BTreeSet::new();

    for target in targets_to_analyze {
        let record = selected.get(target);
        let in_invocation = invocation_harnesses
            .as_ref()
            .is_some_and(|harnesses| harnesses.contains(target));
        match analyze_target_closure(&cx, target, record) {
            Some((outcome, has_docs)) => {
                if record.is_some() && !outcome.skip.is_empty() {
                    selected_functions.insert(target.to_owned(), outcome.selected.clone());
                }
                if in_invocation {
                    any_docs |= has_docs;
                    invocation_harness_names.extend(outcome.harness_names);
                    invocation_live.extend(outcome.selected);
                    if record.is_some() {
                        invocation_skip_candidates.extend(outcome.skip);
                    }
                }
            }
            None => {
                if in_invocation {
                    all_harnesses_complete = false;
                }
            }
        }
    }

    // Shared Cargo invocations pass `--exact --skip=<name>` to every harness.
    // Emit those filters only when every harness in the invocation is proven
    // complete and no live test in any harness shares a skipped name.
    let (skip, harness_names) = if all_harnesses_complete {
        invocation_skip_candidates.retain(|name| !invocation_live.contains(name));
        if Selection::fits_skip_budget(&invocation_skip_candidates) {
            let names = (!any_docs).then_some(invocation_harness_names);
            (invocation_skip_candidates, names)
        } else {
            (BTreeSet::new(), None)
        }
    } else {
        (BTreeSet::new(), None)
    };

    if selected_functions.is_empty() && skip.is_empty() {
        return None;
    }
    Some(Selection {
        skip,
        harness_names,
        selected: selected_functions,
    })
}

fn analyze_target_closure(
    cx: &ClosureContext<'_>,
    target: &str,
    record: Option<&TargetRecord<'_>>,
) -> Option<(TargetOutcome, bool)> {
    let is_selected = record.is_some();
    if let Some(rec) = record
        && !rec.eligible_reason
    {
        return None;
    }
    let entry = cx.graph.node_by_path(target)?;
    if cx.graph.is_external(entry) {
        return None;
    }
    if let Some(plan) = cx.plan
        && !plan.has_root(target)
    {
        return None;
    }

    let mut expected_mask = cx.reach.mask(entry)?;
    if let Some(rec) = record {
        for &required in &rec.required_paths {
            expected_mask |= cx.reach.bit(required)?;
        }
    }
    if is_selected && expected_mask == 0 {
        return None;
    }
    if expected_mask != 0 {
        let expected_paths = cx.reach.paths_for_mask(expected_mask);
        if !cx.base.blobs_fit(&expected_paths, MAX_CONFIG_FILE_BYTES) {
            return None;
        }
    }

    let (closure_roots, extern_deps) =
        affected_dependency_closure(cx.graph, cx.plan, &cx.reach, target)?;

    // Reject opaque crates (custom harness or build.rs) before reading or
    // parsing any source files in this closure.
    let mut ordered_roots = Vec::with_capacity(closure_roots.len());
    for crate_root in closure_roots {
        let crate_entry = cx.graph.node_by_path(crate_root)?;
        let dir = crate::rustnames::crate_dir(cx.graph, crate_entry)?;
        if !cx.crate_manifest_ok(&dir) {
            return None;
        }
        let is_modified_root = cx.reach.bit(crate_root).is_some();
        ordered_roots.push((crate_root, crate_entry, is_modified_root));
    }
    // Parse modified crate roots first so an unsupported syntax/construct in a
    // shared modified dependency fails fast for every downstream target.
    ordered_roots.sort_by_key(|(_, _, is_modified_root)| !*is_modified_root);

    let isolated_target = is_selected
        && expected_mask.count_ones() == 1
        && cx.reach.bit(target) == Some(expected_mask)
        && cx
            .changes
            .iter()
            .filter(|c| c.path == target)
            .all(|c| cx.inputs.test_body_edit(cx.graph, c));

    let mut index = if isolated_target && ordered_roots.len() == 1 {
        Index::isolated_test_target(target, fixture_reads(cx.root, cx.graph, target))
    } else {
        Index::default()
    };
    for (from, name, library) in extern_deps {
        index.add_dependency(from, &name, library);
    }

    let mut budget = MAX_CONFIG_FILE_BYTES;
    let mut seen = HashSet::new();
    let mut covered_mask = 0u128;
    let mut has_docs = false;

    for (crate_root, crate_entry, _) in ordered_roots {
        let doctests = crate_root == target && cx.plan.is_some_and(|p| p.runs_doctests(crate_root));
        let folder = crate_root.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut pending = vec![(crate_entry, String::new(), folder.to_owned(), false)];
        while let Some((id, module, dir, cfg_test)) = pending.pop() {
            if seen.len() >= 256 || !seen.insert(id) || cx.graph.is_external(id) {
                return None;
            }
            // A reader outside an isolated test binary can observe source bytes
            // in ways function call-graph analysis does not model.
            if cx.seed_nodes.contains(&id) && !(isolated_target && id == entry) {
                return None;
            }
            if cx
                .graph
                .out_edges(id)
                .any(|edge| edge.kind() == RefKind::Mod && edge.to.is_none())
            {
                return None;
            }
            let path = cx.graph.path(id);
            if cx.links.iter().any(|link| path == link) {
                return None;
            }
            let text = cx.read_worktree_file(path, &mut budget)?;
            // Rustdoc supplies its own test names. Don't reinterpret a skip
            // substring if it might also have matched a documentation test.
            has_docs |= doctests
                && ["///", "//!", "/**", "/*!", "doc"]
                    .iter()
                    .any(|marker| text.contains(marker));
            let old = if let Some(bit) = cx.reach.bit(path) {
                covered_mask |= bit;
                Some(cx.read_base_file(path)?)
            } else {
                None
            };
            let children =
                index.add_with_cfg_test(crate_root, &module, &text, old.as_deref(), cfg_test)?;
            for child in children {
                let rel = child.path.join("/");
                let base = if dir.is_empty() {
                    rel
                } else {
                    format!("{dir}/{rel}")
                };
                let child_id = match (
                    cx.graph.node_by_path(&format!("{base}.rs")),
                    cx.graph.node_by_path(&format!("{base}/mod.rs")),
                ) {
                    (Some(id), None) | (None, Some(id)) => id,
                    _ => return None,
                };
                if !cx
                    .graph
                    .out_edges(id)
                    .any(|edge| edge.to == Some(child_id) && edge.kind() == RefKind::Mod)
                {
                    return None;
                }
                pending.push((child_id, child.name, base, child.cfg_test));
            }
        }
    }

    if covered_mask != expected_mask {
        return None;
    }
    let outcome = index.finish_target(target, is_selected)?;
    Some((outcome, has_docs))
}

/// Workspace crate/target roots reachable from `target` that lie on a path to
/// at least one modified file, plus their extern crate bindings. Unmodified
/// dependencies that do not reach any edit remain external call roots in
/// `Index`, keeping callers live without forcing uninvoked libraries to parse.
#[allow(clippy::type_complexity)]
fn affected_dependency_closure<'a>(
    graph: &'a Graph,
    plan: Option<&'a TestPlan>,
    reach: &Reachability<'_>,
    target: &'a str,
) -> Option<(BTreeSet<&'a str>, Vec<(&'a str, String, &'a str)>)> {
    let mut roots = BTreeSet::from([target]);
    let mut externs = Vec::new();
    let mut pending = vec![target];
    while let Some(current) = pending.pop() {
        if let Some(plan) = plan {
            let deps = plan.deps(current)?;
            for (dep_path, _) in deps {
                let dep_id = graph.node_by_path(dep_path)?;
                if graph.is_external(dep_id) {
                    return None;
                }
                let dep_graph_path = graph.path(dep_id);
                if reach.mask(dep_id)? != 0 && roots.insert(dep_graph_path) {
                    pending.push(dep_graph_path);
                }
            }
            for (name, library) in plan.externs.get(current).into_iter().flatten() {
                externs.push((current, name.clone(), library.as_str()));
            }
        } else {
            // Standalone `trace affected` has no Cargo unit graph. Only use
            // library edges already resolved by RustResolver::dep_edge, and
            // fail open if any package dependency is unresolved.
            let current_id = graph.node_by_path(current)?;
            for edge in graph
                .out_edges(current_id)
                .filter(|e| e.kind() == RefKind::Package)
            {
                let to = edge.to?;
                if graph.is_external(to) {
                    continue;
                }
                let dep_path = graph.path(to);
                if reach.mask(to)? != 0 && roots.insert(dep_path) {
                    pending.push(dep_path);
                }
                if let Some(name) = edge.specifier.and_then(|label| {
                    label
                        .strip_prefix("crate ")
                        .or_else(|| label.strip_prefix("lib "))
                        .and_then(|s| s.split_whitespace().next())
                }) {
                    externs.push((current, name.replace('-', "_"), dep_path));
                }
            }
        }
    }
    Some((roots, externs))
}

/// An isolated test edit has exactly one modified source. A read is
/// independent only if its call site resolves to one other regular file.
/// Check identity as well as graph paths: fixtures can be links to the test.
fn fixture_reads(root: &Path, graph: &Graph, source: &str) -> BTreeSet<u32> {
    let mut reads = BTreeSet::new();
    let Some(id) = graph.node_by_path(source) else {
        return reads;
    };
    let mut seen = HashSet::new();
    for edge in graph.out_edges(id).filter(|e| e.kind() == RefKind::FsRead) {
        let Some(span) = edge.span else {
            continue;
        };
        if !seen.insert(span.start) {
            reads.remove(&span.start);
            continue;
        }
        if seen.len() > 256 {
            return BTreeSet::new();
        }
        let Some(to) = edge.to else {
            continue;
        };
        if to == id || graph.is_external(to) {
            continue;
        }
        let path = root.join(graph.path(to));
        if path.symlink_metadata().is_ok_and(|m| m.is_file())
            && matches!(same_file::is_same_file(root.join(source), &path), Ok(false))
        {
            reads.insert(span.start);
        }
    }
    for issue in graph.uncertainties(id) {
        if let Some(span) = issue.span {
            reads.remove(&span.start);
        }
    }
    reads
}
