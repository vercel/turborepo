//! Check Cargo's feature unification before narrowing a mixed manifest diff.
//! The base needs manifests, its lockfile and target names, not source code.
//! Never copy Cargo configuration, links or executables from the base. Cargo
//! runs in the current workspace with the same probe environment as the head.
use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
};

use super::{TestPlan, UnitGraph};
use crate::lockdiff::Git;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FeatureUnit(PathBuf, String, String, BTreeSet<String>);

impl UnitGraph {
    pub(super) fn feature_units(&self, root: &Path) -> Vec<FeatureUnit> {
        let mut units: Vec<_> = self
            .units
            .iter()
            .filter(|u| !u.features.is_empty())
            .map(|u| {
                let path = Path::new(&u.target.src_path);
                FeatureUnit(
                    path.strip_prefix(root).unwrap_or(path).to_owned(),
                    u.target.name.clone(),
                    u.mode.clone(),
                    u.features.clone(),
                )
            })
            .collect();
        units.sort_unstable();
        units
    }
}

impl TestPlan {
    pub(crate) fn same_features(&self, root: &Path, git: &Git) -> bool {
        let Some(tmp) = base_manifests(root, git) else {
            return false;
        };
        let Ok(dir) = tmp.path().canonicalize() else {
            return false;
        };
        UnitGraph::load(root, &dir.join("Cargo.toml"), &self.probe_env)
            .is_ok_and(|old| old.feature_units(&dir) == self.feature_units)
    }
}

fn base_manifests(root: &Path, git: &Git) -> Option<tempfile::TempDir> {
    let read = git.reader()?;
    let tree = Command::new("git")
        .current_dir(root)
        .args(["ls-tree", "-rz", &git.rev, "--", "."])
        .output()
        .ok()?;
    if !tree.status.success() {
        return None;
    }
    let tmp = tempfile::tempdir().ok()?;
    let mut manifests = Vec::new();
    let mut sources = 0;
    for entry in std::str::from_utf8(&tree.stdout)
        .ok()?
        .split_terminator('\0')
    {
        let (mode, name) = entry.split_once('\t')?;
        let path = Path::new(name);
        let manifest = matches!(path.file_name()?.to_str()?, "Cargo.toml" | "Cargo.lock");
        if !manifest && !name.ends_with(".rs") {
            continue;
        }
        if !mode.starts_with("100") || !path.components().all(|c| matches!(c, Component::Normal(_)))
        {
            return None;
        }
        let target = tmp.path().join(path);
        fs::create_dir_all(target.parent()?).ok()?;
        if manifest {
            manifests.push(name);
            if manifests.len() > 512 {
                return None;
            }
        } else {
            sources += 1;
            if sources > 10000 {
                return None;
            }
            fs::File::create_new(target).ok()?;
        }
    }
    git.preload(&manifests);
    for path in manifests {
        fs::write(tmp.path().join(path), read(path)?).ok()?;
    }
    Some(tmp)
}
