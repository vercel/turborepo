//! Opt-in narrowing for tasks that don't observe Rust source text or spans.

use std::{collections::HashSet, path::Path};

use turbopath::{AbsoluteSystemPath, read_regular_file_bounded};
use turborepo_cargo::CargoTaskContract;
use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_scm::{GitBase, SCM, git::ChangedFileStatus};

use crate::{adapter::resolve_base, lockdiff::git};

/// An edit that leaves code untouched. Keep workspace doctests for changed
/// documentation unless all its owners are excluded from the workspace suite.
pub struct CommentEdit {
    doc_owners: HashSet<PackageName>,
}

impl CommentEdit {
    /// Filter only test roots, not arbitrary tasks that share a name prefix.
    pub fn skips(&self, graph: &PackageGraph, package: &str, task: &str) -> bool {
        let Some(context) = graph.package_task_context(&PackageName::from(package)) else {
            return false;
        };
        if context.task_contract().is_package_json_scope() {
            return task == "test";
        }
        let Some(contract) = context.task_contract().contract::<CargoTaskContract>() else {
            return false;
        };
        let child = context
            .native_tasks()
            .get(task)
            .and_then(|t| t.command())
            .is_some_and(|cmd| cmd.expansion_parent.as_deref() == Some("test"));
        if task != "test" && !child {
            return false;
        }
        !matches!(task, "test" | "test:doc")
            || !self
                .doc_owners
                .iter()
                .any(|name| contract.includes_tests(name.as_str()))
    }
}

/// A `.rs` file can also be test data. Only consider conventional Cargo
/// sources.
fn source_owner(graph: &PackageGraph, path: &str) -> Option<PackageName> {
    let path = Path::new(path);
    let (name, dir) = graph
        .package_scope_directories()
        .filter(|(_, dir)| path.starts_with(dir.as_path()))
        .max_by_key(|(_, dir)| dir.as_str().len())?;
    let relative = path.strip_prefix(dir.as_path()).ok()?;
    if !(relative.starts_with("src") || relative.starts_with("tests"))
        || relative
            .iter()
            .any(|part| part == "fixtures" || part == "__fixtures__")
    {
        return None;
    }
    graph
        .package_task_context(&name)?
        .task_contract()
        .contract::<CargoTaskContract>()?;
    Some(name)
}

/// Classify a diff only when every change is a Rust line comment.
/// None means normal selection, including for empty and uncertain ranges.
pub fn rust_only(
    graph: &PackageGraph,
    root: &AbsoluteSystemPath,
    base: Option<&str>,
    head: Option<&str>,
) -> Option<CommentEdit> {
    let dir = root.as_std_path();
    let scm = SCM::new(root);
    if let Some(head) = head.filter(|h| *h != "HEAD") {
        let target = GitBase::new(dir, head, true).ok()?;
        if target.rev != git(dir, &["rev-parse", "HEAD"]).ok()?.trim() {
            return None;
        }
    }
    let rev = resolve_base(&scm, base).ok()?;
    let git_base = GitBase::new(dir, &rev, false).ok()?;
    let files = scm
        .changed_files_with_status(root, Some(&git_base.rev), None, true, false, false)
        .ok()?
        .ok()?;
    if files.is_empty()
        || files.len() > 512
        || files.iter().any(|f| {
            f.is_symlink_at_base
                || f.status != ChangedFileStatus::Modified
                || !f.path.as_str().ends_with(".rs")
        })
    {
        return None;
    }
    if !git(
        dir,
        &["diff", "--summary", "--no-renames", &git_base.rev, "--"],
    )
    .ok()?
    .is_empty()
    {
        return None;
    }
    let paths = files
        .iter()
        .map(|f| f.path.to_unix().to_string())
        .collect::<Vec<_>>();
    let names = paths.iter().map(String::as_str).collect::<Vec<_>>();
    if !git_base.blobs_fit(&names, 16 * 1024 * 1024) {
        return None;
    }
    git_base.preload(&names);
    let read = git_base.reader()?;
    let mut doc_owners = HashSet::new();
    for path in paths {
        let owner = source_owner(graph, &path)?;
        let before = String::from_utf8(read(&path)?).ok()?;
        let after = read_regular_file_bounded(dir.join(&path), 1024 * 1024).ok()?;
        if turborepo_trace_lang_rust::lexer::comment_edit(&before, &after)? {
            doc_owners.insert(owner);
        }
    }
    Some(CommentEdit { doc_owners })
}
