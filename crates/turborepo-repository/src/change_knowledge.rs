//! Foundational change knowledge for watch and affectedness.
//!
//! Repository knowledge projects package ownership. Ecosystems contribute
//! immutable observations about membership/resolution triggers and ignored
//! byproduct prefixes. Core owns subscriptions, coalescing, and publication.
//!
//! JavaScript change facts are projected from repository knowledge plus the
//! active package manager. Native ecosystems contribute observations with
//! their package discovery result.

use std::collections::{BTreeMap, HashMap, HashSet};

use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf};

use crate::{
    external_resolution::ExternalResolutionDomainId, knowledge::RepositoryKnowledge,
    package_manager::JsPackageManager, toolchain::WatchSpec,
};

/// One repository-root-relative file that can change external dependency
/// resolution, paired with the external-resolution domain that owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionFile {
    path: AnchoredSystemPathBuf,
    domain: ExternalResolutionDomainId,
}

impl ResolutionFile {
    pub fn new(path: AnchoredSystemPathBuf, domain: ExternalResolutionDomainId) -> Self {
        Self { path, domain }
    }

    pub fn path(&self) -> &AnchoredSystemPath {
        &self.path
    }

    pub fn domain(&self) -> &ExternalResolutionDomainId {
        &self.domain
    }
}

/// Immutable change facts for the repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeKnowledge {
    /// Manifest file names that can change package membership wherever they
    /// appear (e.g. `package.json` for JavaScript).
    membership_file_names: Vec<String>,
    /// Manifest names whose changes require full package rediscovery.
    rediscovery_file_names: Vec<String>,
    /// Repo-root-relative unix paths that can change package membership
    /// (e.g. workspace configuration files).
    membership_paths: Vec<String>,
    /// Native definition/resolution paths whose changes require rediscovery.
    rediscovery_paths: Vec<String>,
    /// Repo-root-relative resolution files (e.g. lockfiles) paired with the
    /// external-resolution domain that owns each file.
    resolution_files: Vec<ResolutionFile>,
    /// Repo-root-relative directory prefixes containing ecosystem byproducts
    /// that must not feed watch loops.
    ignore_prefixes: Vec<String>,
    /// Package identity → repo-relative unix directory for ownership.
    package_directories: BTreeMap<String, String>,
}

/// Parser-neutral change facts contributed by one discovery producer.
///
/// Definition names must be basenames. Resolution paths and ignore prefixes
/// must be non-empty, normalized repository-relative Unix paths. Invalid
/// observations fail package-graph construction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeObservation {
    rediscovery_file_names: Vec<String>,
    resolution_files: Vec<(String, ExternalResolutionDomainId)>,
    ignore_prefixes: Vec<String>,
}

impl ChangeObservation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_rediscovery_file_name(mut self, name: impl Into<String>) -> Self {
        self.rediscovery_file_names.push(name.into());
        self
    }

    pub fn with_resolution_file(
        mut self,
        path: impl Into<String>,
        domain: ExternalResolutionDomainId,
    ) -> Self {
        self.resolution_files.push((path.into(), domain));
        self
    }

    pub fn with_ignore_prefix(mut self, path: impl Into<String>) -> Self {
        self.ignore_prefixes.push(path.into());
        self
    }

    fn validate(&self) -> Result<(), Error> {
        for name in &self.rediscovery_file_names {
            if name.is_empty() || matches!(name.as_str(), "." | "..") || name.contains(['/', '\\'])
            {
                return Err(Error::InvalidFileName(name.clone()));
            }
        }
        for (_, domain) in &self.resolution_files {
            if domain.as_str().is_empty() {
                return Err(Error::EmptyResolutionDomain);
            }
        }
        for path in self
            .resolution_files
            .iter()
            .map(|(path, _)| path)
            .chain(&self.ignore_prefixes)
        {
            let valid = !path.is_empty()
                && !path.contains('\\')
                && turbopath::RelativeUnixPath::new(path).is_ok()
                && path
                    .split('/')
                    .all(|component| !component.is_empty() && !matches!(component, "." | ".."));
            if !valid {
                return Err(Error::InvalidPath(path.clone()));
            }
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid change observation file name {0:?}")]
    InvalidFileName(String),
    #[error("invalid change observation path {0:?}")]
    InvalidPath(String),
    #[error("change observation resolution file has an empty owning domain")]
    EmptyResolutionDomain,
    #[error("resolution file {path:?} is claimed by both domain {first} and domain {second}")]
    ConflictingResolutionFile {
        path: String,
        first: ExternalResolutionDomainId,
        second: ExternalResolutionDomainId,
    },
}

impl ChangeKnowledge {
    /// Project package.json change facts and compose validated native facts.
    pub(crate) fn build(
        knowledge: &RepositoryKnowledge,
        package_manager: Option<&JsPackageManager>,
        native: Vec<ChangeObservation>,
    ) -> Result<Self, Error> {
        let mut membership_file_names = Vec::new();
        let mut membership_paths = Vec::new();
        let mut resolution_files = Vec::new();

        let has_js = knowledge.package_json_packages().next().is_some();

        if has_js {
            membership_file_names.push("package.json".to_string());
            if let Some(package_manager) = package_manager {
                let lockfile_name = package_manager.lockfile_name();
                let path = turbopath::RelativeUnixPath::new(lockfile_name)
                    .map_err(|_| Error::InvalidPath(lockfile_name.to_string()))?
                    .to_anchored_system_path_buf();
                resolution_files.push(ResolutionFile::new(
                    path,
                    crate::package_graph::javascript::RESOLUTION_DOMAIN.clone(),
                ));
                membership_paths.extend(
                    package_manager
                        .workspace_membership_paths()
                        .into_iter()
                        .map(str::to_string),
                );
            }
        }

        let package_directories = knowledge
            .package_json_packages()
            .filter(|(identity, _)| *identity != "//")
            .map(|(identity, directory)| (identity.to_owned(), directory.to_unix().to_string()))
            .collect();

        let mut change = Self {
            membership_file_names,
            rediscovery_file_names: Vec::new(),
            membership_paths,
            rediscovery_paths: Vec::new(),
            resolution_files,
            ignore_prefixes: Vec::new(),
            package_directories,
        };

        for observation in native {
            observation.validate()?;
            change
                .membership_file_names
                .extend(observation.rediscovery_file_names.iter().cloned());
            change
                .rediscovery_file_names
                .extend(observation.rediscovery_file_names);
            for (path, domain) in observation.resolution_files {
                let anchored = turbopath::RelativeUnixPath::new(&path)
                    .map_err(|_| Error::InvalidPath(path.clone()))?
                    .to_anchored_system_path_buf();
                change.rediscovery_paths.push(path);
                change
                    .resolution_files
                    .push(ResolutionFile::new(anchored, domain));
            }
            change.ignore_prefixes.extend(observation.ignore_prefixes);
        }
        change.canonicalize()?;
        Ok(change)
    }

    fn canonicalize(&mut self) -> Result<(), Error> {
        for values in [
            &mut self.membership_file_names,
            &mut self.rediscovery_file_names,
            &mut self.membership_paths,
            &mut self.rediscovery_paths,
            &mut self.ignore_prefixes,
        ] {
            let mut seen = HashSet::with_capacity(values.len());
            values.retain(|value| seen.insert(value.clone()));
        }

        let mut owners: HashMap<AnchoredSystemPathBuf, ExternalResolutionDomainId> =
            HashMap::with_capacity(self.resolution_files.len());
        let mut deduped = Vec::with_capacity(self.resolution_files.len());
        for file in std::mem::take(&mut self.resolution_files) {
            match owners.get(file.path()) {
                None => {
                    owners.insert(file.path().to_owned(), file.domain().clone());
                    deduped.push(file);
                }
                Some(existing) if existing == file.domain() => {}
                Some(existing) => {
                    return Err(Error::ConflictingResolutionFile {
                        path: file.path().to_unix().to_string(),
                        first: existing.clone(),
                        second: file.domain().clone(),
                    });
                }
            }
        }
        self.resolution_files = deduped;
        Ok(())
    }

    pub fn membership_file_names(&self) -> &[String] {
        &self.membership_file_names
    }

    pub fn resolution_files(&self) -> &[ResolutionFile] {
        &self.resolution_files
    }

    pub fn ignore_prefixes(&self) -> &[String] {
        &self.ignore_prefixes
    }

    pub fn package_directories(&self) -> &BTreeMap<String, String> {
        &self.package_directories
    }

    /// Project change knowledge into the watcher `WatchSpec` shape.
    ///
    /// Only rediscovery paths/names and ignore prefixes are projected
    /// into rediscovery triggers. Per-package `package.json` and lockfile
    /// changes continue to flow through `ChangeMapper` / lockfile content
    /// analysis so we preserve today's affectedness granularity; those facts
    /// remain available via [`Self::membership_file_names`] and
    /// [`Self::resolution_files`].
    pub fn to_watch_spec(&self) -> WatchSpec {
        WatchSpec {
            definition_file_names: self.rediscovery_file_names.clone(),
            definition_paths: self
                .membership_paths
                .iter()
                .chain(&self.rediscovery_paths)
                .cloned()
                .collect(),
            ignore_prefixes: self.ignore_prefixes.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use turbopath::AbsoluteSystemPathBuf;

    static CARGO_RESOLUTION_DOMAIN: crate::external_resolution::ExternalResolutionDomainId =
        crate::external_resolution::ExternalResolutionDomainId::from_static("cargo");

    use super::*;
    use crate::{
        knowledge::{PackageScopeObservation, ScopeKind, WorkspaceRootObservation},
        package_manager::JsPackageManager,
        toolchain::{ToolchainId, WorkspaceRoot},
    };

    fn empty_repository() -> RepositoryKnowledge {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        RepositoryKnowledge::build(&root, None, &[], &[]).unwrap()
    }

    fn javascript_repository() -> RepositoryKnowledge {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        RepositoryKnowledge::build(
            &root,
            Some(Some("root".to_string())),
            &[PackageScopeObservation {
                identity: Some("web".to_string()),
                name_source: None,
                definition_path: root.join_components(&["apps", "web", "package.json"]),
                toolchain: ToolchainId::JAVASCRIPT,
                scope_kind: ScopeKind::Package,
                task_contract: crate::task_contracts::ScopeTaskContract::javascript(),
            }],
            &[WorkspaceRootObservation::new(
                WorkspaceRoot::new("npm", root.clone()),
                ToolchainId::JAVASCRIPT,
            )],
        )
        .unwrap()
    }

    fn resolution_file(path: &str, domain: &ExternalResolutionDomainId) -> ResolutionFile {
        ResolutionFile::new(
            turbopath::RelativeUnixPath::new(path)
                .unwrap()
                .to_anchored_system_path_buf(),
            domain.clone(),
        )
    }

    #[test]
    fn empty_repository_has_no_js_triggers() {
        let knowledge = empty_repository();
        let change = ChangeKnowledge::build(&knowledge, None, Vec::new()).unwrap();
        assert!(change.membership_file_names().is_empty());
        assert!(change.resolution_files().is_empty());
        assert!(change.package_directories().is_empty());
    }

    #[test]
    fn javascript_includes_package_json_and_lockfile() {
        let knowledge = javascript_repository();
        let change =
            ChangeKnowledge::build(&knowledge, Some(&JsPackageManager::npm()), Vec::new()).unwrap();
        assert_eq!(change.membership_file_names(), ["package.json"]);
        assert_eq!(
            change.resolution_files(),
            [resolution_file(
                "package-lock.json",
                &crate::package_graph::javascript::RESOLUTION_DOMAIN
            )]
        );
        assert!(change.package_directories().contains_key("web"));
        let watch = change.to_watch_spec();
        assert!(watch.definition_file_names.is_empty());
        assert!(watch.definition_paths.is_empty()); // npm has no workspace config path
    }

    #[test]
    fn pnpm_workspace_config_projects_into_watch_spec() {
        let knowledge = javascript_repository();
        let change =
            ChangeKnowledge::build(&knowledge, Some(&JsPackageManager::pnpm()), Vec::new())
                .unwrap();
        assert_eq!(
            change.resolution_files(),
            [resolution_file(
                "pnpm-lock.yaml",
                &crate::package_graph::javascript::RESOLUTION_DOMAIN
            )]
        );
        let watch = change.to_watch_spec();
        assert!(
            watch
                .definition_paths
                .iter()
                .any(|path| path.contains("pnpm-workspace"))
        );
    }

    #[test]
    fn aube_with_pnpm_lockfile_watches_the_pnpm_workspace_file_it_reads() {
        let knowledge = javascript_repository();
        let change = ChangeKnowledge::build(
            &knowledge,
            Some(&JsPackageManager::aube(
                JsPackageManager::pnpm9().lockfile_format(),
            )),
            Vec::new(),
        )
        .unwrap();

        let watch = change.to_watch_spec();
        assert!(
            watch
                .definition_paths
                .iter()
                .any(|path| path.contains("pnpm-workspace")),
            "{:?}",
            watch.definition_paths
        );
    }

    #[test]
    fn package_json_change_facts_ignore_producer_identity() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let custom = ToolchainId::new("custom");
        let knowledge = RepositoryKnowledge::build(
            &root,
            None,
            &[PackageScopeObservation {
                identity: Some("web".to_string()),
                name_source: None,
                definition_path: root.join_components(&["apps", "web", "package.json"]),
                toolchain: custom.clone(),
                scope_kind: ScopeKind::Package,
                task_contract: crate::task_contracts::ScopeTaskContract::empty()
                    .with_package_json_scope(),
            }],
            &[WorkspaceRootObservation::new(
                WorkspaceRoot::new("custom", root.clone()),
                custom,
            )],
        )
        .unwrap();

        let change =
            ChangeKnowledge::build(&knowledge, Some(&JsPackageManager::npm()), Vec::new()).unwrap();
        assert_eq!(change.membership_file_names(), ["package.json"]);
        assert!(change.package_directories().contains_key("web"));
    }

    #[test]
    fn native_observations_do_not_require_matching_scope_provenance() {
        let observation = ChangeObservation::new()
            .with_rediscovery_file_name("Cargo.toml")
            .with_resolution_file("Cargo.lock", CARGO_RESOLUTION_DOMAIN.clone())
            .with_ignore_prefix("target");
        let change = ChangeKnowledge::build(&empty_repository(), None, vec![observation]).unwrap();

        assert_eq!(change.membership_file_names(), ["Cargo.toml"]);
        assert_eq!(
            change.resolution_files(),
            [resolution_file("Cargo.lock", &CARGO_RESOLUTION_DOMAIN)]
        );
        assert_eq!(change.ignore_prefixes(), ["target"]);
    }

    #[test]
    fn change_facts_preserve_core_resolution_priority_and_deduplicate() {
        let cargo = ChangeObservation::new()
            .with_rediscovery_file_name("Cargo.toml")
            .with_resolution_file("Cargo.lock", CARGO_RESOLUTION_DOMAIN.clone());
        let duplicate = ChangeObservation::new()
            .with_resolution_file("Cargo.lock", CARGO_RESOLUTION_DOMAIN.clone())
            .with_rediscovery_file_name("Cargo.toml");

        let change = ChangeKnowledge::build(
            &javascript_repository(),
            Some(&JsPackageManager::npm()),
            vec![cargo, duplicate],
        )
        .unwrap();

        assert_eq!(
            change.membership_file_names(),
            ["package.json", "Cargo.toml"]
        );
        assert_eq!(
            change.resolution_files(),
            [
                resolution_file(
                    "package-lock.json",
                    &crate::package_graph::javascript::RESOLUTION_DOMAIN
                ),
                resolution_file("Cargo.lock", &CARGO_RESOLUTION_DOMAIN),
            ]
        );
    }

    #[test]
    fn conflicting_resolution_file_owners_are_rejected() {
        let first = ChangeObservation::new()
            .with_resolution_file("Cargo.lock", CARGO_RESOLUTION_DOMAIN.clone());
        let second = ChangeObservation::new()
            .with_resolution_file("Cargo.lock", ExternalResolutionDomainId::new("other"));

        let err = ChangeKnowledge::build(&empty_repository(), None, vec![first, second])
            .expect_err("two domains cannot own the same resolution file");
        assert!(matches!(err, Error::ConflictingResolutionFile { .. }));
    }

    #[test]
    fn malformed_native_observations_are_rejected() {
        for observation in [
            ChangeObservation::new().with_rediscovery_file_name("../Cargo.toml"),
            ChangeObservation::new()
                .with_resolution_file("../Cargo.lock", CARGO_RESOLUTION_DOMAIN.clone()),
            ChangeObservation::new()
                .with_resolution_file("Cargo.lock", ExternalResolutionDomainId::new("")),
            ChangeObservation::new().with_ignore_prefix(""),
        ] {
            assert!(ChangeKnowledge::build(&empty_repository(), None, vec![observation]).is_err());
        }
    }
}
