//! Removal of tool store entries no repository uses. Explicit, bounded and
//! best effort: the generation replaced last survives one more upgrade, so a
//! revert reuses its environment and its trees. It never touches `repos/`.
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{EnvKey, Error, UserStore};

/// Every environment a live repository record still binds.
pub struct Live(BTreeSet<EnvKey>);

impl Live {
    pub fn of(envs: impl IntoIterator<Item = EnvKey>) -> Self {
        Self(envs.into_iter().collect())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reclaimed {
    pub trees: usize,
    pub envs: usize,
    pub staging: usize,
}

/// A setup publishes a tree or an environment before the record that names
/// it, so anything younger may belong to a run still in progress.
pub(crate) const MIN_AGE: Duration = Duration::from_secs(60 * 60);
/// Replaced generations kept, newest first, so a revert reuses them whole.
pub(crate) const GENERATIONS_KEPT: usize = 1;
/// Staging younger than this may belong to a setup still running.
pub(crate) const STAGING_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReclaimEnvEntry<P = PathBuf> {
    pub(crate) env: EnvKey,
    pub(crate) age: Duration,
    pub(crate) path: P,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReclaimTreeEntry<P = PathBuf> {
    pub(crate) key: String,
    pub(crate) age: Option<Duration>,
    pub(crate) path: P,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReclaimStagingEntry<P = PathBuf> {
    pub(crate) age: Option<Duration>,
    pub(crate) path: P,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReclaimPlan<P = PathBuf> {
    pub(crate) remove_envs: Vec<P>,
    pub(crate) remove_trees: Vec<P>,
    pub(crate) remove_staging: Vec<P>,
}

impl<P> Default for ReclaimPlan<P> {
    fn default() -> Self {
        Self {
            remove_envs: Vec::new(),
            remove_trees: Vec::new(),
            remove_staging: Vec::new(),
        }
    }
}

/// Computes which environments, trees, and staging entries may be removed for a
/// reclaim round without touching the filesystem. Fails closed before returning
/// any removal plan if a live or surviving environment's seal cannot be read.
pub(crate) fn plan_reclaim<P>(
    live: &BTreeSet<EnvKey>,
    envs: Vec<ReclaimEnvEntry<P>>,
    trees: Vec<ReclaimTreeEntry<P>>,
    staging: Vec<ReclaimStagingEntry<P>>,
    mut sealed_trees: impl FnMut(&EnvKey) -> Result<Option<BTreeSet<String>>, Error>,
) -> Result<ReclaimPlan<P>, Error> {
    let mut unreferenced: Vec<_> = envs
        .into_iter()
        .filter(|entry| !live.contains(&entry.env))
        .collect();
    unreferenced.sort_by(|a, b| {
        a.age
            .cmp(&b.age)
            .then_with(|| a.env.as_str().cmp(b.env.as_str()))
    });
    let doomed = |index: usize, age: Duration| index >= GENERATIONS_KEPT && age >= MIN_AGE;

    let mut keep = BTreeSet::new();
    for env in live {
        if let Some(trees) = sealed_trees(env)? {
            keep.extend(trees);
        }
    }
    for (index, entry) in unreferenced.iter().enumerate() {
        if doomed(index, entry.age) {
            continue;
        }
        if let Some(trees) = sealed_trees(&entry.env)? {
            keep.extend(trees);
        }
    }

    let remove_envs = unreferenced
        .into_iter()
        .enumerate()
        .filter(|(index, entry)| doomed(*index, entry.age))
        .map(|(_, entry)| entry.path)
        .collect();
    let remove_trees = trees
        .into_iter()
        .filter(|entry| !keep.contains(&entry.key) && entry.age.is_some_and(|age| age >= MIN_AGE))
        .map(|entry| entry.path)
        .collect();
    let remove_staging = staging
        .into_iter()
        .filter(|entry| entry.age.is_some_and(|age| age >= STAGING_MIN_AGE))
        .map(|entry| entry.path)
        .collect();

    Ok(ReclaimPlan {
        remove_envs,
        remove_trees,
        remove_staging,
    })
}

impl UserStore {
    /// Removes environments no record names, keeping the newest replaced
    /// generation whole, and keeps every tree a surviving environment names.
    /// An environment that cannot be read stops the round before the first
    /// removal, so it never acts on a partial view.
    pub fn reclaim(&self, live: &Live, now: SystemTime) -> Result<Reclaimed, Error> {
        let envs = entries(&self.root.join("envs"))?
            .into_iter()
            .filter_map(|(name, path)| {
                let env = EnvKey::try_from(name).ok()?;
                Some(ReclaimEnvEntry {
                    age: age(&path, now).unwrap_or_default(),
                    env,
                    path,
                })
            })
            .collect();
        let trees = entries(&self.root.join("trees"))?
            .into_iter()
            .map(|(key, path)| ReclaimTreeEntry {
                age: age(&path, now),
                key,
                path,
            })
            .collect();
        let staging = staging_entries(&self.tmp())?
            .into_iter()
            .map(|path| ReclaimStagingEntry {
                age: age(&path, now),
                path,
            })
            .collect();

        let plan = plan_reclaim(&live.0, envs, trees, staging, |env| self.sealed_trees(env))?;

        let mut reclaimed = Reclaimed::default();
        for path in plan.remove_envs {
            if remove(&path) {
                reclaimed.envs += 1;
            }
        }
        for path in plan.remove_trees {
            if remove(&path) {
                reclaimed.trees += 1;
            }
        }
        for path in plan.remove_staging {
            if remove(&path) {
                reclaimed.staging += 1;
            }
        }
        Ok(reclaimed)
    }
}

/// The real, key-named directories in `dir`, sorted by name.
fn entries(dir: &Path) -> Result<Vec<(String, PathBuf)>, Error> {
    let mut found = Vec::new();
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
        Err(e) => {
            return Err(crate::Error::Io {
                operation: "entries",
                source: e,
            });
        }
    };
    for entry in read {
        let entry = entry.map_err(|source| crate::Error::Io {
            operation: "entries",
            source,
        })?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !matches!(name.len(), 32 | 64)
            || !name
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !entry
                .file_type()
                .map_err(|source| crate::Error::Io {
                    operation: "entries",
                    source,
                })?
                .is_dir()
        {
            continue;
        }
        found.push((name, entry.path()));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

/// Every entry in `dir`, sorted. A missing directory is empty.
fn staging_entries(dir: &Path) -> Result<Vec<PathBuf>, Error> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(crate::Error::Io {
                operation: "staging_entries",
                source: e,
            });
        }
    };
    let mut found = read
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, io::Error>>()
        .map_err(|source| crate::Error::Io {
            operation: "staging_entries",
            source,
        })?;
    found.sort();
    Ok(found)
}

fn age(path: &Path, now: SystemTime) -> Option<Duration> {
    now.duration_since(fs::symlink_metadata(path).ok()?.modified().ok()?)
        .ok()
}

/// Best effort: whatever is still held open is retried by the next round.
fn remove(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path).is_ok(),
        Ok(_) => fs::remove_file(path).is_ok(),
        Err(_) => false,
    }
}
