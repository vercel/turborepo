//! `package-lock.json` / `npm-shrinkwrap.json`, lockfileVersion 2 and 3 (the
//! `packages` map).
//!
//! Package ids are install paths (`node_modules/a/node_modules/b`).
//! Dependencies are resolved the way Node does: walk up the directory tree
//! looking for `<dir>/node_modules/<name>`. Workspaces appear as `link: true`
//! entries pointing at path keys outside `node_modules`; those path keys (and
//! the root `""`) become importers.

use serde::Deserialize;

use crate::{
    Error, Result,
    json::{MapVec, OneOrMany, Str},
    model::{
        DepEdge, DepKind, Importer, LockedPackage, Lockfile, LockfileFormat, LockfileMeta,
        PackageFlags, Platform, Target, normalize_importer_path,
    },
    util::{self, FxHashMap},
};

#[derive(Deserialize)]
struct Root<'a> {
    #[serde(rename = "lockfileVersion")]
    lockfile_version: u32,
    #[serde(borrow, default)]
    packages: Option<MapVec<Str<'a>, Entry<'a>>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Entry<'a> {
    #[serde(borrow)]
    name: Option<Str<'a>>,
    #[serde(borrow)]
    version: Option<Str<'a>>,
    #[serde(borrow)]
    resolved: Option<Str<'a>>,
    #[serde(borrow)]
    integrity: Option<Str<'a>>,
    link: bool,
    dev: bool,
    optional: bool,
    #[serde(rename = "devOptional")]
    dev_optional: bool,
    peer: bool,
    #[serde(rename = "inBundle")]
    in_bundle: bool,
    #[serde(borrow)]
    dependencies: MapVec<Str<'a>, Str<'a>>,
    #[serde(borrow, rename = "optionalDependencies")]
    optional_dependencies: MapVec<Str<'a>, Str<'a>>,
    #[serde(borrow, rename = "peerDependencies")]
    peer_dependencies: MapVec<Str<'a>, Str<'a>>,
    #[serde(borrow, rename = "devDependencies")]
    dev_dependencies: MapVec<Str<'a>, Str<'a>>,
    #[serde(borrow)]
    os: OneOrMany<'a>,
    #[serde(borrow)]
    cpu: OneOrMany<'a>,
    #[serde(borrow)]
    libc: OneOrMany<'a>,
}

fn is_importer_key(key: &str) -> bool {
    !(key.starts_with("node_modules/") || key.contains("/node_modules/"))
}

/// Parent-directory index for npm's walk-up resolution. Directory ids replace
/// rebuilt `dir/node_modules/name` strings.
struct Ancestors<'a> {
    parent: Vec<u32>,
    /// `(parent dir id, component)` → child dir id.
    comp: FxHashMap<(u32, &'a str), u32>,
    /// `(directory that contains the package folder, folder name)` → entry.
    child: FxHashMap<(u32, &'a str), usize>,
    /// Full key path as a directory id, for each entry.
    key_dir: FxHashMap<&'a str, u32>,
}

impl<'a> Ancestors<'a> {
    fn build(keys: impl Iterator<Item = &'a str>) -> Result<Self> {
        let mut ax = Self {
            parent: vec![0],
            comp: FxHashMap::default(),
            child: FxHashMap::default(),
            key_dir: FxHashMap::default(),
        };
        for (i, key) in keys.enumerate() {
            let depth = key.bytes().filter(|b| *b == b'/').count() + usize::from(!key.is_empty());
            if depth > util::MAX_INSTALL_DEPTH {
                return Err(Error::Syntax {
                    format: LockfileFormat::Npm,
                    line: 1,
                    message: "install path exceeds depth limit".into(),
                });
            }
            let key_dir = ax.intern(key)?;
            ax.key_dir.insert(key, key_dir);
            if let Some((dir, name)) = split_pkg(key) {
                let dir_id = ax.intern(dir)?;
                if ax.child.insert((dir_id, name), i).is_some() {
                    return Err(Error::Syntax {
                        format: LockfileFormat::Npm,
                        line: 1,
                        message: format!("duplicate package key {key}"),
                    });
                }
            }
        }
        Ok(ax)
    }

    fn intern(&mut self, dir: &'a str) -> Result<u32> {
        if dir.is_empty() {
            return Ok(0);
        }
        let mut id = 0u32;
        let mut depth = 0usize;
        for comp in dir.split('/') {
            if comp.is_empty() {
                continue;
            }
            depth += 1;
            if depth > util::MAX_INSTALL_DEPTH {
                return Err(Error::Syntax {
                    format: LockfileFormat::Npm,
                    line: 1,
                    message: "install path exceeds depth limit".into(),
                });
            }
            if let Some(&child) = self.comp.get(&(id, comp)) {
                id = child;
            } else {
                let child = self.parent.len() as u32;
                self.parent.push(id);
                self.comp.insert((id, comp), child);
                id = child;
            }
        }
        Ok(id)
    }

    fn lookup(&self, from: &str, name: &str, steps: &mut usize) -> Result<Option<usize>> {
        let mut dir = self.key_dir.get(from).copied().unwrap_or(0);
        loop {
            *steps += 1;
            if *steps > util::MAX_RESOLVE_STEPS {
                return Err(Error::Syntax {
                    format: LockfileFormat::Npm,
                    line: 1,
                    message: "dependency resolution exceeded work budget".into(),
                });
            }
            if let Some(&nm) = self.comp.get(&(dir, "node_modules"))
                && let Some(&i) = self.child.get(&(nm, name))
            {
                return Ok(Some(i));
            }
            if dir == 0 {
                return Ok(None);
            }
            dir = self.parent[dir as usize];
        }
    }
}

/// `(directory containing the package folder, folder name)` of a `node_modules`
/// key. Scoped names stay one folder (`@scope/name`). The directory includes
/// the `node_modules` segment (`node_modules/a` → `("node_modules", "a")`).
fn split_pkg(key: &str) -> Option<(&str, &str)> {
    let i = key.rfind("node_modules/")?;
    let name = &key[i + "node_modules/".len()..];
    if name.is_empty() {
        return None;
    }
    Some((&key[..i + "node_modules".len()], name))
}

/// Parses a `package-lock.json`.
pub fn parse(src: &str) -> Result<Lockfile> {
    let root: Root<'_> = serde_json::from_str(src).map_err(|e| Error::Json {
        format: LockfileFormat::Npm,
        source: e,
    })?;
    let version = root.lockfile_version.to_string();
    let Some(entries) = root.packages.filter(|_| root.lockfile_version >= 2) else {
        return Err(Error::UnsupportedVersion {
            format: LockfileFormat::Npm,
            version,
        });
    };
    if let Some(k) = entries.duplicate_key() {
        return Err(Error::Syntax {
            format: LockfileFormat::Npm,
            line: 1,
            message: format!("duplicate package key {k}"),
        });
    }
    let entries = entries.0;
    let ancestors = Ancestors::build(entries.iter().map(|(k, _)| &**k))?;
    let mut steps = 0usize;

    // Resolve `name` from the package at `from` by walking parent directories.
    // Lookups are (directory id, name), not a rebuilt prefix hashed at every level.
    let resolve = |from: &str, name: &str, steps: &mut usize| -> Result<Option<usize>> {
        ancestors.lookup(from, name, steps)
    };
    let target_of = |i: usize| -> Target {
        let (key, e) = &entries[i];
        if e.link {
            let path = e.resolved.as_deref().unwrap_or("");
            Target::Importer(normalize_importer_path(path))
        } else if is_importer_key(key) {
            Target::Importer(normalize_importer_path(key))
        } else {
            Target::Package(key.to_string())
        }
    };

    let mut packages = Vec::new();
    let mut importers = Vec::new();
    for (key, e) in &entries {
        if e.link {
            continue;
        }
        let importer = is_importer_key(key);
        let mut edges = Vec::new();
        let sections = [
            (DepKind::Prod, &e.dependencies),
            (DepKind::Optional, &e.optional_dependencies),
            (DepKind::Peer, &e.peer_dependencies),
            (DepKind::Dev, &e.dev_dependencies),
        ];
        for (kind, deps) in sections {
            if kind == DepKind::Dev && !importer {
                continue;
            }
            for (name, range) in &deps.0 {
                let target = match resolve(key, name, &mut steps)? {
                    Some(i) => target_of(i),
                    None => Target::Unresolved(range.to_string()),
                };
                edges.push(DepEdge {
                    name: name.to_string(),
                    kind,
                    target,
                    specifier: Some(range.to_string()),
                });
            }
        }
        if importer {
            importers.push(Importer {
                path: normalize_importer_path(key),
                name: e.name.as_deref().map(str::to_string),
                dependencies: edges,
            });
            continue;
        }
        let folder_name = key.rsplit_once("node_modules/").map_or(&**key, |(_, n)| n);
        let name = e.name.as_deref().unwrap_or(folder_name);
        let mut pkg = LockedPackage::new(key.to_string(), name, e.version.as_deref().unwrap_or(""));
        pkg.integrity = e.integrity.as_deref().map(str::to_string);
        pkg.resolution = e.resolved.as_deref().map(str::to_string);
        pkg.dependencies = edges;
        if e.dev {
            pkg.flags |= PackageFlags::DEV;
        }
        if e.optional {
            pkg.flags |= PackageFlags::OPTIONAL;
        }
        if e.dev_optional {
            pkg.flags |= PackageFlags::DEV | PackageFlags::OPTIONAL;
        }
        if e.peer {
            pkg.flags |= PackageFlags::PEER;
        }
        if e.in_bundle {
            pkg.flags |= PackageFlags::BUNDLED;
        }
        pkg.platform = Platform {
            os: e.os.to_vec(),
            cpu: e.cpu.to_vec(),
            libc: e.libc.to_vec(),
        };
        packages.push(pkg);
    }
    let edges = packages.iter().map(|p| p.dependencies.len()).sum::<usize>()
        + importers
            .iter()
            .map(|i| i.dependencies.len())
            .sum::<usize>();
    if !util::within_parse_budget(packages.len() + importers.len(), edges) {
        return Err(Error::Syntax {
            format: LockfileFormat::Npm,
            line: 1,
            message: "lockfile exceeds work budget".into(),
        });
    }
    Ok(Lockfile::from_parts(
        LockfileFormat::Npm,
        version,
        packages,
        importers,
        LockfileMeta::default(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_install_resolves_nearest_then_root() {
        let src = r#"{"lockfileVersion":3,"packages":{
          "":{"name":"root","dependencies":{"b":"1"}},
          "node_modules/a":{"version":"1.0.0","dependencies":{"b":"1"}},
          "node_modules/a/node_modules/b":{"version":"2.0.0"},
          "node_modules/b":{"version":"1.0.0"}
        }}"#;
        let lock = parse(src).unwrap();
        match lock.resolve(".", "b") {
            Some(crate::Resolved::Package(p)) => assert_eq!(p.version, "1.0.0"),
            other => panic!("{other:?}"),
        }
        match lock.resolve_from_package("node_modules/a", "b") {
            Some(crate::Resolved::Package(p)) => assert_eq!(p.version, "2.0.0"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn duplicate_package_key_is_rejected() {
        let src = r#"{"lockfileVersion":3,"packages":{
          "node_modules/a":{"version":"1.0.0"},
          "node_modules/a":{"version":"2.0.0"}
        }}"#;
        assert!(parse(src).is_err());
    }
}
