//! Shadow-only graph refinement for manifest-relative includes inside exported
//! Rust `macro_rules!` definitions.
//!
//! Bridges the pure workspace macro resolver in
//! [`turborepo_trace_lang_rust::macros`] to a composed
//! [`turborepo_trace_store::Graph`] and [`turborepo_trace_graph::Patch`].
//!
//! This module is intentionally opt-in and shadow-only: default enforced
//! selection paths do not call it, leaving execution policy to the executor and
//! validation tasks.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use turborepo_trace_core::{Fact, Span as CoreSpan, TraceOptions};
use turborepo_trace_graph::{
    Effect, GraphView, NodeId, Origin, Patch, RefKind, Span as GraphSpan, UncertaintyKind,
};
use turborepo_trace_lang_rust::{
    macros::{
        MacroFact, MacroFileNode, MacroRefinementPlan, MacroWorkspaceInput,
        package_dir_from_manifest_path, parse_package_edge_ident, probe_path_on_disk,
    },
    manifest::Manifest,
};
use turborepo_trace_store::Graph;

use crate::api::cargo::TestPlan;

/// Applies shadow-only macro include refinement to `patch` and returns the
/// underlying resolution plan for auditing.
///
/// Leaves `patch` untouched when the graph contains no exported Rust macros
/// with manifest-relative or unsupported includes.
pub(crate) fn refine_patch(
    root: &Path,
    g: &Graph,
    stale_graph: bool,
    cargo: Option<&TestPlan>,
    patch: &mut Patch,
) -> MacroRefinementPlan {
    // Fast path: collect stored macro facts and bail out immediately if no
    // exported macro carries any include sites.
    let mut facts_by_node: HashMap<u32, Vec<MacroFact>> = HashMap::new();
    let mut has_exported_macro_include = false;
    g.for_each_fact(MacroFact::TAG, &mut |n, raw| {
        if let Some(fact) = MacroFact::decode(raw) {
            if let MacroFact::Def(ref d) = fact
                && d.exported
                && !d.includes.is_empty()
            {
                has_exported_macro_include = true;
            }
            facts_by_node.entry(n.0).or_default().push(fact);
        }
    });
    if !has_exported_macro_include {
        return MacroRefinementPlan::default();
    }

    // Cache proc-macro status per package directory; unreadable or unparseable
    // manifests conservatively report `None` so affected packages fall back.
    let mut manifest_proc_macro: HashMap<String, Option<bool>> = HashMap::new();
    let mut check_manifest = |pkg_dir: &str| -> Option<bool> {
        if let Some(&cached) = manifest_proc_macro.get(pkg_dir) {
            return cached;
        }
        let manifest_path = if pkg_dir.is_empty() {
            root.join("Cargo.toml")
        } else {
            root.join(pkg_dir).join("Cargo.toml")
        };
        let dir = manifest_path.parent().unwrap_or(root);
        let parsed = std::fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|text| Manifest::parse(dir, &text).ok())
            .map(|m| m.lib.as_ref().is_some_and(|l| l.proc_macro));
        manifest_proc_macro.insert(pkg_dir.to_owned(), parsed);
        parsed
    };

    let node_count = g.node_count() as usize;
    let mut files = Vec::with_capacity(node_count);

    for idx in 0..node_count {
        let n = NodeId(idx as u32);
        let path = g.path(n).to_owned();
        let is_rust = !g.is_external(n) && g.lang(n) == Some("rust");
        let facts = facts_by_node.remove(&(idx as u32)).unwrap_or_default();

        // Collect macro-definition include spans so a decoy `Embed` edge to a
        // `.rs` file is never misclassified as a normal module child.
        let mut macro_inc_spans: HashSet<GraphSpan> = HashSet::new();
        for fact in &facts {
            if let MacroFact::Def(d) = fact {
                for inc in &d.includes {
                    let sp = inc.span();
                    macro_inc_spans.insert(GraphSpan {
                        start: sp.start,
                        end: sp.end,
                    });
                }
            }
        }

        let mut package_dir: Option<String> = None;
        let mut has_package_edge = false;
        let mut package_deps: Vec<(String, usize)> = Vec::new();
        let mut seen_deps: HashSet<(String, usize)> = HashSet::new();
        let mut mod_children: Vec<usize> = Vec::new();
        let mut embed_children: Vec<(usize, Option<CoreSpan>)> = Vec::new();

        if let Some(plan) = cargo
            && let Some(externs) = plan.externs.get(&path)
        {
            for (extern_name, target_path) in externs {
                if let Some(to) = g.node_by_path(target_path) {
                    let ident = extern_name.replace('-', "_");
                    if seen_deps.insert((ident.clone(), to.index())) {
                        package_deps.push((ident, to.index()));
                    }
                }
            }
        }

        for edge in g.out_edges(n) {
            match edge.kind() {
                RefKind::Manifest if edge.specifier == Some("Cargo.toml") => {
                    if let Some(to) = edge.to {
                        package_dir = package_dir_from_manifest_path(g.path(to));
                    }
                }
                RefKind::Package => {
                    has_package_edge = true;
                    if let Some(to) = edge.to
                        && !g.is_external(to)
                        && let Some(spec) = edge.specifier
                        && let Some(ident) = parse_package_edge_ident(spec)
                        && seen_deps.insert((ident.clone(), to.index()))
                    {
                        package_deps.push((ident, to.index()));
                    }
                }
                RefKind::Mod => {
                    if let Some(to) = edge.to
                        && !g.is_external(to)
                    {
                        let core_span = edge.span.map(|s| CoreSpan::new(s.start, s.end));
                        mod_children.push(to.index());
                        embed_children.push((to.index(), core_span));
                    }
                }
                RefKind::Embed => {
                    if let Some(to) = edge.to
                        && !g.is_external(to)
                    {
                        let core_span = edge.span.map(|s| CoreSpan::new(s.start, s.end));
                        embed_children.push((to.index(), core_span));
                        let is_macro_decoy =
                            edge.span.is_some_and(|sp| macro_inc_spans.contains(&sp));
                        if g.lang(to) == Some("rust") && !is_macro_decoy {
                            mod_children.push(to.index());
                        }
                    }
                }
                _ => {}
            }
        }

        let mut is_proc_macro_crate = false;
        if is_rust && let Some(dir) = package_dir.as_deref() {
            match check_manifest(dir) {
                Some(is_pm) => is_proc_macro_crate = is_pm,
                None => {
                    // Missing or unreadable manifest: drop package_dir so
                    // the resolver triggers `FallbackReason::StaleEvidence`.
                    package_dir = None;
                }
            }
        }

        let mut unresolved_spans = Vec::new();
        let mut has_parse_incomplete = false;
        for u in g.uncertainties(n) {
            match u.kind {
                UncertaintyKind::UnresolvedSpecifier => {
                    if let Some(sp) = u.span {
                        unresolved_spans.push(CoreSpan::new(sp.start, sp.end));
                    }
                }
                UncertaintyKind::ParseIncomplete => {
                    has_parse_incomplete = true;
                }
                _ => {}
            }
        }

        let is_crate_root =
            has_package_edge || cargo.is_some_and(|plan| plan.is_target_root(&path));

        files.push(MacroFileNode {
            path,
            is_rust,
            is_crate_root,
            package_dir,
            is_proc_macro_crate,
            facts,
            has_parse_incomplete,
            package_deps,
            mod_children,
            embed_children,
            unresolved_spans,
        });
    }

    let probe = |rel: &str| probe_path_on_disk(root, rel);
    let input = MacroWorkspaceInput {
        stale_graph,
        files,
        options: TraceOptions::default(),
        probe_file: &probe,
    };
    let plan = turborepo_trace_lang_rust::macros::resolve(&input);
    apply_plan(g, &plan, patch);
    plan
}

fn apply_plan(g: &Graph, plan: &MacroRefinementPlan, patch: &mut Patch) {
    for &(def_idx, core_span) in &plan.drop_uncertainties {
        let def_node = NodeId(def_idx as u32);
        let target_span = GraphSpan {
            start: core_span.start,
            end: core_span.end,
        };
        for u in g.uncertainties(def_node) {
            if u.kind == UncertaintyKind::UnresolvedSpecifier && u.span == Some(target_span) {
                patch.drop_uncertainty(def_node, u.kind, u.line, u.span);
            }
        }
    }

    for &(from_idx, to_idx) in &plan.cut_decoy_edges {
        patch.cut(NodeId(from_idx as u32), NodeId(to_idx as u32));
    }

    for (&node_idx, attr) in &plan.attributions {
        let node = NodeId(node_idx as u32);
        for path in &attr.inputs {
            patch.input(node, path);
        }
        for path in &attr.probes {
            patch.probe(node, path);
        }
    }

    for (node_idx, _reason, detail) in &plan.fallback_uncertainties {
        patch.add_uncertainty_from(
            NodeId(*node_idx as u32),
            UncertaintyKind::UnresolvedSpecifier,
            0,
            detail,
            Effect::Read,
            Origin::Unknown,
        );
    }
}
