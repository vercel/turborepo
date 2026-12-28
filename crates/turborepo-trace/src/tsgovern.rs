use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use rayon::prelude::*;
use turborepo_scm::GitBase;
use turborepo_trace_graph::{Cause, Change, ChangeKind, Engine, GraphView, NodeId};
use turborepo_trace_lang_js::resolve::governance::{Compare, Moved, Overlay, governing_fields};
use turborepo_trace_store::Graph;

type View<'g> = turborepo_trace_graph::Patched<'g, Graph>;

#[derive(Debug, Default)]
pub(crate) struct Effects {
    /// The files to seed, each with its cause.
    pub seeds: Vec<(NodeId, Cause)>,
    /// Readable notes for `--stats` and `--explain`.
    pub notes: Vec<String>,
}

pub(crate) fn enabled() -> bool {
    turborepo_trace_core::debug::var_os("TSCONFIG_GOVERNED").is_none_or(|v| v != "0")
}

pub(crate) struct ChangedPackage<'a> {
    /// The package name.
    pub name: &'a str,
    /// The name resolves to something else for an importer (a workspace link
    /// that became a registry version): it counts for a first-party link
    /// too. Otherwise the contents of a third-party package changed; a
    /// workspace package's files are in the diff.
    pub relinked: bool,
    /// The cause to seed with.
    pub cause: Cause,
}

fn inert(root: &Path, c: &Change, old: Option<&[u8]>) -> bool {
    if c.kind != ChangeKind::Modified {
        return false;
    }
    let (Some(old), Ok(new)) = (old, std::fs::read(root.join(&c.path))) else {
        return false;
    };
    if c.path.rsplit('/').next() == Some("package.json") {
        let view = turborepo_trace_core::manifest::view;
        return matches!((view(old), view(&new)), (Some(a), Some(b)) if a == b);
    }
    let fields = |b: &[u8]| std::str::from_utf8(b).ok().and_then(governing_fields);
    matches!((fields(old), fields(&new)), (Some(a), Some(b)) if a == b)
}

fn rel<'a>(root: &Path, p: &'a Path) -> std::borrow::Cow<'a, str> {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy()
}

fn describe(root: &Path, m: &Moved) -> String {
    let config = |c: &Option<PathBuf>| match c {
        Some(c) => rel(root, c).into_owned(),
        None => "no config".to_owned(),
    };
    let mut parts = Vec::new();
    if m.base != m.head {
        parts.push(format!(
            "governed by {} at the base and by {} now",
            config(&m.base),
            config(&m.head)
        ));
    }
    if !m.loads.is_empty() {
        parts.push(format!(
            "{} loads with other failures than at the base",
            m.loads
                .iter()
                .map(|c| rel(root, c).into_owned())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    parts.join("; ")
}

pub(crate) fn effects(
    engine: &Engine<'_, View<'_>>,
    root: &Path,
    changes: &[Change],
    base: Option<&GitBase>,
    packages: &[ChangedPackage<'_>],
) -> Effects {
    let mut fx = Effects::default();
    if !enabled() {
        return fx;
    }
    let g = engine.graph().base();
    if !g.has_key_observations() {
        return fx;
    }
    let mut seeded: Vec<bool> = Vec::new();
    let mut seed = |fx: &mut Effects, n: NodeId, cause: Cause| {
        if seeded.len() <= n.index() {
            seeded.resize(n.index() + 1, false);
        }
        if !std::mem::replace(&mut seeded[n.index()], true) {
            fx.seeds.push((n, cause));
        }
    };
    let cause = |c: &Change| match c.kind {
        ChangeKind::Deleted => Cause::Deleted {
            path: c.path.clone(),
        },
        _ => Cause::Modified {
            path: c.path.clone(),
        },
    };

    let names: Vec<(&str, bool)> = packages.iter().map(|p| (p.name, p.relinked)).collect();
    let mut by_package: BTreeMap<u32, usize> = BTreeMap::new();
    for (n, i) in g.key_package_observers(&names) {
        *by_package.entry(i).or_default() += 1;
        seed(&mut fx, n, packages[i as usize].cause.clone());
    }
    for (i, files) in by_package {
        fx.notes.push(format!(
            "tsconfig: the package {} changed, and a referenced tsconfig project extends a config \
             of it: the {files} file(s) below the configs that reference the project are seeded \
             (what the package held at the base is not in the tree)",
            names[i as usize].0
        ));
    }

    let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
    let mut observers: BTreeMap<u32, Vec<NodeId>> = BTreeMap::new();
    for (n, i) in g.key_observers(&paths) {
        observers.entry(i).or_default().push(n);
    }
    turborepo_trace_core::timing::mark("affected: tsconfig key observers");
    if observers.is_empty() {
        return fx;
    }
    if let Some(git) = base {
        let modified: Vec<&str> = observers
            .keys()
            .map(|&i| &changes[i as usize])
            .filter(|c| c.kind == ChangeKind::Modified)
            .map(|c| c.path.as_str())
            .collect();
        git.preload(&modified);
    }
    let reader = base.and_then(GitBase::reader);
    turborepo_trace_core::timing::mark("affected: tsconfig base contents");
    let mut moved: Vec<u32> = Vec::new();
    let mut read_at_base: Vec<(u32, Vec<u8>)> = Vec::new();
    for (&i, files) in &observers {
        let c = &changes[i as usize];
        let old = match (&reader, c.kind) {
            (Some(read), ChangeKind::Modified) => read(&c.path),
            _ => None,
        };
        let cleared = inert(root, c, old.as_deref());
        if let Some(old) = old {
            read_at_base.push((i, old));
        }
        if cleared {
            fx.notes.push(format!(
                "tsconfig {}: {} file(s) consulted it as a project that a config above them \
                 references, without being governed by it; its `extends`, `files`, `include`, \
                 `exclude` and `allowJs` are as at the base, so it includes the same files and \
                 loads as before: nothing is selected through them",
                c.path,
                files.len()
            ));
        } else {
            moved.push(i);
        }
    }
    if moved.is_empty() {
        return fx;
    }
    let compare = reader.map(|read| {
        let root_buf = root.to_path_buf();
        let overlay = Overlay::new(
            changes
                .iter()
                .map(|c| (root.join(&c.path), c.kind != ChangeKind::Added)),
            Box::new(move |p: &Path| read(&p.strip_prefix(&root_buf).ok()?.to_string_lossy())),
        )
        .with_links(
            base.map(GitBase::links_at_base)
                .unwrap_or_default()
                .iter()
                .map(|l| root.join(l)),
        );
        for (i, bytes) in read_at_base {
            overlay.preload(&root.join(&changes[i as usize].path), bytes);
        }
        Compare::new(overlay)
    });
    let mut files: Vec<NodeId> = moved
        .iter()
        .flat_map(|i| observers[i].iter().copied())
        .collect();
    files.sort_unstable_by_key(|n| n.0);
    files.dedup();
    let verdicts: BTreeMap<u32, String> = files
        .par_iter()
        .filter_map(|&n| {
            let why = match &compare {
                Some(cmp) => describe(root, &cmp.moved(&root.join(g.path(n)))?),
                None => "there is no single base revision to compare with".to_owned(),
            };
            Some((n.0, why))
        })
        .collect();
    turborepo_trace_core::timing::mark("affected: tsconfig discovery at the base and now");
    for &i in &moved {
        let c = &changes[i as usize];
        let (mut count, mut first) = (0usize, None::<String>);
        for &n in &observers[&i] {
            let Some(why) = verdicts.get(&n.0) else {
                continue;
            };
            count += 1;
            if first.is_none() {
                first = Some(format!("{}: {why}", g.path(n)));
            }
            seed(&mut fx, n, cause(c));
        }
        fx.notes.push(match first {
            Some(first) => format!(
                "tsconfig {}: a project that a config references, or a config such a project \
                 extends, changed in what it includes or whether it loads: {count} of the {} \
                 file(s) that consulted it without being governed by it are governed differently \
                 than at the base and are seeded as changed ({first})",
                c.path,
                observers[&i].len()
            ),
            None => format!(
                "tsconfig {}: a project that a config references, or a config such a project \
                 extends, changed in what it includes or whether it loads: none of the {} file(s) \
                 that consulted it without being governed by it is governed differently than at \
                 the base",
                c.path,
                observers[&i].len()
            ),
        });
    }
    fx
}
