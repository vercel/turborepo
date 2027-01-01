//! Read-only views of the files a package draws its inputs from.
//!
//! Paths passed to and returned from a view are relative to the view's root:
//! the git root for [`RepoGitIndex`] and the turbo root for
//! [`DirectoryWalkView`].

use std::{collections::HashSet, io::ErrorKind};

use tracing::info;
use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, RelativeUnixPathBuf};

use crate::{Error, GitCli, GitHashes, GitRepo, IgnoreSnapshot, OidHash, RepoGitIndex, manual};

/// The questions input selection and hashing ask of a file source.
pub trait SourceView {
    /// The absolute root that view-relative paths are anchored to.
    fn root(&self) -> &AbsoluteSystemPath;

    /// The package's default files, as view-root-relative paths.
    ///
    /// `package_path` is relative to [`SourceView::root`].
    fn default_files(
        &self,
        package_path: &AnchoredSystemPath,
    ) -> Result<Vec<RelativeUnixPathBuf>, Error>;

    /// The recorded blob hash of a clean tracked file, keyed by a
    /// view-root-relative path. Returns `None` when the file is dirty,
    /// untracked, deleted, or unknown to the view.
    fn known_hash(&self, path: &RelativeUnixPathBuf) -> Option<OidHash>;

    /// Whether the view-root-relative path is tracked by Git.
    fn is_tracked(&self, path: &RelativeUnixPathBuf) -> bool;
}

impl SourceView for RepoGitIndex {
    fn root(&self) -> &AbsoluteSystemPath {
        RepoGitIndex::root(self)
    }

    fn default_files(
        &self,
        package_path: &AnchoredSystemPath,
    ) -> Result<Vec<RelativeUnixPathBuf>, Error> {
        let pkg_prefix = package_path.to_unix();
        let (hashes, to_hash) = self.get_package_hashes(&pkg_prefix)?;
        let mut files = Vec::with_capacity(hashes.len() + to_hash.len());
        for package_relative in hashes.into_keys() {
            let path = if pkg_prefix.as_str().is_empty() {
                package_relative
            } else {
                RelativeUnixPathBuf::new(format!(
                    "{}/{}",
                    pkg_prefix.as_str(),
                    package_relative.as_str()
                ))?
            };
            files.push(path);
        }
        files.extend(to_hash);
        files.sort();
        files.dedup();
        Ok(files)
    }

    fn known_hash(&self, path: &RelativeUnixPathBuf) -> Option<OidHash> {
        self.clean_tracked_hash(path)
    }

    fn is_tracked(&self, path: &RelativeUnixPathBuf) -> bool {
        RepoGitIndex::is_tracked(self, path)
    }
}

pub(crate) struct GitPackageView<'a> {
    root: &'a AbsoluteSystemPath,
    package: RelativeUnixPathBuf,
    tracked: GitHashes,
    stale: HashSet<RelativeUnixPathBuf>,
    files: Vec<RelativeUnixPathBuf>,
}

impl<'a> GitPackageView<'a> {
    pub(crate) fn load(
        git: &'a GitRepo,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
    ) -> Result<Self, Error> {
        let full_package_path = turbo_root.resolve(package_path);
        let package = git.root().anchor(&full_package_path)?.to_unix();
        let mut package_hashes = git.git_ls_tree(&full_package_path)?;
        let stale_paths =
            git.append_git_status(&full_package_path, &package, &mut package_hashes)?;

        let mut tracked = GitHashes::with_capacity(package_hashes.len());
        for (package_relative, hash) in package_hashes {
            let absolute = full_package_path.join_unix_path(&package_relative);
            tracked.insert(git.root().anchor(&absolute)?.to_unix(), hash);
        }
        let stale: HashSet<RelativeUnixPathBuf> = stale_paths.into_iter().collect();
        let mut files: Vec<RelativeUnixPathBuf> = tracked.keys().cloned().collect();
        files.extend(stale.iter().cloned());
        files.sort();
        files.dedup();

        Ok(Self {
            root: git.root(),
            package,
            tracked,
            stale,
            files,
        })
    }
}

impl SourceView for GitPackageView<'_> {
    fn root(&self) -> &AbsoluteSystemPath {
        self.root
    }

    fn default_files(
        &self,
        package_path: &AnchoredSystemPath,
    ) -> Result<Vec<RelativeUnixPathBuf>, Error> {
        let requested = package_path.to_unix();
        if requested != self.package {
            return Err(Error::git_error(format!(
                "package view for {} cannot select {requested}",
                self.package
            )));
        }
        Ok(self.files.clone())
    }

    fn known_hash(&self, path: &RelativeUnixPathBuf) -> Option<OidHash> {
        if self.stale.contains(path) {
            return None;
        }
        self.tracked.get(path).copied()
    }

    fn is_tracked(&self, path: &RelativeUnixPathBuf) -> bool {
        self.tracked.contains_key(path)
    }
}

/// A [`SourceView`] backed only by a directory walk and Git's ignore rules.
///
/// It has no index to consult, so [`SourceView::known_hash`] is always `None`
/// and [`SourceView::is_tracked`] is always `false`. A path hidden by
/// `.gitignore` but tracked by Git is therefore missing from
/// [`SourceView::default_files`]. A caller that has a git root and needs that
/// distinction supplies it from a git-backed view instead.
pub struct DirectoryWalkView<'a> {
    turbo_root: &'a AbsoluteSystemPath,
    git_root: Option<&'a AbsoluteSystemPath>,
}

impl<'a> DirectoryWalkView<'a> {
    pub fn new(
        turbo_root: &'a AbsoluteSystemPath,
        git_root: Option<&'a AbsoluteSystemPath>,
    ) -> Self {
        Self {
            turbo_root,
            git_root,
        }
    }

    fn default_files_with_snapshot(
        &self,
        package_path: &AnchoredSystemPath,
        ignore_snapshot: &IgnoreSnapshot,
    ) -> Result<Vec<RelativeUnixPathBuf>, Error> {
        let full_package_path = self.turbo_root.resolve(package_path);
        let effective_root = self.git_root.unwrap_or(self.turbo_root);
        let git_metadata_path = effective_root.join_component(".git");
        let walker = ignore_snapshot
            .walk(&full_package_path)
            .follow_links(true)
            .sort_by_file_name()
            .filter_entry(manual::bounded_entry_filter(
                &full_package_path,
                self.turbo_root,
                Some(git_metadata_path),
            ))
            .build();

        let mut files = Vec::new();
        for dirent in walker {
            let dirent = match dirent {
                Err(error) if manual::is_link_cycle(&error) => continue,
                Err(error) if manual::is_missing_entry(&error) => {
                    info!(error = %error, "skipping missing hash candidate");
                    continue;
                }
                dirent => dirent?,
            };
            let metadata = match dirent.metadata() {
                Ok(metadata) => metadata,
                Err(error)
                    if error
                        .io_error()
                        .is_some_and(|error| error.kind() == ErrorKind::NotFound) =>
                {
                    info!(path = %dirent.path().display(), "discovered hash candidate disappeared");
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if !metadata.is_file() {
                continue;
            }
            let path = AbsoluteSystemPath::from_std_path(dirent.path())?;
            files.push(self.turbo_root.anchor(path)?.to_unix());
        }
        files.sort();
        files.dedup();
        Ok(files)
    }
}

impl SourceView for DirectoryWalkView<'_> {
    fn root(&self) -> &AbsoluteSystemPath {
        self.turbo_root
    }

    fn default_files(
        &self,
        package_path: &AnchoredSystemPath,
    ) -> Result<Vec<RelativeUnixPathBuf>, Error> {
        let full_package_path = self.turbo_root.resolve(package_path);
        let effective_root = self.git_root.unwrap_or(self.turbo_root);
        let git = GitCli::new(effective_root.as_std_path()).ok();
        let ignore_snapshot = IgnoreSnapshot::load_for_walk(
            git.as_ref(),
            self.turbo_root.as_std_path(),
            full_package_path.as_std_path(),
        );
        self.default_files_with_snapshot(package_path, &ignore_snapshot)
    }

    fn known_hash(&self, _path: &RelativeUnixPathBuf) -> Option<OidHash> {
        None
    }

    fn is_tracked(&self, _path: &RelativeUnixPathBuf) -> bool {
        false
    }
}

#[cfg(test)]
pub(crate) struct InProcessDirectoryWalkView<'a> {
    inner: DirectoryWalkView<'a>,
}

#[cfg(test)]
impl<'a> InProcessDirectoryWalkView<'a> {
    pub(crate) fn new(turbo_root: &'a AbsoluteSystemPath) -> Self {
        Self {
            inner: DirectoryWalkView::new(turbo_root, Some(turbo_root)),
        }
    }
}

#[cfg(test)]
impl SourceView for InProcessDirectoryWalkView<'_> {
    fn root(&self) -> &AbsoluteSystemPath {
        self.inner.root()
    }

    fn default_files(
        &self,
        package_path: &AnchoredSystemPath,
    ) -> Result<Vec<RelativeUnixPathBuf>, Error> {
        let full_package_path = self.inner.turbo_root.resolve(package_path);
        let ignore_snapshot = IgnoreSnapshot::load_for_walk_without_git(
            self.inner.turbo_root.as_std_path(),
            full_package_path.as_std_path(),
        );
        self.inner
            .default_files_with_snapshot(package_path, &ignore_snapshot)
    }

    fn known_hash(&self, path: &RelativeUnixPathBuf) -> Option<OidHash> {
        self.inner.known_hash(path)
    }

    fn is_tracked(&self, path: &RelativeUnixPathBuf) -> bool {
        self.inner.is_tracked(path)
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPath, RelativeUnixPathBuf};

    use super::*;
    use crate::{SCM, test_utils};

    const PACKAGE: &str = "packages/a";

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: AbsoluteSystemPathBuf,
    }

    fn write(root: &AbsoluteSystemPath, path: &str, body: &str) {
        let path = root.join_unix_path(RelativeUnixPathBuf::new(path).unwrap());
        path.ensure_dir().unwrap();
        path.create_with_contents(body).unwrap();
    }

    fn fixture() -> Fixture {
        let (tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo(&root);
        root.join_component(".gitignore")
            .create_with_contents(
                "packages/a/ignored.log\npackages/a/tracked-ignored.txt\npackages/a/ignored-dir/\n",
            )
            .unwrap();
        for (path, body) in [
            ("packages/a/package.json", "{}"),
            ("packages/a/src/tracked.ts", "tracked v1"),
            ("packages/a/src/dirty.ts", "dirty v1"),
            ("packages/a/src/deleted.ts", "deleted v1"),
            ("packages/a/tracked-ignored.txt", "tracked ignored v1"),
        ] {
            write(&root, path, body);
        }
        test_utils::require_git_cmd(&root, &["add", "-f", "packages/a/tracked-ignored.txt"]);
        test_utils::commit_all(&root);

        write(&root, "packages/a/src/dirty.ts", "dirty v2");
        std::fs::remove_file(
            root.join_unix_path(RelativeUnixPathBuf::new("packages/a/src/deleted.ts").unwrap())
                .as_std_path(),
        )
        .unwrap();
        write(&root, "packages/a/ignored.log", "ignored v1");
        write(&root, "packages/a/ignored-dir/secret.ts", "ignored dir v1");
        write(&root, "packages/a/src/untracked.ts", "untracked v1");

        Fixture { _tmp: tmp, root }
    }

    fn paths(values: &[&str]) -> Vec<RelativeUnixPathBuf> {
        let mut values: Vec<RelativeUnixPathBuf> = values
            .iter()
            .map(|value| RelativeUnixPathBuf::new(*value).unwrap())
            .collect();
        values.sort();
        values
    }

    fn git_stdout(root: &AbsoluteSystemPath, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn git_index_view_answers_default_files_hash_and_tracked() {
        let fixture = fixture();
        let package = AnchoredSystemPath::new(PACKAGE).unwrap();
        let index = SCM::new(&fixture.root).build_repo_index(16).unwrap();

        assert_eq!(
            index.default_files(package).unwrap(),
            paths(&[
                "packages/a/package.json",
                "packages/a/src/dirty.ts",
                "packages/a/src/tracked.ts",
                "packages/a/src/untracked.ts",
                "packages/a/tracked-ignored.txt",
            ])
        );

        let tracked_hash = index
            .known_hash(&RelativeUnixPathBuf::new("packages/a/src/tracked.ts").unwrap())
            .expect("clean tracked file has a recorded hash");
        assert_eq!(
            &*tracked_hash,
            git_stdout(
                &fixture.root,
                &["rev-parse", "HEAD:packages/a/src/tracked.ts"]
            )
        );
        assert_eq!(
            index.known_hash(&RelativeUnixPathBuf::new("packages/a/tracked-ignored.txt").unwrap()),
            Some(OidHash::from_hex_str(&git_stdout(
                &fixture.root,
                &["rev-parse", "HEAD:packages/a/tracked-ignored.txt"],
            )))
        );

        for dirty_or_unknown in [
            "packages/a/src/dirty.ts",
            "packages/a/src/deleted.ts",
            "packages/a/src/untracked.ts",
            "packages/a/ignored.log",
            "packages/a/missing.ts",
        ] {
            assert_eq!(
                index.known_hash(&RelativeUnixPathBuf::new(dirty_or_unknown).unwrap()),
                None,
                "{dirty_or_unknown} must not reuse a recorded hash"
            );
        }

        for tracked in [
            "packages/a/src/tracked.ts",
            "packages/a/src/dirty.ts",
            "packages/a/tracked-ignored.txt",
        ] {
            assert!(
                index.is_tracked(&RelativeUnixPathBuf::new(tracked).unwrap()),
                "{tracked} is tracked"
            );
        }
        for untracked in [
            "packages/a/src/deleted.ts",
            "packages/a/src/untracked.ts",
            "packages/a/ignored.log",
            "packages/a/missing.ts",
        ] {
            assert!(
                !index.is_tracked(&RelativeUnixPathBuf::new(untracked).unwrap()),
                "{untracked} is not tracked"
            );
        }
    }

    #[test]
    fn package_git_view_answers_like_the_index_view() {
        let fixture = fixture();
        let package = AnchoredSystemPath::new(PACKAGE).unwrap();
        let scm = SCM::new(&fixture.root);
        let index = scm.build_repo_index(16).unwrap();
        let SCM::Git(git) = &scm else {
            panic!("expected git SCM");
        };
        let view = GitPackageView::load(git, &fixture.root, package).unwrap();

        assert_eq!(
            view.default_files(package).unwrap(),
            index.default_files(package).unwrap()
        );
        for probe in [
            "packages/a/package.json",
            "packages/a/src/tracked.ts",
            "packages/a/src/dirty.ts",
            "packages/a/src/deleted.ts",
            "packages/a/src/untracked.ts",
            "packages/a/tracked-ignored.txt",
            "packages/a/ignored.log",
            "packages/a/ignored-dir/secret.ts",
            "packages/a/missing.ts",
        ] {
            let path = RelativeUnixPathBuf::new(probe).unwrap();
            assert_eq!(view.known_hash(&path), index.known_hash(&path), "{probe}");
            assert_eq!(view.is_tracked(&path), index.is_tracked(&path), "{probe}");
        }
    }

    #[test]
    fn directory_walk_view_lists_default_files_without_tracked_overrides() {
        let fixture = fixture();
        let package = AnchoredSystemPath::new(PACKAGE).unwrap();
        let view = DirectoryWalkView::new(&fixture.root, Some(&fixture.root));

        let files = view.default_files(package).unwrap();
        assert_eq!(
            files,
            paths(&[
                "packages/a/package.json",
                "packages/a/src/dirty.ts",
                "packages/a/src/tracked.ts",
                "packages/a/src/untracked.ts",
            ])
        );
        assert!(!files.contains(&RelativeUnixPathBuf::new("packages/a/ignored.log").unwrap()));
        assert!(
            !files.contains(&RelativeUnixPathBuf::new("packages/a/tracked-ignored.txt").unwrap())
        );
        assert!(
            !files.contains(&RelativeUnixPathBuf::new("packages/a/ignored-dir/secret.ts").unwrap())
        );
        assert!(
            view.default_files(AnchoredSystemPath::new("packages/missing").unwrap())
                .unwrap()
                .is_empty()
        );

        let tracked = RelativeUnixPathBuf::new("packages/a/src/tracked.ts").unwrap();
        assert_eq!(view.known_hash(&tracked), None);
        assert!(!view.is_tracked(&tracked));
    }

    #[test]
    fn views_agree_on_every_default_file_they_can_both_see() {
        let fixture = fixture();
        let package = AnchoredSystemPath::new(PACKAGE).unwrap();
        let index = SCM::new(&fixture.root).build_repo_index(16).unwrap();
        let walk = DirectoryWalkView::new(&fixture.root, Some(&fixture.root));

        let indexed = index.default_files(package).unwrap();
        let walked = walk.default_files(package).unwrap();
        let tracked_ignored = RelativeUnixPathBuf::new("packages/a/tracked-ignored.txt").unwrap();
        assert!(indexed.contains(&tracked_ignored));
        assert!(!walked.contains(&tracked_ignored));

        let mut shared = indexed;
        shared.retain(|path| path != &tracked_ignored);
        assert_eq!(walked, shared);
    }

    #[cfg(unix)]
    #[test]
    fn both_views_include_symlinked_file_paths() {
        let fixture = fixture();
        let link = fixture
            .root
            .join_unix_path(RelativeUnixPathBuf::new("packages/a/linked.ts").unwrap());
        std::os::unix::fs::symlink("src/tracked.ts", link.as_std_path()).unwrap();

        let package = AnchoredSystemPath::new(PACKAGE).unwrap();
        let index = SCM::new(&fixture.root).build_repo_index(16).unwrap();
        let walk = DirectoryWalkView::new(&fixture.root, Some(&fixture.root));
        let link = RelativeUnixPathBuf::new("packages/a/linked.ts").unwrap();

        assert!(index.default_files(package).unwrap().contains(&link));
        assert!(walk.default_files(package).unwrap().contains(&link));
        assert_eq!(index.known_hash(&link), None);
        assert!(!index.is_tracked(&link));
        assert_eq!(walk.known_hash(&link), None);
        assert!(!walk.is_tracked(&link));
    }
}
