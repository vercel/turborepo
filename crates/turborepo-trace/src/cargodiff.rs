//! A workspace dependency is a template, not a dependency of every member.
//! Keep the changed manifest as a file: only the implicit workspace links and
//! resolution inputs of members that do not inherit the changed keys can go.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
use turborepo_trace_graph::{Change, ChangeKind, GraphView, NodeId, Patch, RefKind};
use turborepo_trace_lang_rust::manifest::{Manifest, local_dependency_changes};
use turborepo_trace_store::Graph;

use crate::lockdiff::Git;

/// `Patch::cut` removes every base edge between the two files. An explicit
/// read, including `include_str!`, must survive alongside the Cargo links.
fn implicit_reader(g: &Graph, n: NodeId, workspace: NodeId) -> Option<NodeId> {
    let mut member = None;
    let mut inherited = false;
    for edge in g.out_edges(n) {
        if edge.to == Some(workspace) {
            match (edge.kind(), edge.specifier) {
                (RefKind::Manifest, Some("workspace Cargo.toml")) => inherited = true,
                (RefKind::FsRead, Some(label))
                    if edge.attr.is_config() && label.starts_with("cargo-test:config ") => {}
                _ => return None,
            }
        } else if edge.kind() == RefKind::Manifest && edge.specifier == Some("Cargo.toml") {
            member = edge.to;
        }
    }
    member.filter(|_| inherited)
}

pub(crate) fn spare(
    root: &Path,
    g: &Graph,
    changes: &[Change],
    git: Option<&Git>,
    plan: Option<&crate::api::cargo::TestPlan>,
    patch: &mut Patch,
) -> Vec<(String, Vec<NodeId>)> {
    let Some(git) = git else { return Vec::new() };
    let manifests: Vec<_> = changes
        .iter()
        .filter(|c| c.path.rsplit('/').next() == Some("Cargo.toml"))
        .collect();
    if manifests.is_empty() {
        return Vec::new();
    }
    let changed: HashSet<_> = manifests.iter().map(|c| c.path.as_str()).collect();
    let modified: Vec<_> = manifests
        .into_iter()
        .filter(|c| c.kind == ChangeKind::Modified)
        .map(|c| c.path.as_str())
        .collect();
    git.preload(&modified);
    let mut spared = Vec::new();
    let read = |path: &str| read_regular_file_bounded(root.join(path), MAX_CONFIG_FILE_BYTES).ok();
    for path in modified {
        let Some(ws) = g.node_by_path(path) else {
            continue;
        };
        let Some(keys) = git
            .show_config(path)
            .zip(read(path))
            .and_then(|(a, b)| local_dependency_changes(&a, &b))
        else {
            continue;
        };
        // A changed member can enable a feature in an unchanged dependency.
        // The root manifest alone cannot tell us which crates Cargo unifies.
        if changed.len() > 1
            && (path != "Cargo.toml" || !plan.is_some_and(|p| p.same_features(root, git)))
        {
            continue;
        }
        let mut members = HashMap::new();
        let mut nodes = Vec::new();
        g.input_lookup(path, &mut |n| {
            let Some(member) = implicit_reader(g, n, ws) else {
                return;
            };
            let unaffected = members.entry(member).or_insert_with(|| {
                let path = g.path(member);
                // A changed member may have inherited the key at the base.
                if changed.contains(path) {
                    return false;
                }
                read(path)
                    .and_then(|text| Manifest::parse(Path::new(path).parent()?, &text).ok())
                    .is_some_and(|m| {
                        m.is_package()
                            && m.inherited.iter().all(|&i| !keys.contains(&m.deps[i].key))
                    })
            });
            if *unaffected {
                patch.cut(n, ws);
                nodes.push(n);
            }
        });
        if !nodes.is_empty() {
            nodes.sort_unstable();
            spared.push((path.to_owned(), nodes));
        }
    }
    spared
}
