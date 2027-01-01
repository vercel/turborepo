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
pub(crate) struct EnvReclaimPlan<P = PathBuf> {
    pub(crate) keep_trees: BTreeSet<String>,
    pub(crate) remove_envs: Vec<P>,
}

pub(crate) fn plan_env_reclaim<P>(
    live: &BTreeSet<EnvKey>,
    envs: Vec<ReclaimEnvEntry<P>>,
    mut sealed_trees: impl FnMut(&EnvKey) -> Result<Option<BTreeSet<String>>, Error>,
) -> Result<EnvReclaimPlan<P>, Error> {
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

    let mut keep_trees = BTreeSet::new();
    for env in live {
        if let Some(trees) = sealed_trees(env)? {
            keep_trees.extend(trees);
        }
    }
    for (index, entry) in unreferenced.iter().enumerate() {
        if doomed(index, entry.age) {
            continue;
        }
        if let Some(trees) = sealed_trees(&entry.env)? {
            keep_trees.extend(trees);
        }
    }

    let remove_envs = unreferenced
        .into_iter()
        .enumerate()
        .filter(|(index, entry)| doomed(*index, entry.age))
        .map(|(_, entry)| entry.path)
        .collect();
    Ok(EnvReclaimPlan {
        keep_trees,
        remove_envs,
    })
}

pub(crate) fn select_trees_to_reclaim<P>(
    keep_trees: &BTreeSet<String>,
    trees: Vec<ReclaimTreeEntry<P>>,
) -> Vec<P> {
    trees
        .into_iter()
        .filter(|entry| {
            !keep_trees.contains(&entry.key) && entry.age.is_some_and(|age| age >= MIN_AGE)
        })
        .map(|entry| entry.path)
        .collect()
}

pub(crate) fn select_staging_to_reclaim<P>(staging: Vec<ReclaimStagingEntry<P>>) -> Vec<P> {
    staging
        .into_iter()
        .filter(|entry| entry.age.is_some_and(|age| age >= STAGING_MIN_AGE))
        .map(|entry| entry.path)
        .collect()
}

pub(crate) trait ReclaimOps {
    type EnvPath;
    type TreePath;
    type StagingPath;

    fn list_envs(&mut self) -> Result<Vec<ReclaimEnvEntry<Self::EnvPath>>, Error>;
    fn sealed_trees(&mut self, env: &EnvKey) -> Result<Option<BTreeSet<String>>, Error>;
    fn remove_env(&mut self, path: &Self::EnvPath) -> bool;

    fn list_trees(&mut self) -> Result<Vec<ReclaimTreeEntry<Self::TreePath>>, Error>;
    fn remove_tree(&mut self, path: &Self::TreePath) -> bool;

    fn list_staging(&mut self) -> Result<Vec<ReclaimStagingEntry<Self::StagingPath>>, Error>;
    fn remove_staging(&mut self, path: &Self::StagingPath) -> bool;
}

pub(crate) fn reclaim_with<O: ReclaimOps>(
    live: &BTreeSet<EnvKey>,
    ops: &mut O,
) -> Result<Reclaimed, Error> {
    let envs = ops.list_envs()?;
    let env_plan = plan_env_reclaim(live, envs, |env| ops.sealed_trees(env))?;

    let mut reclaimed = Reclaimed::default();
    for path in &env_plan.remove_envs {
        if ops.remove_env(path) {
            reclaimed.envs += 1;
        }
    }
    let trees = ops.list_trees()?;
    for path in select_trees_to_reclaim(&env_plan.keep_trees, trees) {
        if ops.remove_tree(&path) {
            reclaimed.trees += 1;
        }
    }
    let staging = ops.list_staging()?;
    for path in select_staging_to_reclaim(staging) {
        if ops.remove_staging(&path) {
            reclaimed.staging += 1;
        }
    }
    Ok(reclaimed)
}

struct FsReclaimOps<'a> {
    store: &'a UserStore,
    now: SystemTime,
}

impl ReclaimOps for FsReclaimOps<'_> {
    type EnvPath = PathBuf;
    type TreePath = PathBuf;
    type StagingPath = PathBuf;

    fn list_envs(&mut self) -> Result<Vec<ReclaimEnvEntry<PathBuf>>, Error> {
        Ok(entries(&self.store.root.join("envs"))?
            .into_iter()
            .filter_map(|(name, path)| {
                let env = EnvKey::try_from(name).ok()?;
                Some(ReclaimEnvEntry {
                    age: age(&path, self.now).unwrap_or_default(),
                    env,
                    path,
                })
            })
            .collect())
    }

    fn sealed_trees(&mut self, env: &EnvKey) -> Result<Option<BTreeSet<String>>, Error> {
        self.store.sealed_trees(env)
    }

    fn remove_env(&mut self, path: &PathBuf) -> bool {
        remove(path)
    }

    fn list_trees(&mut self) -> Result<Vec<ReclaimTreeEntry<PathBuf>>, Error> {
        Ok(entries(&self.store.root.join("trees"))?
            .into_iter()
            .map(|(key, path)| ReclaimTreeEntry {
                age: age(&path, self.now),
                key,
                path,
            })
            .collect())
    }

    fn remove_tree(&mut self, path: &PathBuf) -> bool {
        remove(path)
    }

    fn list_staging(&mut self) -> Result<Vec<ReclaimStagingEntry<PathBuf>>, Error> {
        Ok(staging_entries(&self.store.tmp())?
            .into_iter()
            .map(|path| ReclaimStagingEntry {
                age: age(&path, self.now),
                path,
            })
            .collect())
    }

    fn remove_staging(&mut self, path: &PathBuf) -> bool {
        remove(path)
    }
}

impl UserStore {
    /// Removes environments no record names, keeping the newest replaced
    /// generation whole, and keeps every tree a surviving environment names.
    /// An environment that cannot be read stops the round before the first
    /// removal, so it never acts on a partial view.
    pub fn reclaim(&self, live: &Live, now: SystemTime) -> Result<Reclaimed, Error> {
        let mut ops = FsReclaimOps { store: self, now };
        reclaim_with(&live.0, &mut ops)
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
