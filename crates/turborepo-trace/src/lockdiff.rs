//! Lockfile and manifest diffs → changed third-party packages (third-party
//! packages are opaque: a change is seen by package, not by file).
//!
//! For every changed lockfile (pnpm, npm, yarn, bun, `Cargo.lock`,
//! `go.mod`/`go.sum`, `uv.lock`, `poetry.lock`, `Pipfile.lock`,
//! `requirements*.txt`):
//!
//! - the importers it governs are the first-party packages below its directory
//!   that no deeper lockfile of the same ecosystem governs. Boundaries come
//!   from the resolution model graph construction uses (a JS lockfile only at
//!   the repository root; every `Cargo.lock` and `go.mod`/`go.sum`), not from
//!   every lockfile-shaped path in the change set. A nested JS lockfile is
//!   ignored and does not narrow the root lockfile. A change whose governance
//!   is not that model is workspace-wide and stays a file change;
//! - with the old contents (`--since <rev>`, through `git show`), the old and
//!   new lockfiles are parsed and diffed; every package in
//!   `affected_packages().closure_changed` (its own identity or anything in its
//!   dependency closure changed) that is a node of the graph is changed for
//!   those importers, and the lockfile path itself is dropped from the file
//!   changes (its only effect on resolution is the package identities). A
//!   Python lockfile is dropped only when nothing it locks changed: a Python
//!   file that imports a module of a distribution that is not installed has the
//!   lockfile itself as an input. `go.mod` stays a file change: it also carries
//!   `replace` and toolchain directives, and nothing in the repository says
//!   which module depends on which. For the same reason `go.sum` stays a file
//!   change unless both sides list the same module hashes
//!   ([`crate::gosumdiff`]);
//! - without old contents (or when either side does not parse), every external
//!   package of that ecosystem is changed for those importers (conservative),
//!   and the lockfile stays a file change.
//!
//! A `package.json` whose dependency ranges changed while no JS lockfile
//! changed counts as a manifest change of its importer: each dependency whose
//! range was added, removed or edited is changed for that importer (the next
//! install may resolve it differently). The file itself stays a change too
//! (every resolution that read it depends on it).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

use turbopath::{MAX_METADATA_FILE_BYTES, read_regular_file_bounded};
use turborepo_lockfiles::diff::{
    LockDiff as JsLockDiff, LockfileView as JsLockfileView, ViewTarget,
};
use turborepo_scm::{
    GitBase,
    git::{ChangedFile, ChangedFileStatus},
};
use turborepo_trace_graph::{Change, ChangeKind, GraphView, PackageId, PackageVersion};
use turborepo_trace_lockfile::{LockDiff, Lockfile};
use turborepo_trace_store::Graph;

/// The debug variable (`TURBO_TRACE_DEBUG_EXACT_BASE`) that makes `--since
/// <rev>` mean exactly `<rev>`, like `--exact-base`. For tooling that passes a
/// base it has resolved itself to binaries of any age, in clones that hold
/// single commits without history. A binary
/// from before the merge-base rule ignores the variable and compares
/// with the revision anyway.
pub(crate) const EXACT_BASE_ENV: &str = "EXACT_BASE";

/// Whether `--since <rev>` is taken as it is ([`EXACT_BASE_ENV`],
/// `--exact-base`).
pub(crate) fn exact_base(flag: bool) -> bool {
    flag || turborepo_trace_core::debug::var_os(EXACT_BASE_ENV).is_some_and(|v| v == "1")
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let cli = turborepo_scm::GitCli::new(dir)?;
    let out = cli.output_in(dir, args.iter().copied())?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// The engine's changes of SCM changed files.
pub(crate) fn scm_changes(files: Vec<ChangedFile>) -> Vec<Change> {
    files
        .into_iter()
        .map(|file| {
            let kind = match file.status {
                ChangedFileStatus::Added => ChangeKind::Added,
                ChangedFileStatus::Modified => ChangeKind::Modified,
                ChangedFileStatus::Deleted => ChangeKind::Deleted,
            };
            Change::new(kind, file.path.to_unix().to_string())
        })
        .collect()
}

/// A package changed for some importers, with the reason.
#[derive(Clone, Debug)]
pub(crate) struct PackageChange {
    /// The graph package.
    pub package: PackageId,
    /// Importers it changed for.
    pub importers: Vec<PackageId>,
    /// The file that caused it.
    pub source: String,
    /// `lockfile diff`, `lockfile changed, no base`, `package.json range`.
    pub reason: &'static str,
}

/// Packages changed for every workspace importer, grouped by the lockfile
/// change that produced them so no importer list is materialized per package.
#[derive(Clone, Debug)]
pub(crate) struct UnscopedChange {
    /// Changed packages.
    pub packages: Vec<PackageId>,
    /// The file that caused it.
    pub source: String,
    /// `lockfile diff`, `lockfile changed, no base`, `lockfile changed,
    /// governance uncertain`, `lockfile changed, external graph unavailable`.
    pub reason: &'static str,
}

/// Everything derived from lockfile and manifest changes.
#[derive(Debug, Default)]
pub(crate) struct Effects {
    /// Changed packages for specific importers.
    pub packages: Vec<PackageChange>,
    /// Packages changed for every workspace importer.
    pub unscoped: Vec<UnscopedChange>,
    /// File changes to drop (lockfiles diffed precisely).
    pub drop: BTreeSet<String>,
    /// Readable notes for `--format json` and `--stats`.
    pub notes: Vec<String>,
    /// Direct dependencies whose lockfile resolution changed for one importer
    /// (added, removed, pointing at other content, such as a workspace link
    /// that became a registry version, or at the same package with another
    /// dependency closure, such as another peer variant): the nodes of that
    /// importer that link the name are affected, also when the package they
    /// now link did not change itself.
    pub importer_deps: Vec<ImporterDep>,
}

impl Effects {
    /// Every package changed for every workspace importer.
    pub(crate) fn unscoped_packages(&self) -> impl Iterator<Item = PackageId> + '_ {
        self.unscoped
            .iter()
            .flat_map(|change| change.packages.iter().copied())
    }

    /// Number of changed package links reported by `--stats`.
    pub(crate) fn package_change_count(&self) -> usize {
        self.packages.len() + self.unscoped_packages().count()
    }
}

/// A direct dependency whose resolution changed for one importer
/// ([`Effects::importer_deps`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImporterDep {
    /// Root of the importing first-party package (`""` for the repository
    /// root).
    pub importer: String,
    /// The dependency name.
    pub name: String,
    /// The lockfile that says so.
    pub source: String,
}

/// Ecosystem of a lockfile name, if it is one.
fn ecosystem(name: &str) -> Option<&'static str> {
    Some(match name {
        "pnpm-lock.yaml"
        | "package-lock.json"
        | "npm-shrinkwrap.json"
        | "yarn.lock"
        | "bun.lock" => "npm",
        "Cargo.lock" => "crates",
        "go.sum" | "go.mod" => "go",
        _ => return None,
    })
}

fn split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("", path),
    }
}

fn under(dir: &str, root: &str) -> bool {
    dir.is_empty() || root == dir || root.starts_with(&format!("{dir}/"))
}

/// Whether `path` is a lockfile graph construction actually resolves.
///
/// JS lockfiles are read only at the repository root (`load_lockfile`). A
/// nested `yarn.lock` (empty, comment-only, or otherwise) is ignored and must
/// not become a boundary. Cargo and Go load every lockfile the walk finds.
fn governing_boundary(path: &str) -> bool {
    let (dir, name) = split(path);
    match ecosystem(name) {
        Some("npm") => dir.is_empty(),
        Some("crates" | "go") => true,
        _ => false,
    }
}

fn canon(eco: &str, name: &str) -> String {
    if eco == "pypi" {
        name.to_ascii_lowercase().replace(['_', '.'], "-")
    } else {
        name.to_owned()
    }
}

/// `(ecosystem, name)` of a graph package name (`pypi:requests` → `("pypi",
/// "requests")`).
fn eco_of(name: &str) -> (&str, &str) {
    match name.split_once(':') {
        Some((e, n)) if !e.contains('/') && !e.starts_with('@') => (e, n),
        _ => ("npm", name),
    }
}

/// One parsed side of a changed lockfile.
enum LockSide {
    /// A Go or Cargo lockfile in the engine's neutral model.
    Engine(Box<Lockfile>),
    /// A JavaScript lockfile in Turborepo's normalized package view.
    Js(JsLockfileView),
}

impl LockSide {
    fn package_name_version(&self, id: &str) -> Option<(String, String)> {
        match self {
            LockSide::Engine(lockfile) => lockfile
                .package(id)
                .map(|p| (p.name.clone(), p.version.clone())),
            LockSide::Js(view) => view
                .package(id)
                .map(|p| (p.name.clone(), p.version.clone())),
        }
    }
}

/// Parses one side of a lockfile change. For Go, `mod` and `sum` are the
/// module's `go.mod` and `go.sum`.
fn parse(name: &str, text: Option<&str>, go_sum: Option<&str>) -> Option<LockSide> {
    let text = text?;
    if name == "go.mod" {
        return turborepo_trace_lockfile::gosum::parse(text, go_sum)
            .ok()
            .map(|lock| LockSide::Engine(Box::new(lock)));
    }
    if name == "Cargo.lock" {
        return turborepo_trace_lockfile::parse_named(name, text)
            .ok()
            .map(|lock| LockSide::Engine(Box::new(lock)));
    }
    let core = turborepo_lockfiles::parse_js_named(name, text)
        .ok()
        .flatten()?;
    let view = turborepo_lockfiles::view(&*core).ok()?;
    Some(LockSide::Js(view))
}

/// Computes the package effects of `changes` (see the module docs).
/// Old and new sides of changed non-Go lockfiles, parsed ahead of [`effects`]
/// (they don't need the graph, so this overlaps with the graph refresh).
#[derive(Default)]
pub(crate) struct PreParsed(HashMap<String, (Option<LockSide>, Option<LockSide>)>);

/// Parses the old (`git show`) and new sides of every changed non-Go lockfile
/// in `changes`.
pub(crate) fn preparse(root: &Path, changes: &[Change], git: Option<&GitBase>) -> PreParsed {
    let todo: Vec<&Change> = changes
        .iter()
        .filter(|c| matches!(ecosystem(split(&c.path).1), Some(e) if e != "go"))
        .collect();
    let parsed = std::thread::scope(|s| {
        let hs: Vec<_> = todo
            .iter()
            .map(|c| {
                let name = split(&c.path).1;
                let old = s
                    .spawn(move || git.and_then(|g| parse(name, g.show(&c.path).as_deref(), None)));
                let new = s.spawn(move || {
                    let text =
                        read_regular_file_bounded(root.join(&c.path), MAX_METADATA_FILE_BYTES).ok();
                    parse(name, text.as_deref(), None)
                });
                (c.path.clone(), old, new)
            })
            .collect();
        hs.into_iter()
            .map(|(p, o, n)| {
                (
                    p,
                    (
                        o.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
                        n.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
                    ),
                )
            })
            .collect()
    });
    PreParsed(parsed)
}

// Invariant: `precise` holds only when `new` is Some.
#[allow(clippy::expect_used)]
pub(crate) fn effects(
    g: &Graph,
    changes: &[Change],
    git: Option<&GitBase>,
    mut pre: PreParsed,
) -> Effects {
    let mut fx = Effects::default();
    let root = Path::new(g.root());
    // First-party packages by root, external packages by (ecosystem, canonical
    // name).
    let mut first: Vec<(String, PackageId)> = Vec::new();
    let mut ext: HashMap<(String, String), Vec<(String, PackageId)>> = HashMap::new();
    for i in 0..g.package_count() {
        let p = PackageId(i);
        let info = g.package_info(p);
        match info.version {
            PackageVersion::Workspace => first.push((info.root.to_owned(), p)),
            PackageVersion::Version(v) => {
                let (eco, name) = eco_of(info.name);
                ext.entry((eco.to_owned(), canon(eco, name)))
                    .or_default()
                    .push((v.to_owned(), p));
            }
        }
    }
    // Lockfile directories per ecosystem (governance), from the graph and the
    // change set.
    let mut lock_dirs: BTreeMap<&'static str, BTreeSet<String>> = BTreeMap::new();
    let lockfiles = g.manifest().lockfiles.iter().map(|l| l.path.as_str());
    for p in lockfiles.chain(changes.iter().map(|c| c.path.as_str())) {
        if !governing_boundary(p) {
            continue;
        }
        let (dir, name) = split(p);
        if let Some(eco) = ecosystem(name) {
            lock_dirs.entry(eco).or_default().insert(dir.to_owned());
        }
    }
    let all_first: Vec<PackageId> = first.iter().map(|(_, p)| *p).collect();
    let first_by_root: HashMap<String, PackageId> = first.iter().cloned().collect();
    let governed = |eco: &str, dir: &str| -> Vec<PackageId> {
        let deeper: Vec<&String> = lock_dirs
            .get(eco)
            .into_iter()
            .flatten()
            .filter(|d| d.as_str() != dir && under(dir, d))
            .collect();
        first
            .iter()
            .filter(|(r, _)| under(dir, r) && !deeper.iter().any(|d| under(d, r)))
            .map(|(_, p)| *p)
            .collect()
    };
    let read_new =
        |path: &str| read_regular_file_bounded(root.join(path), MAX_METADATA_FILE_BYTES).ok();
    let mut js_lock_changed = false;
    let mut go_done: BTreeSet<String> = BTreeSet::new();

    for c in changes {
        let (dir, name) = split(&c.path);
        let Some(eco) = ecosystem(name) else { continue };
        if !governing_boundary(&c.path) {
            // Not a lockfile the package manager resolves. Do not narrow the
            // root scope (already excluded from `lock_dirs`). Governance is
            // uncertain, so every package of this ecosystem changes for every
            // importer and the file stays a change.
            let mut n = 0usize;
            let mut unscoped = Vec::new();
            let mut scoped_remaining = 4096usize;
            for ((e, _), list) in &ext {
                if e != eco {
                    continue;
                }
                for (_, p) in list {
                    n += 1;
                    if eco != "npm" && !all_first.is_empty() && scoped_remaining >= all_first.len()
                    {
                        scoped_remaining -= all_first.len();
                        fx.packages.push(PackageChange {
                            package: *p,
                            importers: all_first.clone(),
                            source: c.path.clone(),
                            reason: "lockfile changed, governance uncertain",
                        });
                    } else {
                        unscoped.push(*p);
                    }
                }
            }
            if !unscoped.is_empty() {
                fx.unscoped.push(UnscopedChange {
                    packages: unscoped,
                    source: c.path.clone(),
                    reason: "lockfile changed, governance uncertain",
                });
            }
            fx.notes.push(format!(
                "{}: not a governing lockfile: all {n} {eco} package(s) changed for every importer",
                c.path
            ));
            continue;
        }
        if eco == "npm" {
            js_lock_changed = true;
        }
        let importers = governed(eco, dir);
        if importers.is_empty() {
            continue;
        }
        // Old and new sides.
        // For Go: whether `go.sum` lists the same module hashes on both sides.
        let mut go_sum_same = false;
        let (old, new, key_name) = if eco == "go" {
            if !go_done.insert(dir.to_owned()) {
                continue;
            }
            let m = |n: &str| {
                if dir.is_empty() {
                    n.to_owned()
                } else {
                    format!("{dir}/{n}")
                }
            };
            let (gm, gs) = (m("go.mod"), m("go.sum"));
            let old_sum = git.and_then(|g| g.show(&gs));
            let new_sum = read_new(&gs);
            go_sum_same = git.is_some()
                && crate::gosumdiff::same_lines(old_sum.as_deref(), new_sum.as_deref());
            let old = git.and_then(|g| {
                let om = g.show(&gm)?;
                parse("go.mod", Some(&om), old_sum.as_deref())
            });
            let new = read_new(&gm).and_then(|nm| parse("go.mod", Some(&nm), new_sum.as_deref()));
            (old, new, gs)
        } else {
            // Old and new sides in parallel (lockfiles can be megabytes).
            let (old, new) = pre.0.remove(&c.path).unwrap_or_else(|| {
                std::thread::scope(|s| {
                    let old =
                        s.spawn(|| git.and_then(|g| parse(name, g.show(&c.path).as_deref(), None)));
                    let new = parse(name, read_new(&c.path).as_deref(), None);
                    (
                        old.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
                        new,
                    )
                })
            });
            (old, new, c.path.clone())
        };
        let precise = matches!((&old, &new), (Some(_), Some(_)))
            || (c.kind == ChangeKind::Added && new.is_some() && git.is_some());
        if precise {
            let new = new.as_ref().expect("precise");
            let mut record_importer = |path: &str, changed: &[String], affected: &[String]| {
                let importer = match (dir, path) {
                    (d, "." | "") => d.to_owned(),
                    ("", p) => p.to_owned(),
                    (d, p) => format!("{d}/{p}"),
                };
                // `changed`: another package, added or removed. `affected`: the same
                // package with another closure, also when no package changed at all
                // (the importer moved to another peer variant of its test runner).
                let names: BTreeSet<&str> = changed
                    .iter()
                    .map(String::as_str)
                    .chain(affected.iter().map(String::as_str))
                    .collect();
                for name in names {
                    fx.importer_deps.push(ImporterDep {
                        importer: importer.clone(),
                        name: name.to_owned(),
                        source: c.path.clone(),
                    });
                }
            };
            let ids: Vec<String> = match (&old, new) {
                (Some(LockSide::Engine(o)), LockSide::Engine(n)) => {
                    let d: LockDiff = turborepo_trace_lockfile::diff(o, n);
                    for imp in &d.importers {
                        let changed: Vec<String> =
                            imp.changed.iter().map(|ch| ch.name.clone()).collect();
                        record_importer(&imp.path, &changed, &imp.affected);
                    }
                    d.affected_packages()
                        .closure_changed
                        .iter()
                        .cloned()
                        .collect()
                }
                (Some(LockSide::Js(o)), LockSide::Js(n)) => {
                    let d: JsLockDiff = turborepo_lockfiles::diff_views(o, n);
                    for imp in &d.importers {
                        let changed: Vec<String> =
                            imp.changed.iter().map(|ch| ch.name.clone()).collect();
                        record_importer(&imp.path, &changed, &imp.affected);
                    }
                    d.affected_packages()
                        .closure_changed
                        .iter()
                        .cloned()
                        .collect()
                }
                // A new lockfile: everything it locks is new.
                (None, LockSide::Engine(n)) => n.packages().iter().map(|p| p.id.clone()).collect(),
                (None, LockSide::Js(n)) => n.packages().iter().map(|p| p.id.clone()).collect(),
                _ => Vec::new(),
            };
            let mut n = 0usize;
            let mut unscoped = Vec::new();
            let mut scoped_remaining = 4096usize;
            for id in &ids {
                let Some((name, version)) = new.package_name_version(id) else {
                    continue;
                };
                let Some(list) = ext.get(&(eco.to_owned(), canon(eco, &name))) else {
                    continue;
                };
                for (v, p) in list {
                    if *v == version || v.trim_start_matches('v') == version.trim_start_matches('v')
                    {
                        n += 1;
                        if eco != "npm"
                            && !importers.is_empty()
                            && scoped_remaining >= importers.len()
                        {
                            scoped_remaining -= importers.len();
                            fx.packages.push(PackageChange {
                                package: *p,
                                importers: importers.clone(),
                                source: c.path.clone(),
                                reason: "lockfile diff",
                            });
                        } else {
                            unscoped.push(*p);
                        }
                    }
                }
            }
            if !unscoped.is_empty() {
                fx.unscoped.push(UnscopedChange {
                    packages: unscoped,
                    source: c.path.clone(),
                    reason: "lockfile diff",
                });
            }
            fx.notes.push(format!(
                "{}: {} package(s) with a changed closure, {} in the graph",
                c.path,
                ids.len(),
                n
            ));
            if eco != "go" {
                fx.drop.insert(c.path.clone());
            } else if go_sum_same {
                // `go.mod` always stays a file change. `go.sum` stays one whenever a module
                // hash was added, removed or changed (see `gosumdiff`).
                fx.drop.insert(key_name);
            }
        } else {
            let mut n = 0usize;
            let mut unscoped = Vec::new();
            let mut scoped_remaining = 4096usize;
            for ((e, _), list) in &ext {
                if e != eco {
                    continue;
                }
                for (_, p) in list {
                    n += 1;
                    if eco != "npm" && !importers.is_empty() && scoped_remaining >= importers.len()
                    {
                        scoped_remaining -= importers.len();
                        fx.packages.push(PackageChange {
                            package: *p,
                            importers: importers.clone(),
                            source: c.path.clone(),
                            reason: "lockfile changed, no base",
                        });
                    } else {
                        unscoped.push(*p);
                    }
                }
            }
            if !unscoped.is_empty() {
                fx.unscoped.push(UnscopedChange {
                    packages: unscoped,
                    source: c.path.clone(),
                    reason: "lockfile changed, no base",
                });
            }
            // With a base revision, the cause is a side that is missing or does not parse.
            let why = match (git.is_some(), old.is_some(), new.is_some()) {
                (false, _, _) => "changed without old contents (use --since)",
                (true, _, false) => "the new contents are missing or do not parse",
                (true, false, true) => "the old contents do not parse",
                (true, true, true) => "changed",
            };
            if eco == "npm" {
                if new.is_none() || (git.is_some() && old.is_none()) {
                    n += all_first.len();
                    fx.unscoped.push(UnscopedChange {
                        packages: all_first.clone(),
                        source: c.path.clone(),
                        reason: "lockfile changed, external graph unavailable",
                    });
                } else if let Some(LockSide::Js(view)) = &new {
                    let mut linked = std::collections::BTreeSet::new();
                    let mut root_linked = false;
                    for importer in view.importers() {
                        if !importer
                            .dependencies
                            .iter()
                            .any(|dep| matches!(dep.target, ViewTarget::Importer(_)))
                        {
                            continue;
                        }
                        let root = match (dir, importer.path.as_str()) {
                            (d, "." | "") => d.to_owned(),
                            ("", p) => p.to_owned(),
                            (d, p) => format!("{d}/{p}"),
                        };
                        if importer.path == "." {
                            root_linked = true;
                        }
                        if let Some(id) = first_by_root.get(&root) {
                            linked.insert(*id);
                        }
                    }
                    let packages = if root_linked {
                        n += all_first.len();
                        all_first.clone()
                    } else {
                        n += linked.len();
                        linked.into_iter().collect()
                    };
                    if !packages.is_empty() {
                        fx.unscoped.push(UnscopedChange {
                            packages,
                            source: c.path.clone(),
                            reason: "lockfile changed, no base",
                        });
                    }
                }
            }
            fx.notes.push(format!(
                "{}: {why}: all {n} {eco} package(s) changed for {} importer(s)",
                c.path,
                importers.len()
            ));
        }
    }

    // package.json dependency ranges.
    if let Some(git) = git
        && !js_lock_changed
    {
        for c in changes.iter().filter(|c| c.kind == ChangeKind::Modified) {
            let (dir, name) = split(&c.path);
            if name != "package.json" {
                continue;
            }
            let Some(&(_, importer)) = first.iter().find(|(r, _)| r == dir) else {
                continue;
            };
            let deps = |text: Option<String>| -> BTreeMap<String, String> {
                let mut m = BTreeMap::new();
                let Some(v) = text.and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                else {
                    return m;
                };
                for k in [
                    "dependencies",
                    "devDependencies",
                    "optionalDependencies",
                    "peerDependencies",
                ] {
                    if let Some(o) = v.get(k).and_then(|x| x.as_object()) {
                        for (n, r) in o {
                            m.insert(format!("{k}:{n}"), r.to_string());
                        }
                    }
                }
                m
            };
            let old = deps(git.show(&c.path));
            let new = deps(read_new(&c.path));
            let mut names: BTreeSet<&str> = BTreeSet::new();
            for (k, v) in old.iter().chain(new.iter()) {
                if old.get(k) != Some(v) || new.get(k) != Some(v) {
                    names.insert(k.split_once(':').map_or(k.as_str(), |x| x.1));
                }
            }
            for n in &names {
                if let Some(list) = ext.get(&("npm".to_owned(), (*n).to_owned())) {
                    for (_, p) in list {
                        fx.packages.push(PackageChange {
                            package: *p,
                            importers: vec![importer],
                            source: c.path.clone(),
                            reason: "package.json range",
                        });
                    }
                }
            }
            if !names.is_empty() {
                fx.notes.push(format!(
                    "{}: dependency range(s) changed without a lockfile change: {}",
                    c.path,
                    names.iter().copied().collect::<Vec<_>>().join(", ")
                ));
            }
        }
    }
    fx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "rust")]
    #[test]
    fn base_blob_budget_counts_all_files_and_rejects_non_blobs() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q"])?;
        std::fs::create_dir(root.join("src"))?;
        std::fs::write(root.join("src/a.rs"), "abc")?;
        std::fs::write(root.join("src/b.rs"), "defg")?;
        git(root, &["add", "src"])?;
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "base",
            ],
        )?;
        let base = GitBase::new(root, "HEAD", true)?;
        let paths = ["src/a.rs", "src/b.rs"];
        assert!(base.blobs_fit(&paths, 7));
        assert!(!base.blobs_fit(&paths, 6));
        assert!(!base.blobs_fit(&["src"], 1024));
        assert!(!base.blobs_fit(&["missing.rs"], 1024));
        assert_eq!(
            base.dirs_at_base(&["src", "src/a.rs"]),
            Some(vec![true, false])
        );
        Ok(())
    }

    #[test]
    fn helpers() {
        assert_eq!(ecosystem("pnpm-lock.yaml"), Some("npm"));
        assert_eq!(ecosystem("requirements-dev.txt"), None);
        assert_eq!(ecosystem("go.sum"), Some("go"));
        assert_eq!(ecosystem("package.json"), None);
        assert!(under("", "apps/web"));
        assert!(under("apps", "apps/web"));
        assert!(!under("app", "apps/web"));
        assert_eq!(eco_of("pypi:requests"), ("pypi", "requests"));
        assert_eq!(eco_of("@scope/x"), ("npm", "@scope/x"));
        assert_eq!(canon("pypi", "Foo_Bar.baz"), "foo-bar-baz");
    }

    #[test]
    fn nested_yarn_lock_does_not_narrow_root() {
        // An empty or comment-only nested yarn.lock is not a boundary. A root
        // Yarn dependency update still governs importers under that directory.
        let paths = [
            "yarn.lock",
            "apps/web/yarn.lock",
            "apps/docs/yarn.lock",
            "services/api/Cargo.lock",
            "go.sum",
        ];
        assert!(governing_boundary("yarn.lock"));
        assert!(!governing_boundary("apps/web/yarn.lock"));
        assert!(governing_boundary("services/api/Cargo.lock"));
        assert!(governing_boundary("go.sum"));
        let mut lock_dirs: std::collections::BTreeMap<
            &'static str,
            std::collections::BTreeSet<String>,
        > = std::collections::BTreeMap::new();
        for p in paths {
            if !governing_boundary(p) {
                continue;
            }
            let (dir, name) = split(p);
            lock_dirs
                .entry(ecosystem(name).unwrap())
                .or_default()
                .insert(dir.to_owned());
        }
        let npm = lock_dirs.get("npm").unwrap();
        assert!(npm.contains(""));
        assert!(!npm.contains("apps/web"));
        assert!(lock_dirs.get("crates").unwrap().contains("services/api"));
        let roots = ["", "apps/web", "apps/docs", "services/api"];
        let deeper: Vec<&String> = lock_dirs
            .get("npm")
            .into_iter()
            .flatten()
            .filter(|d| d.as_str() != "" && under("", d))
            .collect();
        let governed: Vec<&str> = roots
            .iter()
            .copied()
            .filter(|r| under("", r) && !deeper.iter().any(|d| under(d, r)))
            .collect();
        assert_eq!(governed, ["", "apps/web", "apps/docs", "services/api"]);
    }
}
