//! Function analysis can only refine the test files already selected by trace.
//! The only executable result is a list of negative, exact libtest filters.

use std::{
    collections::{BTreeSet, HashSet},
    path::Path,
};

use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
use turborepo_scm::GitBase;
use turborepo_trace_graph::{Change, ChangeKind, ChangeSet, GraphView, RefKind};
use turborepo_trace_lang_rust::functions::{Index, Selection, standard_harness};
use turborepo_trace_store::Graph;

use crate::{
    api::{Reason, cargo::TestPlan},
    selection::{Document, Run},
};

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
            modified.insert(change.path.as_str());
        }
    }
    if modified.is_empty()
        || !base.blobs_fit(
            &modified.iter().copied().collect::<Vec<_>>(),
            MAX_CONFIG_FILE_BYTES,
        )
    {
        return None;
    }
    let mut selected = BTreeSet::new();
    for test in doc.packages.iter().flat_map(|p| &p.selected) {
        if !test.frameworks.iter().any(|f| f == "cargo-test") {
            continue;
        }
        if !matches!(
            test.reason,
            Reason::TestChanged | Reason::FileChanged { .. }
        ) {
            return None;
        }
        selected.insert(test.path.as_str());
    }
    let isolated = selected.len() == 1
        && selected == modified
        && changes.iter().all(|c| inputs.test_body_edit(graph, c));
    // A reader outside the test binary can still require its own harness.
    // Never filter that harness using only the edited test's references.
    if inputs
        .seeds
        .iter()
        .any(|(n, _)| graph.lang(*n) != Some("task-members"))
        && !isolated
    {
        return None;
    }
    if selected.is_empty() {
        return None;
    }
    let targets = match plan {
        Some(plan) => plan.harnesses(&selected)?,
        None => selected.clone(),
    };
    let read_base = base.reader()?;
    let links = base.links_at_base();
    let mut index = if isolated && targets.len() == 1 {
        let source = *selected.first()?;
        Index::isolated_test(fixture_reads(root, graph, source))
    } else {
        Index::default()
    };
    let mut budget = MAX_CONFIG_FILE_BYTES;
    let mut seen = HashSet::new();
    let mut manifests = HashSet::new();
    let mut covered = BTreeSet::new();
    let mut has_docs = false;
    for target in targets {
        let doctests = plan.is_some_and(|p| p.runs_doctests(target));
        let entry = graph.node_by_path(target)?;
        if let Some(plan) = plan {
            for (name, library) in plan.externs.get(target).into_iter().flatten() {
                index.add_dependency(target, name, library);
            }
        } else {
            // Standalone `trace affected` has no Cargo unit graph. Only use
            // library edges already resolved by RustResolver::dep_edge.
            for edge in graph
                .out_edges(entry)
                .filter(|e| e.kind() == RefKind::Package)
            {
                let (Some(to), Some(label)) = (edge.to, edge.specifier) else {
                    continue;
                };
                if let Some(name) = label
                    .strip_prefix("crate ")
                    .or_else(|| label.strip_prefix("lib "))
                    .and_then(|s| s.split_whitespace().next())
                {
                    index.add_dependency(target, &name.replace('-', "_"), graph.path(to));
                }
            }
        }
        let dir = crate::rustnames::crate_dir(graph, entry)?;
        if manifests.insert(dir.clone()) {
            let package = root.join(&dir);
            let manifest =
                read_regular_file_bounded(package.join("Cargo.toml"), MAX_CONFIG_FILE_BYTES)
                    .ok()?;
            if !standard_harness(&manifest) || package.join("build.rs").try_exists().ok()? {
                return None;
            }
        }
        let folder = target.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut pending = vec![(entry, String::new(), folder.to_owned(), false)];
        while let Some((id, module, dir, cfg_test)) = pending.pop() {
            if seen.len() >= 256 || !seen.insert(id) || graph.is_external(id) {
                return None;
            }
            let path = graph.path(id);
            if links.iter().any(|link| path == link) {
                return None;
            }
            let text = read_regular_file_bounded(root.join(path), budget).ok()?;
            budget -= text.len() as u64;
            // Rustdoc supplies its own test names. Don't reinterpret a skip
            // substring if it might also have matched a documentation test.
            has_docs |= doctests
                && ["///", "//!", "/**", "/*!", "doc"]
                    .iter()
                    .any(|marker| text.contains(marker));
            let old = if modified.contains(path) {
                covered.insert(path);
                Some(String::from_utf8(read_base(path)?).ok()?)
            } else {
                None
            };
            let children =
                index.add_with_cfg_test(target, &module, &text, old.as_deref(), cfg_test)?;
            for child in children {
                let rel = child.path.join("/");
                let base = if dir.is_empty() {
                    rel
                } else {
                    format!("{dir}/{rel}")
                };
                let child_id = match (
                    graph.node_by_path(&format!("{base}.rs")),
                    graph.node_by_path(&format!("{base}/mod.rs")),
                ) {
                    (Some(id), None) | (None, Some(id)) => id,
                    _ => return None,
                };
                if !graph
                    .out_edges(id)
                    .any(|edge| edge.to == Some(child_id) && edge.kind() == RefKind::Mod)
                {
                    return None;
                }
                pending.push((child_id, child.name, base, child.cfg_test));
            }
        }
    }
    if covered != modified {
        return None;
    }
    let mut result = index.finish(&selected)?;
    if has_docs || plan.is_none() {
        result.harness_names = None;
    }
    Some(result)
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
