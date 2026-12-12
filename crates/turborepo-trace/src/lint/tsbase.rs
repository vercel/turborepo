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
        let Some(text) = checkout_text(root, rel) else {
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
            let Some(text) = checkout_text(root, &rel) else {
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

/// The text of the checkout's file `rel`: of a file that is below `root`
/// after its links are followed, and no larger than a configuration is. A
/// link out of the checkout, a device and a pipe are not read.
fn checkout_text(root: &Path, rel: &str) -> Option<String> {
    use std::io::Read;
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let path = root.join(rel).canonicalize().ok()?;
    if !path.starts_with(root.canonicalize().ok()?) || !std::fs::metadata(&path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(&path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_BYTES).read_to_string(&mut text).ok()?;
    Some(text)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_text_of_a_file_is_read_inside_the_checkout_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir_all(root.join("apps/web")).unwrap();
        std::fs::write(root.join("apps/web/a.config.ts"), "inside").unwrap();
        std::fs::write(temp.path().join("host.json"), "outside").unwrap();
        // A link to a file of the checkout is read; one that leaves the
        // checkout, a directory and a device are not.
        std::os::unix::fs::symlink("a.config.ts", root.join("apps/web/b.config.ts")).unwrap();
        std::os::unix::fs::symlink("../../../host.json", root.join("apps/web/c.config.ts"))
            .unwrap();
        std::os::unix::fs::symlink("/dev/zero", root.join("apps/web/d.config.ts")).unwrap();
        let read = |rel: &str| checkout_text(&root, rel);
        assert_eq!(read("apps/web/a.config.ts").as_deref(), Some("inside"));
        assert_eq!(read("apps/web/b.config.ts").as_deref(), Some("inside"));
        assert_eq!(read("apps/web/c.config.ts"), None);
        assert_eq!(read("apps/web/d.config.ts"), None);
        assert_eq!(read("apps/web"), None);
        assert_eq!(read("apps/web/missing.ts"), None);
    }
}
