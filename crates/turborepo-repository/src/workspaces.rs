use std::{fmt, str::FromStr as _};

use globwalk::{
    Matcher, PatternSet, Settings, ValidatedGlob, WalkError, WalkType, fix_glob_pattern,
};
use itertools::Itertools as _;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, PathError};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid workspace glob {fixed}: {reason}")]
    Glob {
        fixed: String,
        reason: String,
        #[source]
        err: Box<globwalk::WalkError>,
    },
    #[error("Invalid globwalk pattern {0}")]
    Globwalk(#[from] globwalk::GlobError),
    #[error(transparent)]
    WalkError(#[from] globwalk::WalkError),
    #[error(transparent)]
    Path(#[from] PathError),
    #[error("Workspace package resolves outside repository root: {0}")]
    WorkspacePackageOutsideRepo(String),
}

// WorkspaceGlobs is suitable for finding package.json files via globwalk
#[derive(Clone)]
pub struct WorkspaceGlobs {
    directory_matcher: Matcher,
    package_json_inclusions: Vec<ValidatedGlob>,
    pub raw_inclusions: Vec<String>,
    pub raw_exclusions: Vec<String>,
    validated_exclusions: Vec<ValidatedGlob>,
}

impl Error {
    pub fn invalid_glob(fixed: String, err: WalkError) -> Self {
        let reason = match &err {
            WalkError::BadPattern(_, inner) => inner.to_string(),
            _ => err.to_string(),
        };
        Self::Glob {
            fixed,
            reason,
            err: Box::new(err),
        }
    }
}

impl fmt::Debug for WorkspaceGlobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceGlobs")
            .field("inclusions", &self.raw_inclusions)
            .field("exclusions", &self.raw_exclusions)
            .finish()
    }
}

impl PartialEq for WorkspaceGlobs {
    fn eq(&self, other: &Self) -> bool {
        // Use the literals for comparison, not the compiled globs
        self.raw_inclusions == other.raw_inclusions && self.raw_exclusions == other.raw_exclusions
    }
}

impl Eq for WorkspaceGlobs {}

fn first_invalid_directory_glob(
    raw_inclusions: &[String],
    raw_exclusions: &[String],
) -> Option<Error> {
    raw_inclusions.iter().chain(raw_exclusions).find_map(|raw| {
        let fixed = fix_glob_pattern(raw).into_owned();
        let single = PatternSet::new(std::slice::from_ref(&fixed), &[] as &[String]);
        single
            .exact_matcher()
            .err()
            .map(|err| Error::invalid_glob(fixed, err))
    })
}

fn compile_directory_matcher(
    raw_inclusions: &[String],
    raw_exclusions: &[String],
) -> Result<Matcher, Error> {
    PatternSet::new(raw_inclusions, raw_exclusions)
        .exact_matcher()
        .map_err(|err| {
            first_invalid_directory_glob(raw_inclusions, raw_exclusions).unwrap_or_else(|| {
                let fixed = match &err {
                    WalkError::BadPattern(pattern, _) => pattern.clone(),
                    _ => raw_inclusions.iter().chain(raw_exclusions).join(","),
                };
                Error::invalid_glob(fixed, err)
            })
        })
}

impl WorkspaceGlobs {
    pub fn new<S: Into<String>>(inclusions: Vec<S>, exclusions: Vec<S>) -> Result<Self, Error> {
        Self::compile(
            inclusions.into_iter().map(Into::into).collect(),
            exclusions.into_iter().map(Into::into).collect(),
        )
    }

    fn compile(raw_inclusions: Vec<String>, raw_exclusions: Vec<String>) -> Result<Self, Error> {
        let package_json_inclusions = raw_inclusions
            .iter()
            .map(|s| {
                let mut s: String = s.clone();
                if s.ends_with('/') {
                    s.push_str("package.json");
                } else {
                    s.push_str("/package.json");
                }
                ValidatedGlob::from_str(&s)
            })
            .collect::<Result<Vec<ValidatedGlob>, _>>()?;
        let directory_matcher = compile_directory_matcher(&raw_inclusions, &raw_exclusions)?;
        let validated_exclusions = raw_exclusions
            .iter()
            .map(|e| ValidatedGlob::from_str(e))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            directory_matcher,
            package_json_inclusions,
            validated_exclusions,
            raw_exclusions,
            raw_inclusions,
        })
    }

    /// Checks if the given `target` matches this `WorkspaceGlobs`.
    ///
    /// Errors:
    /// This function returns an Err if `root` is not a valid anchor for
    /// `target`
    pub fn target_is_workspace(
        &self,
        root: &AbsoluteSystemPath,
        target: &AbsoluteSystemPath,
    ) -> Result<bool, PathError> {
        let search_value = root.anchor(target)?;
        let search_value = search_value.to_unix();
        Ok(self.directory_matcher.is_match(search_value.as_str()))
    }

    pub fn get_package_jsons(
        &self,
        repo_root: &AbsoluteSystemPath,
    ) -> Result<impl Iterator<Item = AbsoluteSystemPathBuf> + use<>, Error> {
        let files = {
            let _span = tracing::info_span!("package_json_walk").entered();
            PatternSet::new(&self.package_json_inclusions, &self.validated_exclusions).walk(
                repo_root,
                WalkType::Files,
                Settings::default().follow_links(),
            )?
        };
        let _span = tracing::info_span!("package_json_realpath_check").entered();
        let repo_root = repo_root.to_realpath()?;
        for file in &files {
            let real_file = file.to_realpath()?;
            if !real_file.starts_with(&repo_root) {
                return Err(Error::WorkspacePackageOutsideRepo(file.to_string()));
            }
        }
        Ok(files.into_iter())
    }

    /// Finds manifests for another toolchain using the same validated
    /// workspace glob and repository-boundary semantics as JavaScript.
    pub fn get_manifests(
        &self,
        repo_root: &AbsoluteSystemPath,
        manifest_name: &str,
    ) -> Result<impl Iterator<Item = AbsoluteSystemPathBuf> + use<>, Error> {
        let inclusions = self
            .raw_inclusions
            .iter()
            .map(|pattern| {
                ValidatedGlob::from_str(&format!(
                    "{}/{}",
                    pattern.trim_end_matches('/'),
                    manifest_name
                ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let files = PatternSet::new(&inclusions, &self.validated_exclusions).walk(
            repo_root,
            WalkType::Files,
            Settings::default(),
        )?;
        let real_repo_root = repo_root.to_realpath()?;
        for file in &files {
            let real_file = file.to_realpath()?;
            if !real_file.starts_with(&real_repo_root) {
                return Err(Error::WorkspacePackageOutsideRepo(file.to_string()));
            }
        }
        Ok(files.into_iter())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn directory_globs_preserve_error_context() {
        for pattern in ["[", "{a,", "<a:0,0>"] {
            for (inclusions, exclusions) in [
                (vec![pattern], Vec::<&str>::new()),
                (Vec::<&str>::new(), vec![pattern]),
            ] {
                let err = WorkspaceGlobs::new(inclusions, exclusions).unwrap_err();
                assert!(
                    matches!(err, Error::Glob { .. }),
                    "{pattern}: expected a glob error"
                );
                assert!(
                    err.to_string()
                        .starts_with(&format!("Invalid workspace glob {pattern}: ")),
                    "{pattern}: {err}"
                );
            }
        }
        // Repeated globstars are normalized before compilation.
        WorkspaceGlobs::new(vec!["packages/**/**"], vec![]).unwrap();
        WorkspaceGlobs::new(vec![], vec!["packages/**/**"]).unwrap();
    }

    #[test]
    fn workspace_globs_preserve_directory_selection_and_exclusions() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        for file in [
            "packages/web/package.json",
            "packages/web/Cargo.toml",
            "packages/excluded/nested/package.json",
            "packages/excluded/nested/Cargo.toml",
        ] {
            let path = root.join_components(&file.split('/').collect::<Vec<_>>());
            path.ensure_dir().unwrap();
            path.create_with_contents("{}").unwrap();
        }

        let literal = WorkspaceGlobs::new(vec!["packages/web"], vec![]).unwrap();
        let web = root.join_components(&["packages", "web"]);
        assert!(literal.target_is_workspace(&root, &web).unwrap());
        assert!(
            !literal
                .target_is_workspace(&root, &web.join_component("src"))
                .unwrap(),
            "a literal workspace glob names its own directory, not its tree"
        );
        assert!(
            !literal
                .target_is_workspace(&root, &root.join_components(&["packages", "other"]))
                .unwrap(),
            "negative case: unrelated directory"
        );

        let globs = WorkspaceGlobs::new(vec!["packages/**"], vec!["packages/excluded"]).unwrap();
        let excluded = root.join_components(&["packages", "excluded"]);
        assert!(!globs.target_is_workspace(&root, &excluded).unwrap());
        assert!(
            !globs
                .target_is_workspace(&root, &excluded.join_component("nested"))
                .unwrap(),
            "a bare exclusion also excludes its subtree"
        );
        assert!(globs.target_is_workspace(&root, &web).unwrap());

        let package_jsons: std::collections::HashSet<String> = globs
            .get_package_jsons(&root)
            .unwrap()
            .map(|path| root.anchor(&path).unwrap().to_unix().to_string())
            .collect();
        assert_eq!(
            package_jsons,
            std::collections::HashSet::from(["packages/web/package.json".to_string()]),
            "the ignored subtree stays out of package discovery"
        );

        let manifests: std::collections::HashSet<String> = globs
            .get_manifests(&root, "Cargo.toml")
            .unwrap()
            .map(|path| root.anchor(&path).unwrap().to_unix().to_string())
            .collect();
        assert_eq!(
            manifests,
            std::collections::HashSet::from(["packages/web/Cargo.toml".to_string()])
        );
    }

    #[test]
    fn matcher_reuse_does_not_cache_workspace_configuration() {
        use crate::{package_manager::PackageManager, repo_files::RepoFiles};
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let manifest = root.join_component("package.json");
        manifest
            .create_with_contents(r#"{"workspaces":["packages/*"]}"#)
            .unwrap();
        let repo_files = RepoFiles::new();
        let first = PackageManager::Npm
            .get_workspace_globs(&root, &repo_files)
            .unwrap();
        assert_eq!(first.raw_inclusions, vec!["packages/*"]);
        manifest
            .create_with_contents(r#"{"workspaces":["apps/*"]}"#)
            .unwrap();
        let second = PackageManager::Npm
            .get_workspace_globs(&root, &repo_files)
            .unwrap();
        assert_eq!(second.raw_inclusions, vec!["apps/*"]);
        manifest.create_with_contents("{").unwrap();
        assert!(
            PackageManager::Npm
                .get_workspace_globs(&root, &repo_files)
                .is_err()
        );
        manifest.remove_file().unwrap();
        assert!(
            PackageManager::Npm
                .get_workspace_globs(&root, &repo_files)
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn matcher_reuse_still_rechecks_symlink_containment() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let packages = root.join_component("packages");
        packages.create_dir_all().unwrap();
        let inside = root.join_component("inside");
        inside.create_dir_all().unwrap();
        inside
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();
        let alias = packages.join_component("app");
        std::os::unix::fs::symlink(inside.as_std_path(), alias.as_std_path()).unwrap();
        let globs = WorkspaceGlobs::new(vec!["packages/*"], vec![]).unwrap();
        assert_eq!(globs.get_package_jsons(&root).unwrap().count(), 1);
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("package.json"), "{}").unwrap();
        alias.remove_file().unwrap();
        std::os::unix::fs::symlink(outside.path(), alias.as_std_path()).unwrap();
        let reused = WorkspaceGlobs::new(vec!["packages/*"], vec![]).unwrap();
        assert!(matches!(
            reused.get_package_jsons(&root),
            Err(Error::WorkspacePackageOutsideRepo(_))
        ));
    }

    #[test]
    fn test_workspace_globs_trailing_slash() {
        let globs =
            WorkspaceGlobs::new(vec!["scripts/", "packages/**"], vec!["package/template"]).unwrap();
        assert_eq!(
            &globs
                .package_json_inclusions
                .iter()
                .map(|i| i.as_str())
                .collect::<Vec<_>>(),
            &["scripts/package.json", "packages/**/package.json"]
        );
    }

    // Regression tests for https://github.com/vercel/turborepo/issues/2517
    // Workspace packages behind symlinked directories must be discovered by
    // get_package_jsons().
    #[cfg(unix)]
    mod symlink_workspace_discovery {
        use std::collections::HashSet;

        use turbopath::AbsoluteSystemPathBuf;

        use super::*;

        #[test]
        fn discovers_package_behind_symlinked_directory() {
            let tmp = tempfile::TempDir::with_prefix("ws-symlink").unwrap();
            let root = tmp.path();

            // Real package
            std::fs::create_dir_all(root.join("apps/web")).unwrap();
            std::fs::write(root.join("apps/web/package.json"), r#"{"name": "web"}"#).unwrap();

            // Symlinked package: widgets/widget-a -> ../submodules/widget-a
            std::fs::create_dir_all(root.join("submodules/widget-a")).unwrap();
            std::fs::write(
                root.join("submodules/widget-a/package.json"),
                r#"{"name": "widget-a"}"#,
            )
            .unwrap();
            std::fs::create_dir_all(root.join("widgets")).unwrap();
            std::os::unix::fs::symlink("../submodules/widget-a", root.join("widgets/widget-a"))
                .unwrap();

            let repo_root = AbsoluteSystemPathBuf::try_from(root).unwrap();
            let globs = WorkspaceGlobs::new(vec!["apps/*", "widgets/*"], vec![]).unwrap();

            let package_jsons: HashSet<String> = globs
                .get_package_jsons(&repo_root)
                .unwrap()
                .map(|p| repo_root.anchor(p).unwrap().to_string())
                .collect();

            let expected: HashSet<String> = HashSet::from_iter([
                "apps/web/package.json".replace('/', std::path::MAIN_SEPARATOR_STR),
                "widgets/widget-a/package.json".replace('/', std::path::MAIN_SEPARATOR_STR),
            ]);

            assert_eq!(
                package_jsons, expected,
                "should discover packages behind symlinks"
            );
        }

        #[test]
        fn discovers_package_behind_symlink_with_doublestar_glob() {
            let tmp = tempfile::TempDir::with_prefix("ws-symlink-dstar").unwrap();
            let root = tmp.path();

            // Symlinked nested package
            std::fs::create_dir_all(root.join("external/nested/deep-pkg")).unwrap();
            std::fs::write(
                root.join("external/nested/deep-pkg/package.json"),
                r#"{"name": "deep-pkg"}"#,
            )
            .unwrap();
            std::fs::create_dir_all(root.join("packages")).unwrap();
            std::os::unix::fs::symlink("../external/nested", root.join("packages/nested")).unwrap();

            let repo_root = AbsoluteSystemPathBuf::try_from(root).unwrap();
            let globs = WorkspaceGlobs::new(vec!["packages/**"], vec![]).unwrap();

            let package_jsons: HashSet<String> = globs
                .get_package_jsons(&repo_root)
                .unwrap()
                .map(|p| repo_root.anchor(p).unwrap().to_string())
                .collect();

            assert!(
                package_jsons.contains(
                    &"packages/nested/deep-pkg/package.json"
                        .replace('/', std::path::MAIN_SEPARATOR_STR)
                ),
                "doublestar glob should find packages behind symlinks, got: {package_jsons:?}"
            );
        }

        #[test]
        fn rejects_package_behind_symlink_outside_repo_root() {
            let root_tmp = tempfile::TempDir::with_prefix("ws-symlink-outside-root").unwrap();
            let root = root_tmp.path();
            let outside_tmp = tempfile::TempDir::with_prefix("ws-symlink-outside-target").unwrap();
            let outside = outside_tmp.path();

            std::fs::create_dir_all(outside.join("widget-a")).unwrap();
            std::fs::write(
                outside.join("widget-a/package.json"),
                r#"{"name": "widget-a"}"#,
            )
            .unwrap();
            std::fs::create_dir_all(root.join("widgets")).unwrap();
            std::os::unix::fs::symlink(outside.join("widget-a"), root.join("widgets/widget-a"))
                .unwrap();

            let repo_root = AbsoluteSystemPathBuf::try_from(root).unwrap();
            let globs = WorkspaceGlobs::new(vec!["widgets/*"], vec![]).unwrap();

            let result = globs.get_package_jsons(&repo_root);

            assert!(
                result.is_err(),
                "workspace discovery should reject symlinked packages outside the repo root"
            );
        }
    }
}
