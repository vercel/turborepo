//! The adapters to Turborepo: the JavaScript workspace members come from
//! turbo's package graph ([`Packages`]), and the changed files from turbo's
//! SCM layer (`SCM::changed_files_with_status`: the same range arguments as
//! `turbo run --affected`'s `SCM::changed_files`, with each path's status and
//! whether it was a symbolic link at the base) ([`ScmChanges`]). The base ref
//! is resolved and validated by turbo too (`GitRepo::resolve_base`).
//!
//! A rename is a deletion and an addition, as in the crate's own diff
//! (`crate::lockdiff`). With `--head`, the changes from the base to `head` and
//! from `head` to the working tree count together.

use std::collections::{BTreeMap, BTreeSet};

use turbopath::AbsoluteSystemPath;
use turborepo_repository::package_graph::{PackageGraph, PackageGraphNodeKind, PackageName};
use turborepo_scm::{
    GitBase, GitRepo, SCM,
    git::{ChangedFile, ChangedFileStatus, ChangedFilesRequest},
};
use turborepo_trace_graph::{Change, ChangeKind, ChangeList, ChangeSource};
use turborepo_trace_store::workspace::{ListedMembers, Members};

/// The JavaScript workspace members of turbo's package graph: the directories
/// of its `package.json` packages, relative to the repository root,
/// `/`-separated.
pub(crate) fn js_member_dirs(graph: &PackageGraph) -> Vec<String> {
    let mut dirs: Vec<String> = graph
        .package_scope_directories()
        .filter(|(name, _)| *name != PackageName::Root)
        .filter(|(name, _)| {
            graph.package_view(name).is_some_and(|view| {
                matches!(
                    view.kind(),
                    PackageGraphNodeKind::Package | PackageGraphNodeKind::RootJavaScript
                ) && view
                    .task_contract()
                    .is_some_and(|contract| contract.is_package_json_scope())
            })
        })
        .map(|(_, dir)| dir.to_unix().to_string())
        .filter(|d| !d.is_empty())
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// What the library needs of turbo's package graph, taken once so that the
/// graph (and the rest of the run) can be dropped before the trace's heavy
/// phase: JavaScript and Cargo membership and the package name of each
/// package directory.
#[derive(Clone, Debug, Default)]
pub struct Packages {
    members: Vec<String>,
    cargo: BTreeSet<String>,
    names: BTreeMap<String, String>,
    model: turborepo_trace_core::repo::Model,
}

impl Packages {
    /// The members and names of `graph`.
    pub fn new(graph: &PackageGraph) -> Packages {
        let mut names = BTreeMap::new();
        let mut cargo = BTreeSet::new();
        for (name, dir) in graph.package_scope_directories() {
            if graph.package_toolchain(&name)
                == Some(&turborepo_repository::toolchain::ToolchainId::RUST)
            {
                let rel = dir.to_unix().to_string();
                cargo.insert(if rel.is_empty() { ".".to_owned() } else { rel });
            }
            names
                .entry(dir.to_unix().to_string())
                .or_insert_with(|| name.to_string());
        }
        Packages {
            members: js_member_dirs(graph),
            cargo,
            names,
            model: crate::DiskModel::from_graph(graph).model(),
        }
    }
}

/// Workspace membership supplied by the host, including Cargo when loaded.
pub(crate) fn members(packages: &Packages) -> Members {
    Members(std::sync::Arc::new(ListedMembers {
        js: packages.members.clone(),
        cargo: (!packages.cargo.is_empty()).then(|| packages.cargo.clone()),
        model: packages.model.clone(),
    }))
}

/// turbo's package name for a package directory (`.` or `""`: the root, `//`).
pub(crate) fn package_name(packages: &Packages, dir: &str) -> Option<String> {
    if dir.is_empty() || dir == "." {
        return Some("//".to_owned());
    }
    packages.names.get(dir).cloned()
}

/// The changes of `turbo trace affected` from turbo's SCM layer, computed when
/// the source is made (`SCM` stays with the caller).
#[derive(Debug)]
pub(crate) struct ScmChanges {
    /// The base revision as resolved (`--base`, else the GitHub Actions base,
    /// else `main` or `master`).
    base: Option<String>,
    changes: Result<ChangeList, String>,
}

impl ScmChanges {
    /// The changes from `base` to `head` (default: the working tree, with
    /// uncommitted and untracked files). With `head`, the files that differ
    /// between `head` and the working tree count too: the graph is read
    /// from the working tree.
    pub(crate) fn new(
        root: &AbsoluteSystemPath,
        scm: &SCM,
        base: Option<&str>,
        head: Option<&str>,
    ) -> ScmChanges {
        let resolved = match head
            .map(validate_ref)
            .transpose()
            .and_then(|_| resolve_base(scm, base))
        {
            Ok(b) => b,
            Err(e) => {
                return ScmChanges {
                    base: None,
                    changes: Err(e),
                };
            }
        };
        // The debug variable of the engine's tooling (`EXACT_BASE`): the base as
        // given, for clones without history.
        let exact = crate::lockdiff::exact_base(false);
        let git = match GitBase::new(root.as_std_path(), &resolved, exact) {
            Ok(g) => g,
            Err(e) => {
                return ScmChanges {
                    base: Some(resolved),
                    changes: Err(format!("{e:#}")),
                };
            }
        };
        let changes = match queries(base, head, !exact).as_slice() {
            [q] => changed_paths_with_status(scm, root, q).map(change_list),
            [overall, committed, working] => changed_paths_with_status(scm, root, overall)
                .and_then(|overall| {
                    changed_paths_with_status(scm, root, committed).and_then(|committed| {
                        changed_paths_with_status(scm, root, working)
                            .map(|working| merge_head_changes(overall, committed, working))
                    })
                }),
            _ => unreachable!("queries returns one or three queries"),
        };
        // The changes are against the merge base, and so must be the base's
        // contents: the merge base itself when there is one (`main` may have
        // moved on since), the ref when there are several (a criss-cross
        // history), which `affected` resolves to the same merge bases.
        let base = match git.bases.as_slice() {
            [one] => one.clone(),
            _ => resolved,
        };
        ScmChanges {
            base: Some(base),
            changes,
        }
    }
}

impl ChangeSource for ScmChanges {
    fn base(&self) -> Option<String> {
        self.base.clone()
    }
    fn changes(&self) -> Result<ChangeList, String> {
        self.changes.clone()
    }
}

/// A ref git would read as an option is refused, as turbo refuses it.
pub(crate) fn validate_ref(r: &str) -> Result<(), String> {
    GitRepo::validate_git_ref(r).map_err(|e| e.to_string())
}

/// The base ref as turbo's SCM layer resolves it (`GitRepo::resolve_base`):
/// the given one (validated), else the GitHub Actions base, else `main`, else
/// `master`.
pub(crate) fn resolve_base(scm: &SCM, given: Option<&str>) -> Result<String, String> {
    match scm {
        SCM::Git(repo) => repo
            .resolve_base(
                given.filter(|b| !b.is_empty()),
                turborepo_scm::git::CIEnv::new(),
            )
            .map_err(|e| match e {
                turborepo_scm::Error::UnableToResolveRef => "no base: pass --base (neither main \
                                                             nor master exists, and no GitHub \
                                                             Actions base resolves)"
                    .to_owned(),
                e => e.to_string(),
            }),
        SCM::Manual(_) => Err("not a git repository".to_owned()),
    }
}

/// One `SCM::changed_files_with_status` query: from `from` (`None`: the base
/// turbo resolves) to `to` (`None`: HEAD, and with `uncommitted` the working
/// tree).
struct Query {
    from: Option<String>,
    to: Option<String>,
    uncommitted: bool,
    merge_base: bool,
}

/// The queries of the changes from `base` to `head`: from the merge base of
/// `base` and HEAD to the working tree; with `head`, that same query plus the
/// changes from that merge base to `head`, and from `head` to the working
/// tree. From `base` itself without `merge_base`.
fn queries(base: Option<&str>, head: Option<&str>, merge_base: bool) -> Vec<Query> {
    let base = base.filter(|b| !b.is_empty()).map(str::to_owned);
    match head {
        None => vec![Query {
            from: base,
            to: None,
            uncommitted: true,
            merge_base,
        }],
        Some(h) => {
            let h = h.to_owned();
            vec![
                Query {
                    from: base.clone(),
                    to: None,
                    uncommitted: true,
                    merge_base,
                },
                Query {
                    from: base,
                    to: Some(h.clone()),
                    uncommitted: false,
                    merge_base,
                },
                Query {
                    from: Some(h),
                    to: None,
                    uncommitted: true,
                    merge_base: false,
                },
            ]
        }
    }
}

/// The `SCM::changed_files_with_status` queries [`ScmChanges`] will make for
/// the changes from `base` to `head` at `root`, for `SCM::prefetch_changes`
/// (through `RunBuilder::prefetch_changed_files`): started before turbo's
/// package graph is built, they overlap it.
pub(crate) fn prefetch_requests(
    root: &AbsoluteSystemPath,
    base: Option<&str>,
    head: Option<&str>,
) -> Vec<ChangedFilesRequest> {
    let exact = crate::lockdiff::exact_base(false);
    queries(base, head, !exact)
        .into_iter()
        .map(|q| ChangedFilesRequest {
            turbo_root: root.to_owned(),
            from_commit: q.from,
            to_commit: q.to,
            include_uncommitted: q.uncommitted,
            merge_base: q.merge_base,
            with_status: true,
        })
        .collect()
}

/// The changed files of one `SCM::changed_files_with_status` query.
fn changed_paths_with_status(
    scm: &SCM,
    root: &AbsoluteSystemPath,
    q: &Query,
) -> Result<Vec<ChangedFile>, String> {
    match scm.changed_files_with_status(
        root,
        q.from.as_deref(),
        q.to.as_deref(),
        q.uncommitted,
        false,
        q.merge_base,
    ) {
        Ok(Ok(files)) => Ok(files),
        Ok(Err(range)) => Err(format!(
            "cannot diff {} against {}",
            range.from_ref.as_deref().unwrap_or("the base"),
            range.to_ref.as_deref().unwrap_or("HEAD")
        )),
        Err(e) => Err(e.to_string()),
    }
}

fn trace_kind(status: ChangedFileStatus) -> ChangeKind {
    match status {
        ChangedFileStatus::Added => ChangeKind::Added,
        ChangedFileStatus::Modified => ChangeKind::Modified,
        ChangedFileStatus::Deleted => ChangeKind::Deleted,
    }
}

/// The engine's change list of one query's changed files.
fn change_list(files: Vec<ChangedFile>) -> ChangeList {
    let mut changes = Vec::new();
    let mut links = BTreeSet::new();
    for f in files {
        let path = f.path.to_unix().to_string();
        if f.is_symlink_at_base {
            links.insert(path.clone());
        }
        changes.push(Change::new(trace_kind(f.status), &path));
    }
    changes.sort();
    changes.dedup();
    ChangeList {
        changes,
        links_at_base: links.into_iter().collect(),
    }
}

/// The changes of `--head`: the base-to-working-tree query is the final state
/// of each path against every merge base. The committed and working-tree
/// queries add paths that differ between `head` and the working tree but are
/// unchanged between the base and the working tree. A path in both is judged
/// by whether it exists at the base and in the working tree; a path deleted at
/// `head` and present again in the working tree is modified, and one added at
/// `head` and gone from the working tree is not a change.
fn merge_head_changes(
    overall: Vec<ChangedFile>,
    committed: Vec<ChangedFile>,
    working: Vec<ChangedFile>,
) -> ChangeList {
    let extra = {
        let overall_paths: BTreeSet<&str> = overall.iter().map(|f| f.path.as_str()).collect();
        let working_by_path: BTreeMap<&str, &ChangedFile> =
            working.iter().map(|f| (f.path.as_str(), f)).collect();
        let mut in_committed = BTreeSet::new();
        let mut extra = Vec::new();
        for f in &committed {
            in_committed.insert(f.path.as_str());
            if overall_paths.contains(f.path.as_str()) {
                continue;
            }
            let Some(w) = working_by_path.get(f.path.as_str()) else {
                extra.push(f.clone());
                continue;
            };
            let base_present = f.status != ChangedFileStatus::Added;
            let worktree_present = w.status != ChangedFileStatus::Deleted;
            let status = match (base_present, worktree_present) {
                (true, true) => ChangedFileStatus::Modified,
                (false, true) => ChangedFileStatus::Added,
                (true, false) => ChangedFileStatus::Deleted,
                (false, false) => continue,
            };
            extra.push(ChangedFile {
                path: f.path.clone(),
                status,
                is_symlink_at_base: f.is_symlink_at_base,
            });
        }
        for w in &working {
            if !in_committed.contains(w.path.as_str()) && !overall_paths.contains(w.path.as_str()) {
                extra.push(w.clone());
            }
        }
        extra
    };
    let mut merged = overall;
    merged.extend(extra);
    change_list(merged)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        path::{Path, PathBuf},
    };

    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_repository::{package_graph::PackageGraph, package_json::PackageJson};
    use turborepo_scm::GitBase;
    use turborepo_trace_core::repo::RepoModel;
    use turborepo_trace_store::workspace::{ListedMembers, Members};

    /// The fixture's declared JavaScript members, as a host supplies them.
    fn members(root: &Path) -> Members {
        Members(std::sync::Arc::new(ListedMembers {
            js: turborepo_trace_testkit::declared_workspace_dirs(root),
            cargo: None,
            model: turborepo_trace_testkit::repo_model(root),
        }))
    }

    #[test]
    fn nested_scm_changes_and_base_links_use_graph_paths() {
        let path = Path::new("src").join("link");
        let list = super::change_list(vec![super::ChangedFile {
            path: turbopath::AnchoredSystemPathBuf::try_from(path.as_path()).unwrap(),
            status: super::ChangedFileStatus::Deleted,
            is_symlink_at_base: true,
        }]);
        assert_eq!(list.changes[0].path, "src/link");
        assert_eq!(list.links_at_base, ["src/link"]);
    }

    /// The repositories of the fixture corpora: directories whose
    /// `package.json` declares workspaces, or that have a
    /// `pnpm-workspace.yaml`.
    fn workspace_roots() -> Vec<PathBuf> {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let corpora = [
            crates.join("turborepo-trace-testkit/fixtures"),
            crates.join("../turborepo-tests/integration/fixtures"),
        ];
        let mut out = Vec::new();
        let mut stack: Vec<PathBuf> = corpora.into_iter().filter(|c| c.is_dir()).collect();
        while let Some(d) = stack.pop() {
            let manifest = d.join("package.json");
            let declares = std::fs::read_to_string(&manifest)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .is_some_and(|v| v.get("workspaces").is_some());
            if declares || (manifest.is_file() && d.join("pnpm-workspace.yaml").is_file()) {
                out.push(d.clone());
                continue;
            }
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                let name = e.file_name();
                if e.file_type().is_ok_and(|t| t.is_dir())
                    && name != "node_modules"
                    && name != ".git"
                {
                    stack.push(p);
                }
            }
        }
        out.sort();
        out
    }

    /// The `package.json` files below `root`, root-relative, as the graph walk
    /// lists them (no `node_modules`, no links followed).
    fn manifests(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(t) = e.file_type() else { continue };
                if t.is_dir() && e.file_name() != "node_modules" && e.file_name() != ".git" {
                    stack.push(p);
                } else if t.is_file() && e.file_name() == "package.json" {
                    let rel = p.strip_prefix(root).unwrap_or(&p);
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn default_packages_keep_native_package_boundaries() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "svc/go.mod", "module example.com/svc\n\ngo 1.22\n");
        write(r, "svc/main.go", "package main\n");
        let packages = crate::Packages::default();
        let members = super::members(&packages);
        let files = vec!["svc/go.mod".to_owned(), "svc/main.go".to_owned()];
        let workspace = turborepo_trace_store::workspace::Workspace::discover_with(
            r,
            &files,
            &turborepo_trace_store::smallfiles::SmallFiles::in_memory(),
            &*members.0,
        );
        let svc = workspace
            .packages
            .iter()
            .position(|package| package.root == "svc")
            .expect("Go module package");
        assert_eq!(workspace.packages[svc].name, "go:example.com/svc");
        assert_eq!(workspace.owner("svc/main.go"), svc);
    }

    /// The JavaScript workspace members of turbo's package graph are the
    /// packages the crate's own discovery finds, on every repository of the
    /// fixtures.
    #[tokio::test]
    async fn package_roots_match_turbo_package_graph() {
        let mut compared = 0;
        let mut skipped = Vec::new();
        let mut differ = Vec::new();
        for root in workspace_roots() {
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            let files = manifests(&root);
            let ours: BTreeSet<String> = turborepo_trace_testkit::declared_workspace_dirs(&root)
                .into_iter()
                .collect();
            let Ok(abs) = AbsoluteSystemPathBuf::try_from(root.as_path()) else {
                skipped.push(format!("{}: not an absolute path", root.display()));
                continue;
            };
            let graph = match PackageJson::load(&abs.join_component("package.json")) {
                Ok(pj) => {
                    PackageGraph::builder(&abs, pj)
                        .with_allow_no_package_manager(true)
                        .build()
                        .await
                }
                Err(e) => {
                    skipped.push(format!("{}: {e}", root.display()));
                    continue;
                }
            };
            let graph = match graph {
                Ok(g) => g,
                Err(e) => {
                    skipped.push(format!("{}: {e}", root.display()));
                    continue;
                }
            };
            let walked: BTreeSet<&str> = files
                .iter()
                .filter_map(|f| f.strip_suffix("/package.json"))
                .collect();
            let theirs: BTreeSet<String> = super::js_member_dirs(&graph)
                .into_iter()
                .filter(|d| walked.contains(d.as_str()))
                .collect();
            compared += 1;
            if ours != theirs {
                differ.push(format!(
                    "{}: only ours {:?}, only turbo {:?}",
                    root.display(),
                    ours.difference(&theirs).collect::<Vec<_>>(),
                    theirs.difference(&ours).collect::<Vec<_>>()
                ));
            }
        }
        eprintln!(
            "compared {compared} repositories; skipped {}:",
            skipped.len()
        );
        for s in &skipped {
            eprintln!("  skipped {s}");
        }
        assert!(compared >= 10, "too few repositories compared: {compared}");
        assert!(
            differ.is_empty(),
            "package roots differ:\n{}",
            differ.join("\n")
        );
    }

    /// The trace engine's test host and the production host resolve the same
    /// task definitions over the `turbo.json` fixtures.
    #[test]
    fn task_definitions_match_turbo_loader() {
        fn package_dirs(root: &Path) -> Vec<String> {
            let mut out = Vec::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                let Ok(rd) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for e in rd.flatten() {
                    let p = e.path();
                    let Ok(ft) = e.file_type() else { continue };
                    if ft.is_dir() {
                        if !matches!(
                            e.file_name().to_str(),
                            Some(".git" | "node_modules" | "target" | ".turbo" | ".turbotrace")
                        ) {
                            stack.push(p);
                        }
                    } else if e.file_name() == "package.json" {
                        let rel = dir
                            .strip_prefix(root)
                            .ok()
                            .map(|r| r.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_default();
                        let rel = if rel.is_empty() { ".".to_owned() } else { rel };
                        if !out.contains(&rel) {
                            out.push(rel);
                        }
                    }
                }
            }
            out.sort();
            out
        }
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut roots = Vec::new();
        let tasks = crates.join("turborepo-trace-testkit/fixtures/tasks");
        if let Ok(rd) = std::fs::read_dir(&tasks) {
            for e in rd.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    roots.push(e.path());
                }
            }
        }
        roots.push(crates.join("turborepo-trace-testkit/fixtures/impact/tasks/repo"));
        roots.sort();
        let mut compared = 0;
        let mut errors = Vec::new();
        for root in roots {
            if !root.is_dir() {
                continue;
            }
            let product = crate::DiskModel::default();
            let test = turborepo_trace_testkit::repo_model(&root);
            for rel in package_dirs(&root) {
                let dir = if rel == "." {
                    root.clone()
                } else {
                    root.join(&rel)
                };
                let name = std::fs::read_to_string(dir.join("package.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                    .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_owned));
                let query = turborepo_trace_core::repo::PackageQuery {
                    dir: &dir,
                    rel: &rel,
                    name: name.as_deref(),
                    native_name: None,
                };
                let ours = product.turbo_package(&root, &query);
                let theirs = test.get().turbo_package(&root, &query);
                compared += 1;
                if ours.error.is_some() != theirs.error.is_some() {
                    errors.push(format!(
                        "{} {rel}: product error {:?}, test error {:?}",
                        root.display(),
                        ours.error,
                        theirs.error
                    ));
                } else if ours.error.is_none() && ours.tasks != theirs.tasks {
                    errors.push(format!(
                        "{} {rel}: product {:?}, test {:?}",
                        root.display(),
                        ours.tasks,
                        theirs.tasks
                    ));
                }
            }
        }
        assert!(compared >= 10, "too few packages compared: {compared}");
        assert!(
            errors.is_empty(),
            "definitions differ:\n{}",
            errors.join("\n")
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let o = std::process::Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(["-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn head_sha(dir: &Path) -> String {
        let o = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(o.status.success(), "git rev-parse HEAD");
        String::from_utf8(o.stdout).unwrap().trim().to_owned()
    }

    /// The crate's own changes for `--since <base>`: the diff against the
    /// merge base and the untracked files.
    fn ours(root: &Path, base: &str) -> (BTreeSet<(String, String)>, Vec<String>) {
        let g = GitBase::new(root, base, false).unwrap();
        let mut c = crate::lockdiff::scm_changes(g.tracked_changes().unwrap());
        c.extend(crate::lockdiff::scm_changes(
            g.untracked_with(root, None, None, None).unwrap(),
        ));
        let set = c
            .into_iter()
            .map(|c| (c.kind.as_str().to_owned(), c.path))
            .collect();
        (set, g.links_at_base())
    }

    /// The changes through turbo's SCM layer, with status.
    fn theirs(
        root: &Path,
        base: &str,
        head: Option<&str>,
    ) -> (BTreeSet<(String, String)>, Vec<String>) {
        let abs = AbsoluteSystemPathBuf::try_from(root).unwrap();
        let scm = turborepo_scm::SCM::new(&abs);
        let src = super::ScmChanges::new(&abs, &scm, Some(base), head);
        let list = turborepo_trace_graph::ChangeSource::changes(&src).unwrap();
        let set = list
            .changes
            .into_iter()
            .map(|c| (c.kind.as_str().to_owned(), c.path))
            .collect();
        (set, list.links_at_base)
    }

    /// A repository on `main` with files, directories and a link, and a branch
    /// `work` that `main` gained a commit after (the merge base is the fork
    /// point).
    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = std::fs::canonicalize(d.path()).unwrap();
        git(&r, &["init", "-q"]);
        write(
            &r,
            "package.json",
            r#"{"name":"r","workspaces":["packages/*"]}"#,
        );
        write(&r, "packages/a/package.json", r#"{"name":"a"}"#);
        write(&r, "packages/a/src/x.js", "module.exports = 1;\n");
        write(&r, "packages/a/src/y.js", "module.exports = 2;\n");
        write(&r, "packages/a/old/z.js", "module.exports = 3;\n");
        write(&r, "packages/b/package.json", r#"{"name":"b"}"#);
        write(&r, "packages/b/index.js", "require('a');\n");
        write(&r, "keep.txt", "keep\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink("packages/a/src/x.js", r.join("link.js")).unwrap();
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "base"]);
        git(&r, &["checkout", "-qb", "work"]);
        // Committed on the branch: a modification, a deletion, a rename, a new
        // directory, a removed directory, a link retargeted.
        write(&r, "packages/a/src/x.js", "module.exports = 10;\n");
        git(&r, &["rm", "-q", "packages/a/src/y.js"]);
        git(&r, &["mv", "packages/b/index.js", "packages/b/main.js"]);
        write(&r, "packages/c/package.json", r#"{"name":"c"}"#);
        write(&r, "packages/c/lib/n.js", "module.exports = 4;\n");
        git(&r, &["rm", "-rq", "packages/a/old"]);
        #[cfg(unix)]
        {
            std::fs::remove_file(r.join("link.js")).unwrap();
            std::os::unix::fs::symlink("packages/b/main.js", r.join("link.js")).unwrap();
        }
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "work"]);
        // `main` moves on: its later changes are not the branch's.
        git(&r, &["checkout", "-q", "main"]);
        write(&r, "keep.txt", "changed on main\n");
        git(&r, &["commit", "-qam", "main moves"]);
        git(&r, &["checkout", "-q", "work"]);
        // Uncommitted: a modification, a staged addition, an untracked file in a new
        // directory, a deleted tracked file, a file replaced by a directory.
        write(&r, "packages/c/lib/n.js", "module.exports = 5;\n");
        write(&r, "packages/c/staged.js", "1;\n");
        git(&r, &["add", "packages/c/staged.js"]);
        write(&r, "untracked/dir/u.js", "2;\n");
        std::fs::remove_file(r.join("packages/b/package.json")).unwrap();
        d
    }

    /// turbo's SCM query with status gives the changes the crate's own diff
    /// gives: adds, deletes, renames (as a deletion and an
    /// addition), directories made and removed, links at the base,
    /// committed and uncommitted changes.
    #[test]
    fn changes_match_the_engine_diff() {
        let d = repo();
        let r = std::fs::canonicalize(d.path()).unwrap();
        let (a, la) = ours(&r, "main");
        let (b, lb) = theirs(&r, "main", None);
        assert_eq!(a, b, "own diff (left) vs turbo's SCM + status (right)");
        assert_eq!(la, lb, "links at the base");
        assert!(a.contains(&("deleted".to_owned(), "packages/b/index.js".to_owned())));
        assert!(a.contains(&("added".to_owned(), "packages/b/main.js".to_owned())));
        assert!(a.contains(&("added".to_owned(), "untracked/dir/u.js".to_owned())));
        assert!(!a.iter().any(|(_, p)| p == "keep.txt"), "main's own change");
    }

    /// With the base at HEAD, only the working tree's changes.
    #[test]
    fn changes_match_the_engine_diff_from_head() {
        let d = repo();
        let r = std::fs::canonicalize(d.path()).unwrap();
        assert_eq!(ours(&r, "HEAD"), theirs(&r, "HEAD", None));
    }

    /// A clean tree against its own commit: no change either way.
    #[test]
    fn no_changes_on_a_clean_tree() {
        let d = repo();
        let r = std::fs::canonicalize(d.path()).unwrap();
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "all"]);
        let (b, _) = theirs(&r, "HEAD", None);
        assert!(b.is_empty(), "{b:?}");
        assert_eq!(ours(&r, "HEAD").0, b);
    }

    /// The engine's changes for `turbo trace affected` without `--head`: the
    /// diff against the merge base, and as untracked files the files of the
    /// graph build's walk that git does not track (`(kind, path)` pairs, the
    /// graph directory left out, as `affected` leaves it out).
    fn walked(root: &Path, base: &str) -> BTreeSet<(String, String)> {
        let loc = crate::graph::GraphLoc {
            root: Some(root.to_path_buf()),
            graph: None,
            members: members(root),
            cwd: None,
            cache_base: None,
        };
        let report = crate::graph::open_graph(crate::graph::OpenGraph {
            loc: &loc,
            no_refresh: false,
            stats: false,
        })
        .unwrap()
        .report
        .unwrap();
        let g = GitBase::new(root, base, false).unwrap();
        let mut c = crate::lockdiff::scm_changes(g.tracked_changes().unwrap());
        c.extend(crate::lockdiff::scm_changes(
            g.untracked_with(
                root,
                Some((&report.walked, &report.walked_links)),
                None,
                None,
            )
            .unwrap(),
        ));
        let graph_dir = format!("{}/", turborepo_trace_store::DEFAULT_GRAPH_PATH);
        c.into_iter()
            .filter(|c| !c.path.starts_with(&graph_dir))
            .map(|c| (c.kind.as_str().to_owned(), c.path))
            .collect()
    }

    /// turbo's SCM layer, with the graph directory left out.
    fn theirs_without_graph(root: &Path, base: &str) -> BTreeSet<(String, String)> {
        let graph_dir = format!("{}/", turborepo_trace_store::DEFAULT_GRAPH_PATH);
        theirs(root, base, None)
            .0
            .into_iter()
            .filter(|(_, p)| !p.starts_with(&graph_dir))
            .collect()
    }

    /// Untracked files from the walk are the ones git lists: source files and
    /// others, in new directories and in existing ones, at any depth; ignored
    /// files are in neither; with the committed and uncommitted changes of
    /// [`repo`] around them.
    #[test]
    fn untracked_files_from_the_walk_match_git() {
        let d = repo();
        let r = std::fs::canonicalize(d.path()).unwrap();
        write(&r, ".gitignore", "ignored/\n*.log\n");
        write(&r, "ignored/i.js", "3;\n");
        write(&r, "packages/a/debug.log", "x\n");
        write(&r, "packages/a/src/new.ts", "export const n = 1;\n");
        write(&r, "packages/a/data.json", "{}\n");
        write(&r, "notes.txt", "n\n");
        write(&r, "deep/a/b/c/d.mjs", "export default 1;\n");
        let a = walked(&r, "main");
        let b = theirs_without_graph(&r, "main");
        assert_eq!(
            a, b,
            "the engine with the walk (left) vs turbo's SCM (right)"
        );
        for p in [
            "packages/a/src/new.ts",
            "packages/a/data.json",
            "notes.txt",
            "deep/a/b/c/d.mjs",
            ".gitignore",
            "untracked/dir/u.js",
        ] {
            assert!(
                a.contains(&("added".to_owned(), p.to_owned())),
                "{p}: {a:?}"
            );
        }
        assert!(
            !a.iter()
                .any(|(_, p)| p.starts_with("ignored/") || p.ends_with(".log")),
            "{a:?}"
        );
    }

    /// A clean tree: no change from the walk either.
    #[test]
    fn untracked_files_from_the_walk_on_a_clean_tree() {
        let d = repo();
        let r = std::fs::canonicalize(d.path()).unwrap();
        write(&r, ".gitignore", ".turbo/\n");
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "all"]);
        let a = walked(&r, "HEAD");
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(a, theirs_without_graph(&r, "HEAD"));
    }

    /// `--head`: the branch's commits from the base to `head`, and what differs
    /// between `head` and the working tree (the graph is read from there):
    /// the same set as against the base directly.
    #[test]
    fn head_and_working_tree() {
        let d = repo();
        let r = std::fs::canonicalize(d.path()).unwrap();
        let (a, _) = ours(&r, "main");
        let (b, _) = theirs(&r, "main", Some("HEAD"));
        assert_eq!(a, b);
    }

    /// The changes compare against every merge base of a criss-cross history,
    /// as the crate's own diff does.
    #[test]
    fn several_merge_bases_match_the_engine_diff() {
        let d = tempfile::tempdir().unwrap();
        let r = std::fs::canonicalize(d.path()).unwrap();
        git(&r, &["init", "-q"]);
        write(&r, "a.js", "module.exports = 1;\n");
        write(&r, "m.js", "module.exports = 2;\n");
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "base"]);
        git(&r, &["checkout", "-qb", "feature"]);
        write(&r, "a.js", "module.exports = 10;\n");
        git(&r, &["commit", "-qam", "feature: a"]);
        let f1 = head_sha(&r);
        git(&r, &["checkout", "-q", "main"]);
        write(&r, "m.js", "module.exports = 20;\n");
        git(&r, &["commit", "-qam", "main: m"]);
        let m1 = head_sha(&r);
        git(
            &r,
            &["merge", "-q", "--no-ff", "-m", "main merges feature", &f1],
        );
        git(&r, &["checkout", "-q", "feature"]);
        git(
            &r,
            &["merge", "-q", "--no-ff", "-m", "feature merges main", &m1],
        );
        write(&r, "c.js", "module.exports = 30;\n");
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "feature: c"]);

        let (a, la) = ours(&r, "main");
        let (b, lb) = theirs(&r, "main", None);
        assert_eq!(a, b, "own diff (left) vs turbo's SCM (right)");
        assert_eq!(la, lb, "links at the base");
        for expected in [
            ("modified", "a.js"),
            ("modified", "m.js"),
            ("added", "c.js"),
        ] {
            assert!(
                a.contains(&(expected.0.to_owned(), expected.1.to_owned())),
                "{expected:?}: {a:?}"
            );
        }
    }

    /// A file changed on the branch and changed back to the base's content in
    /// the working tree is not a change, as the crate's own diff says.
    #[test]
    fn a_change_reverted_to_the_base_is_not_a_change() {
        let d = change_repo(&[("src/x.js", "module.exports = 1;\n")]);
        let r = std::fs::canonicalize(d.path()).unwrap();
        git(&r, &["checkout", "-qb", "work"]);
        write(&r, "src/x.js", "module.exports = 2;\n");
        git(&r, &["commit", "-qam", "change"]);
        write(&r, "src/x.js", "module.exports = 1;\n");

        let (a, la) = ours(&r, "main");
        let (b, lb) = theirs(&r, "main", None);
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(a, b, "own diff (left) vs turbo's SCM (right)");
        assert_eq!(la, lb, "links at the base");
    }

    /// `--head HEAD`: a file added at head, then removed from the index while
    /// still in the working tree, remains an addition.
    #[test]
    fn head_keeps_an_untracked_addition_after_staged_removal() {
        let d = change_repo(&[("src/keep.js", "module.exports = 1;\n")]);
        let r = std::fs::canonicalize(d.path()).unwrap();
        git(&r, &["checkout", "-qb", "work"]);
        write(&r, "src/new.js", "module.exports = 2;\n");
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "add new"]);
        git(&r, &["rm", "--cached", "-q", "src/new.js"]);

        let (a, la) = ours(&r, "main");
        assert!(
            a.contains(&("added".to_owned(), "src/new.js".to_owned())),
            "{a:?}"
        );
        let (b, lb) = theirs(&r, "main", Some("HEAD"));
        assert_eq!(a, b, "own diff (left) vs turbo's SCM + head (right)");
        assert_eq!(la, lb, "links at the base");
        let (c, lc) = theirs(&r, "main", None);
        assert_eq!(a, c, "own diff (left) vs turbo's SCM (right)");
        assert_eq!(la, lc, "links at the base");
    }

    /// `--head HEAD`: with two merge bases, a path deleted in the working tree
    /// stays deleted when head matches it in one merge base.
    #[test]
    fn head_keeps_a_deletion_from_an_unchanged_merge_base() {
        let d = tempfile::tempdir().unwrap();
        let r = std::fs::canonicalize(d.path()).unwrap();
        git(&r, &["init", "-q"]);
        write(&r, "base.js", "module.exports = 0;\n");
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "base"]);
        git(&r, &["checkout", "-qb", "feature"]);
        write(&r, "x.js", "module.exports = 1;\n");
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "feature: x"]);
        let f1 = head_sha(&r);
        git(&r, &["checkout", "-q", "main"]);
        write(&r, "m.js", "module.exports = 2;\n");
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "main: m"]);
        let m1 = head_sha(&r);
        git(
            &r,
            &["merge", "-q", "--no-ff", "-m", "main merges feature", &f1],
        );
        git(&r, &["checkout", "-q", "feature"]);
        git(
            &r,
            &["merge", "-q", "--no-ff", "-m", "feature merges main", &m1],
        );
        std::fs::remove_file(r.join("x.js")).unwrap();

        let (a, la) = ours(&r, "main");
        assert!(
            a.contains(&("deleted".to_owned(), "x.js".to_owned())),
            "{a:?}"
        );
        let (b, lb) = theirs(&r, "main", Some("HEAD"));
        assert_eq!(a, b, "own diff (left) vs turbo's SCM + head (right)");
        assert_eq!(la, lb, "links at the base");
        let (c, lc) = theirs(&r, "main", None);
        assert_eq!(a, c, "own diff (left) vs turbo's SCM (right)");
        assert_eq!(la, lc, "links at the base");
    }

    /// A small repository on `main`: one commit.
    fn change_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = std::fs::canonicalize(d.path()).unwrap();
        git(&r, &["init", "-q"]);
        write(&r, "package.json", r#"{"name":"r"}"#);
        for (rel, text) in files {
            write(&r, rel, text);
        }
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "base"]);
        d
    }

    /// An untracked file that a `.ignore` file hides is a change: git does not
    /// read `.ignore` files, and the changes are git's, as for `turbo run
    /// --affected`. The graph's own walk does not read them either, so its
    /// untracked files are the same.
    #[test]
    fn untracked_file_hidden_by_dot_ignore_is_changed() {
        let d = change_repo(&[(".ignore", "hidden/\n*.gen.js\n"), ("src/x.js", "1;\n")]);
        let r = std::fs::canonicalize(d.path()).unwrap();
        write(&r, "hidden/h.js", "2;\n");
        write(&r, "src/y.gen.js", "3;\n");
        let (b, _) = theirs(&r, "HEAD", None);
        for p in ["hidden/h.js", "src/y.gen.js"] {
            assert!(
                b.contains(&("added".to_owned(), p.to_owned())),
                "{p}: {b:?}"
            );
        }
        assert_eq!(
            walked(&r, "HEAD"),
            theirs_without_graph(&r, "HEAD"),
            "the engine with the walk (left) vs turbo's SCM (right)"
        );
    }

    /// A file replaced by a directory of the same name. git says the file is
    /// deleted, and so does the SCM query with status.
    #[test]
    fn file_replaced_by_a_directory_is_deleted() {
        let d = change_repo(&[("src/data", "module.exports = 1;\n")]);
        let r = std::fs::canonicalize(d.path()).unwrap();
        std::fs::remove_file(r.join("src/data")).unwrap();
        write(&r, "src/data/note.txt", "x\n");
        let (a, _) = ours(&r, "HEAD");
        let (b, _) = theirs(&r, "HEAD", None);
        assert!(a.contains(&("deleted".to_owned(), "src/data".to_owned())));
        assert_eq!(a, b, "own diff (left) vs turbo's SCM + status (right)");
    }

    /// A link replaced by a directory. git says the link is deleted (and it
    /// was a link at the base), and so does the SCM query with status.
    #[cfg(unix)]
    #[test]
    fn link_replaced_by_a_directory_is_deleted() {
        let d = change_repo(&[("real/index.js", "module.exports = 1;\n")]);
        let r = std::fs::canonicalize(d.path()).unwrap();
        std::os::unix::fs::symlink("real", r.join("data")).unwrap();
        git(&r, &["add", "-A"]);
        git(&r, &["commit", "-qm", "link"]);
        std::fs::remove_file(r.join("data")).unwrap();
        write(&r, "data/note.txt", "x\n");
        let (a, la) = ours(&r, "HEAD");
        let (b, lb) = theirs(&r, "HEAD", None);
        assert!(a.contains(&("deleted".to_owned(), "data".to_owned())));
        assert_eq!(a, b, "own diff (left) vs turbo's SCM + status (right)");
        assert_eq!(la, lb, "links at the base");
    }

    /// The base a change source names is the commit the changes
    /// and their statuses were computed against. `affected` takes it as it is
    /// (`GitBase::new(root, base, exact = true)`) and reads the base's files
    /// from it. `ScmChanges::base` gives the ref (`main`), not the merge
    /// base: once `main` has moved on, the statuses are those of the merge
    /// base and the contents those of `main`'s tip.
    #[test]
    fn the_source_base_is_the_merge_base() {
        let d = change_repo(&[("src/x.js", "module.exports = 1;\n")]);
        let r = std::fs::canonicalize(d.path()).unwrap();
        git(&r, &["checkout", "-qb", "work"]);
        write(&r, "src/x.js", "module.exports = 2;\n");
        git(&r, &["commit", "-qam", "work"]);
        git(&r, &["checkout", "-q", "main"]);
        write(&r, "src/x.js", "module.exports = 2;\n");
        git(&r, &["commit", "-qam", "the same edit on main"]);
        git(&r, &["checkout", "-q", "work"]);
        let abs = AbsoluteSystemPathBuf::try_from(r.as_path()).unwrap();
        let scm = turborepo_scm::SCM::new(&abs);
        let src = super::ScmChanges::new(&abs, &scm, Some("main"), None);
        let base = turborepo_trace_graph::ChangeSource::base(&src).unwrap();
        // What `affected` does with it.
        let read_from = GitBase::new(&r, &base, true).unwrap().rev;
        let merge_base = GitBase::new(&r, "main", false).unwrap().rev;
        assert_eq!(
            read_from, merge_base,
            "the base's files are read from {read_from} (main's tip), the changes are against \
             {merge_base}"
        );
    }

    /// An unknown base is an error (which selects every test), never a guess.
    #[test]
    fn unknown_base_is_an_error() {
        let d = repo();
        let r = std::fs::canonicalize(d.path()).unwrap();
        let abs = AbsoluteSystemPathBuf::try_from(r.as_path()).unwrap();
        let scm = turborepo_scm::SCM::new(&abs);
        let src = super::ScmChanges::new(&abs, &scm, Some("no-such-ref"), None);
        assert!(turborepo_trace_graph::ChangeSource::changes(&src).is_err());
    }
}
