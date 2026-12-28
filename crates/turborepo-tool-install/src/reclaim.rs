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
const MIN_AGE: Duration = Duration::from_secs(60 * 60);
/// Replaced generations kept, newest first, so a revert reuses them whole.
const GENERATIONS_KEPT: usize = 1;
/// Staging younger than this may belong to a setup still running.
const STAGING_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

impl UserStore {
    /// Removes environments no record names, keeping the newest replaced
    /// generation whole, and keeps every tree a surviving environment names.
    /// An environment that cannot be read stops the round before the first
    /// removal, so it never acts on a partial view.
    pub fn reclaim(&self, live: &Live, now: SystemTime) -> Result<Reclaimed, Error> {
        let mut unreferenced = Vec::new();
        for (name, path) in entries(&self.root.join("envs"))? {
            let Ok(env) = EnvKey::try_from(name) else {
                continue;
            };
            if live.0.contains(&env) {
                continue;
            }
            // An environment whose age cannot be read survives this round.
            unreferenced.push((age(&path, now).unwrap_or_default(), env, path));
        }
        // Newest first, so the generation replaced last survives one upgrade.
        unreferenced.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));
        let doomed = |index: usize, age: Duration| index >= GENERATIONS_KEPT && age >= MIN_AGE;

        let mut keep = BTreeSet::new();
        for env in &live.0 {
            if let Some(trees) = self.sealed_trees(env)? {
                keep.extend(trees);
            }
        }
        for (index, (age, env, _)) in unreferenced.iter().enumerate() {
            if doomed(index, *age) {
                continue;
            }
            if let Some(trees) = self.sealed_trees(env)? {
                keep.extend(trees);
            }
        }

        let mut reclaimed = Reclaimed::default();
        for (index, (age, _, path)) in unreferenced.iter().enumerate() {
            if doomed(index, *age) && remove(path) {
                reclaimed.envs += 1;
            }
        }
        for (name, path) in entries(&self.root.join("trees"))? {
            if keep.contains(&name) || !old_enough(&path, now, MIN_AGE) {
                continue;
            }
            if remove(&path) {
                reclaimed.trees += 1;
            }
        }
        for path in staging_entries(&self.tmp())? {
            if old_enough(&path, now, STAGING_MIN_AGE) && remove(&path) {
                reclaimed.staging += 1;
            }
        }
        Ok(reclaimed)
    }
}

fn old_enough(path: &Path, now: SystemTime, min_age: Duration) -> bool {
    age(path, now).is_some_and(|age| age >= min_age)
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
