//! Relative `/` paths whose type records the directory they start from.
//!
//! A [`GitPath`] starts at the Git root, a [`RepoPath`] at the repository
//! root, and a [`PackagePath`] at a package directory. Conversions between
//! the three anchors go through [`GitRepo`] so the roots involved in the
//! conversion are explicit.

use std::fmt::{Display, Formatter};

use turbopath::{AbsoluteSystemPath, PathError, RelativeUnixPath, RelativeUnixPathBuf};

use crate::{Error, GitRepo};

fn validate_relative_path(path: String) -> Result<RelativeUnixPathBuf, PathError> {
    let relative = RelativeUnixPathBuf::new(path.as_str())?;
    if !path.is_empty()
        && path
            .split('/')
            .any(|component| component.is_empty() || matches!(component, "." | ".."))
    {
        return Err(PathError::MalformedPath(path));
    }
    Ok(relative)
}

macro_rules! anchored_path {
    ($( $(#[$meta:meta])* $name:ident ),+ $(,)?) => {
        $(
            $(#[$meta])*
            #[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $name(RelativeUnixPathBuf);

            impl $name {
                /// Validates that `path` is a normalized path relative to this
                /// type's anchor.
                pub fn new(path: impl Into<String>) -> Result<Self, PathError> {
                    Ok(Self(validate_relative_path(path.into())?))
                }

                pub fn as_str(&self) -> &str {
                    self.0.as_str()
                }

                pub fn as_relative(&self) -> &RelativeUnixPath {
                    &self.0
                }

                pub fn is_empty(&self) -> bool {
                    self.0.is_empty()
                }
            }

            impl Display for $name {
                fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
                    Display::fmt(&self.0, f)
                }
            }

            impl TryFrom<&str> for $name {
                type Error = PathError;

                fn try_from(path: &str) -> Result<Self, Self::Error> {
                    Self::new(path)
                }
            }

            impl TryFrom<String> for $name {
                type Error = PathError;

                fn try_from(path: String) -> Result<Self, Self::Error> {
                    Self::new(path)
                }
            }

            impl AsRef<RelativeUnixPath> for $name {
                fn as_ref(&self) -> &RelativeUnixPath {
                    self.as_relative()
                }
            }
        )+
    };
}

anchored_path! {
    /// A path relative to the Git repository root.
    GitPath,
    /// A path relative to the Turborepo repository root.
    RepoPath,
    /// A path relative to a package directory.
    PackagePath,
}

fn join_relative(
    prefix: &RelativeUnixPath,
    path: &RelativeUnixPath,
) -> Result<RelativeUnixPathBuf, PathError> {
    if prefix.is_empty() {
        return Ok(path.to_owned());
    }
    if path.is_empty() {
        return Ok(prefix.to_owned());
    }
    RelativeUnixPathBuf::new(format!("{}/{}", prefix.as_str(), path.as_str()))
}

fn strip_anchor(
    prefix: &RelativeUnixPath,
    path: &RelativeUnixPath,
) -> Result<RelativeUnixPathBuf, PathError> {
    path.strip_prefix(prefix).map(RelativeUnixPath::to_owned)
}

impl GitRepo {
    fn git_prefix(&self, repo_root: &AbsoluteSystemPath) -> Result<GitPath, Error> {
        let prefix = self.root().anchor(repo_root)?.to_unix();
        Ok(GitPath::new(prefix.into_inner())?)
    }

    /// Converts a repository-root-relative path to a Git-root-relative path.
    pub fn to_git(
        &self,
        repo_root: &AbsoluteSystemPath,
        path: &RepoPath,
    ) -> Result<GitPath, Error> {
        let prefix = self.git_prefix(repo_root)?;
        let joined = join_relative(prefix.as_relative(), path.as_relative())?;
        Ok(GitPath::new(joined.into_inner())?)
    }

    /// Converts a Git-root-relative path to a repository-root-relative path.
    /// Fails if the path is outside the repository root.
    pub fn to_repo(
        &self,
        repo_root: &AbsoluteSystemPath,
        path: &GitPath,
    ) -> Result<RepoPath, Error> {
        let prefix = self.git_prefix(repo_root)?;
        let stripped = strip_anchor(prefix.as_relative(), path.as_relative())?;
        Ok(RepoPath::new(stripped.into_inner())?)
    }

    /// Converts a repository-root-relative path to a package-relative path.
    /// Fails if the path is outside the package directory.
    pub fn to_package(&self, package: &RepoPath, path: &RepoPath) -> Result<PackagePath, Error> {
        let stripped = strip_anchor(package.as_relative(), path.as_relative())?;
        Ok(PackagePath::new(stripped.into_inner())?)
    }

    /// Converts a package-relative path to a repository-root-relative path.
    pub fn to_repo_from_package(
        &self,
        package: &RepoPath,
        path: &PackagePath,
    ) -> Result<RepoPath, Error> {
        let joined = join_relative(package.as_relative(), path.as_relative())?;
        Ok(RepoPath::new(joined.into_inner())?)
    }

    /// Converts a package-relative path to a Git-root-relative path.
    pub fn to_git_from_package(
        &self,
        repo_root: &AbsoluteSystemPath,
        package: &RepoPath,
        path: &PackagePath,
    ) -> Result<GitPath, Error> {
        let repo_path = self.to_repo_from_package(package, path)?;
        self.to_git(repo_root, &repo_path)
    }

    /// Converts a Git-root-relative path to a package-relative path.
    /// Fails if the path is outside the package directory.
    pub fn to_package_from_git(
        &self,
        repo_root: &AbsoluteSystemPath,
        package: &RepoPath,
        path: &GitPath,
    ) -> Result<PackagePath, Error> {
        let repo_path = self.to_repo(repo_root, path)?;
        self.to_package(package, &repo_path)
    }
}

#[cfg(test)]
mod tests {
    use turbopath::{
        AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, PathError,
        RelativeUnixPathBuf,
    };

    use super::{GitPath, PackagePath, RepoPath};
    use crate::{Error, SCM, test_utils};

    fn write(root: &AbsoluteSystemPath, path: &str, body: &str) {
        let path = root.join_unix_path(RelativeUnixPathBuf::new(path).unwrap());
        path.ensure_dir().unwrap();
        path.create_with_contents(body).unwrap();
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        git_root: AbsoluteSystemPathBuf,
        repo_root: AbsoluteSystemPathBuf,
    }

    fn fixture() -> Fixture {
        let (tmp, git_root) = test_utils::tmp_dir();
        test_utils::init_repo(&git_root);
        let repo_root = git_root.join_component("project");
        write(&repo_root, ".gitignore", "packages/app/ignored.log\n");
        write(&repo_root, "packages/app/package.json", "{}");
        write(&repo_root, "packages/app/src/main.rs", "fn main() {}");
        write(&repo_root, "packages/app/ignored.log", "ignored");
        test_utils::commit_all(&git_root);
        Fixture {
            _tmp: tmp,
            git_root,
            repo_root,
        }
    }

    fn git_repo(fixture: &Fixture) -> crate::GitRepo {
        let scm = SCM::new(&fixture.repo_root);
        let SCM::Git(git) = scm else {
            panic!("expected Git SCM");
        };
        git
    }

    #[test]
    fn converts_between_git_repo_and_package_anchors() {
        let fixture = fixture();
        let git = git_repo(&fixture);
        let package = RepoPath::new("packages/app").unwrap();
        let git_file = GitPath::new("project/packages/app/src/main.rs").unwrap();

        let repo_file = git.to_repo(&fixture.repo_root, &git_file).unwrap();
        assert_eq!(repo_file.as_str(), "packages/app/src/main.rs");

        let package_file = git.to_package(&package, &repo_file).unwrap();
        assert_eq!(package_file.as_str(), "src/main.rs");

        assert_eq!(
            git.to_package_from_git(&fixture.repo_root, &package, &git_file)
                .unwrap(),
            package_file
        );
        assert_eq!(
            git.to_repo_from_package(&package, &package_file).unwrap(),
            repo_file
        );
        assert_eq!(
            git.to_git_from_package(&fixture.repo_root, &package, &package_file)
                .unwrap(),
            git_file
        );
        assert_eq!(
            git.to_git(&fixture.repo_root, &repo_file).unwrap(),
            git_file
        );

        assert_eq!(
            git.to_repo(&fixture.repo_root, &GitPath::new("project").unwrap())
                .unwrap(),
            RepoPath::new("").unwrap()
        );
        assert_eq!(
            git.to_git(&fixture.repo_root, &RepoPath::new("").unwrap())
                .unwrap(),
            GitPath::new("project").unwrap()
        );
        assert_eq!(
            git.to_package(&package, &package).unwrap(),
            PackagePath::new("").unwrap()
        );
        assert_eq!(
            git.to_repo_from_package(&package, &PackagePath::new("").unwrap())
                .unwrap(),
            package
        );

        let git_root_file = GitPath::new("project/packages/app/package.json").unwrap();
        let repo_root_file = git.to_repo(&fixture.git_root, &git_root_file).unwrap();
        assert_eq!(repo_root_file.as_str(), "project/packages/app/package.json");
        assert_eq!(
            git.to_git(&fixture.git_root, &repo_root_file).unwrap(),
            git_root_file
        );
    }

    #[test]
    fn package_at_repository_root_uses_identity_prefix() {
        let fixture = fixture();
        let git = git_repo(&fixture);
        let package = RepoPath::new("").unwrap();
        let repo_file = RepoPath::new("packages/app/package.json").unwrap();

        assert_eq!(
            git.to_package(&package, &repo_file).unwrap(),
            PackagePath::new("packages/app/package.json").unwrap()
        );
        assert_eq!(
            git.to_repo_from_package(
                &package,
                &PackagePath::new("packages/app/package.json").unwrap()
            )
            .unwrap(),
            repo_file
        );
    }

    #[test]
    fn ignored_path_converts_and_stays_out_of_package_hashes() {
        let fixture = fixture();
        let git = git_repo(&fixture);
        let package = RepoPath::new("packages/app").unwrap();
        let ignored = GitPath::new("project/packages/app/ignored.log").unwrap();

        let ignored_repo = git.to_repo(&fixture.repo_root, &ignored).unwrap();
        let ignored_package = git.to_package(&package, &ignored_repo).unwrap();
        assert_eq!(ignored_package.as_str(), "ignored.log");

        let scm = SCM::new(&fixture.repo_root);
        let hashes = scm
            .get_package_file_hashes::<&str>(
                &fixture.repo_root,
                AnchoredSystemPath::new("packages/app").unwrap(),
                &[],
                false,
                None,
            )
            .unwrap();
        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("package.json").unwrap()));
        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("src/main.rs").unwrap()));
        assert!(!hashes.contains_key(&RelativeUnixPathBuf::new("ignored.log").unwrap()));
    }

    #[test]
    fn nested_repo_input_hashes_keep_package_anchor() {
        let (_tmp, git_root) = test_utils::tmp_dir();
        test_utils::init_repo(&git_root);
        let repo_root = git_root.join_components(&["packages", "app"]);
        write(&repo_root, ".gitignore", "packages/app/ignored.log\n");
        write(&repo_root, "packages/app/package.json", "{}");
        write(&repo_root, "packages/app/src/main.rs", "fn main() {}");
        write(&repo_root, "packages/app/ignored.log", "ignored");
        write(&repo_root, "packages/other/sibling.txt", "sibling");
        test_utils::commit_all(&git_root);

        let scm = SCM::new(&repo_root);
        let index = std::sync::Arc::new(scm.build_repo_index(16).unwrap());
        let scm = scm.with_repo_index(index);
        let package = AnchoredSystemPath::new("packages/app").unwrap();
        let inputs = ["src/**", "../other/sibling.txt"];
        let hashes = scm
            .get_package_file_hashes::<&str>(&repo_root, package, &inputs, true, None)
            .unwrap();

        let mut keys: Vec<_> = hashes.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["../other/sibling.txt", "package.json", "src/main.rs"]
        );

        let manual = crate::manual::get_package_file_hashes_without_git(
            &repo_root, package, &inputs, true, None, None,
        )
        .unwrap();
        assert_eq!(hashes, manual);
    }

    #[test]
    fn rejects_paths_outside_package() {
        let fixture = fixture();
        let git = git_repo(&fixture);
        let package = RepoPath::new("packages/app").unwrap();

        let err = git
            .to_package(&package, &RepoPath::new("packages/apple/main.rs").unwrap())
            .unwrap_err();
        assert!(matches!(err, Error::Path(PathError::PrefixError(..), _)));

        let err = git
            .to_package(&package, &RepoPath::new("packages/other/main.rs").unwrap())
            .unwrap_err();
        assert!(matches!(err, Error::Path(PathError::NotParent(..), _)));
    }

    #[test]
    fn rejects_git_paths_outside_repository_and_bad_inputs() {
        let fixture = fixture();
        let git = git_repo(&fixture);

        let err = git
            .to_repo(
                &fixture.repo_root,
                &GitPath::new("project-sibling/file.txt").unwrap(),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Path(PathError::PrefixError(..), _)));

        let err = git
            .to_repo(
                &fixture.repo_root,
                &GitPath::new("outside/file.txt").unwrap(),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Path(PathError::NotParent(..), _)));

        assert!(matches!(
            GitPath::new("/absolute/path"),
            Err(PathError::NotRelative(_))
        ));
        assert!(matches!(
            RepoPath::new("../outside"),
            Err(PathError::MalformedPath(_))
        ));
        assert!(matches!(
            PackagePath::new("packages//app"),
            Err(PathError::MalformedPath(_))
        ));
        assert!(matches!(
            PackagePath::new("./file"),
            Err(PathError::MalformedPath(_))
        ));

        let err = git
            .to_repo(
                &fixture.git_root.join_component("other"),
                &GitPath::new("project/file.txt").unwrap(),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Path(PathError::NotParent(..), _)));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_absolute_paths() {
        for path in [
            "C:/absolute/path",
            "C:\\absolute\\path",
            "\\\\server\\share\\path",
        ] {
            assert!(matches!(GitPath::new(path), Err(PathError::NotRelative(_))));
            assert!(matches!(
                RepoPath::new(path),
                Err(PathError::NotRelative(_))
            ));
            assert!(matches!(
                PackagePath::new(path),
                Err(PathError::NotRelative(_))
            ));
        }
    }
}
