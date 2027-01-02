use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
    RelativeUnixPathBuf,
};
use turborepo_lockfiles::Lockfile;
pub use turborepo_repository::package_graph::{
    ChangedPackagesError, JAVASCRIPT_RESOLUTION_DOMAIN as RESOLUTION_DOMAIN, ResolutionError,
};
use turborepo_repository::{
    external_resolution::{
        DeclaredDependency, ExternalFileHashes, ExternalPackageIdentity, ExternalResolutionChanges,
        ExternalResolutionData, ExternalResolutionDomain, ExternalResolutionDomainId,
        PackageResolution, PackageResolutionChange, PeerDeclarations, ResolutionCompleteness,
        ResolutionUnavailableReason, compare_resolution_data, external_declarations,
    },
    knowledge::{RelationshipKnowledge, RepositoryKnowledge},
    package_graph::{ExternalDependencyChange, PackageGraph, ROOT_PKG_NAME},
    package_json::PackageJson,
    package_manager::JsPackageManager,
    resolution_diff::{ResolutionDiff, ResolutionDiffContext},
    toolchain::ToolchainId,
};

fn resolution_packages(knowledge: &RepositoryKnowledge) -> Vec<(&str, &AnchoredSystemPath)> {
    let mut packages = knowledge.package_json_packages().collect::<Vec<_>>();
    packages.sort_unstable_by_key(|(identity, _)| *identity);
    packages
}

pub fn external_dependencies(
    knowledge: &RepositoryKnowledge,
    relationships: &RelationshipKnowledge,
) -> HashMap<String, BTreeMap<String, String>> {
    let packages = resolution_packages(knowledge);
    let directories = packages
        .iter()
        .map(|(identity, directory)| ((*identity).to_string(), *directory))
        .collect::<HashMap<_, _>>();
    let mut by_source: BTreeMap<String, BTreeMap<String, String>> = packages
        .into_iter()
        .map(|(identity, _)| (identity.to_string(), BTreeMap::new()))
        .collect();
    for group in relationships.groups() {
        let Some(dependencies) = by_source.get_mut(group.source()) else {
            continue;
        };
        for declaration in external_declarations(
            group
                .relationships()
                .iter()
                .map(DeclaredDependency::from_relationship),
            PeerDeclarations::Drop,
        ) {
            dependencies
                .entry(declaration.package_name.to_owned())
                .or_insert_with(|| declaration.specifier.to_owned());
        }
    }

    by_source
        .into_iter()
        .filter_map(|(identity, dependencies)| {
            let directory = directories.get(&identity)?;
            Some((directory.to_unix().to_string(), dependencies))
        })
        .collect()
}

/// Computes the JavaScript external resolution domain from repository package
/// membership and classified relationships.
pub(crate) fn knowledge_resolution_domain(
    repo_root: &AbsoluteSystemPath,
    knowledge: &RepositoryKnowledge,
    relationships: &RelationshipKnowledge,
    lockfile: Option<&dyn Lockfile>,
    definition_source: AnchoredSystemPathBuf,
) -> Result<ExternalResolutionDomain, ResolutionError> {
    let members = resolution_packages(knowledge)
        .into_iter()
        .map(|(identity, directory)| (identity.to_string(), directory.to_owned()))
        .collect::<Vec<_>>();
    resolution_domain(
        repo_root,
        &members,
        external_dependencies(knowledge, relationships),
        lockfile,
        definition_source,
    )
}

/// Computes the JavaScript external resolution domain: the external versions
/// each JavaScript package resolves to, or why they could not be resolved.
///
/// `members` pairs every JavaScript package identity with its directory, and
/// `external_dependencies` maps each package directory to its declared external
/// dependencies. A `None` lockfile means the lockfile could not be read or
/// parsed, recorded as `lockfile-unavailable` with the conservative fallback
/// inputs consumers hash instead.
pub(crate) fn resolution_domain(
    repo_root: &AbsoluteSystemPath,
    members: &[(String, AnchoredSystemPathBuf)],
    external_dependencies: HashMap<String, BTreeMap<String, String>>,
    lockfile: Option<&dyn Lockfile>,
    definition_source: AnchoredSystemPathBuf,
) -> Result<ExternalResolutionDomain, ResolutionError> {
    let mut members = members
        .iter()
        .map(|(identity, directory)| (identity.as_str(), directory.as_ref()))
        .collect::<Vec<_>>();
    members.sort_unstable_by_key(|(identity, _)| *identity);
    let Some(lockfile) = lockfile else {
        return Ok(unavailable_resolution_domain(
            &members,
            definition_source,
            None,
            "lockfile-unavailable",
            "JavaScript lockfile could not be read or parsed".to_string(),
        ));
    };
    let closures = match turborepo_lockfiles::all_transitive_closures_indexed(
        lockfile,
        external_dependencies,
        false,
    ) {
        Ok(closures) => closures,
        Err(error) => {
            if (lockfile as &dyn std::any::Any).is::<turborepo_lockfiles::BunLockfile>()
                && !lockfile
                    .patches()
                    .map_err(|error| ResolutionError::from(error.to_string()))?
                    .is_empty()
            {
                return Err(ResolutionError::from(format!(
                    "unable to resolve Bun patch file inputs: {error}"
                )));
            }
            let message = error.to_string();
            tracing::warn!("Unable to calculate transitive closures: {message}");
            return Ok(unavailable_resolution_domain(
                &members,
                definition_source,
                Some(lockfile),
                "closure-unavailable",
                message,
            ));
        }
    };
    let (package_files, file_hashes) =
        hash_file_inputs(repo_root, lockfile, &closures.packages).map_err(ResolutionError::from)?;
    let packages = package_resolutions(&members, lockfile, closures, &package_files, &file_hashes);
    let members = packages
        .iter()
        .map(|package| package.package().to_string())
        .collect::<Vec<_>>();
    Ok(ExternalResolutionDomain::new(
        RESOLUTION_DOMAIN.clone(),
        ToolchainId::JAVASCRIPT,
        AnchoredSystemPathBuf::default(),
        members,
        [definition_source],
        ExternalResolutionData::Resolved {
            completeness: ResolutionCompleteness::Complete,
            packages,
        },
    ))
}

#[expect(
    clippy::expect_used,
    reason = "package.json is a validated static path"
)]
fn unavailable_resolution_domain(
    members: &[(&str, &AnchoredSystemPath)],
    definition_source: AnchoredSystemPathBuf,
    lockfile: Option<&dyn Lockfile>,
    code: &str,
    message: String,
) -> ExternalResolutionDomain {
    let mut fallback_inputs = vec![
        AnchoredSystemPathBuf::try_from("package.json").expect("static path is valid"),
        definition_source.clone(),
    ];
    if let Some(lockfile) = lockfile
        && let Ok(patches) = lockfile.patches()
    {
        for patch in patches {
            fallback_inputs.push(patch.to_anchored_system_path_buf());
        }
    }
    ExternalResolutionDomain::new(
        RESOLUTION_DOMAIN.clone(),
        ToolchainId::JAVASCRIPT,
        AnchoredSystemPathBuf::default(),
        members.iter().map(|(identity, _)| (*identity).to_string()),
        [definition_source],
        ExternalResolutionData::Unavailable(ResolutionUnavailableReason::new(code, message)),
    )
    .with_fallback_inputs(fallback_inputs)
}

fn package_resolutions(
    resolution_members: &[(&str, &AnchoredSystemPath)],
    lockfile: &dyn Lockfile,
    closures: turborepo_lockfiles::IndexedClosures,
    package_files: &[Vec<RelativeUnixPathBuf>],
    file_hashes: &ExternalFileHashes,
) -> Vec<PackageResolution> {
    use rayon::prelude::*;

    let turborepo_lockfiles::IndexedClosures {
        packages: table,
        closures,
    } = closures;
    let mut index_of: HashMap<&[u32], usize, IndexHashBuilder> = HashMap::default();
    let mut distinct_closures: Vec<&[u32]> = Vec::new();
    let mut plan: Vec<(&str, usize)> = Vec::with_capacity(resolution_members.len());
    for &(identity, directory) in resolution_members {
        let members: &[u32] = closures
            .get(directory.to_unix().as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let idx = *index_of.entry(members).or_insert_with(|| {
            distinct_closures.push(members);
            distinct_closures.len() - 1
        });
        plan.push((identity, idx));
    }
    drop(index_of);

    let interned: Vec<ExternalPackageIdentity> = table
        .par_iter()
        .map(|package| {
            let mut identity =
                ExternalPackageIdentity::new(package.key.as_str(), package.version.as_str());
            if let Some(human_name) = lockfile.human_name(package) {
                identity = identity.with_human_name(human_name);
            }
            if let Some(artifact) = lockfile.artifact_identity(package) {
                identity = identity.with_artifact(artifact);
            }
            identity
        })
        .collect();

    let built: Vec<_> = distinct_closures
        .par_iter()
        .map(|indices| {
            let identities = PackageResolution::shared_identity_list(
                indices.iter().map(|&i| interned[i as usize].clone()),
            );
            let files: ExternalFileHashes = indices
                .iter()
                .flat_map(|&i| package_files.get(i as usize).into_iter().flatten())
                .map(|path| (path.clone(), file_hashes[path]))
                .collect();
            (identities, Arc::new(files))
        })
        .collect();
    drop(distinct_closures);

    plan.into_iter()
        .map(|(identity, idx)| {
            let (identities, files) = &built[idx];
            PackageResolution::from_shared(identity, Arc::clone(identities))
                .with_file_inputs(Arc::clone(files))
        })
        .collect()
}

fn validate_file_input(
    repo_root: &AbsoluteSystemPath,
    path: &RelativeUnixPathBuf,
) -> Result<(), String> {
    if path.as_str().contains('\\') || path.as_str().as_bytes().get(1) == Some(&b':') {
        return Err(format!("not a repository-relative Unix path: {path}"));
    }
    let absolute = repo_root.resolve(&path.to_anchored_system_path_buf());
    if !repo_root.contains(&absolute) {
        return Err(format!("path escapes the repository: {path}"));
    }
    Ok(())
}

fn hash_file_inputs(
    repo_root: &AbsoluteSystemPath,
    lockfile: &dyn Lockfile,
    packages: &[Arc<turborepo_lockfiles::Package>],
) -> Result<(Vec<Vec<RelativeUnixPathBuf>>, ExternalFileHashes), String> {
    let mut used_paths = BTreeMap::new();
    let mut package_files = Vec::with_capacity(packages.len());
    for package in packages {
        let context = |error| format!("external file input for {}: {error}", package.key);
        let paths = lockfile
            .external_file_inputs(package)
            .map_err(|error| context(error.to_string()))?;
        for path in &paths {
            validate_file_input(repo_root, path).map_err(&context)?;
            used_paths
                .entry(path.clone())
                .or_insert(package.key.as_str());
        }
        package_files.push(paths);
    }

    let mut hashes = ExternalFileHashes::new();
    if !used_paths.is_empty() {
        let physical_root = dunce::canonicalize(repo_root.as_std_path())
            .map_err(|error| format!("external file inputs in {repo_root}: {error}"))?;
        for (path, package) in used_paths {
            let context = |error| format!("external file input {path} for {package}: {error}");
            let absolute = repo_root.resolve(&path.to_anchored_system_path_buf());
            let physical_path = dunce::canonicalize(absolute.as_std_path())
                .map_err(|error| context(error.to_string()))?;
            if !physical_path.starts_with(&physical_root) {
                return Err(context("symlink target escapes the repository".to_string()));
            }
            let bytes =
                std::fs::read(&physical_path).map_err(|error| context(error.to_string()))?;
            hashes.insert(path, xxhash_rust::xxh64::xxh64(&bytes, 0).to_le_bytes());
        }
    }
    Ok((package_files, hashes))
}

/// Resolves one lockfile into per-package external identities for comparison,
/// without reading file inputs or computing fingerprints.
pub(crate) fn lockfile_identity_resolution(
    knowledge: &RepositoryKnowledge,
    lockfile: &dyn Lockfile,
    dependencies: HashMap<String, BTreeMap<String, String>>,
) -> Result<ExternalResolutionData, String> {
    lockfile_resolution(&resolution_packages(knowledge), lockfile, dependencies)
}

fn lockfile_resolution(
    members: &[(&str, &AnchoredSystemPath)],
    lockfile: &dyn Lockfile,
    dependencies: HashMap<String, BTreeMap<String, String>>,
) -> Result<ExternalResolutionData, String> {
    let closures =
        turborepo_lockfiles::all_transitive_closures_indexed(lockfile, dependencies, true)
            .map_err(|error| error.to_string())?;
    Ok(ExternalResolutionData::Resolved {
        completeness: ResolutionCompleteness::Complete,
        packages: package_resolutions(members, lockfile, closures, &[], &ExternalFileHashes::new()),
    })
}

/// Multiplicative (Fx-style) hasher for closure index slices. Grouping
/// hashes every closure member (workspaces x closure size on large
/// monorepos), and the keys are internal, so SipHash's DoS resistance buys
/// nothing; slices are consumed eight bytes at a time.
#[derive(Default)]
struct IndexHasher(u64);

impl std::hash::Hasher for IndexHasher {
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }

    fn write(&mut self, bytes: &[u8]) {
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            self.write_u64(u64::from_le_bytes(chunk));
        }
        for &byte in remainder {
            self.write_u64(u64::from(byte));
        }
    }

    fn write_u64(&mut self, value: u64) {
        const SEED: u64 = 0xf135_7aea_2e62_a9c5;
        self.0 = self.0.wrapping_add(value).wrapping_mul(SEED);
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

type IndexHashBuilder = std::hash::BuildHasherDefault<IndexHasher>;

/// JavaScript comparisons against a lockfile whose contents are supplied by
/// the caller rather than read from disk.
pub trait JavaScriptLockfileChanges {
    /// Returns packages whose normalized external resolution changed from the
    /// provided previous lockfile. Callers remain responsible for detecting
    /// descriptor changes independently.
    fn changed_packages_from_lockfile(
        &self,
        previous_lockfile: &dyn Lockfile,
    ) -> Result<Vec<ExternalDependencyChange>, ChangedPackagesError>;
}

impl JavaScriptLockfileChanges for PackageGraph {
    fn changed_packages_from_lockfile(
        &self,
        previous_lockfile: &dyn Lockfile,
    ) -> Result<Vec<ExternalDependencyChange>, ChangedPackagesError> {
        let current_lockfile = self
            .javascript()
            .lockfile()
            .ok_or(ChangedPackagesError::NoLockfile)?;
        self.javascript()
            .package_manager()
            .ok_or(ChangedPackagesError::NoLockfile)?;
        let knowledge = self.repository_knowledge();
        let relationships = self.relationship_knowledge();
        let previous_resolution = turborepo_blocking::block_in_place(|| {
            lockfile_identity_resolution(
                knowledge,
                previous_lockfile,
                external_dependencies(knowledge, relationships),
            )
        })
        .map_err(ChangedPackagesError::Resolution)?;
        let generation = self
            .external_resolution_generation()
            .ok_or(ChangedPackagesError::ResolutionUnavailable)?;
        let current_resolution = generation
            .domain(&RESOLUTION_DOMAIN)
            .map(ExternalResolutionDomain::data)
            .ok_or(ChangedPackagesError::ResolutionUnavailable)?;
        let changes = compare_javascript_lockfiles(
            current_lockfile,
            previous_lockfile,
            current_resolution,
            &previous_resolution,
        )?;
        self.external_dependency_changes(changes)
    }
}

/// Packages whose dependency closure, before or after the change, contains the
/// target of an override that changed between the two lockfiles. A scoped
/// override (`parent>target`) only reaches packages that are `parent` or
/// whose closure also contains `parent`.
fn packages_reaching_changed_overrides(
    current_lockfile: &dyn Lockfile,
    previous_lockfile: &dyn Lockfile,
    current: &ExternalResolutionData,
    previous: &ExternalResolutionData,
) -> HashSet<String> {
    let overrides = current_lockfile.changed_overrides(previous_lockfile);
    let (
        ExternalResolutionData::Resolved {
            completeness: ResolutionCompleteness::Complete,
            packages: current,
        },
        ExternalResolutionData::Resolved {
            completeness: ResolutionCompleteness::Complete,
            packages: previous,
        },
    ) = (current, previous)
    else {
        return HashSet::new();
    };
    if overrides.is_empty() {
        return HashSet::new();
    }

    let relevant = overrides
        .iter()
        .flat_map(|rule| std::iter::once(rule.target.as_str()).chain(rule.parent.as_deref()))
        .collect::<HashSet<_>>();
    let previous_by_package = previous
        .iter()
        .map(|package| (package.package(), package))
        .collect::<HashMap<_, _>>();
    let mut names = HashMap::<&str, Option<&str>>::new();
    let mut affected = HashSet::new();
    for package in current {
        let closures = std::iter::once(package)
            .chain(previous_by_package.get(package.package()).copied())
            .flat_map(|resolution| resolution.identities());
        let mut reached = HashSet::new();
        for identity in closures {
            let name = *names.entry(identity.key()).or_insert_with(|| {
                current_lockfile
                    .package_name(identity.key())
                    .filter(|name| relevant.contains(name))
            });
            reached.extend(name);
        }
        let is_affected = overrides.iter().any(|rule| {
            reached.contains(rule.target.as_str())
                && rule
                    .parent
                    .as_deref()
                    .is_none_or(|parent| parent == package.package() || reached.contains(parent))
        });
        if is_affected {
            affected.insert(package.package().to_string());
        }
    }
    affected
}

/// Compares two JavaScript lockfiles' resolutions, including packages a
/// changed override reaches without changing their resolved package set.
pub(crate) fn compare_javascript_lockfiles(
    current_lockfile: &dyn Lockfile,
    previous_lockfile: &dyn Lockfile,
    current_resolution: &ExternalResolutionData,
    previous_resolution: &ExternalResolutionData,
) -> Result<Vec<PackageResolutionChange>, ChangedPackagesError> {
    let global_change = current_lockfile.global_change(previous_lockfile);
    let override_affected = if global_change {
        HashSet::new()
    } else {
        packages_reaching_changed_overrides(
            current_lockfile,
            previous_lockfile,
            current_resolution,
            previous_resolution,
        )
    };
    let changes = compare_resolution_data(
        current_resolution,
        previous_resolution,
        global_change,
        ROOT_PKG_NAME,
    )
    .map_err(|_| ChangedPackagesError::ResolutionUnavailable)?;
    let mut changes = match changes {
        ExternalResolutionChanges::All => {
            let ExternalResolutionData::Resolved { packages, .. } = current_resolution else {
                return Err(ChangedPackagesError::ResolutionUnavailable);
            };
            packages
                .iter()
                .map(|package| PackageResolutionChange {
                    package: package.package().to_string(),
                    added: Vec::new(),
                    removed: Vec::new(),
                })
                .collect()
        }
        ExternalResolutionChanges::Packages(changes) => changes,
    };

    let already_changed = changes
        .iter()
        .map(|change| change.package.clone())
        .collect::<HashSet<_>>();
    let mut added = override_affected
        .into_iter()
        .filter(|name| name != ROOT_PKG_NAME && !already_changed.contains(name))
        .collect::<Vec<_>>();
    added.sort_unstable();
    changes.extend(added.into_iter().map(|package| PackageResolutionChange {
        package,
        added: Vec::new(),
        removed: Vec::new(),
    }));
    Ok(changes)
}

/// JavaScript's comparison of a changed package-manager lockfile against the
/// external resolution this graph was built from.
#[derive(Debug)]
pub struct JavaScriptResolutionDiff {
    package_manager: JsPackageManager,
    root_package_json: PackageJson,
    /// Every JavaScript package identity with its repository-relative
    /// directory, sorted by identity.
    members: Vec<(String, AnchoredSystemPathBuf)>,
    /// Declared external dependencies per package directory.
    external_dependencies: HashMap<String, BTreeMap<String, String>>,
    /// The lockfile this graph resolved from.
    current_lockfile: Option<Arc<dyn Lockfile>>,
}

impl ResolutionDiff for JavaScriptResolutionDiff {
    fn domain(&self) -> &ExternalResolutionDomainId {
        &RESOLUTION_DOMAIN
    }

    fn resolution_file(&self) -> &str {
        self.package_manager.lockfile_name()
    }

    fn changed_packages(
        &self,
        context: &ResolutionDiffContext<'_>,
        previous_contents: &[u8],
    ) -> Result<Vec<PackageResolutionChange>, ChangedPackagesError> {
        let format = self.package_manager.lockfile_format();
        let yarnrc = format.read_yarnrc(context.root())?;
        let previous = format.parse_lockfile(&self.root_package_json, previous_contents, yarnrc)?;
        let current_lockfile = self
            .current_lockfile
            .as_deref()
            .ok_or(ChangedPackagesError::NoLockfile)?;
        let members = self
            .members
            .iter()
            .map(|(identity, directory)| (identity.as_str(), directory.as_ref()))
            .collect::<Vec<_>>();
        let previous_resolution = lockfile_resolution(
            &members,
            previous.as_ref(),
            self.external_dependencies.clone(),
        )
        .map_err(ChangedPackagesError::Resolution)?;
        let domain = context
            .domain()
            .ok_or(ChangedPackagesError::ResolutionUnavailable)?;
        compare_javascript_lockfiles(
            current_lockfile,
            previous.as_ref(),
            domain.data(),
            &previous_resolution,
        )
    }
}

/// The file whose contents caused a lockfile read error, when it is known.
pub(crate) fn lockfile_error_path(
    error: &turborepo_repository::package_manager::Error,
    package_manager: &JsPackageManager,
    repo_root: &AbsoluteSystemPath,
) -> AbsoluteSystemPathBuf {
    match error {
        turborepo_repository::package_manager::Error::LockfileMissing(path)
        | turborepo_repository::package_manager::Error::UnrecognizedYarnLockfile(path) => {
            path.clone()
        }
        turborepo_repository::package_manager::Error::Yarnrc(_) => {
            repo_root.join_component(turborepo_repository::package_manager::yarnrc::YARNRC_FILENAME)
        }
        _ => package_manager.lockfile_path(repo_root),
    }
}

/// Logs the non-fatal warning when the JavaScript lockfile cannot be read or
/// parsed, naming the file that caused it.
pub(crate) fn warn_lockfile_read_error(
    package_manager: &JsPackageManager,
    repo_root: &AbsoluteSystemPath,
    error: turborepo_repository::package_manager::Error,
) {
    let path = lockfile_error_path(&error, package_manager, repo_root);
    tracing::warn!(
        "An issue occurred while attempting to parse {}. Turborepo will still function, but some \
         features may not be available:\n {:?}",
        path,
        miette::Report::new(error)
    );
}

/// Builds the JavaScript resolution-file comparator from graph construction
/// state: the package manager, the root manifest, the JavaScript packages, and
/// the lockfile the graph resolved from.
pub fn resolution_differ(
    package_manager: JsPackageManager,
    root_package_json: PackageJson,
    knowledge: &RepositoryKnowledge,
    relationships: &RelationshipKnowledge,
    lockfile: Option<Arc<dyn Lockfile>>,
) -> JavaScriptResolutionDiff {
    let mut members = knowledge
        .package_json_packages()
        .map(|(identity, directory)| (identity.to_string(), directory.to_owned()))
        .collect::<Vec<_>>();
    members.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    JavaScriptResolutionDiff {
        package_manager,
        root_package_json,
        members,
        external_dependencies: external_dependencies(knowledge, relationships),
        current_lockfile: lockfile,
    }
}

#[cfg(test)]
mod tests {
    use std::hash::Hasher;

    use turbopath::AbsoluteSystemPath;
    use turborepo_lockfiles::{BunLockfile, NpmLockfile, PnpmLockfile};
    use turborepo_repository::{
        knowledge::{PackageScopeObservation, ScopeKind, WorkspaceRootObservation},
        toolchain::WorkspaceRoot,
    };

    use super::*;

    fn bun_lockfile(patch: &str) -> BunLockfile {
        serde_json::json!({
            "lockfileVersion": 1,
            "workspaces": {
                "": { "name": "root" },
                "direct": { "name": "direct" },
                "transitive": { "name": "transitive" },
                "unrelated": { "name": "unrelated" }
            },
            "packages": {
                "foo": ["foo@1.0.0", "", {}, "sha512-foo"],
                "parent": ["parent@1.0.0", "", { "dependencies": { "foo": "1.0.0" } }, "sha512-parent"],
                "bar": ["bar@1.0.0", "", {}, "sha512-bar"]
            },
            "patchedDependencies": {
                "foo@1.0.0": patch,
                "unused@1.0.0": "missing-unused.patch"
            }
        })
        .to_string()
        .parse()
        .unwrap()
    }

    fn bun_artifact_lockfile(foo_checksum: &str) -> BunLockfile {
        serde_json::json!({
            "lockfileVersion": 1,
            "workspaces": {
                "": { "name": "root" },
                "direct": { "name": "direct" },
                "transitive": { "name": "transitive" },
                "unrelated": { "name": "unrelated" }
            },
            "packages": {
                "foo": ["foo@1.0.0", "", {}, foo_checksum],
                "parent": ["parent@1.0.0", "", { "dependencies": { "foo": "1.0.0" } }, "sha512-parent"],
                "bar": ["bar@1.0.0", "", {}, "sha512-bar"]
            }
        })
        .to_string()
        .parse()
        .unwrap()
    }

    fn npm_lockfile(foo_integrity: &str) -> NpmLockfile {
        let json = serde_json::json!({
            "lockfileVersion": 3,
            "packages": {
                "": { "name": "root", "dependencies": { "foo": "1.0.0" } },
                "direct": { "name": "direct", "version": "1.0.0", "dependencies": { "foo": "1.0.0" } },
                "transitive": { "name": "transitive", "version": "1.0.0", "dependencies": { "parent": "1.0.0" } },
                "unrelated": { "name": "unrelated", "version": "1.0.0", "dependencies": { "bar": "1.0.0" } },
                "node_modules/foo": {
                    "version": "1.0.0",
                    "resolved": "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz",
                    "integrity": foo_integrity
                },
                "node_modules/parent": {
                    "version": "1.0.0",
                    "resolved": "https://registry.npmjs.org/parent/-/parent-1.0.0.tgz",
                    "integrity": "sha512-parent",
                    "dependencies": { "foo": "1.0.0" }
                },
                "node_modules/bar": {
                    "version": "1.0.0",
                    "resolved": "https://registry.npmjs.org/bar/-/bar-1.0.0.tgz",
                    "integrity": "sha512-bar"
                }
            }
        });
        NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap()
    }

    fn pnpm_lockfile(foo_integrity: &str, foo_tarball: &str) -> PnpmLockfile {
        let tarball = if foo_tarball.is_empty() {
            String::new()
        } else {
            format!(", tarball: '{foo_tarball}'")
        };
        let yaml = format!(
            r#"lockfileVersion: '9.0'
importers:
  .: {{}}
  direct:
    dependencies:
      foo:
        specifier: 1.0.0
        version: 1.0.0
  transitive:
    dependencies:
      parent:
        specifier: 1.0.0
        version: 1.0.0
  unrelated:
    dependencies:
      bar:
        specifier: 1.0.0
        version: 1.0.0
packages:
  foo@1.0.0:
    resolution: {{integrity: {foo_integrity}{tarball}}}
  parent@1.0.0:
    resolution: {{integrity: sha512-parent}}
  bar@1.0.0:
    resolution: {{integrity: sha512-bar}}
snapshots:
  foo@1.0.0: {{}}
  parent@1.0.0:
    dependencies:
      foo: 1.0.0
  bar@1.0.0: {{}}
"#
        );
        PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap()
    }

    fn test_repository(root: &AbsoluteSystemPath) -> RepositoryKnowledge {
        let observations =
            ["direct", "transitive", "unrelated"].map(|name| PackageScopeObservation {
                identity: Some(name.to_string()),
                name_source: None,
                definition_path: root.join_components(&[name, "package.json"]),
                toolchain: ToolchainId::JAVASCRIPT,
                scope_kind: ScopeKind::Package,
                task_contract: turborepo_repository::task_contracts::ScopeTaskContract::javascript(
                ),
            });
        RepositoryKnowledge::build(
            root,
            Some(Some("root".to_string())),
            &observations,
            &[WorkspaceRootObservation::new(
                WorkspaceRoot::new("bun", root.to_owned()),
                ToolchainId::JAVASCRIPT,
            )],
        )
        .unwrap()
    }

    fn test_dependencies() -> HashMap<String, BTreeMap<String, String>> {
        [
            ("", "foo"),
            ("direct", "foo"),
            ("transitive", "parent"),
            ("unrelated", "bar"),
        ]
        .into_iter()
        .map(|(workspace, dependency)| {
            (
                workspace.to_string(),
                BTreeMap::from([(dependency.to_string(), "1.0.0".to_string())]),
            )
        })
        .collect()
    }

    fn test_members(knowledge: &RepositoryKnowledge) -> Vec<(String, AnchoredSystemPathBuf)> {
        let mut members = knowledge
            .package_json_packages()
            .map(|(identity, directory)| (identity.to_string(), directory.to_owned()))
            .collect::<Vec<_>>();
        members.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        members
    }

    /// Resolves a test domain through a generation, as graph construction
    /// does, so its packages carry their fingerprints.
    fn test_resolution_data(
        knowledge: &RepositoryKnowledge,
        domain: ExternalResolutionDomain,
    ) -> ExternalResolutionData {
        turborepo_repository::external_resolution::ExternalResolutionGeneration::build(
            knowledge,
            vec![domain],
        )
        .expect("test domain resolves against the test repository")
        .domain(&RESOLUTION_DOMAIN)
        .expect("test domain is registered")
        .data()
        .clone()
    }

    fn test_snapshot(
        root: &AbsoluteSystemPath,
        knowledge: &RepositoryKnowledge,
        lockfile: &dyn Lockfile,
    ) -> Result<ExternalResolutionData, String> {
        resolution_domain(
            root,
            &test_members(knowledge),
            test_dependencies(),
            Some(lockfile),
            AnchoredSystemPathBuf::try_from("bun.lock").unwrap(),
        )
        .map_err(|error| error.to_string())
        .map(|domain| test_resolution_data(knowledge, domain))
    }

    /// Asserts that a lockfile which keeps every name and version while
    /// swapping only the bytes one package installs selects exactly `affected`.
    fn assert_artifact_substitution_selects(
        before: &ExternalResolutionData,
        after: &ExternalResolutionData,
        affected: [&str; 2],
    ) {
        for name in ["direct", "transitive", "unrelated"] {
            let before_package = before.package_resolution(name).unwrap();
            let after_package = after.package_resolution(name).unwrap();
            if affected.contains(&name) {
                assert_ne!(
                    before_package.identities(),
                    after_package.identities(),
                    "{name}"
                );
                assert_ne!(
                    before_package.fingerprint(),
                    after_package.fingerprint(),
                    "{name}"
                );
            } else {
                assert_eq!(before_package.identities(), after_package.identities());
                assert_eq!(before_package.fingerprint(), after_package.fingerprint());
            }
        }

        let ExternalResolutionChanges::Packages(changes) =
            compare_resolution_data(after, before, false, ROOT_PKG_NAME).unwrap()
        else {
            panic!("a dependency-level change must not invalidate every workspace");
        };
        assert_eq!(
            changes
                .iter()
                .map(|change| change.package.as_str())
                .collect::<Vec<_>>(),
            affected
        );
    }

    #[test]
    #[cfg(unix)]
    fn lockfile_read_errors_report_their_source_file() {
        let repo_root = AbsoluteSystemPathBuf::new("/my-project").unwrap();
        let berry = JsPackageManager::berry();
        let yarnrc_error = turborepo_repository::package_manager::Error::Yarnrc(
            turborepo_repository::package_manager::yarnrc::Error::Io {
                operation: "test",
                source: std::io::Error::other("invalid yarnrc"),
            },
        );
        assert_eq!(
            lockfile_error_path(&yarnrc_error, &berry, &repo_root),
            repo_root
                .join_component(turborepo_repository::package_manager::yarnrc::YARNRC_FILENAME)
        );

        let pnpm = JsPackageManager::pnpm9();
        let workspace_lockfile = repo_root.join_components(&["packages", "app", "pnpm-lock.yaml"]);
        let missing_lockfile = turborepo_repository::package_manager::Error::LockfileMissing(
            workspace_lockfile.clone(),
        );
        assert_eq!(
            lockfile_error_path(&missing_lockfile, &pnpm, &repo_root),
            workspace_lockfile
        );

        let parse_error = turborepo_repository::package_manager::Error::Lockfile(
            turborepo_lockfiles::Error::MissingPackage("pnpm-lock.yaml".to_string()),
        );
        assert_eq!(
            lockfile_error_path(&parse_error, &pnpm, &repo_root),
            repo_root.join_component("pnpm-lock.yaml")
        );
    }

    #[test]
    fn bun_artifact_substitution_invalidates_only_consuming_workspaces() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let dependencies: HashMap<String, BTreeMap<String, String>> = [
            ("direct", "foo"),
            ("transitive", "parent"),
            ("unrelated", "bar"),
        ]
        .into_iter()
        .map(|(workspace, dependency)| {
            (
                workspace.to_string(),
                BTreeMap::from([(dependency.to_string(), "1.0.0".to_string())]),
            )
        })
        .collect();
        let resolve = |checksum: &str| {
            let domain = resolution_domain(
                root,
                &test_members(&knowledge),
                dependencies.clone(),
                Some(&bun_artifact_lockfile(checksum)),
                AnchoredSystemPathBuf::try_from("bun.lock").unwrap(),
            )
            .unwrap();
            test_resolution_data(&knowledge, domain)
        };
        let before = resolve("sha512-before");
        let after = resolve("sha512-after");
        let foo_version = |data: &ExternalResolutionData| {
            data.package_resolution("direct")
                .unwrap()
                .identities()
                .first()
                .unwrap()
                .version()
                .to_string()
        };
        assert_eq!(foo_version(&before), foo_version(&after));

        assert_artifact_substitution_selects(&before, &after, ["direct", "transitive"]);
    }

    #[test]
    fn npm_artifact_substitution_invalidates_only_consuming_workspaces() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let dependencies: HashMap<String, BTreeMap<String, String>> = [
            ("direct", "foo"),
            ("transitive", "parent"),
            ("unrelated", "bar"),
        ]
        .into_iter()
        .map(|(workspace, dependency)| {
            (
                workspace.to_string(),
                BTreeMap::from([(dependency.to_string(), "1.0.0".to_string())]),
            )
        })
        .collect();
        let resolve = |integrity: &str| {
            let domain = resolution_domain(
                root,
                &test_members(&knowledge),
                dependencies.clone(),
                Some(&npm_lockfile(integrity)),
                AnchoredSystemPathBuf::try_from("package-lock.json").unwrap(),
            )
            .unwrap();
            test_resolution_data(&knowledge, domain)
        };
        let before = resolve("sha512-before");
        let after = resolve("sha512-after");
        let foo_version = |data: &ExternalResolutionData| {
            data.package_resolution("direct")
                .unwrap()
                .identities()
                .first()
                .unwrap()
                .version()
                .to_string()
        };
        assert_eq!(foo_version(&before), foo_version(&after));

        assert_artifact_substitution_selects(&before, &after, ["direct", "transitive"]);
    }

    #[test]
    fn pnpm_artifact_substitution_invalidates_only_consuming_workspaces() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let dependencies: HashMap<String, BTreeMap<String, String>> = [
            ("direct", "foo"),
            ("transitive", "parent"),
            ("unrelated", "bar"),
        ]
        .into_iter()
        .map(|(workspace, dependency)| {
            (
                workspace.to_string(),
                BTreeMap::from([(dependency.to_string(), "1.0.0".to_string())]),
            )
        })
        .collect();
        let resolve = |integrity: &str, tarball: &str| {
            let domain = resolution_domain(
                root,
                &test_members(&knowledge),
                dependencies.clone(),
                Some(&pnpm_lockfile(integrity, tarball)),
                AnchoredSystemPathBuf::try_from("pnpm-lock.yaml").unwrap(),
            )
            .unwrap();
            test_resolution_data(&knowledge, domain)
        };
        let tarball = "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz";
        let before = resolve("sha512-before", tarball);
        let after_integrity = resolve("sha512-after", tarball);
        let after_tarball = resolve("sha512-before", "https://example.com/foo-1.0.0.tgz");
        let foo_version = |data: &ExternalResolutionData| {
            data.package_resolution("direct")
                .unwrap()
                .identities()
                .first()
                .unwrap()
                .version()
                .to_string()
        };
        assert_eq!(foo_version(&before), foo_version(&after_integrity));
        assert_eq!(foo_version(&before), foo_version(&after_tarball));

        assert_artifact_substitution_selects(&before, &after_integrity, ["direct", "transitive"]);
        assert_artifact_substitution_selects(&before, &after_tarball, ["direct", "transitive"]);
    }

    #[test]
    fn shared_corpus_pnpm_lockfile_reformat_keeps_fingerprint_while_bump_changes_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let observations = [
            ("@fx/app", "packages", "app"),
            ("@fx/lib", "packages", "lib"),
        ]
        .map(|(name, parent, dir)| PackageScopeObservation {
            identity: Some(name.to_string()),
            name_source: None,
            definition_path: root.join_components(&[parent, dir, "package.json"]),
            toolchain: ToolchainId::JAVASCRIPT,
            scope_kind: ScopeKind::Package,
            task_contract: turborepo_repository::task_contracts::ScopeTaskContract::javascript(),
        });
        let knowledge = RepositoryKnowledge::build(
            root,
            Some(Some("root".to_string())),
            &observations,
            &[WorkspaceRootObservation::new(
                WorkspaceRoot::new("pnpm", root.to_owned()),
                ToolchainId::JAVASCRIPT,
            )],
        )
        .unwrap();

        let dependencies: HashMap<String, BTreeMap<String, String>> = HashMap::from([
            (
                "".to_string(),
                BTreeMap::from([("typescript".to_string(), "^5.4.0".to_string())]),
            ),
            (
                "packages/app".to_string(),
                BTreeMap::from([
                    ("debug".to_string(), "4.3.4".to_string()),
                    ("react".to_string(), "catalog:".to_string()),
                    ("react-dom".to_string(), "^18.3.1".to_string()),
                    (
                        "string-width-cjs".to_string(),
                        "npm:string-width@4.2.3".to_string(),
                    ),
                    ("fsevents".to_string(), "^2.3.3".to_string()),
                ]),
            ),
            (
                "packages/lib".to_string(),
                BTreeMap::from([
                    ("left-pad".to_string(), "1.3.0".to_string()),
                    ("ms".to_string(), "^2.1.3".to_string()),
                    (
                        "tarball-pkg".to_string(),
                        "https://codeload.github.com/fx/tarball-pkg/tar.gz/abc123".to_string(),
                    ),
                ]),
            ),
        ]);

        let resolve = |yaml: &str| {
            let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
            let domain = resolution_domain(
                root,
                &test_members(&knowledge),
                dependencies.clone(),
                Some(&lockfile),
                AnchoredSystemPathBuf::try_from("pnpm-lock.yaml").unwrap(),
            )
            .unwrap();
            test_resolution_data(&knowledge, domain)
        };

        let base_yaml =
            include_str!("../../turborepo-trace-testkit/fixtures/lockfile/pnpm/v9/pnpm-lock.yaml");
        let reformatted_yaml = format!(
            "# resolution-preserving formatting edit\r\n{}",
            base_yaml
                .replace(
                    "  ms@2.1.2:\n    resolution: {integrity: sha512-ms212==}",
                    "  'ms@2.1.2':\n    # comment inside packages\n    resolution:\n      \
                     integrity: \"sha512-ms212==\""
                )
                .replace(
                    "  debug@4.3.4:\n    dependencies:\n      ms: 2.1.2",
                    "  \"debug@4.3.4\":\n    dependencies: {ms: '2.1.2'}"
                )
                .replace('\n', "\r\n")
        );
        assert_ne!(reformatted_yaml, base_yaml);

        let bumped_yaml = base_yaml
            .replace("ms@2.1.2:", "ms@2.1.4:")
            .replace("sha512-ms212==", "sha512-ms214==")
            .replace("      ms: 2.1.2", "      ms: 2.1.4");
        assert_ne!(bumped_yaml, base_yaml);

        let base = resolve(base_yaml);
        let reformatted = resolve(&reformatted_yaml);
        let bumped = resolve(&bumped_yaml);

        let fingerprint = |data: &ExternalResolutionData, workspace: &str| {
            data.package_resolution(workspace)
                .unwrap()
                .fingerprint()
                .unwrap()
                .as_str()
                .to_string()
        };

        let root_fp = fingerprint(&base, "//");
        let app_fp = fingerprint(&base, "@fx/app");
        let lib_fp = fingerprint(&base, "@fx/lib");
        let bumped_app_fp = fingerprint(&bumped, "@fx/app");

        for workspace in ["//", "@fx/app", "@fx/lib"] {
            assert_eq!(
                fingerprint(&reformatted, workspace),
                fingerprint(&base, workspace),
                "formatting-only edit changed fingerprint for {workspace}"
            );
            assert_eq!(
                reformatted
                    .package_resolution(workspace)
                    .unwrap()
                    .identities(),
                base.package_resolution(workspace).unwrap().identities(),
            );
        }

        assert_eq!(fingerprint(&bumped, "//"), root_fp);
        assert_eq!(fingerprint(&bumped, "@fx/lib"), lib_fp);
        assert_ne!(bumped_app_fp, app_fp);

        assert_eq!(
            compare_resolution_data(&reformatted, &base, false, ROOT_PKG_NAME).unwrap(),
            ExternalResolutionChanges::Packages(Vec::new())
        );
        let ExternalResolutionChanges::Packages(changes) =
            compare_resolution_data(&bumped, &base, false, ROOT_PKG_NAME).unwrap()
        else {
            panic!("a transitive dependency bump must not invalidate every workspace");
        };
        assert_eq!(
            changes
                .iter()
                .map(|change| change.package.as_str())
                .collect::<Vec<_>>(),
            ["@fx/app"]
        );

        assert_eq!(root_fp, "fe9de287e5a2568c");
        assert_eq!(app_fp, "1aa40369fb6c8da4");
        assert_eq!(lib_fp, "a7181077e9447c44");
        assert_eq!(bumped_app_fp, "415d4afc9e31545f");

        fn app_keys(data: &ExternalResolutionData) -> Vec<&str> {
            data.package_resolution("@fx/app")
                .unwrap()
                .identities()
                .iter()
                .map(|identity| identity.key())
                .collect()
        }
        assert!(app_keys(&base).contains(&"ms@2.1.2"));
        assert!(app_keys(&bumped).contains(&"ms@2.1.4"));
        assert!(!app_keys(&bumped).contains(&"ms@2.1.2"));
    }

    #[test]
    fn bun_nested_child_of_a_duplicate_install_invalidates_its_consumer() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let lockfile_for = |nested_child: &str| -> BunLockfile {
            serde_json::json!({
                "lockfileVersion": 1,
                "workspaces": {
                    "": { "name": "root" },
                    "direct": { "name": "direct" },
                    "transitive": { "name": "transitive" },
                    "unrelated": { "name": "unrelated" }
                },
                "packages": {
                    "foo": ["foo@1.0.0", "", { "dependencies": { "child": "1.0.0" } }, "sha512-foo"],
                    "parent": ["parent@1.0.0", "", { "dependencies": { "foo": "^1.0.0" } }, "sha512-parent"],
                    "parent/foo": ["foo@1.0.0", "", { "dependencies": { "child": nested_child } }, "sha512-foo"],
                    "child": ["child@1.0.0", "", {}, "sha512-child1"],
                    "parent/child": [format!("child@{nested_child}"), "", {}, "sha512-child2"],
                    "bar": ["bar@1.0.0", "", {}, "sha512-bar"]
                }
            })
            .to_string()
            .parse()
            .unwrap()
        };
        let resolve = |nested_child: &str| {
            let dependencies: HashMap<String, BTreeMap<String, String>> = [
                ("direct", "foo"),
                ("transitive", "parent"),
                ("unrelated", "bar"),
            ]
            .into_iter()
            .map(|(workspace, dependency)| {
                (
                    workspace.to_string(),
                    BTreeMap::from([(dependency.to_string(), "1.0.0".to_string())]),
                )
            })
            .collect();
            let domain = resolution_domain(
                root,
                &test_members(&knowledge),
                dependencies,
                Some(&lockfile_for(nested_child)),
                AnchoredSystemPathBuf::try_from("bun.lock").unwrap(),
            )
            .unwrap();
            domain.data().clone()
        };

        let before = resolve("2.0.0");
        let after = resolve("3.0.0");
        let keys = |data: &ExternalResolutionData, workspace: &str| -> Vec<String> {
            data.package_resolution(workspace)
                .unwrap()
                .identities()
                .iter()
                .map(|identity| identity.key().to_string())
                .collect()
        };
        assert!(
            keys(&before, "transitive").contains(&"child@2.0.0".to_string()),
            "transitive must resolve the child of the install it reaches"
        );
        assert!(
            keys(&after, "transitive").contains(&"child@3.0.0".to_string()),
            "an update beneath that install must reach its consumer"
        );

        let ExternalResolutionChanges::Packages(changes) =
            compare_resolution_data(&after, &before, false, ROOT_PKG_NAME).unwrap()
        else {
            panic!("a nested dependency change must not invalidate every workspace");
        };
        let changed: Vec<&str> = changes
            .iter()
            .map(|change| change.package.as_str())
            .collect();
        assert!(changed.contains(&"transitive"), "{changed:?}");
        assert!(!changed.contains(&"unrelated"), "{changed:?}");
    }

    #[test]
    fn bun_nested_scoped_ancestor_dependency_invalidates_its_consumer() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let lockfile_for = |nested_dep: &str| -> BunLockfile {
            serde_json::json!({
                "lockfileVersion": 1,
                "workspaces": {
                    "": { "name": "root" },
                    "direct": { "name": "direct" },
                    "transitive": { "name": "transitive" },
                    "unrelated": { "name": "unrelated" }
                },
                "packages": {
                    "r": ["r@1.0.0", "", { "dependencies": { "@s/b": "1.0.0" } }, "sha512-r"],
                    "r/@s/b": ["@s/b@1.0.0", "", { "dependencies": { "c": "1.0.0" } }, "sha512-b"],
                    "r/@s/b/c": ["c@1.0.0", "", { "dependencies": { "dep": "^1.0.0" } }, "sha512-c"],
                    "r/@s/b/dep": [format!("dep@{nested_dep}"), "", {}, "sha512-nested-dep"],
                    "dep": ["dep@1.5.0", "", {}, "sha512-hoisted-dep"],
                    "bar": ["bar@1.0.0", "", {}, "sha512-bar"]
                }
            })
            .to_string()
            .parse()
            .unwrap()
        };
        let resolve = |nested_dep: &str| {
            let dependencies: HashMap<String, BTreeMap<String, String>> =
                [("transitive", "r"), ("unrelated", "bar")]
                    .into_iter()
                    .map(|(workspace, dependency)| {
                        (
                            workspace.to_string(),
                            BTreeMap::from([(dependency.to_string(), "1.0.0".to_string())]),
                        )
                    })
                    .collect();
            let domain = resolution_domain(
                root,
                &test_members(&knowledge),
                dependencies,
                Some(&lockfile_for(nested_dep)),
                AnchoredSystemPathBuf::try_from("bun.lock").unwrap(),
            )
            .unwrap();
            domain.data().clone()
        };

        let before = resolve("1.0.0");
        let after = resolve("1.0.1");
        let keys = |data: &ExternalResolutionData, workspace: &str| -> Vec<String> {
            data.package_resolution(workspace)
                .unwrap()
                .identities()
                .iter()
                .map(|identity| identity.key().to_string())
                .collect()
        };
        assert!(
            keys(&before, "transitive").contains(&"dep@1.0.0".to_string()),
            "transitive must resolve the nested dep"
        );
        assert!(
            !keys(&before, "transitive").contains(&"dep@1.5.0".to_string()),
            "transitive must not resolve the hoisted dep"
        );
        assert!(
            keys(&after, "transitive").contains(&"dep@1.0.1".to_string()),
            "an update to the ancestor-hoisted dep must reach its consumer"
        );

        let ExternalResolutionChanges::Packages(changes) =
            compare_resolution_data(&after, &before, false, ROOT_PKG_NAME).unwrap()
        else {
            panic!("a nested scoped dependency change must not invalidate every workspace");
        };
        let changed: Vec<&str> = changes
            .iter()
            .map(|change| change.package.as_str())
            .collect();
        assert!(changed.contains(&"transitive"), "{changed:?}");
        assert!(!changed.contains(&"unrelated"), "{changed:?}");
    }

    #[test]
    fn bun_patch_bytes_change_only_consuming_fingerprints() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let lockfile = bun_lockfile("foo.patch");
        std::fs::write(temp.path().join("foo.patch"), b"first patch\r\n").unwrap();
        let before = test_snapshot(root, &knowledge, &lockfile).unwrap();
        std::fs::write(temp.path().join("foo.patch"), b"second patch\xff\n").unwrap();
        let after = test_snapshot(root, &knowledge, &lockfile).unwrap();
        for name in ["//", "direct", "transitive", "unrelated"] {
            let before = before.package_resolution(name).unwrap();
            let after = after.package_resolution(name).unwrap();
            assert_eq!(before.identities(), after.identities());
            if name == "unrelated" {
                assert_eq!(before.fingerprint(), after.fingerprint());
            } else {
                assert_ne!(before.fingerprint(), after.fingerprint(), "{name}");
            }
        }
    }

    #[test]
    fn missing_used_bun_patch_is_fatal() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let error = test_snapshot(root, &knowledge, &bun_lockfile("missing.patch"))
            .expect_err("a missing patch must fail current resolution");
        assert!(error.contains("missing.patch"), "{error}");
        assert!(error.contains("foo@1.0.0"), "{error}");
    }

    #[test]
    fn historical_bun_resolution_never_reads_current_patch_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let previous = lockfile_identity_resolution(
            &knowledge,
            &bun_lockfile("absent-old.patch"),
            test_dependencies(),
        )
        .unwrap();
        let old = previous.package_resolution("direct").unwrap();
        assert_eq!(old.identities()[0].key(), "foo@1.0.0");
        assert_eq!(old.identities()[0].version(), "1.0.0+absent-old.patch");
        std::fs::write(temp.path().join("current.patch"), b"current patch").unwrap();
        let current = test_snapshot(root, &knowledge, &bun_lockfile("current.patch")).unwrap();
        assert_eq!(
            compare_resolution_data(&current, &previous, false, ROOT_PKG_NAME).unwrap(),
            ExternalResolutionChanges::All
        );
    }

    #[test]
    fn bun_closure_failure_with_patches_cannot_use_lockfile_only_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let resolve = |lockfile: &dyn Lockfile| {
            resolution_domain(
                root,
                &test_members(&knowledge),
                HashMap::from([(
                    "absent-workspace".to_string(),
                    BTreeMap::from([("foo".to_string(), "1.0.0".to_string())]),
                )]),
                Some(lockfile),
                AnchoredSystemPathBuf::try_from("bun.lock").unwrap(),
            )
        };
        let error = resolve(&bun_lockfile("missing.patch"))
            .expect_err("patches must not be omitted on closure failure");
        assert!(
            error.to_string().contains("Bun patch file inputs"),
            "{error}"
        );

        let unpatched: BunLockfile = r#"{
            "lockfileVersion": 1,
            "workspaces": { "": { "name": "root" } },
            "packages": {}
        }"#
        .parse()
        .unwrap();
        let fallback = resolve(&unpatched).unwrap();
        assert!(matches!(
            fallback.data(),
            ExternalResolutionData::Unavailable(reason) if reason.code() == "closure-unavailable"
        ));
    }

    #[test]
    fn external_file_inputs_preserve_and_deduplicate_declared_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        std::fs::create_dir(temp.path().join("nested")).unwrap();
        std::fs::write(temp.path().join("foo.patch"), b"patch\0\xff\r\n").unwrap();
        std::fs::write(temp.path().join(".gitignore"), "*.patch\n").unwrap();
        let lockfile = bun_lockfile("./nested/../foo.patch");
        let package = Arc::new(turborepo_lockfiles::Package::new("foo@1.0.0", "1.0.0"));
        let (files, hashes) =
            hash_file_inputs(root, &lockfile, &[Arc::clone(&package), package]).unwrap();
        let path = RelativeUnixPathBuf::new("./nested/../foo.patch").unwrap();
        assert_eq!(files, vec![vec![path.clone()], vec![path.clone()]]);
        assert_eq!(hashes.len(), 1);
        assert_eq!(
            hashes[&path],
            xxhash_rust::xxh64::xxh64(b"patch\0\xff\r\n", 0).to_le_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn external_file_inputs_reject_missing_intermediate_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        std::fs::write(temp.path().join("foo.patch"), b"patch").unwrap();
        let lockfile = bun_lockfile("missing/../foo.patch");
        let package = Arc::new(turborepo_lockfiles::Package::new("foo@1.0.0", "1.0.0"));
        let error = hash_file_inputs(root, &lockfile, &[package]).unwrap_err();
        assert!(error.contains("missing/../foo.patch"), "{error}");
        assert!(error.contains("foo@1.0.0"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn external_file_inputs_follow_symlink_before_parent_directory() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        std::fs::create_dir_all(temp.path().join("target/nested")).unwrap();
        std::fs::write(temp.path().join("foo.patch"), b"lexical").unwrap();
        std::fs::write(temp.path().join("target/foo.patch"), b"physical").unwrap();
        symlink("target/nested", temp.path().join("link")).unwrap();
        let lockfile = bun_lockfile("link/../foo.patch");
        let package = Arc::new(turborepo_lockfiles::Package::new("foo@1.0.0", "1.0.0"));
        let (files, hashes) = hash_file_inputs(root, &lockfile, &[package]).unwrap();
        let path = RelativeUnixPathBuf::new("link/../foo.patch").unwrap();
        assert_eq!(hashes.len(), 1);
        assert_eq!(
            hashes.values().next().unwrap(),
            &xxhash_rust::xxh64::xxh64(b"physical", 0).to_le_bytes()
        );
        assert_eq!(files, vec![vec![path.clone()]]);
        assert!(hashes.contains_key(&path));
    }

    #[cfg(unix)]
    #[test]
    fn external_file_inputs_reject_symlink_parent_escape() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        std::fs::create_dir(outside.path().join("nested")).unwrap();
        std::fs::write(temp.path().join("foo.patch"), b"lexical").unwrap();
        std::fs::write(outside.path().join("foo.patch"), b"outside").unwrap();
        symlink(outside.path().join("nested"), temp.path().join("link")).unwrap();
        let lockfile = bun_lockfile("link/../foo.patch");
        let package = Arc::new(turborepo_lockfiles::Package::new("foo@1.0.0", "1.0.0"));
        let error = hash_file_inputs(root, &lockfile, &[package]).unwrap_err();
        assert!(error.contains("link/../foo.patch"), "{error}");
        assert!(error.contains("foo@1.0.0"), "{error}");
        assert!(error.contains("escapes"), "{error}");
    }

    #[test]
    fn invalid_bun_patch_paths_and_directories_are_fatal() {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        std::fs::create_dir(temp.path().join("directory.patch")).unwrap();
        for path in [
            "../escape.patch",
            "/absolute.patch",
            "C:/absolute.patch",
            r"C:\absolute.patch",
            "directory.patch",
        ] {
            let error = test_snapshot(root, &knowledge, &bun_lockfile(path)).expect_err(path);
            assert!(error.contains("foo@1.0.0"), "{error}");
            assert!(error.contains(path), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn bun_patch_symlinks_hash_contained_target_bytes_and_reject_escapes() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(temp.path()).unwrap();
        let knowledge = test_repository(root);
        let lockfile = bun_lockfile("link.patch");
        std::fs::write(temp.path().join("target.patch"), b"first").unwrap();
        symlink("target.patch", temp.path().join("link.patch")).unwrap();
        let before = test_snapshot(root, &knowledge, &lockfile).unwrap();
        std::fs::write(temp.path().join("target.patch"), b"second").unwrap();
        let after = test_snapshot(root, &knowledge, &lockfile).unwrap();
        assert_ne!(
            before.package_resolution("direct").unwrap().fingerprint(),
            after.package_resolution("direct").unwrap().fingerprint()
        );
        std::fs::remove_file(temp.path().join("link.patch")).unwrap();
        std::fs::write(outside.path().join("outside.patch"), b"outside").unwrap();
        symlink(
            outside.path().join("outside.patch"),
            temp.path().join("link.patch"),
        )
        .unwrap();
        let error =
            test_snapshot(root, &knowledge, &lockfile).expect_err("escaping symlink must fail");
        assert!(error.contains("link.patch"), "{error}");
        assert!(error.contains("foo@1.0.0"), "{error}");
        assert!(error.contains("escapes"), "{error}");
    }

    #[test]
    fn index_hasher_preserves_byte_hashes_for_all_remainders_and_alignments() {
        let bytes: Vec<u8> = (0..136).map(|i| (i * 73) as u8).collect();
        for start in 0..8 {
            for len in 0..=128 {
                let bytes = &bytes[start..start + len];
                let mut hasher = IndexHasher::default();
                hasher.write(bytes);

                let whole_bytes = bytes.len() / 8 * 8;
                let words = bytes[..whole_bytes]
                    .chunks(8)
                    .map(|chunk| u64::from_le_bytes(chunk.try_into().unwrap()));
                let tail = bytes[whole_bytes..].iter().copied().map(u64::from);
                let expected = words.chain(tail).fold(0u64, |hash, value| {
                    hash.wrapping_add(value).wrapping_mul(0xf135_7aea_2e62_a9c5)
                });
                assert_eq!(hasher.finish(), expected.rotate_left(26));
            }
        }
    }
}
