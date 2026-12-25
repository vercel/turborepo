//! JavaScript root recognition, independent of graph contributor construction.

use std::io::ErrorKind;

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

pub use crate::package_manager::PackageManagerFallback;
use crate::{
    package_json::{self, PackageJson},
    package_manager::{self, JsPackageManager, pnpm},
    repo_files::RepoFiles,
    workspaces::WorkspaceGlobs,
};

/// A workspace whose package manager and workspace configuration are resolved
/// once.
#[derive(Debug, Clone)]
pub struct ResolvedJavaScript {
    package_manager: JsPackageManager,
    declared_version: Option<String>,
    configured_globs: Option<Vec<String>>,
    globs: Result<WorkspaceGlobs, std::sync::Arc<package_manager::Error>>,
    pnpm: Option<pnpm::PnpmWorkspaceFile>,
}

impl ResolvedJavaScript {
    /// The package manager resolved for this workspace.
    pub fn package_manager(&self) -> &JsPackageManager {
        &self.package_manager
    }

    /// Consume the resolution, returning the package manager.
    pub fn into_package_manager(self) -> JsPackageManager {
        self.package_manager
    }

    /// The declaration version retained for display, when the declaration
    /// supplied one.
    pub fn declared_version(&self) -> Option<&str> {
        self.declared_version.as_deref()
    }

    /// How `turbo info` displays this package manager.
    pub fn package_manager_display(&self) -> String {
        match self.declared_version() {
            Some(version) => format!("{}@{version}", self.package_manager.command()),
            None => self.package_manager.command().to_string(),
        }
    }

    /// The workspace globs exactly as configured, before default exclusions.
    pub fn configured_globs(&self) -> Option<&[String]> {
        self.configured_globs.as_deref()
    }

    /// The workspace globs read with this resolution, when they are usable.
    pub fn workspace_globs(&self) -> Option<&WorkspaceGlobs> {
        self.globs.as_ref().ok()
    }

    pub(crate) fn globs(&self) -> Result<&WorkspaceGlobs, &std::sync::Arc<package_manager::Error>> {
        self.globs.as_ref()
    }

    /// The parsed pnpm workspace file read with this resolution, when there
    /// was one.
    pub(crate) fn pnpm_settings(&self) -> Option<&pnpm::PnpmWorkspaceFile> {
        self.pnpm.as_ref()
    }
}

/// Optional JavaScript facts, never a prerequisite for identifying a
/// repository.
#[derive(Debug)]
pub struct JavaScriptRoot {
    pub package_json: PackageJson,
    pub package_manager: Result<JsPackageManager, package_manager::Error>,
}

/// A construction-scoped root observation; probing never enumerates
/// packages or constructs a graph contributor.
#[derive(Debug)]
pub struct JavaScriptWorkspace {
    root: AbsoluteSystemPathBuf,
    metadata: JavaScriptRoot,
    resolved: Option<ResolvedJavaScript>,
}

impl JavaScriptWorkspace {
    /// Resolve the package manager, workspace globs, and pnpm settings once.
    ///
    /// This is the only function that builds [`JsPackageManager`]. Callers
    /// pass their fallback policy in and pass the result on instead of
    /// detecting again.
    pub fn resolve(
        dir: &AbsoluteSystemPath,
        package_json: &PackageJson,
        repo_files: &RepoFiles,
        fallback: PackageManagerFallback,
    ) -> Result<ResolvedJavaScript, package_manager::Error> {
        let (package_manager, declared_version) =
            JsPackageManager::resolve_package_manager(dir, package_json, fallback)?
                .into_manager_and_version();
        let declared_version = declared_version.map(str::to_owned);
        let read = package_manager.workspace_source().read(dir, repo_files);
        let configured_globs = read.globs.as_ref().ok().and_then(Clone::clone);
        let pnpm = read.pnpm;
        let globs = package_manager
            .workspace_globs_from_configured(read.globs)
            .map_err(std::sync::Arc::new);
        Ok(ResolvedJavaScript {
            package_manager,
            declared_version,
            configured_globs,
            globs,
            pnpm,
        })
    }

    pub fn root(&self) -> &AbsoluteSystemPath {
        &self.root
    }

    fn globs(&self) -> Option<&WorkspaceGlobs> {
        self.resolved
            .as_ref()
            .and_then(ResolvedJavaScript::workspace_globs)
    }

    pub fn resolved(&self) -> Option<&ResolvedJavaScript> {
        self.resolved.as_ref()
    }

    pub fn is_workspace(&self) -> bool {
        self.globs().is_some()
    }

    /// Preserve JavaScript's declared glob membership, including
    /// exclusions. Invalid/outside-root membership queries do not
    /// claim a package.
    pub fn owns(&self, target: &AbsoluteSystemPath) -> bool {
        self.root.contains(target)
            && self.globs().is_some_and(|globs| {
                globs
                    .target_is_workspace(&self.root, target)
                    .unwrap_or(false)
            })
    }

    /// Whether this manifest supplies JavaScript graph behavior, rather than
    /// incidental repository metadata such as a name, version or license.
    /// Native-only repositories must not acquire a package-manager requirement
    /// merely because they publish metadata in package.json. Explicit manager,
    /// workspace, dependency and task declarations still receive normal JS
    /// validation, including invalid package-manager diagnostics.
    pub fn participates_in_graph(&self) -> bool {
        let package = &self.metadata.package_json;
        self.metadata.package_manager.is_ok()
            || package.package_manager.is_some()
            || package.dev_engines.is_some()
            || !package.scripts.is_empty()
            || package.all_dependencies().next().is_some()
            || package.other.contains_key("workspaces")
            || package.pnpm.is_some()
            || package.resolutions.is_some()
            || package.patched_dependencies.is_some()
            || self.root.join_component("pnpm-workspace.yaml").exists()
            || self.root.join_component("aube-workspace.yaml").exists()
    }

    pub fn package_json(&self) -> &PackageJson {
        &self.metadata.package_json
    }

    pub fn into_root(self) -> JavaScriptRoot {
        self.metadata
    }

    pub(crate) fn into_root_and_resolution(self) -> (JavaScriptRoot, Option<ResolvedJavaScript>) {
        (self.metadata, self.resolved)
    }
}

pub struct JavaScriptBootstrap;

impl JavaScriptBootstrap {
    /// A missing manifest makes no root claim; malformed/unreadable
    /// manifests remain errors. Package-manager and glob failures
    /// retain the legacy standalone-package fallback, with the
    /// manager error kept in metadata.
    pub fn probe(
        dir: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Result<Option<JavaScriptWorkspace>, package_json::Error> {
        match Self::observe(dir, repo_files) {
            Ok(workspace) => Ok(Some(workspace)),
            Err(package_json::Error::Io { source: io, .. }) if io.kind() == ErrorKind::NotFound => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Observe once, retaining the original missing-manifest error for graph
    /// callers.
    pub(super) fn observe(
        dir: &AbsoluteSystemPath,
        repo_files: &RepoFiles,
    ) -> Result<JavaScriptWorkspace, package_json::Error> {
        let package_json = PackageJson::load(&dir.join_component("package.json"))?;
        let resolution = JavaScriptWorkspace::resolve(
            dir,
            &package_json,
            repo_files,
            PackageManagerFallback::InvalidDeclaration,
        );
        let (package_manager, resolved) = match resolution {
            Ok(resolved) => (Ok(*resolved.package_manager()), Some(resolved)),
            Err(error) => (Err(error), None),
        };
        Ok(JavaScriptWorkspace {
            root: dir.to_owned(),
            metadata: JavaScriptRoot {
                package_json,
                package_manager,
            },
            resolved,
        })
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;
    use crate::bootstrap::{Registry, RepositoryBootstrap};

    fn write(root: &AbsoluteSystemPath, relative: &str, contents: &str) {
        let path = root.join_component(relative);
        if let Some(parent) = path.parent() {
            parent.create_dir_all().unwrap();
        }
        path.create_with_contents(contents).unwrap();
    }

    fn resolve_fixture(
        package_json: &str,
        files: &[(&str, &str)],
        fallback: PackageManagerFallback,
    ) -> (
        tempfile::TempDir,
        Result<ResolvedJavaScript, package_manager::Error>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        write(root, "package.json", package_json);
        for (path, contents) in files {
            write(root, path, contents);
        }
        let package_json = PackageJson::load_from_str(package_json, "package.json").unwrap();
        let resolved =
            JavaScriptWorkspace::resolve(root, &package_json, &RepoFiles::new(), fallback);
        (temp, resolved)
    }

    #[test]
    fn resolve_has_one_fallback_policy_for_each_caller() {
        use package_manager::Error;

        let npm_lock = [("package-lock.json", "{}")];
        let pnpm_lock = [("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")];

        // A malformed legacy declaration falls back to the lockfile for every
        // policy that allows detection; strict declaration resolution rejects it.
        let malformed = r#"{"packageManager":"nonsense","workspaces":["packages/*"]}"#;
        for policy in [
            PackageManagerFallback::InvalidDeclaration,
            PackageManagerFallback::Detect,
            PackageManagerFallback::DetectKeepingDeclaration,
            PackageManagerFallback::DetectOrNpm,
        ] {
            let (_dir, resolved) = resolve_fixture(malformed, &npm_lock, policy);
            let resolved = resolved.unwrap();
            assert_eq!(
                resolved.package_manager(),
                &JsPackageManager::npm(),
                "{policy:?}"
            );
            assert_eq!(resolved.declared_version(), None);
            assert_eq!(resolved.package_manager_display(), "npm");
        }
        let (_dir, resolved) = resolve_fixture(
            malformed,
            &npm_lock,
            PackageManagerFallback::DeclarationOnly,
        );
        assert!(matches!(
            resolved.unwrap_err(),
            Error::InvalidPackageManager { .. }
        ));

        // A missing declaration is still required by `InvalidDeclaration`;
        // explicit detection policies may infer from the lockfile.
        let missing = r#"{"workspaces":["packages/*"]}"#;
        let (_dir, resolved) = resolve_fixture(
            missing,
            &pnpm_lock,
            PackageManagerFallback::InvalidDeclaration,
        );
        assert!(matches!(
            resolved.unwrap_err(),
            Error::MissingPackageManager
        ));
        let (_dir, resolved) =
            resolve_fixture(missing, &pnpm_lock, PackageManagerFallback::DeclarationOnly);
        assert!(matches!(
            resolved.unwrap_err(),
            Error::MissingPackageManager
        ));
        for policy in [
            PackageManagerFallback::Detect,
            PackageManagerFallback::DetectKeepingDeclaration,
            PackageManagerFallback::DetectOrNpm,
        ] {
            let (_dir, resolved) = resolve_fixture(missing, &pnpm_lock, policy);
            assert_eq!(
                resolved.unwrap().package_manager(),
                &JsPackageManager::pnpm(),
                "{policy:?}"
            );
        }

        // Detection failures differ by policy: surfacing the detection error,
        // keeping the declaration error, or defaulting to npm.
        let (_dir, resolved) = resolve_fixture(missing, &[], PackageManagerFallback::Detect);
        assert!(matches!(resolved.unwrap_err(), Error::NoPackageManager(_)));
        let (_dir, resolved) = resolve_fixture(
            missing,
            &[],
            PackageManagerFallback::DetectKeepingDeclaration,
        );
        assert!(matches!(
            resolved.unwrap_err(),
            Error::MissingPackageManager
        ));
        let (_dir, resolved) = resolve_fixture(missing, &[], PackageManagerFallback::DetectOrNpm);
        assert_eq!(
            resolved.unwrap().package_manager(),
            &JsPackageManager::npm()
        );

        // An invalid devEngines declaration is a definitive error under the
        // declaration policy, not a lockfile guess.
        let invalid_dev_engines = r#"{
            "devEngines": {"packageManager": {"name": "pnpm", "version": ">=9.0.0"}}
        }"#;
        let (_dir, resolved) = resolve_fixture(
            invalid_dev_engines,
            &pnpm_lock,
            PackageManagerFallback::InvalidDeclaration,
        );
        assert!(matches!(
            resolved.unwrap_err(),
            Error::InvalidDevEnginesPackageManager { .. }
        ));

        // A valid declaration keeps its version for display and builds the
        // composed value once.
        let declared = r#"{"packageManager":"pnpm@9.12.3","workspaces":["packages/*"]}"#;
        let (_dir, resolved) =
            resolve_fixture(declared, &pnpm_lock, PackageManagerFallback::DetectOrNpm);
        let resolved = resolved.unwrap();
        assert_eq!(resolved.package_manager(), &JsPackageManager::pnpm9());
        assert_eq!(resolved.declared_version(), Some("9.12.3"));
        assert_eq!(resolved.package_manager_display(), "pnpm@9.12.3");
        assert_eq!(resolved.package_manager().family().name(), "pnpm");
    }

    fn repository_root() -> AbsoluteSystemPathBuf {
        let cwd = AbsoluteSystemPathBuf::cwd().unwrap();
        cwd.ancestors()
            .find(|ancestor| ancestor.join_component(".git").exists())
            .expect("repository root")
            .to_owned()
    }

    #[test]
    fn resolve_matches_pnpm_and_yarn_repository_fixtures() {
        let examples = repository_root().join_component("examples");
        let expected = [
            "apps/docs/package.json",
            "apps/web/package.json",
            "packages/eslint-config/package.json",
            "packages/typescript-config/package.json",
            "packages/ui/package.json",
        ];
        for (fixture, command) in [("basic", "pnpm"), ("with-yarn", "yarn")] {
            let root = examples.join_component(fixture);
            let package_json = PackageJson::load(&root.join_component("package.json")).unwrap();
            let resolved = JavaScriptWorkspace::resolve(
                &root,
                &package_json,
                &RepoFiles::new(),
                PackageManagerFallback::DeclarationOnly,
            )
            .unwrap();
            assert_eq!(resolved.package_manager().command(), command);
            let globs = resolved.workspace_globs().expect("fixture workspaces");
            let mut members = globs
                .get_package_jsons(&root)
                .unwrap()
                .map(|path| root.anchor(path).unwrap().to_unix().to_string())
                .collect::<Vec<_>>();
            members.sort();
            assert_eq!(members, expected, "{fixture}");
        }
    }

    #[test]
    fn resolve_reads_workspace_globs_and_pnpm_settings_once_and_fresh() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let package_json = PackageJson::from_value(serde_json::json!({
            "name": "root",
            "packageManager": "pnpm@9.0.0"
        }))
        .unwrap();
        write(
            root,
            "pnpm-workspace.yaml",
            "packages:\n  - apps/*\nlinkWorkspacePackages: false\ncatalog:\n  zod: ^4.0.0\n",
        );
        let repo_files = RepoFiles::new();
        let resolved = JavaScriptWorkspace::resolve(
            root,
            &package_json,
            &repo_files,
            PackageManagerFallback::DeclarationOnly,
        )
        .unwrap();
        assert_eq!(
            resolved
                .workspace_globs()
                .expect("workspace globs")
                .raw_inclusions,
            vec!["apps/*"]
        );
        let settings = resolved.pnpm_settings().expect("pnpm settings");
        assert_eq!(settings.link_workspace_packages(), Some(false));
        assert_eq!(
            settings
                .catalogs()
                .and_then(|catalogs| catalogs.resolve("zod", "catalog:").map(str::to_owned)),
            Some("^4.0.0".to_string())
        );
        assert!(
            !resolved
                .package_manager()
                .link_workspace_packages_resolved(root, resolved.pnpm_settings())
        );
        assert!(
            resolved
                .package_manager()
                .read_catalogs_resolved(root, resolved.pnpm_settings())
                .is_some()
        );

        // A later resolution reads the changed files instead of reusing a
        // previous parse or compiled globs.
        write(root, "pnpm-workspace.yaml", "packages:\n  - libs/*\n");
        let changed = JavaScriptWorkspace::resolve(
            root,
            &package_json,
            &repo_files,
            PackageManagerFallback::DeclarationOnly,
        )
        .unwrap();
        assert_eq!(
            changed
                .workspace_globs()
                .expect("changed workspace globs")
                .raw_inclusions,
            vec!["libs/*"]
        );
        assert!(changed.pnpm_settings().unwrap().catalogs().is_none());
    }

    #[test_case(r#"{"name":"metadata","private":true,"version":"1.0.0"}"#, false; "metadata_only")]
    #[test_case(r#"{"scripts":{"build":"echo build"}}"#, true; "scripts")]
    #[test_case(r#"{"dependencies":{"library":"1.0.0"}}"#, true; "dependencies")]
    #[test_case(r#"{"devDependencies":{"turbo":"2.0.0"}}"#, true; "dev_dependencies")]
    #[test_case(r#"{"workspaces":[]}"#, true; "empty_workspace_declaration")]
    #[test_case(r#"{"packageManager":"invalid"}"#, true; "invalid_explicit_manager")]
    #[test_case(r#"{"devEngines":{"packageManager":{"name":"invalid"}}}"#, true; "invalid_dev_engines")]
    fn native_root_only_omits_incidental_javascript(contents: &str, participates: bool) {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        root.join_component("package.json")
            .create_with_contents(contents)
            .unwrap();
        root.join_component("Cargo.toml")
            .create_with_contents("[workspace]\nmembers = []\n")
            .unwrap();
        let bootstrap =
            RepositoryBootstrap::new(Registry::new([crate::toolchain::ToolchainId::RUST]));
        let observation = bootstrap.observe(root).unwrap();
        assert!(observation.is_repository());
        let (javascript, plan) = observation.into_graph_parts().unwrap();
        assert_eq!(javascript.is_some(), participates);
        assert_eq!(plan.native_workspaces().len(), 1);

        // Omitting metadata is permitted only when another ecosystem recognizes
        // the root; JS-only repositories retain their legacy validation path.
        let (javascript, _) = RepositoryBootstrap::default()
            .observe(root)
            .unwrap()
            .into_graph_parts()
            .unwrap();
        assert!(javascript.is_some());
    }
}
