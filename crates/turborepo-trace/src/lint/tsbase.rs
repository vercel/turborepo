//! The rule `tsconfig-base-not-found`: a tsconfig that extends a package that
//! is not installed.
//!
//! `tsc` takes `include`, `exclude` and the emit directories of a project from
//! its tsconfig and the configs that one extends. When a base is a package
//! (`"extends": "@acme/tsconfig/base.json"`) and the package is not there (a
//! tree without `node_modules`), the trace cannot know them: the task reads its
//! whole package, and every test that depends on the task (through its build
//! output, through another task) is selected when any file of the package
//! changes. The selection is sound and much larger than after an install.
//!
//! One finding per tsconfig and base, at the line of the `extends`. Its cost
//! is the tests that depend on the tasks that run `tsc` with the tsconfig; of
//! those, `exclusive` counts the ones that depend on no task of another
//! finding. The key is the base.

use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use turborepo_trace_graph::{GraphView, NodeId, NodeSet, output::missing_tsconfig_base};

use super::{Cost, Ctx, Derived, Finding};

const RULE: &str = "tsconfig-base-not-found";

/// The tsconfig that extends `base` for the task `task`, and the line that
/// says so: a configuration the task read (the one `-p` names, wherever it
/// is, and the shared configs it extends, also outside the directories above
/// the package); else a `tsconfig*.json` of the task's package, or of a
/// directory above it. The task itself, without a line, when none says so.
pub(crate) fn extending(root: &Path, g: &Derived<'_>, task: NodeId, base: &str) -> (String, u32) {
    let quoted = format!("\"{base}\"");
    let mut read: Vec<&str> = g
        .out_edges(task)
        .filter_map(|e| e.to)
        .map(|n| g.path(n))
        .chain(g.inputs(task))
        .filter(|p| p.ends_with(".json"))
        .collect();
    read.sort_unstable();
    read.dedup();
    for rel in read {
        let Ok(text) = std::fs::read_to_string(root.join(rel)) else {
            continue;
        };
        if let Some(i) = text.lines().position(|l| l.contains(&quoted)) {
            return (rel.to_owned(), i as u32 + 1);
        }
    }
    // `task:<package directory>#<name>`.
    let id = g.path(task);
    let package = id
        .split_once(':')
        .map_or(id, |x| x.1)
        .rsplit_once('#')
        .map_or("", |x| x.0)
        .trim_matches('/');
    let mut dir = Some(package);
    while let Some(d) = dir {
        let mut names: Vec<String> = std::fs::read_dir(root.join(d))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("tsconfig") && n.ends_with(".json"))
            .collect();
        names.sort_unstable();
        for name in names {
            let rel = if d.is_empty() {
                name
            } else {
                format!("{d}/{name}")
            };
            let Ok(text) = std::fs::read_to_string(root.join(&rel)) else {
                continue;
            };
            if let Some(i) = text.lines().position(|l| l.contains(&quoted)) {
                return (rel, i as u32 + 1);
            }
        }
        dir = match d {
            "" => None,
            d => Some(d.rsplit_once('/').map_or("", |x| x.0)),
        };
    }
    (id.to_owned(), 0)
}

/// `tsconfig-base-not-found`.
pub fn missing(ctx: &Ctx<'_, '_>) -> Result<Vec<Finding>> {
    let g = ctx.derived;
    // (tsconfig, line, base) -> the tasks that run `tsc` with it.
    let mut sites: BTreeMap<(String, u32, String), Vec<NodeId>> = BTreeMap::new();
    for i in 0..g.node_count() {
        let n = NodeId(i);
        if !turborepo_trace_store::tasks::is_pseudo_lang(g.lang(n)) {
            continue;
        }
        let mut bases: Vec<&str> = g
            .uncertainties(n)
            .filter_map(|u| missing_tsconfig_base(u.detail))
            .collect();
        bases.sort_unstable();
        bases.dedup();
        for base in bases {
            let (file, line) = extending(ctx.root, g, n, base);
            sites
                .entry((file, line, base.to_owned()))
                .or_default()
                .push(n);
        }
    }
    // The tests that depend on the tasks of each finding.
    let universe = ctx.entries.universe();
    let reached: Vec<NodeSet> = sites
        .values()
        .map(|tasks| {
            let seeds = NodeSet::from_iter_in(universe, tasks.iter().copied());
            let mut tests = ctx.engine.rdeps(&seeds, None);
            tests.intersect_with(ctx.entries);
            // A test whose runner transpiles file by file does not follow a
            // type-only import, and `affected` does not select it through one.
            let mut by_types_only = tests.clone();
            by_types_only.intersect_with(ctx.runtime_entries);
            by_types_only.difference_with(&ctx.engine.runtime_rdeps(&seeds));
            tests.difference_with(&by_types_only);
            tests
        })
        .collect();
    let mut out = Vec::new();
    for (i, ((file, line, base), tasks)) in sites.iter().enumerate() {
        let mut only = reached[i].clone();
        for (j, other) in reached.iter().enumerate() {
            if j != i {
                only.difference_with(other);
            }
        }
        let mut names: Vec<&str> = tasks.iter().map(|&n| g.path(n)).collect();
        names.sort_unstable();
        let listed = names.iter().take(3).copied().collect::<Vec<_>>().join(", ");
        let more = match names.len().saturating_sub(3) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        out.push(Finding {
            rule: RULE,
            file: file.clone(),
            line: *line,
            key: format!("tsconfig base not found: {base}"),
            message: format!(
                "tsconfig base not found: `{base}` is not installed, so what it sets (include, \
                 exclude, the emit directories) is unknown and {listed}{more} read{} the whole \
                 package",
                if names.len() == 1 { "s" } else { "" }
            ),
            cost: Some(Cost {
                reached: reached[i].len(),
                exclusive: only.len(),
                bounded: false,
                package: true,
            }),
            fix: "Run turbo trace after the package manager's install, so that the base is in \
                  node_modules: the tasks then read what the tsconfig includes."
                .to_owned(),
        });
    }
    Ok(out)
}
