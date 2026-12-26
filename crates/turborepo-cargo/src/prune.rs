use std::collections::{HashMap, HashSet};

use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf};
use turborepo_repository::{
    prune_knowledge::{PruneDomain, PruneFile, PruneFileTarget, PruneOptions, PrunePlan},
    toolchain::ProbeEnv,
};

use crate::{CARGO_LOCK, CARGO_TOML, Error, PRUNE_DOMAIN, metadata::CargoCrate};

/// Rewrite the workspace root Cargo.toml for a pruned repository containing
/// only `kept_dirs` (workspace-relative unix paths of the retained crates).
///
/// * `members` becomes the explicit kept list — glob patterns like `crates/*`
///   would otherwise still match removed directories' absence, but explicitness
///   costs nothing and `default-members`/path hygiene need the concrete set
///   anyway.
/// * `default-members` is filtered to kept dirs (dropped when empty), since
///   entries referencing removed crates make Cargo error at load.
/// * `[workspace.dependencies]` entries whose `path` points at a removed crate
///   are dropped: no kept crate can reference them (anything referenced is in
///   the closure and therefore kept), and Cargo validates the paths of
///   workspace dependencies eagerly.
///
/// Everything else — profiles, lints, `[patch]`, non-path workspace
/// dependencies, comments, formatting — is preserved via `toml_edit`.
pub fn prune_root_manifest(contents: &str, kept_dirs: &[String]) -> Result<String, Error> {
    let mut doc: toml_edit::DocumentMut = contents.parse().map_err(Box::new)?;
    let normalized_kept: HashSet<String> = kept_dirs.iter().map(|d| normalize_dir(d)).collect();

    let workspace = doc
        .get_mut("workspace")
        .and_then(|item| item.as_table_like_mut())
        .ok_or(Error::NotAWorkspace)?;

    let mut members = toml_edit::Array::new();
    let mut sorted_dirs = kept_dirs.to_vec();
    sorted_dirs.sort();
    sorted_dirs.dedup();
    for dir in &sorted_dirs {
        members.push(dir.as_str());
    }
    workspace.insert("members", toml_edit::value(members));

    if let Some(default_members) = workspace
        .get_mut("default-members")
        .and_then(|item| item.as_array_mut())
    {
        default_members.retain(|entry| {
            entry
                .as_str()
                .is_some_and(|dir| normalized_kept.contains(&normalize_dir(dir)))
        });
        if default_members.is_empty() {
            workspace.remove("default-members");
        }
    }

    if let Some(dependencies) = workspace
        .get_mut("dependencies")
        .and_then(|item| item.as_table_like_mut())
    {
        let removed: Vec<String> = dependencies
            .iter()
            .filter(|(_, value)| {
                value
                    .get("path")
                    .and_then(|path| path.as_str())
                    .is_some_and(|path| !normalized_kept.contains(&normalize_dir(path)))
            })
            .map(|(name, _)| name.to_string())
            .collect();
        for name in removed {
            dependencies.remove(&name);
        }
    }

    Ok(doc.to_string())
}

/// Normalize a manifest-relative directory path for comparison: unix
/// separators, no leading `./`, no trailing `/`.
fn normalize_dir(dir: &str) -> String {
    dir.replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

/// Cargo prune inputs captured atomically with the discovery generation.
#[derive(Debug)]
pub(super) struct CargoPruneKnowledge {
    domain: turborepo_repository::prune_knowledge::PruneDomainId,
    lockfile: Result<String, String>,
    root_manifest: String,
    package_directories: HashMap<String, String>,
    probe_env: ProbeEnv,
}

impl CargoPruneKnowledge {
    pub(super) fn discover(
        repo_root: &AbsoluteSystemPath,
        crates: &[CargoCrate],
        lockfile: Result<String, String>,
        probe_env: ProbeEnv,
    ) -> Result<Self, Error> {
        let root_manifest = repo_root
            .join_component(CARGO_TOML)
            .read_to_string()
            .map_err(Error::WorkspaceFileRead)?;
        let package_directories = crates
            .iter()
            .filter_map(|cargo_crate| {
                let directory = cargo_crate.manifest_path.parent()?;
                let directory = AnchoredSystemPathBuf::new(repo_root, directory).ok()?;
                Some((cargo_crate.name.clone(), directory.to_unix().to_string()))
            })
            .collect();
        Ok(Self {
            domain: PRUNE_DOMAIN.clone(),
            lockfile,
            root_manifest,
            package_directories,
            probe_env,
        })
    }
}

impl PruneDomain for CargoPruneKnowledge {
    fn id(&self) -> &turborepo_repository::prune_knowledge::PruneDomainId {
        &self.domain
    }

    fn plan(
        &self,
        kept_packages: &[String],
        _options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, turborepo_repository::prune_knowledge::Error> {
        if kept_packages.is_empty() {
            return Ok(None);
        }
        let failed =
            |error: Error| turborepo_repository::prune_knowledge::Error::Failed(Box::new(error));
        let lockfile = self
            .lockfile
            .as_ref()
            .map_err(|reason| failed(Error::ResolutionUnavailable(reason.clone())))?;
        let pruned_lock = turborepo_lockfiles::cargo_prune_lock(lockfile, kept_packages)
            .map_err(|error| failed(Error::Lockfile(error)))?;

        let mut kept_dirs = Vec::with_capacity(pruned_lock.members.len());
        let mut extra_packages = Vec::new();
        for member in &pruned_lock.members {
            let Some(directory) = self.package_directories.get(member) else {
                tracing::warn!(
                    "Cargo.lock member {member} is not a discovered workspace crate; skipping"
                );
                continue;
            };
            kept_dirs.push(directory.clone());
            if !kept_packages.contains(member) {
                extra_packages.push(member.clone());
            }
        }
        let pruned_manifest =
            prune_root_manifest(&self.root_manifest, &kept_dirs).map_err(failed)?;
        Ok(Some(PrunePlan {
            extra_packages,
            files: vec![
                PruneFile::text(CARGO_LOCK, pruned_lock.lockfile, PruneFileTarget::Project),
                PruneFile::text(CARGO_TOML, pruned_manifest, PruneFileTarget::Project),
            ],
            copies: [
                "rust-toolchain.toml",
                "rust-toolchain",
                ".cargo/config.toml",
                ".cargo/config",
            ]
            .into_iter()
            .map(|path| {
                turborepo_repository::prune_knowledge::PruneCopy::new(
                    path,
                    PruneFileTarget::Project,
                )
            })
            .collect(),
            patches: Vec::new(),
        }))
    }

    fn finalize(&self, pruned_root: &AbsoluteSystemPath) -> Vec<String> {
        finalize_cargo_prune(pruned_root, &self.probe_env)
    }
}

/// Let Cargo remove feature-dead entries after the reachability-based lockfile
/// projection. Failure is non-fatal: the superset lock remains buildable.
fn finalize_cargo_prune(pruned_root: &AbsoluteSystemPath, probe_env: &ProbeEnv) -> Vec<String> {
    let sync = |offline: bool| {
        let mut cmd = probe_env.command("cargo", pruned_root.as_std_path());
        cmd.args(["metadata", "--format-version", "1"]);
        if offline {
            cmd.arg("--offline");
        }
        cmd.current_dir(pruned_root.as_std_path()).output()
    };
    match sync(true).and_then(|offline| {
        if offline.status.success() {
            Ok(offline)
        } else {
            sync(false)
        }
    }) {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            tracing::warn!(
                "unable to canonicalize the pruned Cargo.lock; `cargo build --locked` may require \
                 a lockfile refresh: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Err(error) => {
            tracing::warn!("unable to run cargo to canonicalize the pruned Cargo.lock: {error}");
        }
    }
    vec![CARGO_LOCK.to_string()]
}
