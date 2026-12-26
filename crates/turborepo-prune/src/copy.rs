//! Copying repository files and directories into a pruned workspace.
//!
//! Copies honor the repository's ignore files and preserve file metadata. A
//! [`CopyPlan`] copies every selected package from one walk of the repository
//! instead of one walk per package.

use std::{
    collections::{HashMap, HashSet},
    fs::{DirBuilder, FileType, Permissions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

// `fs_err` preserves paths in the error messages unlike `std::fs`
use fs_err as fs;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_scm::{GitCli, IgnoreSnapshot};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error(transparent)]
    Io(turbopath::IoError),
    #[error("Error walking directory during recursive copy: {0}")]
    Walk(#[from] ignore::Error),
}

/// One path found beneath a source directory during a walk.
struct PlannedEntry {
    /// Path of the entry relative to the source directory.
    suffix: AnchoredSystemPathBuf,
    kind: PlannedEntryKind,
}

#[derive(Clone)]
enum PlannedEntryKind {
    /// Permissions are captured during the walk so the copy can recreate the
    /// directory without a second `stat`.
    Directory(Permissions),
    File(FileType),
}

/// Copies of directories out of one repository, sharing a single walk.
///
/// Honoring the ignore files that live *above* a source directory means
/// anchoring the walk at the repository root. Walking from the root once per
/// source re-reads every directory on the way down and recompiles every ignore
/// file above it, so the cost of copying `n` packages grows with
/// `n * repository fan-out`. Planning the copies together walks the repository
/// once and hands each source the entries that belong to it.
///
/// Sources that were not planned, or that do not resolve their ignore rules
/// from a shared root, are walked on demand by [`CopyPlan::copy`].
pub(crate) struct CopyPlan {
    use_gitignore: bool,
    gitignore_root: Option<AbsoluteSystemPathBuf>,
    ignore: Option<Arc<IgnoreSnapshot>>,
    planned: HashMap<AbsoluteSystemPathBuf, Vec<PlannedEntry>>,
}

fn load_ignore_snapshot(root: &AbsoluteSystemPath) -> Arc<IgnoreSnapshot> {
    let git = GitCli::new(root.as_std_path()).ok();
    Arc::new(IgnoreSnapshot::load(git.as_ref(), root.as_std_path()))
}

impl CopyPlan {
    /// A plan that walks every source on demand.
    pub(crate) fn unplanned(
        use_gitignore: bool,
        gitignore_root: Option<&AbsoluteSystemPath>,
    ) -> Self {
        let ignore = if use_gitignore {
            gitignore_root.map(load_ignore_snapshot)
        } else {
            None
        };
        Self {
            use_gitignore,
            gitignore_root: gitignore_root.map(|root| root.to_owned()),
            ignore,
            planned: HashMap::new(),
        }
    }

    /// Resolve the contents of every source directory that shares a walk root
    /// with the others, so that copying them performs one walk in total.
    pub(crate) fn new<'a>(
        srcs: impl IntoIterator<Item = &'a AbsoluteSystemPath>,
        use_gitignore: bool,
        gitignore_root: Option<&AbsoluteSystemPath>,
    ) -> Result<Self, Error> {
        let mut plan = Self::unplanned(use_gitignore, gitignore_root);
        let Some(root) = gitignore_root else {
            return Ok(plan);
        };

        // Only sources that resolve their ignore rules from the shared root
        // benefit from a shared walk. Anything else keeps walking itself,
        // which is what it would have done on its own anyway.
        let shared: Vec<&AbsoluteSystemPath> = srcs
            .into_iter()
            .filter(|src| walk_root_for(src, use_gitignore, Some(root)) == root)
            .filter(|src| {
                src.symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_dir())
            })
            .collect();

        if !shared.is_empty() {
            let empty;
            let snapshot = match plan.ignore.as_deref() {
                Some(snapshot) => snapshot,
                None => {
                    empty = IgnoreSnapshot::empty(root.as_std_path());
                    &empty
                }
            };
            collect_entries(
                root,
                &shared,
                use_gitignore,
                true,
                snapshot,
                &mut plan.planned,
            )?;
        }

        Ok(plan)
    }

    /// Copy `src` into `dst`, reusing the planned walk when there is one.
    pub(crate) fn copy(
        &self,
        src: impl AsRef<AbsoluteSystemPath>,
        dst: impl AsRef<AbsoluteSystemPath>,
    ) -> Result<(), Error> {
        let src = src.as_ref();
        let dst = dst.as_ref();

        if let Some(entries) = self.planned.get(src) {
            return copy_entries(src, dst, entries);
        }

        let src_metadata = src.symlink_metadata()?;
        if !src_metadata.is_dir() {
            return copy_file_with_type(src, src_metadata.file_type(), dst);
        }

        let walk_root = walk_root_for(src, self.use_gitignore, self.gitignore_root.as_deref());
        let snapshot = match (&self.ignore, self.use_gitignore) {
            (Some(snapshot), true) => snapshot.clone(),
            (None, true) => load_ignore_snapshot(walk_root),
            _ => Arc::new(IgnoreSnapshot::empty(walk_root.as_std_path())),
        };
        let mut entries = HashMap::new();
        collect_entries(
            walk_root,
            &[src],
            self.use_gitignore,
            false,
            snapshot.as_ref(),
            &mut entries,
        )?;
        match entries.get(src) {
            Some(entries) => copy_entries(src, dst, entries),
            None => Ok(()),
        }
    }
}

/// Where a copy of `src` has to start walking for its ignore rules to match
/// what git would do. Parent `.gitignore` files need to be evaluated from
/// their own directory so rooted patterns keep the same meaning.
fn walk_root_for<'a>(
    src: &'a AbsoluteSystemPath,
    use_gitignore: bool,
    gitignore_root: Option<&'a AbsoluteSystemPath>,
) -> &'a AbsoluteSystemPath {
    match gitignore_root {
        Some(root)
            if use_gitignore
                && src != root
                && src.as_std_path().starts_with(root.as_std_path()) =>
        {
            root
        }
        _ => src,
    }
}

/// Walk `walk_root` once and record the entries belonging to each source in
/// `srcs`. Every source must be `walk_root` or live beneath it.
///
/// Each source's entries are recorded so that a directory comes before
/// anything inside it. A `parallel` walk reads directories and records entries
/// on several threads, then orders each source's entries by depth, which keeps
/// that guarantee.
fn collect_entries(
    walk_root: &AbsoluteSystemPath,
    srcs: &[&AbsoluteSystemPath],
    use_gitignore: bool,
    parallel: bool,
    snapshot: &IgnoreSnapshot,
    out: &mut HashMap<AbsoluteSystemPathBuf, Vec<PlannedEntry>>,
) -> Result<(), Error> {
    let walk_from_root = !(srcs.len() == 1 && srcs[0] == walk_root);

    let mut walk = snapshot
        .walk(walk_root.as_path())
        .ignore_rules(use_gitignore);

    let sources: Arc<HashSet<PathBuf>> = Arc::new(
        srcs.iter()
            .map(|src| src.as_std_path().to_path_buf())
            .collect(),
    );

    if walk_from_root {
        // Directories that have to be descended into to reach a source.
        let mut approaches: HashSet<PathBuf> = HashSet::new();
        for src in srcs {
            for ancestor in src.as_std_path().ancestors().skip(1) {
                if !ancestor.starts_with(walk_root.as_std_path()) {
                    break;
                }
                approaches.insert(ancestor.to_path_buf());
            }
        }

        let filter_sources = sources.clone();
        walk = walk.filter_entry(move |entry| {
            let path = entry.path();
            if owning_sources(&filter_sources, path).next().is_some() {
                return true;
            }
            entry
                .file_type()
                .is_some_and(|file_type| file_type.is_dir())
                && approaches.contains(path)
        });
    }

    if !parallel {
        for entry in walk.build() {
            if let Some((path, kind)) = classify_entry(&sources, entry)? {
                record_entry(&sources, &path, kind, out)?;
            }
        }
        return Ok(());
    }

    let found = Mutex::new(HashMap::new());
    let first_error = Mutex::new(None);
    walk.build_parallel().visit(&mut CollectVisitorBuilder {
        sources: &sources,
        found: &found,
        first_error: &first_error,
    });
    if let Some(error) = first_error
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
    {
        return Err(error);
    }

    for (owner, mut entries) in found.into_inner().unwrap_or_else(PoisonError::into_inner) {
        // A directory is shallower than everything beneath it, so ordering by
        // depth creates each directory before anything is copied into it.
        entries.sort_unstable_by_key(|(depth, _)| *depth);
        let recorded = out
            .entry(AbsoluteSystemPath::from_std_path(&owner)?.to_owned())
            .or_default();
        if recorded.is_empty() {
            *recorded = entries.into_iter().map(|(_, entry)| entry).collect();
        } else {
            recorded.extend(entries.into_iter().map(|(_, entry)| entry));
            recorded.sort_by_cached_key(|entry| entry.suffix.as_path().components().count());
        }
    }

    Ok(())
}

/// Decide whether a walked entry is copied, and how.
///
/// Returns `None` for entries that belong to no source, broken symlinks,
/// special files, and I/O errors, which skip the path being walked.
fn classify_entry(
    sources: &HashSet<PathBuf>,
    entry: Result<ignore::DirEntry, ignore::Error>,
) -> Result<Option<(PathBuf, PlannedEntryKind)>, Error> {
    let entry = match entry {
        Err(e) => {
            if e.io_error().is_some() {
                // Matches go behavior where we translate path errors
                // into skipping the path we're currently walking
                return Ok(None);
            } else {
                return Err(e.into());
            }
        }
        Ok(entry) => entry,
    };

    if owning_sources(sources, entry.path()).next().is_none() {
        return Ok(None);
    }

    let file_type = match entry.file_type() {
        Some(file_type) => file_type,
        None => entry.metadata()?.file_type(),
    };

    // Note that we also don't currently copy broken symlinks
    if file_type.is_symlink()
        && AbsoluteSystemPath::from_std_path(entry.path())?
            .stat()
            .is_err()
    {
        // If we have a broken link, skip this entry
        return Ok(None);
    }

    let kind = if file_type.is_dir() {
        PlannedEntryKind::Directory(entry.metadata()?.permissions())
    } else if file_type.is_file() || file_type.is_symlink() {
        PlannedEntryKind::File(file_type)
    } else {
        // Skip special files (sockets, FIFOs, device nodes)
        return Ok(None);
    };

    Ok(Some((entry.into_path(), kind)))
}

/// Record `path` for every source that contains it.
fn record_entry(
    sources: &HashSet<PathBuf>,
    path: &Path,
    kind: PlannedEntryKind,
    out: &mut HashMap<AbsoluteSystemPathBuf, Vec<PlannedEntry>>,
) -> Result<(), Error> {
    let path = AbsoluteSystemPath::from_std_path(path)?;
    for owner in owning_sources(sources, path.as_std_path()) {
        let owner = AbsoluteSystemPath::from_std_path(owner)?;
        let suffix = AnchoredSystemPathBuf::new(owner, path)?;
        out.entry(owner.to_owned()).or_default().push(PlannedEntry {
            suffix,
            kind: kind.clone(),
        });
    }
    Ok(())
}

/// Planned entries of one source, each with its depth below the source.
type DepthEntries = Vec<(usize, PlannedEntry)>;

struct CollectVisitorBuilder<'s> {
    sources: &'s HashSet<PathBuf>,
    found: &'s Mutex<HashMap<PathBuf, DepthEntries>>,
    first_error: &'s Mutex<Option<Error>>,
}

impl<'s> ignore::ParallelVisitorBuilder<'s> for CollectVisitorBuilder<'s> {
    fn build(&mut self) -> Box<dyn ignore::ParallelVisitor + 's> {
        Box::new(CollectVisitor {
            sources: self.sources,
            local: HashMap::new(),
            found: self.found,
            first_error: self.first_error,
        })
    }
}

/// Records one walker thread's entries per source and hands them over when the
/// thread finishes, so threads do not contend on every entry.
struct CollectVisitor<'s> {
    sources: &'s HashSet<PathBuf>,
    local: HashMap<PathBuf, DepthEntries>,
    found: &'s Mutex<HashMap<PathBuf, DepthEntries>>,
    first_error: &'s Mutex<Option<Error>>,
}

impl CollectVisitor<'_> {
    fn record(&mut self, path: &Path, kind: PlannedEntryKind) -> Result<(), Error> {
        let absolute = AbsoluteSystemPath::from_std_path(path)?;
        for owner in owning_sources(self.sources, path) {
            let suffix =
                AnchoredSystemPathBuf::new(AbsoluteSystemPath::from_std_path(owner)?, absolute)?;
            let depth = suffix.as_path().components().count();
            let entry = (
                depth,
                PlannedEntry {
                    suffix,
                    kind: kind.clone(),
                },
            );
            match self.local.get_mut(owner) {
                Some(entries) => entries.push(entry),
                None => {
                    self.local.insert(owner.to_path_buf(), vec![entry]);
                }
            }
        }
        Ok(())
    }
}

impl ignore::ParallelVisitor for CollectVisitor<'_> {
    fn visit(&mut self, entry: Result<ignore::DirEntry, ignore::Error>) -> ignore::WalkState {
        let recorded = match classify_entry(self.sources, entry) {
            Ok(Some((path, kind))) => self.record(&path, kind),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        match recorded {
            Ok(()) => ignore::WalkState::Continue,
            Err(error) => {
                record_first_error(self.first_error, error);
                ignore::WalkState::Quit
            }
        }
    }
}

impl Drop for CollectVisitor<'_> {
    fn drop(&mut self) {
        let mut found = self.found.lock().unwrap_or_else(PoisonError::into_inner);
        for (owner, entries) in self.local.drain() {
            found.entry(owner).or_default().extend(entries);
        }
    }
}

/// The sources that contain `path`, nearest first. A source contains itself.
fn owning_sources<'a>(
    sources: &'a HashSet<PathBuf>,
    path: &'a Path,
) -> impl Iterator<Item = &'a Path> {
    path.ancestors()
        .filter(move |ancestor| sources.contains(*ancestor))
}

/// Below this many files a source is copied on the calling thread; handing a
/// handful of copies to the thread pool costs more than it saves.
const PARALLEL_COPY_MIN_FILES: usize = 16;

fn copy_entries(
    src: &AbsoluteSystemPath,
    dst: &AbsoluteSystemPath,
    entries: &[PlannedEntry],
) -> Result<(), Error> {
    let file_count = entries
        .iter()
        .filter(|entry| matches!(entry.kind, PlannedEntryKind::File(_)))
        .count();
    if file_count < PARALLEL_COPY_MIN_FILES {
        for entry in entries {
            let target = dst.resolve(&entry.suffix);
            match &entry.kind {
                PlannedEntryKind::Directory(permissions) => make_dir_copy(&target, permissions)?,
                PlannedEntryKind::File(file_type) => {
                    copy_planned_file(&src.resolve(&entry.suffix), *file_type, &target)?
                }
            }
        }
        return Ok(());
    }

    // Copying a file is dominated by per-file system calls rather than by
    // bytes moved, and every copy is independent of the others. Directories
    // are created in walk order, which visits a directory before anything
    // inside it, so each file's parent exists by the time its copy is spawned.
    let first_error: Mutex<Option<Error>> = Mutex::new(None);
    rayon::scope(|scope| {
        for entry in entries {
            let target = dst.resolve(&entry.suffix);
            match &entry.kind {
                PlannedEntryKind::Directory(permissions) => {
                    if let Err(error) = make_dir_copy(&target, permissions) {
                        record_first_error(&first_error, error);
                        return;
                    }
                }
                PlannedEntryKind::File(file_type) => {
                    let file_type = *file_type;
                    let first_error = &first_error;
                    scope.spawn(move |_| {
                        if let Err(error) =
                            copy_planned_file(&src.resolve(&entry.suffix), file_type, &target)
                        {
                            record_first_error(first_error, error);
                        }
                    });
                }
            }
        }
    });

    match first_error
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
    {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn record_first_error(slot: &Mutex<Option<Error>>, error: Error) {
    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if slot.is_none() {
        *slot = Some(error);
    }
}

/// Copy a file whose parent directory was already created from the plan.
///
/// The parent is only created here if the copy reports it missing, which
/// saves the two `ensure_dir` system calls per file on the common path.
fn copy_planned_file(
    from: &AbsoluteSystemPath,
    from_type: FileType,
    to: &AbsoluteSystemPath,
) -> Result<(), Error> {
    if from_type.is_symlink() {
        return copy_file_with_type(from, from_type, to);
    }
    match fs::copy(from.as_path(), to.as_path()) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            copy_file_with_type(from, from_type, to)
        }
        Err(error) => Err(crate::copy::Error::Io(turbopath::IoError::new(
            "copy_planned_file",
            error,
        ))),
    }
}

fn make_dir_copy(
    dir: impl AsRef<AbsoluteSystemPath>,
    #[allow(unused_variables)] src_permissions: &Permissions,
) -> Result<(), Error> {
    let dir = dir.as_ref();
    let mut builder = DirBuilder::new();
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(src_permissions.mode());
    }
    builder.recursive(true);
    builder.create(dir.as_path()).map_err(|source| {
        crate::copy::Error::Io(turbopath::IoError::new("make_dir_copy", source))
    })?;
    Ok(())
}

pub(crate) fn copy_file(
    from: impl AsRef<AbsoluteSystemPath>,
    to: impl AsRef<AbsoluteSystemPath>,
) -> Result<(), Error> {
    let from = from.as_ref();
    let metadata = from.symlink_metadata()?;
    copy_file_with_type(from, metadata.file_type(), to)
}

fn copy_file_with_type(
    from: impl AsRef<AbsoluteSystemPath>,
    from_type: FileType,
    to: impl AsRef<AbsoluteSystemPath>,
) -> Result<(), Error> {
    let from = from.as_ref();
    let to = to.as_ref();
    if from_type.is_symlink() {
        let target = from.read_link().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("copy_file_with_type", source))
        })?;
        to.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("copy_file_with_type", source))
        })?;
        if to.symlink_metadata().is_ok() {
            to.remove_file().map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("copy_file_with_type", source))
            })?;
        }
        to.symlink_to_file(target)?;
        Ok(())
    } else {
        to.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("copy_file_with_type", source))
        })?;
        fs::copy(from.as_path(), to.as_path()).map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("copy_file_with_type", source))
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, process::Command};

    use test_case::test_case;
    use turbopath::AbsoluteSystemPathBuf;

    use super::*;

    fn tmp_dir() -> Result<(tempfile::TempDir, AbsoluteSystemPathBuf), Error> {
        let tmp_dir = tempfile::tempdir()
            .map_err(|source| crate::copy::Error::Io(turbopath::IoError::new("tmp_dir", source)))?;
        let dir = AbsoluteSystemPathBuf::try_from(tmp_dir.path())?;
        Ok((tmp_dir, dir))
    }

    #[test]
    fn test_copy_missing_file() -> Result<(), Error> {
        let (_src_tmp, src_dir) = tmp_dir()?;
        let src_file = src_dir.join_component("src");

        let (_dst_tmp, dst_dir) = tmp_dir()?;
        let dst_file = dst_dir.join_component("dest");

        let err = match copy_file(src_file, dst_file) {
            Err(Error::Path(err)) => err,
            Err(err) => panic!("expected path error, got {err}"),
            Ok(()) => panic!("expected path error, got success"),
        };
        assert!(err.is_io_error(io::ErrorKind::NotFound));
        Ok(())
    }

    #[test]
    fn test_basic_copy_file() -> Result<(), Error> {
        let (_src_tmp, src_dir) = tmp_dir()?;
        let src_file = src_dir.join_component("src");

        let (_dst_tmp, dst_dir) = tmp_dir()?;
        let dst_file = dst_dir.join_component("dest");

        // src exists, dst doesn't
        src_file.create_with_contents("src").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_basic_copy_file", source))
        })?;

        copy_file(&src_file, &dst_file)?;
        assert_file_matches(&src_file, &dst_file)?;
        Ok(())
    }

    #[test]
    fn test_symlinks() -> Result<(), Error> {
        let (_src_tmp, src_dir) = tmp_dir()?;
        let src_symlink = src_dir.join_component("symlink");

        let (_target_tmp, target_dir) = tmp_dir()?;
        let src_target = target_dir.join_component("target");

        let (_dst_tmp, dst_dir) = tmp_dir()?;
        let dst_file = dst_dir.join_component("dest");

        // create symlink target
        src_target
            .create_with_contents("target")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("test_symlinks", source))
            })?;
        src_symlink.symlink_to_file(src_target.as_path())?;

        copy_file(&src_symlink, &dst_file)?;
        assert_target_matches(&dst_file, &src_target)?;
        Ok(())
    }

    #[test]
    fn test_symlink_to_dir() -> Result<(), Error> {
        let (_src_tmp, src_dir) = tmp_dir()?;
        let src_symlink = src_dir.join_component("symlink");

        let (_target_tmp, target_dir) = tmp_dir()?;
        let src_target = target_dir.join_component("target");

        let target_a = src_target.join_component("a");
        target_a.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_symlink_to_dir", source))
        })?;
        target_a.create_with_contents("solid").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_symlink_to_dir", source))
        })?;

        let (_dst_tmp, dst_dir) = tmp_dir()?;
        let dst_file = dst_dir.join_component("dest");

        // create symlink target
        src_symlink.symlink_to_dir(src_target.as_path())?;

        copy_file(&src_symlink, &dst_file)?;
        assert_target_matches(&dst_file, &src_target)?;

        let target = dst_file.read_link().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_symlink_to_dir", source))
        })?;
        assert_eq!(
            target
                .read_dir()
                .map_err(|source| crate::copy::Error::Io(turbopath::IoError::new(
                    "test_symlink_to_dir",
                    source
                )))?
                .count(),
            1
        );

        Ok(())
    }

    #[test]
    fn test_copy_file_with_perms() -> Result<(), Error> {
        let (_src_tmp, src_dir) = tmp_dir()?;
        let src_file = src_dir.join_component("src");

        let (_dst_tmp, dst_dir) = tmp_dir()?;
        let dst_file = dst_dir.join_component("dest");

        // src exists, dst doesn't
        src_file.create_with_contents("src").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_copy_file_with_perms", source))
        })?;
        src_file.set_readonly()?;

        copy_file(&src_file, &dst_file)?;
        assert_file_matches(&src_file, &dst_file)?;
        assert!(dst_file.is_readonly()?);
        Ok(())
    }

    #[test]
    fn test_recursive_copy() -> Result<(), Error> {
        // Directory layout:
        //
        // <src>/
        //   b
        //   child/
        //     a
        //     link -> ../b
        //     broken -> missing
        //     circle -> ../child
        //     other -> ../sibling
        //   sibling/
        //     c
        let (_src_tmp, src_dir) = tmp_dir()?;

        let sibling_dir = src_dir.join_component("sibling");
        let c_path = sibling_dir.join_component("c");
        c_path.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_recursive_copy", source))
        })?;
        c_path
            .create_with_contents("right here")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("test_recursive_copy", source))
            })?;

        let child_dir = src_dir.join_component("child");
        let a_path = child_dir.join_component("a");
        a_path.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_recursive_copy", source))
        })?;
        a_path.create_with_contents("hello").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_recursive_copy", source))
        })?;

        let b_path = src_dir.join_component("b");
        b_path.create_with_contents("bFile").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_recursive_copy", source))
        })?;

        let link_path = child_dir.join_component("link");
        link_path.symlink_to_file(["..", "b"].join(std::path::MAIN_SEPARATOR_STR))?;

        let broken_link_path = child_dir.join_component("broken");
        broken_link_path.symlink_to_file("missing")?;

        let circle_path = child_dir.join_component("circle");
        circle_path.symlink_to_dir(["..", "child"].join(std::path::MAIN_SEPARATOR_STR))?;

        let other_path = child_dir.join_component("other");
        other_path.symlink_to_dir(["..", "sibling"].join(std::path::MAIN_SEPARATOR_STR))?;

        let (_dst_tmp, dst_dir) = tmp_dir()?;

        CopyPlan::unplanned(true, None).copy(&src_dir, &dst_dir)?;

        // Ensure double copy doesn't error
        CopyPlan::unplanned(true, None).copy(&src_dir, &dst_dir)?;

        let dst_child_path = dst_dir.join_component("child");
        let dst_a_path = dst_child_path.join_component("a");
        assert_file_matches(&a_path, dst_a_path)?;

        let dst_b_path = dst_dir.join_component("b");
        assert_file_matches(&b_path, dst_b_path)?;

        let dst_link_path = dst_child_path.join_component("link");
        assert_target_matches(
            dst_link_path,
            ["..", "b"].join(std::path::MAIN_SEPARATOR_STR),
        )?;

        let dst_broken_path = dst_child_path.join_component("broken");
        assert!(!dst_broken_path.as_path().exists());

        let dst_circle_path = dst_child_path.join_component("circle");
        let dst_circle_metadata = fs::symlink_metadata(dst_circle_path).map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("test_recursive_copy", source))
        })?;
        assert!(dst_circle_metadata.is_symlink());

        let num_files = fs::read_dir(dst_child_path.as_path())
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("test_recursive_copy", source))
            })?
            .count();
        // We don't copy the broken symlink so there are only 4 entries
        assert_eq!(num_files, 4);

        let dst_other_path = dst_child_path.join_component("other");

        let dst_other_metadata =
            fs::symlink_metadata(dst_other_path.as_path()).map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("test_recursive_copy", source))
            })?;
        assert!(dst_other_metadata.is_symlink());

        let dst_c_path = dst_other_path.join_component("c");

        assert_file_matches(&c_path, dst_c_path)?;

        Ok(())
    }

    #[test_case(true)]
    #[test_case(false)]
    fn test_recursive_copy_gitignore(use_gitignore: bool) -> Result<(), Error> {
        // Directory layout:
        //
        // <src>/
        //   .gitignore
        //   invisible.txt <- ignored
        //   dist/ <- ignored
        //     output.txt
        //   child/
        //     seen.txt
        //     .hidden
        let (_src_tmp, src_dir) = tmp_dir()?;
        // Need to create this for `.gitignore` to be respected
        src_dir
            .join_component(".git")
            .create_dir_all()
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_gitignore",
                    source,
                ))
            })?;
        src_dir
            .join_component(".gitignore")
            .create_with_contents("invisible.txt\ndist/\n")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_gitignore",
                    source,
                ))
            })?;
        src_dir
            .join_component("invisible.txt")
            .create_with_contents("not here")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_gitignore",
                    source,
                ))
            })?;
        let output = src_dir.join_components(&["dist", "output.txt"]);
        output.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_gitignore",
                source,
            ))
        })?;
        output.create_with_contents("hi!").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_gitignore",
                source,
            ))
        })?;

        let child = src_dir.join_component("child");
        let seen = child.join_component("seen.txt");
        seen.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_gitignore",
                source,
            ))
        })?;
        seen.create_with_contents("here").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_gitignore",
                source,
            ))
        })?;
        let hidden = child.join_component(".hidden");
        hidden.create_with_contents("polo").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_gitignore",
                source,
            ))
        })?;

        let (_dst_tmp, dst_dir) = tmp_dir()?;
        CopyPlan::unplanned(use_gitignore, None).copy(&src_dir, &dst_dir)?;

        assert!(dst_dir.join_component(".gitignore").exists());
        assert_eq!(
            !dst_dir.join_component("invisible.txt").exists(),
            use_gitignore
        );
        assert_eq!(!dst_dir.join_component("dist").exists(), use_gitignore);
        assert!(dst_dir.join_component("child").exists());
        assert!(dst_dir.join_components(&["child", "seen.txt"]).exists());
        assert!(dst_dir.join_components(&["child", ".hidden"]).exists());

        Ok(())
    }

    #[test_case(true)]
    #[test_case(false)]
    fn test_recursive_copy_respects_repo_gitignore(use_gitignore: bool) -> Result<(), Error> {
        let (_root_tmp, root) = tmp_dir()?;
        root.join_component(".git")
            .create_dir_all()
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_respects_repo_gitignore",
                    source,
                ))
            })?;
        root.join_component(".gitignore")
            .create_with_contents("node_modules\n/apps/web/coverage\n*.log\n")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_respects_repo_gitignore",
                    source,
                ))
            })?;

        let web = root.join_components(&["apps", "web"]);
        web.create_dir_all().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_respects_repo_gitignore",
                source,
            ))
        })?;
        web.join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_respects_repo_gitignore",
                    source,
                ))
            })?;

        let node_modules = web.join_components(&["node_modules", "dep", "index.js"]);
        node_modules.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_respects_repo_gitignore",
                source,
            ))
        })?;
        node_modules.create_with_contents("dep").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_respects_repo_gitignore",
                source,
            ))
        })?;

        let coverage = web.join_components(&["coverage", "report.txt"]);
        coverage.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_respects_repo_gitignore",
                source,
            ))
        })?;
        coverage.create_with_contents("report").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_respects_repo_gitignore",
                source,
            ))
        })?;

        let nested_coverage = web.join_components(&["src", "api", "coverage", "keep.js"]);
        nested_coverage.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_respects_repo_gitignore",
                source,
            ))
        })?;
        nested_coverage
            .create_with_contents("keep")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_respects_repo_gitignore",
                    source,
                ))
            })?;

        web.join_components(&["src", "api", ".gitignore"])
            .create_with_contents("ignored.js\n")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_respects_repo_gitignore",
                    source,
                ))
            })?;
        web.join_components(&["src", "api", "ignored.js"])
            .create_with_contents("ignored")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_respects_repo_gitignore",
                    source,
                ))
            })?;

        let keep_log = web.join_components(&["logs", "keep.log"]);
        keep_log.ensure_dir().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_respects_repo_gitignore",
                source,
            ))
        })?;
        web.join_components(&["logs", ".gitignore"])
            .create_with_contents("!keep.log\n")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_respects_repo_gitignore",
                    source,
                ))
            })?;
        keep_log.create_with_contents("keep").map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_recursive_copy_respects_repo_gitignore",
                source,
            ))
        })?;
        web.join_components(&["logs", "drop.log"])
            .create_with_contents("drop")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_recursive_copy_respects_repo_gitignore",
                    source,
                ))
            })?;

        let (_dst_tmp, dst_dir) = tmp_dir()?;
        CopyPlan::unplanned(use_gitignore, Some(&root)).copy(&web, &dst_dir)?;

        assert!(dst_dir.join_component("package.json").exists());
        assert!(
            dst_dir
                .join_components(&["src", "api", "coverage", "keep.js"])
                .exists()
        );

        assert_eq!(
            !dst_dir
                .join_components(&["node_modules", "dep", "index.js"])
                .exists(),
            use_gitignore
        );
        assert_eq!(
            !dst_dir
                .join_components(&["coverage", "report.txt"])
                .exists(),
            use_gitignore
        );
        assert_eq!(
            !dst_dir
                .join_components(&["src", "api", "ignored.js"])
                .exists(),
            use_gitignore
        );
        assert!(dst_dir.join_components(&["logs", "keep.log"]).exists());
        assert_eq!(
            !dst_dir.join_components(&["logs", "drop.log"]).exists(),
            use_gitignore
        );

        Ok(())
    }

    /// A repository whose ignore rules exercise every place the walk root
    /// matters: a root ignore file, a package-level ignore file, a negation
    /// that only the nearest ignore file can express, and an anchored root
    /// pattern that must not match the same relative path in another package.
    fn ignore_fixture() -> Result<(tempfile::TempDir, AbsoluteSystemPathBuf), Error> {
        let (tmp, root) = tmp_dir()?;
        root.join_component(".git")
            .create_dir_all()
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
        root.join_component(".gitignore")
            .create_with_contents("node_modules\n/apps/web/coverage\n*.log\n")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;

        for package in fixture_packages() {
            let dir = root.join_components(&package);
            dir.create_dir_all().map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
            dir.join_component("package.json")
                .create_with_contents("{}")
                .map_err(|source| {
                    crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
                })?;
            let source = dir.join_components(&["src", "index.ts"]);
            source.ensure_dir().map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
            source.create_with_contents("export {}").map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
            let dep = dir.join_components(&["node_modules", "dep", "index.js"]);
            dep.ensure_dir().map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
            dep.create_with_contents("dep").map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
            let coverage = dir.join_components(&["coverage", "report.txt"]);
            coverage.ensure_dir().map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
            coverage.create_with_contents("report").map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
            let keep = dir.join_components(&["logs", "keep.log"]);
            keep.ensure_dir().map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
            keep.create_with_contents("keep").map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
            })?;
            dir.join_components(&["logs", ".gitignore"])
                .create_with_contents("!keep.log\n")
                .map_err(|source| {
                    crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
                })?;
            dir.join_components(&["logs", "drop.log"])
                .create_with_contents("drop")
                .map_err(|source| {
                    crate::copy::Error::Io(turbopath::IoError::new("ignore_fixture", source))
                })?;
        }

        Ok((tmp, root))
    }

    fn fixture_packages() -> [[&'static str; 2]; 3] {
        [["apps", "web"], ["apps", "docs"], ["packages", "ui"]]
    }

    /// Every path under `dir`, relative to it, sorted.
    fn listing(dir: &AbsoluteSystemPath) -> Result<Vec<String>, Error> {
        fn collect(
            base: &AbsoluteSystemPath,
            dir: &AbsoluteSystemPath,
            paths: &mut Vec<String>,
        ) -> Result<(), Error> {
            for entry in fs::read_dir(dir.as_path()).map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new("collect", source))
            })? {
                let entry = entry.map_err(|source| {
                    crate::copy::Error::Io(turbopath::IoError::new("collect", source))
                })?;
                let path = AbsoluteSystemPathBuf::try_from(entry.path().as_path())?;
                paths.push(AnchoredSystemPathBuf::new(base, &path)?.to_string());
                if entry
                    .file_type()
                    .map_err(|source| {
                        crate::copy::Error::Io(turbopath::IoError::new("collect", source))
                    })?
                    .is_dir()
                {
                    collect(base, &path, paths)?;
                }
            }
            Ok(())
        }

        let mut paths = Vec::new();
        collect(dir, dir, &mut paths)?;
        paths.sort();
        Ok(paths)
    }

    #[test_case(true)]
    #[test_case(false)]
    fn test_copy_plan_matches_individual_copies(use_gitignore: bool) -> Result<(), Error> {
        let (_root_tmp, root) = ignore_fixture()?;
        let packages: Vec<AbsoluteSystemPathBuf> = fixture_packages()
            .iter()
            .map(|package| root.join_components(package))
            .collect();

        let plan = CopyPlan::new(
            packages.iter().map(|package| package.as_ref()),
            use_gitignore,
            Some(&root),
        )?;

        for package in &packages {
            let (_planned_tmp, planned_dst) = tmp_dir()?;
            let (_single_tmp, single_dst) = tmp_dir()?;

            plan.copy(package, &planned_dst)?;
            CopyPlan::unplanned(use_gitignore, Some(&root)).copy(package, &single_dst)?;

            assert_eq!(
                listing(&planned_dst)?,
                listing(&single_dst)?,
                "planned copy of {package} should match an individual copy"
            );
        }

        Ok(())
    }

    #[test]
    fn test_copy_plan_honors_ignore_files_above_the_package() -> Result<(), Error> {
        let (_root_tmp, root) = ignore_fixture()?;
        let web = root.join_components(&["apps", "web"]);
        let docs = root.join_components(&["apps", "docs"]);

        let plan = CopyPlan::new([web.as_ref(), docs.as_ref()], true, Some(&root))?;

        let (_web_tmp, web_dst) = tmp_dir()?;
        plan.copy(&web, &web_dst)?;
        let (_docs_tmp, docs_dst) = tmp_dir()?;
        plan.copy(&docs, &docs_dst)?;

        for dst in [&web_dst, &docs_dst] {
            assert!(dst.join_components(&["src", "index.ts"]).exists());
            // `node_modules` from the root ignore file
            assert!(!dst.join_component("node_modules").exists());
            // `*.log` from the root ignore file, and the nearer negation of it
            assert!(dst.join_components(&["logs", "keep.log"]).exists());
            assert!(!dst.join_components(&["logs", "drop.log"]).exists());
        }

        // `/apps/web/coverage` is anchored at the root, so it must not take
        // the identically named directory in another package with it.
        assert!(
            !web_dst
                .join_components(&["coverage", "report.txt"])
                .exists()
        );
        assert!(
            docs_dst
                .join_components(&["coverage", "report.txt"])
                .exists()
        );

        Ok(())
    }

    #[test]
    fn test_copy_plan_honors_ignore_files_without_git_metadata() -> Result<(), Error> {
        let (_root_tmp, root) = ignore_fixture()?;
        root.join_component(".git")
            .remove_dir_all()
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_copy_plan_honors_ignore_files_without_git_metadata",
                    source,
                ))
            })?;
        let web = root.join_components(&["apps", "web"]);

        let plan = CopyPlan::new([web.as_ref()], true, Some(&root))?;
        let (_web_tmp, web_dst) = tmp_dir()?;
        plan.copy(&web, &web_dst)?;

        assert!(web_dst.join_components(&["src", "index.ts"]).exists());
        assert!(!web_dst.join_component("node_modules").exists());

        Ok(())
    }

    #[test]
    fn test_copy_plan_walks_unplanned_sources() -> Result<(), Error> {
        let (_root_tmp, root) = ignore_fixture()?;
        let web = root.join_components(&["apps", "web"]);
        let ui = root.join_components(&["packages", "ui"]);

        // Only `web` is planned; `ui` has to fall back to its own walk.
        let plan = CopyPlan::new([web.as_ref()], true, Some(&root))?;

        let (_ui_tmp, planned_dst) = tmp_dir()?;
        plan.copy(&ui, &planned_dst)?;
        let (_single_tmp, single_dst) = tmp_dir()?;
        CopyPlan::unplanned(true, Some(&root)).copy(&ui, &single_dst)?;

        assert_eq!(listing(&planned_dst)?, listing(&single_dst)?);
        assert!(!planned_dst.join_component("node_modules").exists());

        Ok(())
    }

    #[test]
    fn test_copy_plan_copies_nested_packages_into_both_sources() -> Result<(), Error> {
        let (_root_tmp, root) = ignore_fixture()?;
        let web = root.join_components(&["apps", "web"]);
        let nested = web.join_components(&["nested", "pkg"]);
        nested.create_dir_all().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_copy_plan_copies_nested_packages_into_both_sources",
                source,
            ))
        })?;
        nested
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_copy_plan_copies_nested_packages_into_both_sources",
                    source,
                ))
            })?;

        let plan = CopyPlan::new([web.as_ref(), nested.as_ref()], true, Some(&root))?;

        let (_web_tmp, web_dst) = tmp_dir()?;
        plan.copy(&web, &web_dst)?;
        let (_nested_tmp, nested_dst) = tmp_dir()?;
        plan.copy(&nested, &nested_dst)?;

        assert!(
            web_dst
                .join_components(&["nested", "pkg", "package.json"])
                .exists()
        );
        assert!(nested_dst.join_component("package.json").exists());

        Ok(())
    }

    #[test]
    fn test_copy_plan_uses_shared_git_ignore_rules() -> Result<(), Error> {
        let (_root_tmp, root) = tmp_dir()?;
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(root.as_std_path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);

        let excludes = root.join_component("global-excludes");
        excludes
            .create_with_contents("global-excluded.txt\n")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_copy_plan_uses_shared_git_ignore_rules",
                    source,
                ))
            })?;
        git(&[
            "config",
            "core.excludesFile",
            excludes.as_std_path().to_str().unwrap(),
        ]);
        root.join_components(&[".git", "info", "exclude"])
            .create_with_contents("info-excluded.txt\n")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_copy_plan_uses_shared_git_ignore_rules",
                    source,
                ))
            })?;
        root.join_component(".gitignore")
            .create_with_contents("gitignored.txt\n")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_copy_plan_uses_shared_git_ignore_rules",
                    source,
                ))
            })?;

        let web = root.join_components(&["apps", "web"]);
        web.create_dir_all().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new(
                "test_copy_plan_uses_shared_git_ignore_rules",
                source,
            ))
        })?;
        web.join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_copy_plan_uses_shared_git_ignore_rules",
                    source,
                ))
            })?;
        web.join_component("keep.txt")
            .create_with_contents("keep")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_copy_plan_uses_shared_git_ignore_rules",
                    source,
                ))
            })?;
        web.join_component(".ignore")
            .create_with_contents("keep.txt\nignore-only.txt\n")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_copy_plan_uses_shared_git_ignore_rules",
                    source,
                ))
            })?;
        web.join_component("ignore-only.txt")
            .create_with_contents("keep")
            .map_err(|source| {
                crate::copy::Error::Io(turbopath::IoError::new(
                    "test_copy_plan_uses_shared_git_ignore_rules",
                    source,
                ))
            })?;
        for ignored in ["gitignored.txt", "info-excluded.txt", "global-excluded.txt"] {
            web.join_component(ignored)
                .create_with_contents("drop")
                .map_err(|source| {
                    crate::copy::Error::Io(turbopath::IoError::new(
                        "test_copy_plan_uses_shared_git_ignore_rules",
                        source,
                    ))
                })?;
        }

        let (_dst_tmp, dst_dir) = tmp_dir()?;
        CopyPlan::unplanned(true, Some(&root)).copy(&web, &dst_dir)?;

        assert!(dst_dir.join_component("keep.txt").exists());
        assert!(dst_dir.join_component("ignore-only.txt").exists());
        for ignored in ["gitignored.txt", "info-excluded.txt", "global-excluded.txt"] {
            assert!(
                !dst_dir.join_component(ignored).exists(),
                "{ignored} should be ignored"
            );
        }

        Ok(())
    }

    fn assert_file_matches(
        a: impl AsRef<AbsoluteSystemPath>,
        b: impl AsRef<AbsoluteSystemPath>,
    ) -> Result<(), Error> {
        let a = a.as_ref();
        let b = b.as_ref();
        let a_contents = fs::read_to_string(a.as_path()).map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("assert_file_matches", source))
        })?;
        let b_contents = fs::read_to_string(b.as_path()).map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("assert_file_matches", source))
        })?;
        assert_eq!(a_contents, b_contents);
        Ok(())
    }

    fn assert_target_matches(
        link: impl AsRef<AbsoluteSystemPath>,
        expected: impl AsRef<Path>,
    ) -> Result<(), Error> {
        let link = link.as_ref();
        let path = link.read_link().map_err(|source| {
            crate::copy::Error::Io(turbopath::IoError::new("assert_target_matches", source))
        })?;
        assert_eq!(path.as_path(), expected.as_ref());
        Ok(())
    }
}
