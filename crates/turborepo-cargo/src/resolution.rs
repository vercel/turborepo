use std::{collections::HashSet, io};

use turbopath::AbsoluteSystemPath;
use turborepo_repository::{
    external_resolution::{
        ExternalPackageIdentity, ExternalResolutionChanges, ExternalResolutionData,
        ExternalResolutionDomainId, PackageResolution, PackageResolutionChange,
        ResolutionCompleteness, compare_resolution_data,
    },
    package_graph::{ChangedPackagesError, ROOT_PKG_NAME},
    resolution_diff::{ResolutionDiff, ResolutionDiffContext},
    toolchain::ProbeEnv,
};

use super::metadata::{Metadata, metadata_path};
use crate::{CARGO_LOCK, CARGO_TOML, Error, RESOLUTION_DOMAIN};

/// Builds package resolutions from indexed lockfile closures. Members'
/// closures overlap heavily, so each external identity is materialized and
/// ordered once and shared by every resolution that contains it.
pub(super) struct ResolutionIdentities {
    /// Every closure identity, in [`ExternalPackageIdentity`] order.
    sorted: Vec<ExternalPackageIdentity>,
    /// Position in `sorted` of each closure package index.
    rank: Vec<usize>,
    compiler: Option<ExternalPackageIdentity>,
}

impl ResolutionIdentities {
    pub(super) fn new(
        packages: &[turborepo_lockfiles::Package],
        compiler: Option<&turborepo_lockfiles::Package>,
    ) -> Self {
        let identity = |package: &turborepo_lockfiles::Package| {
            ExternalPackageIdentity::new(package.key.as_str(), package.version.as_str())
        };
        let identities: Vec<_> = packages.iter().map(identity).collect();
        let mut order: Vec<usize> = (0..identities.len()).collect();
        order.sort_by(|&a, &b| identities[a].cmp(&identities[b]));
        let mut rank = vec![0; identities.len()];
        for (position, &idx) in order.iter().enumerate() {
            rank[idx] = position;
        }
        Self {
            sorted: order
                .into_iter()
                .map(|idx| identities[idx].clone())
                .collect(),
            rank,
            compiler: compiler.map(identity),
        }
    }

    /// The resolution of `package`: its closure plus the compiler identity.
    pub(super) fn resolution(
        &self,
        package: impl Into<String>,
        closure: impl IntoIterator<Item = usize>,
    ) -> PackageResolution {
        let mut ranks: Vec<usize> = closure.into_iter().map(|idx| self.rank[idx]).collect();
        ranks.sort_unstable();
        PackageResolution::new(
            package,
            ranks
                .into_iter()
                .map(|rank| self.sorted[rank].clone())
                .chain(self.compiler.clone()),
        )
    }
}

fn parse_rustc_info(stdout: &[u8]) -> Result<(turborepo_lockfiles::Package, String), Error> {
    let stdout = std::str::from_utf8(stdout)?;
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines
        .first()
        .filter(|line| {
            line.strip_prefix("rustc ")
                .is_some_and(|version| !version.trim().is_empty())
        })
        .ok_or(Error::InvalidRustcOutput {
            reason: "missing compiler version",
        })?;
    let mut hosts = lines
        .iter()
        .filter_map(|line| line.strip_prefix("host:").map(str::trim));
    let host = hosts
        .next()
        .filter(|host| !host.is_empty())
        .ok_or(Error::InvalidRustcOutput {
            reason: "missing host triple",
        })?;
    if hosts.next().is_some() {
        return Err(Error::InvalidRustcOutput {
            reason: "multiple host triples",
        });
    }

    Ok((
        turborepo_lockfiles::Package {
            key: "rustc".to_string(),
            version: lines.join("\n"),
        },
        host.to_string(),
    ))
}

#[cfg(test)]
pub(super) fn parse_rustc_identity(stdout: &[u8]) -> Result<turborepo_lockfiles::Package, Error> {
    parse_rustc_info(stdout).map(|(identity, _)| identity)
}

pub(super) fn rustc_info(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<(turborepo_lockfiles::Package, String), Error> {
    let output = probe_env
        .command("rustc", repo_root.as_std_path())
        .arg("-vV")
        .current_dir(repo_root.as_std_path())
        .output()
        .map_err(Error::RustcSpawn)?;
    if !output.status.success() {
        return Err(Error::Rustc {
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    parse_rustc_info(&output.stdout)
}

pub(super) fn rustc_supported_targets(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> HashSet<String> {
    probe_env
        .command("rustc", repo_root.as_std_path())
        .args(["--print", "target-list"])
        .current_dir(repo_root.as_std_path())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|stdout| stdout.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

pub(super) fn read_lockfile(repo_root: &AbsoluteSystemPath) -> Result<String, Error> {
    match repo_root.join_component(CARGO_LOCK).read_to_string() {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Error::MissingLockfile),
        Err(error) => Err(Error::LockfileRead(error)),
    }
}

pub(super) fn external_closures_from_lockfile(
    contents: &str,
    members: &[String],
) -> Result<turborepo_lockfiles::CargoExternalClosures, Error> {
    Ok(turborepo_lockfiles::cargo_external_closure_indices(
        contents, members,
    )?)
}

/// Verify Cargo can resolve the workspace without changing Cargo.lock and that
/// every resolved local package is an in-repository workspace member.
/// Validation happens before task hashes and cache lookup, so artifacts are
/// always keyed by sources Turborepo can hash, watch, and prune.
pub fn validate_lockfile(repo_root: &AbsoluteSystemPath) -> Result<(), Error> {
    require_lockfile(repo_root)?;
    let metadata = locked_metadata(repo_root, &ProbeEnv::default())?;
    validate_resolved_local_packages(repo_root, &metadata)
}

pub(super) fn require_lockfile(repo_root: &AbsoluteSystemPath) -> Result<(), Error> {
    read_lockfile(repo_root).map(drop)
}

pub(super) fn locked_metadata(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<Metadata, Error> {
    let root_manifest_path = repo_root.join_component(CARGO_TOML);
    let output = probe_env
        .command("cargo", repo_root.as_std_path())
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--all-features",
            "--manifest-path",
            root_manifest_path.as_str(),
        ])
        .current_dir(repo_root.as_std_path())
        .output()
        .map_err(Error::LockfileValidationSpawn)?;
    if !output.status.success() {
        return Err(Error::InvalidLockfile {
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    Ok(serde_json::from_slice(&output.stdout)?)
}

pub(super) fn validate_resolved_local_packages(
    repo_root: &AbsoluteSystemPath,
    metadata: &Metadata,
) -> Result<(), Error> {
    let real_repo_root = repo_root
        .to_realpath()
        .map_err(|source| Error::LocalPackagePath {
            path: repo_root.to_string(),
            source,
        })?;
    for package in &metadata.packages {
        if package.source.is_some() {
            continue;
        }
        let Some(manifest_path) = metadata_path(&package.manifest_path) else {
            return Err(Error::OutsideRepositoryLocalPackage {
                name: package.name.clone(),
                manifest_path: package.manifest_path.clone(),
            });
        };
        let real_manifest_path =
            manifest_path
                .to_realpath()
                .map_err(|source| Error::LocalPackagePath {
                    path: package.manifest_path.clone(),
                    source,
                })?;
        if !real_repo_root.contains(&real_manifest_path) {
            return Err(Error::OutsideRepositoryLocalPackage {
                name: package.name.clone(),
                manifest_path: package.manifest_path.clone(),
            });
        }
        if !metadata.workspace_members.contains(&package.id) {
            return Err(Error::NonMemberLocalPackage {
                name: package.name.clone(),
                manifest_path: package.manifest_path.clone(),
            });
        }
    }

    Ok(())
}

/// Cargo's comparison of a changed `Cargo.lock` against the resolution this
/// generation was built from.
#[derive(Debug)]
pub struct CargoResolutionDiff;

impl ResolutionDiff for CargoResolutionDiff {
    fn domain(&self) -> &ExternalResolutionDomainId {
        &RESOLUTION_DOMAIN
    }

    fn resolution_file(&self) -> &str {
        CARGO_LOCK
    }

    /// The compiler identity is left out of both sides: rustc detection
    /// supplies it rather than `Cargo.lock`, so it cannot differ between two
    /// lockfiles.
    fn changed_packages(
        &self,
        context: &ResolutionDiffContext<'_>,
        previous_contents: &[u8],
    ) -> Result<Vec<PackageResolutionChange>, ChangedPackagesError> {
        let previous = std::str::from_utf8(previous_contents)
            .map_err(|_| ChangedPackagesError::NonUtf8Lockfile)?;
        let current = context
            .root()
            .join_component(CARGO_LOCK)
            .read_to_string()
            .map_err(|source| turborepo_repository::package_manager::Error::Io {
                operation: "changed_packages",
                source,
            })?;
        let domain = context
            .domain()
            .ok_or(ChangedPackagesError::ResolutionUnavailable)?;
        // A domain resolved without the lockfile has no closures to compare
        // against.
        if !matches!(
            domain.data(),
            ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Complete,
                ..
            }
        ) {
            return Err(ChangedPackagesError::ResolutionUnavailable);
        }
        let (crates, aggregates): (Vec<String>, Vec<String>) = domain
            .members()
            .iter()
            .cloned()
            .partition(|member| !context.is_aggregate(member));

        fn to_identities<'a>(
            packages: impl IntoIterator<Item = &'a turborepo_lockfiles::Package>,
        ) -> Vec<ExternalPackageIdentity> {
            packages
                .into_iter()
                .map(|package| {
                    ExternalPackageIdentity::new(package.key.clone(), package.version.clone())
                })
                .collect()
        }
        let resolve = |contents: &str| -> Result<ExternalResolutionData, ChangedPackagesError> {
            let closures = turborepo_lockfiles::cargo_external_closures(contents, &crates)?;
            let workspace_identities = to_identities(closures.values().flatten());
            let mut packages = closures
                .iter()
                .map(|(name, closure)| PackageResolution::new(name.clone(), to_identities(closure)))
                .chain(aggregates.iter().map(|name| {
                    PackageResolution::new(name.clone(), workspace_identities.iter().cloned())
                }))
                .collect::<Vec<_>>();
            packages.sort_by(|a, b| a.package().cmp(b.package()));
            Ok(ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Complete,
                packages,
            })
        };
        let changes = compare_resolution_data(
            &resolve(&current)?,
            &resolve(previous)?,
            false,
            ROOT_PKG_NAME,
        )
        .map_err(|_| ChangedPackagesError::ResolutionUnavailable)?;
        let ExternalResolutionChanges::Packages(changes) = changes else {
            return Err(ChangedPackagesError::ResolutionUnavailable);
        };
        Ok(changes)
    }
}
