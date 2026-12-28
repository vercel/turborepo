use super::{discovery::*, manifest::*, *};

// ---------------------------------------------------------------------------
// External dependency hashing
// ---------------------------------------------------------------------------

pub(super) struct UvToolchainIdentity {
    pub(super) packages: [turborepo_lockfiles::Package; 2],
    pub(super) uv_version: node_semver::Version,
}

pub(super) fn bundled_uv_build_matches(
    requirement: &str,
    uv_version: &node_semver::Version,
) -> bool {
    let Some(name) = pep508_name(requirement) else {
        return false;
    };
    if normalize_name(name) != "uv-build" {
        return false;
    }
    let specifier = requirement[name.len()..].trim();
    if specifier.is_empty() {
        return true;
    }
    let mut range = Vec::new();
    for clause in specifier.split(',').map(str::trim) {
        let Some((operator, version)) =
            [">=", "<=", "==", ">", "<"]
                .into_iter()
                .find_map(|operator| {
                    clause
                        .strip_prefix(operator)
                        .map(|version| (operator, version))
                })
        else {
            return false;
        };
        if version.is_empty()
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
        {
            return false;
        }
        let mut release = version.split('.').collect::<Vec<_>>();
        if release.len() > 3 || release.iter().any(|component| component.is_empty()) {
            return false;
        }
        release.resize(3, "0");
        let version = release.join(".");
        range.push(format!(
            "{}{version}",
            if operator == "==" { "=" } else { operator }
        ));
    }
    node_semver::Range::parse(range.join(" ")).is_ok_and(|range| range.satisfies(uv_version))
}

#[cfg(any(target_os = "linux", windows))]
pub(super) fn host_compatibility_identity() -> Option<String> {
    Some(format!(
        "{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ))
}

#[cfg(target_os = "macos")]
pub(super) fn host_compatibility_identity() -> Option<String> {
    let mut command = Command::new("/usr/bin/sw_vers");
    command.arg("-productVersion");
    successful_stdout(command)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn host_compatibility_identity() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
pub(super) fn successful_stdout(mut command: Command) -> Option<String> {
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = std::str::from_utf8(&output.stdout).ok()?.trim();
    (!stdout.is_empty()).then(|| stdout.to_string())
}

pub(super) fn identity_stdout(mut command: Command, probe: &str) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("unable to run {probe}: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if stderr.trim().is_empty() {
            String::new()
        } else {
            format!(": {}", stderr.trim())
        };
        return Err(format!("{probe} exited with {}{detail}", output.status));
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|_| format!("{probe} returned non-UTF-8 output"))?
        .trim();
    (!stdout.is_empty())
        .then(|| stdout.to_string())
        .ok_or_else(|| format!("{probe} returned no output"))
}

/// A uv inside the repository could be repository content, so its identity is
/// never trusted, unless it is exactly the managed uv.
pub(super) fn trusted_uv(
    uv: &std::path::Path,
    repo_root: &AbsoluteSystemPath,
    managed_bin: Option<&std::path::Path>,
) -> Result<(), String> {
    if uv.starts_with(repo_root.as_std_path()) && uv.parent() != managed_bin {
        return Err("the uv executable is inside the repository".to_string());
    }
    Ok(())
}

/// Resolve the exact uv frontend and Python interpreter selected for this
/// workspace. Discovery remains available without either binary, but native
/// command tasks stay uncached until both identities can be proven.
pub(super) fn toolchain_identities(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<UvToolchainIdentity, String> {
    let uv = probe_env
        .which("uv", repo_root.as_std_path())
        .map_err(|error| format!("unable to find uv: {error}"))?;
    trusted_uv(&uv, repo_root, probe_env.trusted_bin())?;
    let mut uv_version = Command::new(&uv);
    probe_env.apply_to(&mut uv_version);
    uv_version
        .arg("--version")
        .current_dir(repo_root.as_std_path());
    let uv_version_output = identity_stdout(uv_version, "uv --version")?;
    let version = uv_version_output
        .strip_prefix("uv ")
        .and_then(|version| version.split_whitespace().next())
        .ok_or_else(|| format!("unexpected uv version output: {uv_version_output}"))?;
    let uv_version = node_semver::Version::parse(version)
        .map_err(|error| format!("unable to parse uv version {version:?}: {error}"))?;
    let uv_identity = uv_version_output;

    let mut python = Command::new(&uv);
    probe_env.apply_to(&mut python);
    python
        .args(["python", "find", "--resolve-links", "--no-python-downloads"])
        .current_dir(repo_root.as_std_path());
    let python_path = std::path::PathBuf::from(identity_stdout(python, "uv python find")?);
    let host = host_compatibility_identity()
        .ok_or_else(|| "unable to identify host compatibility".to_string())?;

    let mut python_version = Command::new(&python_path);
    probe_env.apply_to(&mut python_version);
    python_version
        .args(["--version"])
        .current_dir(repo_root.as_std_path());
    let python_version = identity_stdout(python_version, "Python --version")?;
    let python_identity = format!("{python_version}\nhost:{host}");

    Ok(UvToolchainIdentity {
        packages: [
            turborepo_lockfiles::Package {
                key: "uv".to_string(),
                version: uv_identity,
            },
            turborepo_lockfiles::Package {
                key: "python".to_string(),
                version: python_identity,
            },
        ],
        uv_version,
    })
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct UvWorkspaceMetadata {
    pub(super) members: Vec<UvMetadataMember>,
    pub(super) resolution: HashMap<String, UvMetadataNode>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct UvMetadataMember {
    pub(super) name: String,
    pub(super) path: String,
    pub(super) id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct UvMetadataNode {
    pub(super) name: Option<String>,
    pub(super) version: Option<String>,
    #[serde(default)]
    pub(super) kind: serde_json::Value,
    source: Option<serde_json::Value>,
    #[serde(default)]
    pub(super) dependencies: Vec<UvMetadataDependency>,
    #[serde(default)]
    pub(super) optional_dependencies: Vec<UvMetadataDependency>,
    #[serde(default)]
    pub(super) dependency_groups: Vec<UvMetadataDependency>,
    sdist: Option<UvMetadataArtifact>,
    #[serde(default)]
    wheels: Vec<UvMetadataArtifact>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct UvMetadataDependency {
    pub(super) id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct UvMetadataArtifact {
    #[serde(default)]
    hashes: BTreeMap<String, String>,
}

pub(super) fn workspace_metadata(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<UvWorkspaceMetadata, Error> {
    let output = probe_env
        .command("uv", repo_root.as_std_path())
        .args([
            "workspace",
            "metadata",
            "--frozen",
            "--offline",
            "--preview-features",
            "workspace-metadata",
        ])
        .current_dir(repo_root.as_std_path())
        .output()
        .map_err(Error::MetadataSpawn)?;
    if !output.status.success() {
        return Err(Error::MetadataCommand(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(Error::MetadataParse)
}

pub fn discover_workspace(repo_root: &AbsoluteSystemPath) -> Result<DiscoveredWorkspace, Error> {
    let root_manifest_path = repo_root.join_component(PYPROJECT_TOML);
    let Some(root_manifest) = PyProjectManifest::load(&root_manifest_path)? else {
        return Ok(empty_workspace(None));
    };
    let name = workspace_name(&root_manifest, true)?;
    if !root_manifest.has_workspace() {
        return Ok(empty_workspace(name));
    }
    let metadata = workspace_metadata(repo_root, &ProbeEnv::default())?;
    discover_workspace_from_metadata(repo_root, &metadata)
}

pub(super) fn empty_workspace(name: Option<String>) -> DiscoveredWorkspace {
    DiscoveredWorkspace {
        name,
        packages: Vec::new(),
        root_project_name: None,
        quality_plan: QualityPlan::default(),
        pytest: None,
    }
}

pub(super) fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Array(values) => values
            .iter()
            .map(canonical_json)
            .collect::<Vec<_>>()
            .join(","),
        serde_json::Value::Object(values) => {
            let mut values = values.iter().collect::<Vec<_>>();
            values.sort_unstable_by_key(|(key, _)| *key);
            values
                .into_iter()
                .map(|(key, value)| format!("{key}={}", canonical_json(value)))
                .collect::<Vec<_>>()
                .join(",")
        }
    }
}

pub(super) fn metadata_package_identity(
    node: &UvMetadataNode,
) -> Option<turborepo_lockfiles::Package> {
    let source = node.source.as_ref()?.as_object()?;
    let name = node.name.clone()?;
    let mut version = node.version.clone().unwrap_or_default();
    for (key, value) in source {
        version.push(' ');
        version.push_str(key);
        version.push('+');
        version.push_str(&canonical_json(value));
    }
    let mut hashes = node
        .sdist
        .iter()
        .chain(&node.wheels)
        .flat_map(|artifact| &artifact.hashes)
        .map(|(algorithm, hash)| format!("{algorithm}:{hash}"))
        .collect::<Vec<_>>();
    hashes.sort_unstable();
    hashes.dedup();
    for hash in hashes {
        version.push(' ');
        version.push_str(&hash);
    }
    Some(turborepo_lockfiles::Package { key: name, version })
}

pub(super) fn collect_metadata_nodes<'a>(
    metadata: &'a UvWorkspaceMetadata,
    root: &'a str,
    visited: &mut HashSet<&'a str>,
) -> Result<(), Error> {
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let node = metadata
            .resolution
            .get(id)
            .ok_or_else(|| Error::UnknownMetadataNode(id.to_string()))?;
        pending.extend(
            node.dependencies
                .iter()
                .chain(&node.optional_dependencies)
                .chain(&node.dependency_groups)
                .map(|dependency| dependency.id.as_str()),
        );
    }
    Ok(())
}

pub(super) fn metadata_closure(
    metadata: &UvWorkspaceMetadata,
    root: &str,
) -> Result<HashSet<turborepo_lockfiles::Package>, Error> {
    let member_ids = metadata
        .members
        .iter()
        .map(|member| member.id.as_str())
        .collect::<HashSet<_>>();
    let mut pending = vec![root];
    let mut visited = HashSet::new();
    let mut packages = HashSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let node = metadata
            .resolution
            .get(id)
            .ok_or_else(|| Error::UnknownMetadataNode(id.to_string()))?;
        let is_local = node
            .source
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .is_some_and(|source| {
                source.keys().any(|key| {
                    matches!(key.as_str(), "editable" | "virtual" | "directory" | "path")
                })
            });
        if is_local && node.kind == "package" && !member_ids.contains(id) {
            return Err(Error::UnsupportedLocalMetadataNode(id.to_string()));
        }
        if !is_local && let Some(package) = metadata_package_identity(node) {
            packages.insert(package);
        }
        pending.extend(
            node.dependencies
                .iter()
                .chain(&node.optional_dependencies)
                .chain(&node.dependency_groups)
                .map(|dependency| dependency.id.as_str()),
        );
    }
    Ok(packages)
}

/// Per-package external dependency closures from uv's supported metadata API.
pub(super) fn external_closures(
    metadata: &UvWorkspaceMetadata,
    members: &[String],
) -> Result<HashMap<String, HashSet<turborepo_lockfiles::Package>>, Error> {
    let member_ids = metadata
        .members
        .iter()
        .map(|member| (normalize_name(&member.name), member.id.as_str()))
        .collect::<HashMap<_, _>>();
    members
        .iter()
        .map(|member| {
            let id = member_ids
                .get(member)
                .ok_or_else(|| Error::UnknownMetadataNode(member.clone()))?;
            Ok((member.clone(), metadata_closure(metadata, id)?))
        })
        .collect()
}

pub(super) fn read_lockfile(repo_root: &AbsoluteSystemPath) -> Result<String, Error> {
    match repo_root.join_component(UV_LOCK).read_to_string() {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Error::MissingLockfile),
        Err(error) => Err(Error::LockfileRead(error)),
    }
}

pub(super) fn package_resolution(
    package: impl Into<String>,
    identities: &HashSet<turborepo_lockfiles::Package>,
) -> PackageResolution {
    PackageResolution::new(
        package,
        identities.iter().map(|identity| {
            ExternalPackageIdentity::new(identity.key.clone(), identity.version.clone())
        }),
    )
}

/// uv's comparison of a changed `uv.lock` against the resolution this
/// generation was built from.
#[derive(Debug)]
pub struct UvResolutionDiff;

impl ResolutionDiff for UvResolutionDiff {
    fn domain(&self) -> &ExternalResolutionDomainId {
        &RESOLUTION_DOMAIN
    }

    fn resolution_file(&self) -> &str {
        UV_LOCK
    }

    /// Selects the packages whose closure contains a lockfile entry that
    /// changed between the two files. uv's closures come from
    /// `uv workspace metadata` for the current lockfile, so a removed entry
    /// cannot be attributed to the closure that used to hold it.
    fn changed_packages(
        &self,
        context: &ResolutionDiffContext<'_>,
        previous_contents: &[u8],
    ) -> Result<Vec<PackageResolutionChange>, ChangedPackagesError> {
        let previous = std::str::from_utf8(previous_contents)
            .map_err(|_| ChangedPackagesError::NonUtf8Lockfile)?;
        let current = context
            .root()
            .join_component(UV_LOCK)
            .read_to_string()
            .map_err(|source| turborepo_repository::package_manager::Error::Io {
                operation: "changed_packages",
                source,
            })?;
        let changed_names = turborepo_lockfiles::uv_changed_packages(previous, &current)?;
        if changed_names.is_empty() {
            return Ok(Vec::new());
        }
        let domain = context
            .domain()
            .ok_or(ChangedPackagesError::ResolutionUnavailable)?;
        // A conservative domain resolved no closures, so it cannot attribute a
        // changed entry to any package.
        if !matches!(
            domain.data(),
            ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Complete,
                ..
            }
        ) {
            return Err(ChangedPackagesError::ResolutionUnavailable);
        }
        let ExternalResolutionData::Resolved { packages, .. } = domain.data() else {
            return Err(ChangedPackagesError::ResolutionUnavailable);
        };

        let mut changes = Vec::new();
        for resolution in packages {
            let added = resolution
                .identities()
                .iter()
                .filter(|identity| {
                    changed_names.contains(identity.display_name())
                        || changed_names.contains(identity.key())
                })
                .cloned()
                .collect::<Vec<_>>();
            if added.is_empty() {
                continue;
            }
            changes.push(PackageResolutionChange {
                package: resolution.package().to_string(),
                added,
                removed: Vec::new(),
            });
        }
        Ok(changes)
    }
}
