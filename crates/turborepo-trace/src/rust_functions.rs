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
    collections::{BTreeMap, BTreeSet, HashSet},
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

struct ClosureContext<'a> {
    root: &'a Path,
    graph: &'a Graph,
    base: &'a GitBase,
    changes: &'a [Change],
    inputs: &'a ChangeSet,
    plan: Option<&'a TestPlan>,
    modified: &'a BTreeSet<&'a str>,
    seed_nodes: &'a HashSet<NodeId>,
    links: &'a [String],
    read_base: &'a dyn Fn(&str) -> Option<Vec<u8>>,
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

    let read_base = base.reader()?;
    let links = base.links_at_base();
    let cx = ClosureContext {
        root,
        graph,
        base,
        changes,
        inputs,
        plan,
        modified: &modified,
        seed_nodes: &seed_nodes,
        links: &links,
        read_base: &read_base,
    };

    let mut targets_to_analyze = selected_paths;
    if let Some(harnesses) = &invocation_harnesses {
        targets_to_analyze.extend(harnesses.iter().copied());
    }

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

    let mut expected_modified = reachable_modified(cx.graph, cx.plan, entry, cx.modified)?;
    if let Some(rec) = record {
        for &required in &rec.required_paths {
            if !cx.modified.contains(required) {
                return None;
            }
            expected_modified.insert(required);
        }
    }
    if is_selected && expected_modified.is_empty() {
        return None;
    }
    if !expected_modified.is_empty()
        && !cx.base.blobs_fit(
            &expected_modified.iter().copied().collect::<Vec<_>>(),
            MAX_CONFIG_FILE_BYTES,
        )
    {
        return None;
    }

    let (closure_roots, extern_deps) =
        affected_dependency_closure(cx.graph, cx.plan, target, cx.modified)?;

    let isolated_target = is_selected
        && expected_modified.len() == 1
        && expected_modified.contains(target)
        && cx
            .changes
            .iter()
            .filter(|c| c.path == target)
            .all(|c| cx.inputs.test_body_edit(cx.graph, c));

    let mut index = if isolated_target && closure_roots.len() == 1 {
        Index::isolated_test_target(target, fixture_reads(cx.root, cx.graph, target))
    } else {
        Index::default()
    };
    for (from, name, library) in extern_deps {
        index.add_dependency(from, &name, library);
    }

    let mut budget = MAX_CONFIG_FILE_BYTES;
    let mut seen = HashSet::new();
    let mut manifests = HashSet::new();
    let mut covered = BTreeSet::new();
    let mut has_docs = false;

    for crate_root in closure_roots {
        let doctests = crate_root == target && cx.plan.is_some_and(|p| p.runs_doctests(crate_root));
        let crate_entry = cx.graph.node_by_path(crate_root)?;
        let dir = crate::rustnames::crate_dir(cx.graph, crate_entry)?;
        if manifests.insert(dir.clone()) {
            let package = cx.root.join(&dir);
            let manifest =
                read_regular_file_bounded(package.join("Cargo.toml"), MAX_CONFIG_FILE_BYTES)
                    .ok()?;
            if !standard_harness(&manifest) || package.join("build.rs").try_exists().ok()? {
                return None;
            }
        }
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
            let text = read_regular_file_bounded(cx.root.join(path), budget).ok()?;
            budget -= text.len() as u64;
            // Rustdoc supplies its own test names. Don't reinterpret a skip
            // substring if it might also have matched a documentation test.
            has_docs |= doctests
                && ["///", "//!", "/**", "/*!", "doc"]
                    .iter()
                    .any(|marker| text.contains(marker));
            let old = if cx.modified.contains(path) {
                covered.insert(path);
                Some(String::from_utf8((cx.read_base)(path)?).ok()?)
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

    if covered != expected_modified {
        return None;
    }
    let outcome = index.finish_target(target, is_selected)?;
    Some((outcome, has_docs))
}

/// All modified files reachable from `start` through any trace graph edge or
/// Cargo unit-graph dependency. Returns `None` if an unresolved dependency or
/// module edge makes reachability incomplete.
fn reachable_modified<'a>(
    graph: &'a Graph,
    plan: Option<&TestPlan>,
    start: NodeId,
    modified: &BTreeSet<&'a str>,
) -> Option<BTreeSet<&'a str>> {
    let mut found = BTreeSet::new();
    let mut visited = HashSet::from([start]);
    let mut pending = vec![start];
    while let Some(id) = pending.pop() {
        let path = graph.path(id);
        if modified.contains(path) {
            found.insert(path);
        }
        for edge in graph.out_edges(id) {
            match edge.to {
                Some(to) => {
                    if !graph.is_external(to) && visited.insert(to) {
                        pending.push(to);
                    }
                }
                None if matches!(edge.kind(), RefKind::Package | RefKind::Mod) => {
                    return None;
                }
                None => {}
            }
        }
        if let Some(plan) = plan
            && let Some(deps) = plan.deps(path)
        {
            for (dep_path, _) in deps {
                let to = graph.node_by_path(dep_path)?;
                if !graph.is_external(to) && visited.insert(to) {
                    pending.push(to);
                }
            }
        }
    }
    Some(found)
}

/// Workspace crate/target roots reachable from `target` that lie on a path to
/// at least one modified file, plus their extern crate bindings. Unmodified
/// dependencies that do not reach any edit remain external call roots in
/// `Index`, keeping callers live without forcing uninvoked libraries to parse.
#[allow(clippy::type_complexity)]
fn affected_dependency_closure<'a>(
    graph: &'a Graph,
    plan: Option<&'a TestPlan>,
    target: &'a str,
    modified: &BTreeSet<&'a str>,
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
                if !reachable_modified(graph, Some(plan), dep_id, modified)?.is_empty()
                    && roots.insert(dep_graph_path)
                {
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
                if !reachable_modified(graph, None, to, modified)?.is_empty()
                    && roots.insert(dep_path)
                {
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
