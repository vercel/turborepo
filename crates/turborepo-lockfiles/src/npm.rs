use std::{any::Any, collections::HashMap, sync::OnceLock};

use semver::Version;
use serde::{
    Deserialize, Serialize,
    de::{self, Deserializer, IgnoredAny, MapAccess, Visitor},
    ser::{SerializeMap, Serializer},
};
use serde_json::Value;
use turbopath::RelativeUnixPathBuf;

use super::{Error, Lockfile, Package};

type Map<K, V> = std::collections::BTreeMap<K, V>;

const MAX_INSTALL_DEPTH: usize = 256;
const MAX_RESOLVE_STEPS: usize = 2_000_000;

fn install_depth(key: &str) -> usize {
    key.bytes().filter(|b| *b == b'/').count() + usize::from(!key.is_empty())
}

fn charge_step(steps: &mut usize) -> Result<(), Error> {
    *steps += 1;
    if *steps > MAX_RESOLVE_STEPS {
        return Err(Error::NpmResolveBudget);
    }
    Ok(())
}

fn package_key_parts(key: &str) -> Option<(&str, &str)> {
    let prefix = match key.rfind("/node_modules/") {
        Some(index) => index + 1,
        None if key.starts_with("node_modules/") => 0,
        None => return None,
    };
    let name = &key[prefix + "node_modules/".len()..];
    if name.is_empty() {
        return None;
    }
    Some((&key[..prefix + "node_modules".len()], name))
}

const MAX_TRIE_NODES: usize = 1_000_000;

#[derive(Debug)]
struct Ancestors {
    parent: Vec<u32>,
    edge_is_node_modules: Vec<bool>,
    children: HashMap<(u32, String), u32>,
    packages: HashMap<(u32, String), String>,
    too_large: bool,
}

impl Default for Ancestors {
    fn default() -> Self {
        Self {
            parent: vec![0],
            edge_is_node_modules: vec![false],
            children: HashMap::new(),
            packages: HashMap::new(),
            too_large: false,
        }
    }
}

impl Ancestors {
    fn build(packages: &HashMap<String, NpmPackage>) -> Self {
        let mut index = Self::default();
        for key in packages.keys() {
            if index.intern(key).is_none() {
                break;
            }
            if let Some((dir, name)) = package_key_parts(key) {
                let Some(dir_id) = index.intern(dir) else {
                    break;
                };
                if index.packages.len() >= MAX_TRIE_NODES {
                    index.too_large = true;
                    break;
                }
                index
                    .packages
                    .insert((dir_id, name.to_string()), key.clone());
            }
        }
        index
    }

    fn intern(&mut self, path: &str) -> Option<u32> {
        let mut dir = 0;
        for component in path.split('/') {
            if component.is_empty() {
                continue;
            }
            let key = (dir, component.to_string());
            if let Some(&child) = self.children.get(&key) {
                dir = child;
                continue;
            }
            if self.parent.len() >= MAX_TRIE_NODES {
                self.too_large = true;
                return None;
            }
            let child = self.parent.len() as u32;
            self.parent.push(dir);
            self.edge_is_node_modules.push(component == "node_modules");
            self.children.entry(key).or_insert(child);
            dir = child;
        }
        Some(dir)
    }

    fn dir_id(&self, path: &str) -> u32 {
        let mut dir = 0;
        for component in path.split('/') {
            if component.is_empty() {
                continue;
            }
            let Some(&child) = self.children.get(&(dir, component.to_string())) else {
                return 0;
            };
            dir = child;
        }
        dir
    }

    fn package_key(&self, dir: u32, name: &str) -> Option<&str> {
        let nm_dir = *self.children.get(&(dir, "node_modules".to_string()))?;
        self.packages
            .get(&(nm_dir, name.to_string()))
            .map(String::as_str)
    }

    fn lookup_every_ancestor<'a>(
        &'a self,
        from: &str,
        name: &str,
        steps: &mut usize,
    ) -> Result<Option<&'a str>, Error> {
        if self.too_large {
            return Err(Error::NpmResolveBudget);
        }
        let mut dir = self.dir_id(from);
        loop {
            charge_step(steps)?;
            if let Some(key) = self.package_key(dir, name) {
                return Ok(Some(key));
            }
            if dir == 0 {
                return Ok(None);
            }
            dir = self.parent[dir as usize];
        }
    }
}

#[derive(Debug, Default)]
pub struct NpmLockfile {
    lockfile_version: i32,
    packages: HashMap<String, NpmPackage>,
    index: OnceLock<Ancestors>,
    has_legacy_dependencies: bool,
    other: Map<String, Value>,
}

impl<'de> Deserialize<'de> for NpmLockfile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NpmLockfileVisitor;

        impl<'de> Visitor<'de> for NpmLockfileVisitor {
            type Value = NpmLockfile;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("struct NpmLockfile")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut lockfile_version = None;
                let mut packages = None;
                let mut has_legacy_dependencies = None;
                let mut other = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "lockfileVersion" => {
                            if lockfile_version.is_some() {
                                return Err(de::Error::duplicate_field("lockfileVersion"));
                            }
                            lockfile_version = Some(map.next_value::<i32>()?);
                        }
                        "packages" => {
                            if packages.is_some() {
                                return Err(de::Error::duplicate_field("packages"));
                            }
                            packages = Some(map.next_value::<HashMap<String, NpmPackage>>()?);
                        }
                        "dependencies" => {
                            if has_legacy_dependencies.is_some() {
                                return Err(de::Error::duplicate_field("dependencies"));
                            }
                            has_legacy_dependencies =
                                Some(map.next_value::<LegacyDependencies>()?.0);
                        }
                        _ => {
                            other.insert(key, map.next_value::<Value>()?);
                        }
                    }
                }

                Ok(NpmLockfile {
                    lockfile_version: lockfile_version
                        .ok_or_else(|| de::Error::missing_field("lockfileVersion"))?,
                    packages: packages.unwrap_or_default(),
                    index: OnceLock::new(),
                    has_legacy_dependencies: has_legacy_dependencies.unwrap_or(false),
                    other,
                })
            }
        }

        deserializer.deserialize_map(NpmLockfileVisitor)
    }
}

struct LegacyDependencies(bool);

impl<'de> Deserialize<'de> for LegacyDependencies {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_legacy_dependencies(deserializer).map(Self)
    }
}

fn deserialize_legacy_dependencies<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    struct LegacyDependenciesVisitor;

    impl<'de> Visitor<'de> for LegacyDependenciesVisitor {
        type Value = bool;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut has_entries = false;
            while map.next_key::<IgnoredAny>()?.is_some() {
                map.next_value::<IgnoredAny>()?;
                has_entries = true;
            }
            Ok(has_entries)
        }
    }

    deserializer.deserialize_map(LegacyDependenciesVisitor)
}

impl Serialize for NpmLockfile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sorted_packages: Vec<_> = self.packages.iter().collect();
        sorted_packages.sort_unstable_by_key(|(a, _)| *a);

        let field_count = 2 + self.other.len();
        let mut map = serializer.serialize_map(Some(field_count))?;
        map.serialize_entry("lockfileVersion", &self.lockfile_version)?;

        map.serialize_entry("packages", &SortedPackages(&sorted_packages))?;

        for (k, v) in &self.other {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

struct SortedPackages<'a>(&'a [(&'a String, &'a NpmPackage)]);

impl Serialize for SortedPackages<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

#[derive(Debug, Clone)]
struct NpmPackage {
    version: Option<String>,
    resolved: Option<String>,
    integrity: Option<String>,
    name: Option<String>,
    license: Option<Value>,
    dev: bool,
    optional: bool,
    peer: bool,
    link: bool,
    has_install_script: bool,
    deprecated: Option<String>,
    bin: Option<Value>,
    engines: Option<Value>,
    os: Option<Value>,
    cpu: Option<Value>,
    funding: Option<Value>,
    workspaces: Option<Value>,
    dependencies: Map<String, String>,
    dev_dependencies: Map<String, String>,
    peer_dependencies: Map<String, String>,
    optional_dependencies: Map<String, String>,
    peer_dependencies_meta: Option<Value>,
    other: Map<String, Value>,
}

impl Serialize for NpmPackage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut len = self.other.len();
        len += self.version.is_some() as usize
            + self.resolved.is_some() as usize
            + self.integrity.is_some() as usize
            + self.name.is_some() as usize
            + self.license.is_some() as usize
            + self.dev as usize
            + self.optional as usize
            + self.peer as usize
            + self.link as usize
            + self.has_install_script as usize
            + self.deprecated.is_some() as usize
            + self.bin.is_some() as usize
            + self.engines.is_some() as usize
            + self.os.is_some() as usize
            + self.cpu.is_some() as usize
            + self.funding.is_some() as usize
            + self.workspaces.is_some() as usize
            + !self.dependencies.is_empty() as usize
            + !self.dev_dependencies.is_empty() as usize
            + !self.peer_dependencies.is_empty() as usize
            + !self.optional_dependencies.is_empty() as usize
            + self.peer_dependencies_meta.is_some() as usize;

        let mut map = serializer.serialize_map(Some(len))?;
        if let Some(value) = &self.version {
            map.serialize_entry("version", value)?;
        }
        if let Some(value) = &self.resolved {
            map.serialize_entry("resolved", value)?;
        }
        if let Some(value) = &self.integrity {
            map.serialize_entry("integrity", value)?;
        }
        if let Some(value) = &self.name {
            map.serialize_entry("name", value)?;
        }
        if let Some(value) = &self.license {
            map.serialize_entry("license", value)?;
        }
        if self.dev {
            map.serialize_entry("dev", &true)?;
        }
        if self.optional {
            map.serialize_entry("optional", &true)?;
        }
        if self.peer {
            map.serialize_entry("peer", &true)?;
        }
        if self.link {
            map.serialize_entry("link", &true)?;
        }
        if self.has_install_script {
            map.serialize_entry("hasInstallScript", &true)?;
        }
        if let Some(value) = &self.deprecated {
            map.serialize_entry("deprecated", value)?;
        }
        if let Some(value) = &self.bin {
            map.serialize_entry("bin", value)?;
        }
        if let Some(value) = &self.engines {
            map.serialize_entry("engines", value)?;
        }
        if let Some(value) = &self.os {
            map.serialize_entry("os", value)?;
        }
        if let Some(value) = &self.cpu {
            map.serialize_entry("cpu", value)?;
        }
        if let Some(value) = &self.funding {
            map.serialize_entry("funding", value)?;
        }
        if let Some(value) = &self.workspaces {
            map.serialize_entry("workspaces", value)?;
        }
        if !self.dependencies.is_empty() {
            map.serialize_entry("dependencies", &self.dependencies)?;
        }
        if !self.dev_dependencies.is_empty() {
            map.serialize_entry("devDependencies", &self.dev_dependencies)?;
        }
        if !self.peer_dependencies.is_empty() {
            map.serialize_entry("peerDependencies", &self.peer_dependencies)?;
        }
        if !self.optional_dependencies.is_empty() {
            map.serialize_entry("optionalDependencies", &self.optional_dependencies)?;
        }
        if let Some(value) = &self.peer_dependencies_meta {
            map.serialize_entry("peerDependenciesMeta", value)?;
        }
        for (key, value) in &self.other {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for NpmPackage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NpmPackageVisitor;

        impl<'de> Visitor<'de> for NpmPackageVisitor {
            type Value = NpmPackage;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("struct NpmPackage")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut version = None;
                let mut resolved = None;
                let mut integrity = None;
                let mut name = None;
                let mut license = None;
                let mut dev = None;
                let mut optional = None;
                let mut peer = None;
                let mut link = None;
                let mut has_install_script = None;
                let mut deprecated = None;
                let mut bin = None;
                let mut engines = None;
                let mut os = None;
                let mut cpu = None;
                let mut funding = None;
                let mut workspaces = None;
                let mut dependencies = None;
                let mut dev_dependencies = None;
                let mut peer_dependencies = None;
                let mut optional_dependencies = None;
                let mut peer_dependencies_meta = None;
                let mut other = Map::new();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "version" => {
                            if version.is_some() {
                                return Err(de::Error::duplicate_field("version"));
                            }
                            version = Some(map.next_value::<Option<String>>()?);
                        }
                        "resolved" => {
                            if resolved.is_some() {
                                return Err(de::Error::duplicate_field("resolved"));
                            }
                            resolved = Some(map.next_value::<Option<String>>()?);
                        }
                        "integrity" => {
                            if integrity.is_some() {
                                return Err(de::Error::duplicate_field("integrity"));
                            }
                            integrity = Some(map.next_value::<Option<String>>()?);
                        }
                        "name" => {
                            if name.is_some() {
                                return Err(de::Error::duplicate_field("name"));
                            }
                            name = Some(map.next_value::<Option<String>>()?);
                        }
                        "license" => {
                            if license.is_some() {
                                return Err(de::Error::duplicate_field("license"));
                            }
                            license = Some(map.next_value::<Option<Value>>()?);
                        }
                        "dev" => {
                            if dev.is_some() {
                                return Err(de::Error::duplicate_field("dev"));
                            }
                            dev = Some(map.next_value::<bool>()?);
                        }
                        "optional" => {
                            if optional.is_some() {
                                return Err(de::Error::duplicate_field("optional"));
                            }
                            optional = Some(map.next_value::<bool>()?);
                        }
                        "peer" => {
                            if peer.is_some() {
                                return Err(de::Error::duplicate_field("peer"));
                            }
                            peer = Some(map.next_value::<bool>()?);
                        }
                        "link" => {
                            if link.is_some() {
                                return Err(de::Error::duplicate_field("link"));
                            }
                            link = Some(map.next_value::<bool>()?);
                        }
                        "hasInstallScript" => {
                            if has_install_script.is_some() {
                                return Err(de::Error::duplicate_field("hasInstallScript"));
                            }
                            has_install_script = Some(map.next_value::<bool>()?);
                        }
                        "deprecated" => {
                            if deprecated.is_some() {
                                return Err(de::Error::duplicate_field("deprecated"));
                            }
                            deprecated = Some(map.next_value::<Option<String>>()?);
                        }
                        "bin" => {
                            if bin.is_some() {
                                return Err(de::Error::duplicate_field("bin"));
                            }
                            bin = Some(map.next_value::<Option<Value>>()?);
                        }
                        "engines" => {
                            if engines.is_some() {
                                return Err(de::Error::duplicate_field("engines"));
                            }
                            engines = Some(map.next_value::<Option<Value>>()?);
                        }
                        "os" => {
                            if os.is_some() {
                                return Err(de::Error::duplicate_field("os"));
                            }
                            os = Some(map.next_value::<Option<Value>>()?);
                        }
                        "cpu" => {
                            if cpu.is_some() {
                                return Err(de::Error::duplicate_field("cpu"));
                            }
                            cpu = Some(map.next_value::<Option<Value>>()?);
                        }
                        "funding" => {
                            if funding.is_some() {
                                return Err(de::Error::duplicate_field("funding"));
                            }
                            funding = Some(map.next_value::<Option<Value>>()?);
                        }
                        "workspaces" => {
                            if workspaces.is_some() {
                                return Err(de::Error::duplicate_field("workspaces"));
                            }
                            workspaces = Some(map.next_value::<Option<Value>>()?);
                        }
                        "dependencies" => {
                            if dependencies.is_some() {
                                return Err(de::Error::duplicate_field("dependencies"));
                            }
                            dependencies = Some(map.next_value::<Map<String, String>>()?);
                        }
                        "devDependencies" => {
                            if dev_dependencies.is_some() {
                                return Err(de::Error::duplicate_field("devDependencies"));
                            }
                            dev_dependencies = Some(map.next_value::<Map<String, String>>()?);
                        }
                        "peerDependencies" => {
                            if peer_dependencies.is_some() {
                                return Err(de::Error::duplicate_field("peerDependencies"));
                            }
                            peer_dependencies = Some(map.next_value::<Map<String, String>>()?);
                        }
                        "optionalDependencies" => {
                            if optional_dependencies.is_some() {
                                return Err(de::Error::duplicate_field("optionalDependencies"));
                            }
                            optional_dependencies = Some(map.next_value::<Map<String, String>>()?);
                        }
                        "peerDependenciesMeta" => {
                            if peer_dependencies_meta.is_some() {
                                return Err(de::Error::duplicate_field("peerDependenciesMeta"));
                            }
                            peer_dependencies_meta = Some(map.next_value::<Option<Value>>()?);
                        }
                        _ => {
                            other.insert(key, map.next_value::<Value>()?);
                        }
                    }
                }

                Ok(NpmPackage {
                    version: version.unwrap_or(None),
                    resolved: resolved.unwrap_or(None),
                    integrity: integrity.unwrap_or(None),
                    name: name.unwrap_or(None),
                    license: license.unwrap_or(None),
                    dev: dev.unwrap_or(false),
                    optional: optional.unwrap_or(false),
                    peer: peer.unwrap_or(false),
                    link: link.unwrap_or(false),
                    has_install_script: has_install_script.unwrap_or(false),
                    deprecated: deprecated.unwrap_or(None),
                    bin: bin.unwrap_or(None),
                    engines: engines.unwrap_or(None),
                    os: os.unwrap_or(None),
                    cpu: cpu.unwrap_or(None),
                    funding: funding.unwrap_or(None),
                    workspaces: workspaces.unwrap_or(None),
                    dependencies: dependencies.unwrap_or_default(),
                    dev_dependencies: dev_dependencies.unwrap_or_default(),
                    peer_dependencies: peer_dependencies.unwrap_or_default(),
                    optional_dependencies: optional_dependencies.unwrap_or_default(),
                    peer_dependencies_meta: peer_dependencies_meta.unwrap_or(None),
                    other,
                })
            }
        }

        deserializer.deserialize_map(NpmPackageVisitor)
    }
}

impl Lockfile for NpmLockfile {
    #[tracing::instrument(skip_all)]
    fn resolve_package(
        &self,
        workspace_path: &str,
        name: &str,
        _version: &str,
    ) -> Result<Option<Package>, Error> {
        if !self.packages.contains_key(workspace_path) {
            return Err(Error::MissingWorkspace(workspace_path.to_string()));
        }

        let lockfile_key = name.contains("node_modules/").then(|| name.to_string());
        let possible_keys = [
            format!("{workspace_path}/node_modules/{name}"),
            format!("node_modules/{name}"),
        ];
        lockfile_key
            .into_iter()
            .chain(possible_keys)
            .filter_map(|key| {
                self.packages.get(&key).map(|pkg| {
                    let version = pkg.version.clone().unwrap_or_default();
                    Ok(Package { key, version })
                })
            })
            .next()
            .transpose()
    }

    #[tracing::instrument(skip_all)]
    fn all_dependencies(
        &self,
        key: &str,
    ) -> Result<Option<std::borrow::Cow<'_, std::collections::BTreeMap<String, String>>>, Error>
    {
        let Some(pkg) = self.packages.get(key) else {
            return Ok(None);
        };

        let mut deps = std::collections::BTreeMap::new();
        let mut steps = 0usize;
        for name in pkg.dep_keys() {
            if let Some((resolved_key, version)) =
                self.find_dep_in_lockfile(key, name, &mut steps)?
            {
                deps.insert(resolved_key, version);
            }
        }
        Ok(Some(std::borrow::Cow::Owned(deps)))
    }

    fn transitive_edge_resolver(&self) -> Option<Box<dyn crate::TransitiveEdgeResolver + '_>> {
        Some(Box::new(NpmEdgeResolver { lockfile: self }))
    }

    fn subgraph(
        &self,
        workspace_packages: &[String],
        packages: &[String],
    ) -> Result<Box<dyn Lockfile>, Error> {
        let mut pruned_packages = HashMap::new();
        for pkg_key in packages {
            let pkg = self.get_package(pkg_key)?;
            pruned_packages.insert(pkg_key.to_string(), pkg.clone());
        }
        if let Some(root) = self.packages.get("") {
            pruned_packages.insert("".into(), root.clone());
        }
        let ws_set: std::collections::HashSet<&str> =
            workspace_packages.iter().map(|s| s.as_str()).collect();
        let mut workspace_links: HashMap<&str, (&String, &NpmPackage)> =
            HashMap::with_capacity(ws_set.len());
        for (key, entry) in &self.packages {
            if let Some(resolved) = entry.resolved.as_deref()
                && ws_set.contains(resolved)
            {
                workspace_links.entry(resolved).or_insert((key, entry));
            }
        }

        for workspace in workspace_packages {
            let pkg = self.get_package(workspace)?;
            pruned_packages.insert(workspace.to_string(), pkg.clone());

            if let Some(&(key, entry)) = workspace_links.get(workspace.as_str()) {
                pruned_packages.insert(key.clone(), entry.clone());
            }
        }

        let requested: std::collections::HashSet<&str> =
            packages.iter().map(|s| s.as_str()).collect();
        Self::rehoist_packages(&mut pruned_packages, &ws_set, &requested, &self.packages);

        Ok(Box::new(Self {
            lockfile_version: self.lockfile_version,
            packages: pruned_packages,
            index: OnceLock::new(),
            has_legacy_dependencies: false,
            other: self.other.clone(),
        }))
    }

    fn encode(&self) -> Result<Vec<u8>, crate::Error> {
        Ok(serde_json::to_vec_pretty(&self)?)
    }

    fn patches(&self) -> Result<Vec<RelativeUnixPathBuf>, Error> {
        // npm 12 records patch paths on the package entries. Reading them from
        // the subgraph naturally excludes patches for packages removed by prune.
        self.packages
            .values()
            .filter_map(|package| package.other.get("patched")?.get("path")?.as_str())
            .map(|path| RelativeUnixPathBuf::new(path).map_err(Error::from))
            .collect()
    }

    fn global_change(&self, other: &dyn Lockfile) -> bool {
        let any_other = other as &dyn Any;
        if let Some(other) = any_other.downcast_ref::<Self>() {
            self.lockfile_version != other.lockfile_version
                || self.other.get("requires") != other.other.get("requires")
        } else {
            true
        }
    }

    fn turbo_version(&self) -> Option<String> {
        let turbo_entry = self.packages.get("node_modules/turbo")?;
        let version = turbo_entry.version.as_ref()?;
        Version::parse(version).ok()?;
        Some(version.clone())
    }

    fn human_name(&self, package: &Package) -> Option<String> {
        let npm_package = self.packages.get(&package.key)?;
        let version = npm_package.version.as_deref()?;
        // Aliased dependencies are stored under the alias path, but npm records
        // the resolved package's actual name in the entry itself.
        let name = npm_package
            .name
            .as_deref()
            .or_else(|| package.key.split("node_modules/").last())?;
        Some(format!("{name}@{version}"))
    }

    fn package_source(&self, package: &Package) -> crate::PackageSource {
        let Some(entry) = self.packages.get(&package.key) else {
            return crate::PackageSource::Registry;
        };
        if entry.link {
            crate::PackageSource::Link
        } else {
            entry
                .resolved
                .as_deref()
                .map(crate::package_source_from_identifier)
                .unwrap_or(crate::PackageSource::Registry)
        }
    }

    fn artifact_identity(&self, package: &Package) -> Option<String> {
        let entry = self.packages.get(&package.key)?;
        let resolved = entry.resolved.as_deref().unwrap_or_default();
        let integrity = entry.integrity.as_deref().unwrap_or_default();
        if resolved.is_empty() && integrity.is_empty() {
            return None;
        }
        Some(format!("{}:{resolved}{integrity}", resolved.len()))
    }

    fn format_version(&self) -> Option<String> {
        Some(self.lockfile_version.to_string())
    }
}

struct NpmEdgeResolver<'a> {
    lockfile: &'a NpmLockfile,
}

impl crate::TransitiveEdgeResolver for NpmEdgeResolver<'_> {
    fn resolve_edge(
        &self,
        name: &str,
        _version: &str,
    ) -> Result<crate::TransitiveEdgeResolution, crate::Error> {
        Ok(match self.lockfile.packages.get(name) {
            Some(pkg) => crate::TransitiveEdgeResolution::Global(Some(Package {
                key: name.to_string(),
                version: pkg.version.clone().unwrap_or_default(),
            })),
            None => crate::TransitiveEdgeResolution::WorkspaceSensitive,
        })
    }
}

impl NpmLockfile {
    pub fn load(content: &[u8]) -> Result<Self, Error> {
        let lockfile: NpmLockfile = serde_json::from_slice(content)?;

        // We don't support lockfiles without 'packages' as older versions
        // required reading through the contents of node_modules in order
        // to resolve dependencies.
        // See https://github.com/npm/cli/blob/9609e9eed87c735f0319ac0af265f4d406cbf800/workspaces/arborist/lib/shrinkwrap.js#L674
        if lockfile.lockfile_version <= 1
            || (lockfile.packages.is_empty() && lockfile.has_legacy_dependencies)
        {
            return Err(Error::UnsupportedNpmVersion);
        }
        for key in lockfile.packages.keys() {
            if install_depth(key) > MAX_INSTALL_DEPTH {
                return Err(Error::NpmInstallDepth);
            }
        }
        Ok(lockfile)
    }

    fn get_package(&self, package: impl AsRef<str>) -> Result<&NpmPackage, Error> {
        let pkg_str = package.as_ref();
        self.packages
            .get(pkg_str)
            .ok_or_else(|| Error::MissingPackage(pkg_str.to_string()))
    }

    fn rehoist_packages(
        pruned: &mut HashMap<String, NpmPackage>,
        workspace_packages: &std::collections::HashSet<&str>,
        requested: &std::collections::HashSet<&str>,
        original_packages: &HashMap<String, NpmPackage>,
    ) {
        let mut candidates: HashMap<String, Vec<String>> = HashMap::new();

        for key in pruned.keys() {
            let Some(idx) = key.find("/node_modules/") else {
                continue;
            };
            let prefix = &key[..idx];
            if prefix.contains("node_modules/") || !workspace_packages.contains(prefix) {
                continue;
            }
            let pkg_name = &key[idx + "/node_modules/".len()..];
            if pkg_name.is_empty() || pkg_name.contains("/node_modules/") {
                continue;
            }
            let hoisted_key = format!("node_modules/{pkg_name}");

            if requested.contains(hoisted_key.as_str()) {
                continue;
            }

            if pruned.get(&hoisted_key).is_some_and(|entry| entry.link) {
                continue;
            }

            if !original_packages.contains_key(&hoisted_key) {
                continue;
            }

            candidates.entry(hoisted_key).or_default().push(key.clone());
        }

        let mut to_rehoist: Vec<(String, String)> = candidates
            .into_iter()
            .filter_map(|(hoisted_key, nested_keys)| {
                if nested_keys.len() == 1 {
                    nested_keys
                        .into_iter()
                        .next()
                        .map(|nested_key| (nested_key, hoisted_key))
                } else {
                    None
                }
            })
            .collect();
        to_rehoist.sort();

        for (nested_key, hoisted_key) in &to_rehoist {
            let old_prefix = format!("{hoisted_key}/");
            let old_sub: Vec<String> = pruned
                .keys()
                .filter(|k| k.starts_with(&old_prefix))
                .cloned()
                .collect();
            for k in old_sub {
                pruned.remove(&k);
            }
            pruned.remove(hoisted_key);

            if let Some(pkg) = pruned.remove(nested_key) {
                pruned.insert(hoisted_key.clone(), pkg);
            }

            let nested_prefix = format!("{nested_key}/");
            let new_prefix = format!("{hoisted_key}/");
            let sub_keys: Vec<String> = pruned
                .keys()
                .filter(|k| k.starts_with(&nested_prefix))
                .cloned()
                .collect();
            for sub_key in sub_keys {
                if let Some(pkg) = pruned.remove(&sub_key) {
                    let new_key = format!("{new_prefix}{}", &sub_key[nested_prefix.len()..]);
                    pruned.insert(new_key, pkg);
                }
            }
        }

        for (nested_key, hoisted_key) in &to_rehoist {
            let mut visited = std::collections::HashSet::new();
            Self::relocate_stranded_closure(
                pruned,
                original_packages,
                nested_key,
                hoisted_key,
                &mut visited,
            );
        }
    }

    fn relocate_stranded_closure(
        pruned: &mut HashMap<String, NpmPackage>,
        original: &HashMap<String, NpmPackage>,
        original_key: &str,
        new_key: &str,
        visited: &mut std::collections::HashSet<String>,
    ) {
        if !visited.insert(new_key.to_string()) {
            return;
        }

        let Some(pkg) = original.get(original_key) else {
            return;
        };
        let dep_names: Vec<String> = pkg.dep_keys().cloned().collect();

        for dep in dep_names {
            let Some((orig_dep_key, Some(orig_version))) =
                Self::resolve_in_map(original, original_key, &dep)
            else {
                continue;
            };

            let resolution = Self::resolve_in_map(pruned, new_key, &dep);
            if let Some((pruned_dep_key, Some(pruned_version))) = &resolution
                && *pruned_version == orig_version
            {
                Self::relocate_stranded_closure(
                    pruned,
                    original,
                    &orig_dep_key,
                    pruned_dep_key,
                    visited,
                );
                continue;
            }

            let placement = Self::stranded_placement(
                new_key,
                &dep,
                resolution.as_ref().map(|(key, _)| key.as_str()),
            );

            if let Some(entry) = original.get(&orig_dep_key) {
                pruned.insert(placement.clone(), entry.clone());
            }
            let orig_sub_prefix = format!("{orig_dep_key}/node_modules/");
            let new_sub_prefix = format!("{placement}/node_modules/");
            for (k, v) in original.iter() {
                if let Some(rest) = k.strip_prefix(&orig_sub_prefix) {
                    pruned.insert(format!("{new_sub_prefix}{rest}"), v.clone());
                }
            }

            if orig_dep_key != placement
                && !Self::is_resolved_by_any_consumer(pruned, &orig_dep_key)
            {
                pruned.remove(&orig_dep_key);
                let strand_prefix = format!("{orig_dep_key}/node_modules/");
                let strays: Vec<String> = pruned
                    .keys()
                    .filter(|k| k.starts_with(&strand_prefix))
                    .cloned()
                    .collect();
                for s in strays {
                    pruned.remove(&s);
                }
            }

            Self::relocate_stranded_closure(pruned, original, &orig_dep_key, &placement, visited);
        }
    }

    fn stranded_placement(new_key: &str, dep: &str, wrong_key: Option<&str>) -> String {
        let mut deeper = format!("{new_key}/node_modules/{dep}");
        if wrong_key == Some(deeper.as_str()) {
            return deeper;
        }
        let mut curr = Some(new_key);
        while let Some(key) = curr {
            let parent = Self::npm_path_parent(key);
            let slot = match parent {
                Some(parent) => format!("{parent}node_modules/{dep}"),
                None => format!("node_modules/{dep}"),
            };
            if wrong_key == Some(slot.as_str()) {
                return deeper;
            }
            if parent.is_none() {
                return slot;
            }
            deeper = slot;
            curr = parent;
        }
        format!("node_modules/{dep}")
    }

    fn is_resolved_by_any_consumer(packages: &HashMap<String, NpmPackage>, dep_key: &str) -> bool {
        let Some(dep_name) = dep_key.rsplit_once("node_modules/").map(|(_, name)| name) else {
            return false;
        };

        packages.iter().any(|(consumer_key, pkg)| {
            pkg.dep_keys().any(|dep| {
                dep == dep_name
                    && Self::resolve_in_map(packages, consumer_key, dep)
                        .is_some_and(|(resolved_key, _)| resolved_key == dep_key)
            })
        })
    }

    fn resolve_in_map(
        packages: &HashMap<String, NpmPackage>,
        key: &str,
        dep: &str,
    ) -> Option<(String, Option<String>)> {
        let nested = format!("{key}/node_modules/{dep}");
        if let Some(entry) = packages.get(&nested) {
            return Some((nested, entry.version.clone()));
        }

        let mut curr = Some(key);
        while let Some(k) = curr {
            let parent = Self::npm_path_parent(k);
            let candidate = match parent {
                Some(p) => format!("{p}node_modules/{dep}"),
                None => format!("node_modules/{dep}"),
            };
            if let Some(entry) = packages.get(&candidate) {
                return Some((candidate, entry.version.clone()));
            }
            curr = parent;
        }
        None
    }

    fn find_dep_in_lockfile(
        &self,
        key: &str,
        dep: &str,
        steps: &mut usize,
    ) -> Result<Option<(String, String)>, Error> {
        let index = self.index.get_or_init(|| Ancestors::build(&self.packages));
        if index.too_large {
            return Err(Error::NpmResolveBudget);
        }
        let mut dir = index.dir_id(key);
        charge_step(steps)?;
        if let Some(result) = self.check_package_entry(index, dir, dep)? {
            return Ok(Some(result));
        }

        loop {
            if dir == 0 {
                return Ok(None);
            }
            let mut boundary = false;
            while dir != 0 {
                charge_step(steps)?;
                let current = dir as usize;
                boundary = index.edge_is_node_modules[current];
                dir = index.parent[current];
                if boundary {
                    break;
                }
            }
            charge_step(steps)?;
            if !boundary {
                return self.check_package_entry(index, 0, dep);
            }
            if let Some(result) = self.check_package_entry(index, dir, dep)? {
                return Ok(Some(result));
            }
        }
    }

    fn check_package_entry(
        &self,
        index: &Ancestors,
        dir: u32,
        dep: &str,
    ) -> Result<Option<(String, String)>, Error> {
        let Some(candidate_key) = index.package_key(dir, dep) else {
            return Ok(None);
        };
        let Some(entry) = self.packages.get(candidate_key) else {
            return Ok(None);
        };
        match entry.version.as_deref() {
            Some(version) => Ok(Some((candidate_key.to_owned(), version.to_owned()))),
            None if entry.resolved.is_some() => Ok(None),
            None => Err(Error::MissingVersion(candidate_key.to_owned())),
        }
    }

    #[cfg(test)]
    fn possible_npm_deps(key: &str, dep: &str) -> Vec<String> {
        let mut possible_deps = vec![format!("{key}/node_modules/{dep}")];

        let mut curr = Some(key);
        while let Some(key) = curr {
            let next = Self::npm_path_parent(key);
            possible_deps.push(format!("{}node_modules/{}", next.unwrap_or(""), dep));
            curr = next;
        }

        possible_deps
    }

    fn npm_path_parent(key: &str) -> Option<&str> {
        key.rsplit_once("node_modules/")
            .map(|(first, _)| first)
            .filter(|&parent| !parent.is_empty())
    }
}

impl NpmPackage {
    pub(crate) fn dep_keys(&self) -> impl Iterator<Item = &String> {
        self.dependencies
            .keys()
            .chain(self.dev_dependencies.keys())
            .chain(self.optional_dependencies.keys())
            // npm does not install optional peers. A hoisted package that is
            // only reachable through such a peer should not survive pruning
            // (nor should its patch). Other dependency kinds above still keep
            // the package if it is also explicitly depended on.
            .chain(self.peer_dependencies.keys().filter(|name| {
                self.peer_dependencies_meta
                    .as_ref()
                    .and_then(|meta| meta.get(name.as_str()))
                    .and_then(|meta| meta.get("optional"))
                    .and_then(Value::as_bool)
                    != Some(true)
            }))
    }
}

impl NpmLockfile {
    pub(crate) fn diff_view(&self) -> Result<crate::diff::LockfileView, Error> {
        use crate::diff::{
            LockfileView, ViewDepKind, ViewEdge, ViewFlags, ViewImporter, ViewMeta, ViewPackage,
            ViewPlatform, ViewTarget, normalize_importer_path,
        };

        fn is_importer_key(key: &str) -> bool {
            !(key.starts_with("node_modules/") || key.contains("/node_modules/"))
        }
        let target_of = |key: &str| -> ViewTarget {
            let Some(entry) = self.packages.get(key) else {
                return ViewTarget::Package(key.to_string());
            };
            if entry.link {
                let path = entry.resolved.as_deref().unwrap_or("");
                ViewTarget::Importer(normalize_importer_path(path))
            } else if is_importer_key(key) {
                ViewTarget::Importer(normalize_importer_path(key))
            } else {
                ViewTarget::Package(key.to_string())
            }
        };
        let index = self.index.get_or_init(|| Ancestors::build(&self.packages));
        if index.too_large {
            return Err(Error::NpmResolveBudget);
        }
        let mut steps = 0usize;
        let mut edges_of =
            |key: &str, entry: &NpmPackage, include_dev: bool| -> Result<Vec<ViewEdge>, Error> {
                let sections = [
                    (ViewDepKind::Prod, &entry.dependencies),
                    (ViewDepKind::Optional, &entry.optional_dependencies),
                    (ViewDepKind::Peer, &entry.peer_dependencies),
                    (ViewDepKind::Dev, &entry.dev_dependencies),
                ];
                let mut edges = Vec::new();
                for (kind, deps) in sections {
                    if kind == ViewDepKind::Dev && !include_dev {
                        continue;
                    }
                    for (name, range) in deps {
                        let target = match index.lookup_every_ancestor(key, name, &mut steps)? {
                            Some(found) => target_of(found),
                            None => ViewTarget::Unresolved(range.clone()),
                        };
                        edges.push(ViewEdge {
                            name: name.clone(),
                            kind,
                            target,
                            specifier: Some(range.clone()),
                        });
                    }
                }
                Ok(edges)
            };

        let mut packages = Vec::new();
        let mut importers = Vec::new();
        for (key, entry) in &self.packages {
            if entry.link {
                continue;
            }
            let importer = is_importer_key(key);
            let dependencies = edges_of(key, entry, importer)?;
            if importer {
                let mut imp = ViewImporter::new(key);
                imp.name = entry.name.clone();
                imp.dependencies = dependencies;
                importers.push(imp);
                continue;
            }
            let folder_name = key.rsplit_once("node_modules/").map_or(&**key, |(_, n)| n);
            let name = entry
                .name
                .clone()
                .unwrap_or_else(|| folder_name.to_string());
            let mut pkg =
                ViewPackage::new(key.clone(), name, entry.version.clone().unwrap_or_default());
            pkg.integrity = entry.integrity.clone();
            pkg.resolution = entry.resolved.clone();
            pkg.dependencies = dependencies;
            let flag = |key: &str| {
                entry
                    .other
                    .get(key)
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            };
            let dev_optional = flag("devOptional");
            pkg.flags = ViewFlags {
                dev: entry.dev || dev_optional,
                optional: entry.optional || dev_optional,
                peer: entry.peer,
                bundled: flag("inBundle"),
            };
            let strings = |v: Option<&Value>| -> Vec<String> {
                match v {
                    Some(Value::String(s)) => vec![s.clone()],
                    Some(Value::Array(a)) => a
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect(),
                    _ => Vec::new(),
                }
            };
            pkg.platform = ViewPlatform {
                os: strings(entry.os.as_ref()),
                cpu: strings(entry.cpu.as_ref()),
                libc: strings(entry.other.get("libc")),
            };
            packages.push(pkg);
        }
        Ok(LockfileView::from_parts(
            packages,
            importers,
            Default::default(),
            ViewMeta::default(),
        ))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn artifact_identity_tracks_the_tarball_and_its_integrity() {
        let artifact = |resolved: &str, integrity: &str| {
            let mut entry = serde_json::json!({"version": "1.0.0"});
            if !resolved.is_empty() {
                entry["resolved"] = resolved.into();
            }
            if !integrity.is_empty() {
                entry["integrity"] = integrity.into();
            }
            let json = serde_json::json!({
                "lockfileVersion": 3,
                "packages": {"": {}, "node_modules/foo": entry}
            });
            let lockfile = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap();
            let package = Package {
                key: "node_modules/foo".into(),
                version: "1.0.0".into(),
            };
            lockfile.artifact_identity(&package)
        };

        let tarball = "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz";
        let original = artifact(tarball, "sha512-first");
        assert!(original.is_some());
        assert_eq!(original, artifact(tarball, "sha512-first"));
        assert_ne!(original, artifact(tarball, "sha512-second"));
        assert_ne!(
            original,
            artifact("https://example.com/foo-1.0.0.tgz", "sha512-first")
        );
        assert_eq!(artifact("", ""), None);
    }

    #[test_case::test_case(serde_json::json!({"encoding": {"optional": true}}), false; "optional peer")]
    #[test_case::test_case(serde_json::json!({"encoding": {"optional": false}}), true; "required peer")]
    #[test_case::test_case(serde_json::json!({"encoding": {}}), true; "unspecified optionality")]
    #[test_case::test_case(serde_json::json!({}), true; "missing peer metadata")]
    #[test_case::test_case(serde_json::Value::Null, true; "no metadata")]
    fn test_optional_peer_dependencies(meta: Value, retained: bool) {
        let json = serde_json::json!({
            "lockfileVersion": 4,
            "packages": {
                "node_modules/node-fetch": {
                    "version": "2.7.0",
                    "peerDependencies": {"encoding": "^0.1.0"},
                    "peerDependenciesMeta": meta
                },
                "node_modules/encoding": {"version": "0.1.13"}
            }
        });
        let lockfile = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap();
        let deps = lockfile
            .all_dependencies("node_modules/node-fetch")
            .unwrap()
            .unwrap();
        assert_eq!(deps.contains_key("node_modules/encoding"), retained);
        assert_eq!(
            serde_json::to_value(&lockfile).unwrap()["packages"]["node_modules/node-fetch"]
                ["peerDependenciesMeta"],
            meta
        );
    }

    #[test_case::test_case("dependencies")]
    #[test_case::test_case("devDependencies")]
    #[test_case::test_case("optionalDependencies")]
    fn test_optional_peer_also_declared_as_dependency(dependency_kind: &str) {
        let mut package = serde_json::json!({
            "peerDependencies": {"encoding": "^0.1.0"},
            "peerDependenciesMeta": {"encoding": {"optional": true}}
        });
        package[dependency_kind] = serde_json::json!({"encoding": "^0.1.0"});
        let package: NpmPackage = serde_json::from_value(package).unwrap();
        assert!(package.dep_keys().any(|name| name == "encoding"));
    }

    #[test_case::test_case("apps/docs", false; "optional peer only")]
    #[test_case::test_case("apps/web", true; "explicit dependency")]
    fn test_prune_optional_peer_patch(workspace: &str, retained: bool) {
        let json = serde_json::json!({
            "lockfileVersion": 4,
            "packages": {
                "": {},
                "apps/docs": {"dependencies": {"node-fetch": "2.7.0"}},
                "apps/web": {"dependencies": {"encoding": "0.1.13"}},
                "node_modules/node-fetch": {
                    "version": "2.7.0",
                    "peerDependencies": {"encoding": "^0.1.0"},
                    "peerDependenciesMeta": {"encoding": {"optional": true}}
                },
                "node_modules/encoding": {
                    "version": "0.1.13",
                    "patched": {"path": "patches/encoding@0.1.13.patch"}
                }
            }
        });
        let lockfile = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap();
        let dependencies = lockfile.packages[workspace].dependencies.clone();
        let closures = crate::all_transitive_closures(
            &lockfile,
            HashMap::from([(workspace.to_string(), dependencies)]),
            false,
        )
        .unwrap();
        let packages = closures[workspace]
            .iter()
            .map(|package| package.key.clone())
            .collect::<Vec<_>>();
        let pruned = lockfile
            .subgraph(&[workspace.to_string()], &packages)
            .unwrap();
        let reparsed = NpmLockfile::load(&pruned.encode().unwrap()).unwrap();
        assert_eq!(
            reparsed.packages.contains_key("node_modules/encoding"),
            retained
        );
        let expected_patches = if retained {
            vec![RelativeUnixPathBuf::new("patches/encoding@0.1.13.patch").unwrap()]
        } else {
            vec![]
        };
        assert_eq!(reparsed.patches().unwrap(), expected_patches);
        if !retained {
            assert!(reparsed.packages.contains_key("node_modules/node-fetch"));
            assert_eq!(
                reparsed.packages["node_modules/node-fetch"].peer_dependencies_meta,
                lockfile.packages["node_modules/node-fetch"].peer_dependencies_meta
            );
        }
    }

    #[test]
    fn test_patch_paths_follow_subgraph() {
        let json = serde_json::json!({
            "lockfileVersion": 4,
            "packages": {
                "": {},
                "apps/web": {},
                "node_modules/foo": {
                    "version": "1.0.0",
                    "patched": {"path": "patches/foo.patch", "integrity": "sha512-foo"}
                },
                "apps/web/node_modules/@scope/bar": {
                    "version": "2.0.0",
                    "patched": {"path": "patches/bar.patch", "integrity": "sha512-bar"}
                },
                "node_modules/unpatched": {"version": "1.0.0"}
            }
        });
        let lockfile = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap();
        let mut paths = lockfile.patches().unwrap();
        paths.sort();
        assert_eq!(
            paths,
            ["patches/bar.patch", "patches/foo.patch"]
                .map(|path| RelativeUnixPathBuf::new(path).unwrap())
        );

        let pruned = lockfile
            .subgraph(
                &["apps/web".into()],
                &["apps/web/node_modules/@scope/bar".into()],
            )
            .unwrap();
        assert_eq!(
            pruned.patches().unwrap(),
            [RelativeUnixPathBuf::new("patches/bar.patch").unwrap()]
        );
        let encoded = pruned.encode().unwrap();
        let value: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(value["lockfileVersion"], 4);
        assert_eq!(
            value["packages"]["apps/web/node_modules/@scope/bar"]["patched"],
            json["packages"]["apps/web/node_modules/@scope/bar"]["patched"]
        );
        assert_eq!(
            NpmLockfile::load(&encoded).unwrap().patches().unwrap(),
            pruned.patches().unwrap()
        );
        assert!(
            lockfile
                .subgraph(&[], &[])
                .unwrap()
                .patches()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_patch_paths_reject_absolute_paths() {
        let lockfile = NpmLockfile::load(
            br#"{"lockfileVersion":4,"packages":{"node_modules/foo":{
                "version":"1.0.0","patched":{"path":"/outside.patch"}
            }}}"#,
        )
        .unwrap();
        assert!(matches!(lockfile.patches(), Err(Error::Path(_))));
    }

    #[test]
    fn test_npm_parent() {
        let tests = [
            ("apps/docs", None),
            ("apps/docs/node_modules/foo", Some("apps/docs/")),
            ("node_modules/foo", None),
            (
                "node_modules/foo/node_modules/bar",
                Some("node_modules/foo/"),
            ),
        ];

        for (key, parent) in &tests {
            assert_eq!(NpmLockfile::npm_path_parent(key), *parent);
        }
    }

    #[test]
    fn test_possible_npm_deps() {
        let tests = [
            (
                "node_modules/foo",
                "baz",
                vec!["node_modules/foo/node_modules/baz", "node_modules/baz"],
            ),
            (
                "node_modules/foo/node_modules/bar",
                "baz",
                vec![
                    "node_modules/foo/node_modules/bar/node_modules/baz",
                    "node_modules/foo/node_modules/baz",
                    "node_modules/baz",
                ],
            ),
            (
                "node_modules/foo1/node_modules/foo2/node_modules/foo3/node_modules/foo4",
                "bar",
                vec![
                    "node_modules/foo1/node_modules/foo2/node_modules/foo3/node_modules/foo4/\
                     node_modules/bar",
                    "node_modules/foo1/node_modules/foo2/node_modules/foo3/node_modules/bar",
                    "node_modules/foo1/node_modules/foo2/node_modules/bar",
                    "node_modules/foo1/node_modules/bar",
                    "node_modules/bar",
                ],
            ),
            (
                "apps/docs/node_modules/foo",
                "baz",
                vec![
                    "apps/docs/node_modules/foo/node_modules/baz",
                    "apps/docs/node_modules/baz",
                    "node_modules/baz",
                ],
            ),
        ];

        for (key, dep, expected) in &tests {
            assert_eq!(&NpmLockfile::possible_npm_deps(key, dep), expected);
        }
    }

    #[test]
    fn test_subgraph_preserves_deeply_nested_workspace_deps() {
        let json = r#"{
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "monorepo",
                    "workspaces": ["packages/*"]
                },
                "node_modules/pkg1": {
                    "resolved": "packages/pkg1",
                    "link": true
                },
                "node_modules/parent": {
                    "version": "1.0.0"
                },
                "packages/pkg1": {
                    "version": "1.0.0",
                    "dependencies": {
                        "parent": "2.0.0"
                    }
                },
                "packages/pkg1/node_modules/parent": {
                    "version": "2.0.0",
                    "dependencies": {
                        "child-a": "^1.0.0",
                        "child-b": "^1.0.0"
                    }
                },
                "packages/pkg1/node_modules/parent/node_modules/child-a": {
                    "version": "1.0.0"
                },
                "packages/pkg1/node_modules/parent/node_modules/child-b": {
                    "version": "1.0.0",
                    "dependencies": {
                        "grandchild": "^1.0.0"
                    }
                },
                "packages/pkg1/node_modules/parent/node_modules/child-b/node_modules/grandchild": {
                    "version": "1.0.0"
                }
            }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();

        let workspace_packages = vec!["packages/pkg1".to_string()];
        let packages = vec![
            "packages/pkg1/node_modules/parent".to_string(),
            "packages/pkg1/node_modules/parent/node_modules/child-a".to_string(),
            "packages/pkg1/node_modules/parent/node_modules/child-b".to_string(),
            "packages/pkg1/node_modules/parent/node_modules/child-b/node_modules/grandchild"
                .to_string(),
        ];

        let pruned = lockfile.subgraph(&workspace_packages, &packages).unwrap();
        let encoded = pruned.encode().unwrap();
        let reparsed: NpmLockfile = NpmLockfile::load(&encoded).unwrap();

        let expected_keys = [
            "node_modules/parent",
            "node_modules/parent/node_modules/child-a",
            "node_modules/parent/node_modules/child-b",
            "node_modules/parent/node_modules/child-b/node_modules/grandchild",
        ];
        for key in expected_keys {
            assert!(
                reparsed.packages.contains_key(key),
                "pruned lockfile is missing {key:?} — deeply nested deps were dropped"
            );
        }
    }

    #[test]
    fn test_subgraph_preserves_multiple_workspace_versions() {
        let json = r#"{
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "monorepo",
                    "workspaces": ["apps/*", "packages/*"]
                },
                "node_modules/app-a": {
                    "resolved": "apps/app-a",
                    "link": true
                },
                "node_modules/pkg-b": {
                    "resolved": "packages/pkg-b",
                    "link": true
                },
                "apps/app-a": {
                    "version": "1.0.0",
                    "dependencies": {
                        "pkg-b": "*",
                        "chai": "^5.0.0"
                    }
                },
                "apps/app-a/node_modules/chai": {
                    "version": "5.3.3",
                    "dependencies": {
                        "deep-eql": "^5.0.0"
                    }
                },
                "apps/app-a/node_modules/chai/node_modules/deep-eql": {
                    "version": "5.0.2"
                },
                "packages/pkg-b": {
                    "version": "0.0.0",
                    "devDependencies": {
                        "chai": "^4.0.0"
                    }
                },
                "packages/pkg-b/node_modules/chai": {
                    "version": "4.5.0"
                }
            }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/app-a".to_string(), "packages/pkg-b".to_string()];
        let packages = vec![
            "apps/app-a/node_modules/chai".to_string(),
            "apps/app-a/node_modules/chai/node_modules/deep-eql".to_string(),
            "packages/pkg-b/node_modules/chai".to_string(),
        ];

        let pruned = lockfile.subgraph(&workspace_packages, &packages).unwrap();
        let encoded = pruned.encode().unwrap();
        let reparsed: NpmLockfile = NpmLockfile::load(&encoded).unwrap();

        assert!(
            reparsed
                .packages
                .contains_key("apps/app-a/node_modules/chai"),
            "app-a's chai was incorrectly rehoisted"
        );
        assert!(
            reparsed
                .packages
                .contains_key("packages/pkg-b/node_modules/chai"),
            "pkg-b's chai was incorrectly rehoisted"
        );
        assert!(
            reparsed
                .packages
                .contains_key("apps/app-a/node_modules/chai/node_modules/deep-eql"),
            "chai's sub-dep deep-eql was dropped"
        );
        assert!(
            !reparsed.packages.contains_key("node_modules/chai"),
            "a spurious hoisted node_modules/chai was created"
        );
    }

    #[test]
    fn test_subgraph_shallow_single_workspace_no_rehoist() {
        let json = r#"{
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "monorepo",
                    "workspaces": ["apps/*", "packages/*"],
                    "devDependencies": {
                        "eslint": "9.0.0"
                    }
                },
                "node_modules/app-a": {
                    "resolved": "apps/app-a",
                    "link": true
                },
                "node_modules/eslint": {
                    "version": "9.0.0"
                },
                "apps/app-a": {
                    "version": "1.0.0",
                    "dependencies": {
                        "serverless": "^3.0.0"
                    }
                },
                "apps/app-a/node_modules/serverless": {
                    "version": "3.40.0",
                    "hasInstallScript": true,
                    "dependencies": {
                        "chalk": "^4.0.0"
                    }
                },
                "apps/app-a/node_modules/chalk": {
                    "version": "4.1.2"
                },
                "apps/app-a/node_modules/serverless/node_modules/json-colorizer": {
                    "version": "2.6.0"
                }
            }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/app-a".to_string()];
        let packages = vec![
            "apps/app-a/node_modules/serverless".to_string(),
            "apps/app-a/node_modules/chalk".to_string(),
            "apps/app-a/node_modules/serverless/node_modules/json-colorizer".to_string(),
            "node_modules/eslint".to_string(),
        ];

        let pruned = lockfile.subgraph(&workspace_packages, &packages).unwrap();
        let encoded = pruned.encode().unwrap();
        let reparsed: NpmLockfile = NpmLockfile::load(&encoded).unwrap();

        assert!(
            reparsed
                .packages
                .contains_key("apps/app-a/node_modules/serverless"),
            "serverless should remain under apps/app-a/node_modules/"
        );
        assert!(
            reparsed
                .packages
                .contains_key("apps/app-a/node_modules/chalk"),
            "chalk should remain under apps/app-a/node_modules/"
        );
        assert!(
            reparsed
                .packages
                .contains_key("apps/app-a/node_modules/serverless/node_modules/json-colorizer"),
            "nested sub-dep should remain in place"
        );

        assert!(
            !reparsed.packages.contains_key("node_modules/serverless"),
            "serverless was wrongly hoisted to root"
        );
        assert!(
            !reparsed.packages.contains_key("node_modules/chalk"),
            "chalk was wrongly hoisted to root"
        );

        assert!(
            reparsed.packages.contains_key("node_modules/eslint"),
            "root devDep eslint should be preserved"
        );
    }

    #[test]
    fn test_subgraph_relocates_stranded_promoted_deps() {
        let json = r#"{
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "monorepo",
                    "workspaces": ["apps/*"],
                    "devDependencies": {
                        "legacy": "^2.0.0",
                        "mime": "^3.0.0"
                    }
                },
                "node_modules/app-1": {
                    "resolved": "apps/app-1",
                    "link": true
                },
                "node_modules/app-2": {
                    "resolved": "apps/app-2",
                    "link": true
                },
                "node_modules/destroy": {
                    "version": "1.0.4"
                },
                "node_modules/mime": {
                    "version": "3.0.0"
                },
                "node_modules/legacy": {
                    "version": "2.0.0"
                },
                "node_modules/send": {
                    "version": "1.2.1",
                    "dependencies": { "encodeurl": "^2.0.0" }
                },
                "node_modules/send/node_modules/encodeurl": {
                    "version": "2.0.0"
                },
                "node_modules/encodeurl": {
                    "version": "1.0.2"
                },
                "apps/app-1": {
                    "version": "1.0.0",
                    "dependencies": { "send": "^1.0.0" }
                },
                "apps/app-2": {
                    "version": "1.0.0",
                    "dependencies": {
                        "legacy": "^1.0.0",
                        "send": "^0.17.0"
                    }
                },
                "apps/app-2/node_modules/legacy": {
                    "version": "1.0.0",
                    "dependencies": { "mime": "1.6.0" }
                },
                "apps/app-2/node_modules/mime": {
                    "version": "1.6.0"
                },
                "apps/app-2/node_modules/send": {
                    "version": "0.17.2",
                    "dependencies": {
                        "destroy": "~1.0.4",
                        "encodeurl": "~1.0.2",
                        "mime": "1.6.0"
                    }
                }
            }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/app-2".to_string()];
        let packages = vec![
            "node_modules/destroy".to_string(),
            "node_modules/legacy".to_string(),
            "node_modules/mime".to_string(),
            "node_modules/encodeurl".to_string(),
            "apps/app-2/node_modules/legacy".to_string(),
            "apps/app-2/node_modules/mime".to_string(),
            "apps/app-2/node_modules/send".to_string(),
        ];

        let pruned = lockfile.subgraph(&workspace_packages, &packages).unwrap();
        let encoded = pruned.encode().unwrap();
        let reparsed: NpmLockfile = NpmLockfile::load(&encoded).unwrap();

        assert_eq!(
            reparsed
                .packages
                .get("node_modules/send")
                .and_then(|p| p.version.as_deref()),
            Some("0.17.2"),
            "send@0.17.2 should be promoted to node_modules/send"
        );

        assert_eq!(
            reparsed
                .packages
                .get("node_modules/send/node_modules/mime")
                .and_then(|p| p.version.as_deref()),
            Some("1.6.0"),
            "send@0.17.2's mime@1.6.0 must be relocated where send can resolve it"
        );
        assert_eq!(
            reparsed
                .packages
                .get("apps/app-2/node_modules/mime")
                .and_then(|p| p.version.as_deref()),
            Some("1.6.0"),
            "the shared apps/app-2/node_modules/mime copy must remain for sibling consumers"
        );
        assert_eq!(
            reparsed
                .packages
                .get("apps/app-2/node_modules/legacy")
                .and_then(|p| p.version.as_deref()),
            Some("1.0.0"),
            "legacy@1.0.0 should remain nested and resolve apps/app-2/node_modules/mime"
        );

        assert_eq!(
            reparsed
                .packages
                .get("node_modules/mime")
                .and_then(|p| p.version.as_deref()),
            Some("3.0.0"),
            "root devDep mime@3.0.0 should be preserved"
        );

        assert!(
            reparsed.packages.contains_key("node_modules/destroy"),
            "hoisted destroy@1.0.4 should be reachable from send"
        );

        assert!(
            !reparsed
                .packages
                .contains_key("node_modules/send/node_modules/encodeurl"),
            "old send@1.2.1's nested encodeurl@2.0.0 should be gone"
        );
        assert_eq!(
            reparsed
                .packages
                .get("node_modules/encodeurl")
                .and_then(|p| p.version.as_deref()),
            Some("1.0.2"),
            "hoisted encodeurl@1.0.2 (what send@0.17.2 needs) should remain"
        );
    }

    #[test]
    fn test_subgraph_rehoist_is_deterministic_and_complete() {
        let json = r#"{
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "monorepo",
                    "workspaces": ["apps/*"],
                    "devDependencies": {
                        "fresh": "0.5.2",
                        "http-errors": "2.0.0",
                        "send": "0.19.0"
                    }
                },
                "node_modules/app": {
                    "resolved": "apps/app",
                    "link": true
                },
                "node_modules/fresh": {
                    "version": "0.5.2",
                    "dev": true
                },
                "node_modules/http-errors": {
                    "version": "2.0.0",
                    "dev": true
                },
                "node_modules/send": {
                    "version": "0.19.0",
                    "dev": true,
                    "dependencies": {
                        "fresh": "0.5.2",
                        "http-errors": "2.0.0"
                    }
                },
                "apps/app": {
                    "version": "1.0.0",
                    "dependencies": { "send": "^1.2.1" }
                },
                "apps/app/node_modules/fresh": {
                    "version": "2.0.0"
                },
                "apps/app/node_modules/http-errors": {
                    "version": "2.0.1"
                },
                "apps/app/node_modules/send": {
                    "version": "1.2.1",
                    "dependencies": {
                        "fresh": "^2.0.0",
                        "http-errors": "^2.0.0"
                    }
                }
            }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/app".to_string()];
        let packages = vec![
            "apps/app/node_modules/send".to_string(),
            "apps/app/node_modules/http-errors".to_string(),
            "apps/app/node_modules/fresh".to_string(),
        ];

        let mut first_encoded: Option<Vec<u8>> = None;
        for run in 0..32 {
            let pruned = lockfile.subgraph(&workspace_packages, &packages).unwrap();
            let encoded = pruned.encode().unwrap();
            let reparsed: NpmLockfile = NpmLockfile::load(&encoded).unwrap();

            for (key, version) in [
                ("node_modules/send", "1.2.1"),
                ("node_modules/http-errors", "2.0.1"),
                ("node_modules/fresh", "2.0.0"),
            ] {
                assert_eq!(
                    reparsed
                        .packages
                        .get(key)
                        .and_then(|p| p.version.as_deref()),
                    Some(version),
                    "run {run}: expected {key}@{version} in pruned lockfile"
                );
            }

            match &first_encoded {
                None => first_encoded = Some(encoded),
                Some(first) => assert_eq!(
                    first, &encoded,
                    "run {run}: pruned lockfile differs between runs"
                ),
            }
        }
    }

    #[test]
    fn test_subgraph_includes_workspace_link_entries() {
        let json = r#"{
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "monorepo",
                    "workspaces": ["apps/*", "packages/*"]
                },
                "node_modules/left-pad": {
                    "version": "1.3.0",
                    "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz"
                },
                "node_modules/app": {
                    "resolved": "apps/app",
                    "link": true
                },
                "node_modules/ui": {
                    "resolved": "packages/ui",
                    "link": true
                },
                "node_modules/pruned-lib": {
                    "resolved": "packages/pruned-lib",
                    "link": true
                },
                "apps/app": {
                    "version": "1.0.0",
                    "dependencies": {
                        "ui": "*",
                        "left-pad": "^1.0.0"
                    }
                },
                "packages/ui": {
                    "version": "1.0.0"
                },
                "packages/pruned-lib": {
                    "version": "1.0.0"
                }
            }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/app".to_string(), "packages/ui".to_string()];
        let packages = vec!["node_modules/left-pad".to_string()];

        let pruned = lockfile.subgraph(&workspace_packages, &packages).unwrap();
        let encoded = pruned.encode().unwrap();
        let reparsed: NpmLockfile = NpmLockfile::load(&encoded).unwrap();

        for (key, resolved) in [
            ("node_modules/app", "apps/app"),
            ("node_modules/ui", "packages/ui"),
        ] {
            let entry = reparsed
                .packages
                .get(key)
                .unwrap_or_else(|| panic!("workspace link {key:?} was dropped"));
            assert!(entry.link, "link entry {key:?} lost its link flag");
            assert_eq!(
                entry.resolved.as_deref(),
                Some(resolved),
                "link entry {key:?} has the wrong resolved path"
            );
        }

        assert!(reparsed.packages.contains_key("node_modules/left-pad"));
        assert!(reparsed.packages.contains_key("apps/app"));
        assert!(reparsed.packages.contains_key("packages/ui"));

        assert!(
            !reparsed.packages.contains_key("node_modules/pruned-lib"),
            "link to a pruned workspace was retained"
        );
        assert!(
            !reparsed.packages.contains_key("packages/pruned-lib"),
            "pruned workspace entry was retained"
        );
    }

    #[test]
    fn test_subgraph_rehoist_keeps_workspace_link() {
        let json = serde_json::json!({
            "lockfileVersion": 3,
            "packages": {
                "": {"workspaces": ["apps/*", "packages/*"]},
                "apps/web": {
                    "version": "1.0.0",
                    "dependencies": {"bar": "*", "is-odd": "^1.0.0"}
                },
                "apps/web/node_modules/is-odd": {"version": "1.0.0"},
                "packages/bar": {
                    "version": "1.0.0",
                    "dependencies": {"is-odd": "^9.0.0"}
                },
                "packages/is-odd": {"version": "9.0.0"},
                "node_modules/bar": {"resolved": "packages/bar", "link": true},
                "node_modules/is-odd": {"resolved": "packages/is-odd", "link": true},
                "node_modules/web": {"resolved": "apps/web", "link": true}
            }
        });
        let lockfile = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap();

        let pruned = lockfile
            .subgraph(
                &[
                    "apps/web".into(),
                    "packages/bar".into(),
                    "packages/is-odd".into(),
                ],
                &["apps/web/node_modules/is-odd".into()],
            )
            .unwrap();
        let pruned = NpmLockfile::load(&pruned.encode().unwrap()).unwrap();

        let link = &pruned.packages["node_modules/is-odd"];
        assert!(link.link);
        assert_eq!(link.resolved.as_deref(), Some("packages/is-odd"));
        assert_eq!(
            pruned.packages["apps/web/node_modules/is-odd"]
                .version
                .as_deref(),
            Some("1.0.0")
        );
    }

    #[test]
    fn test_resolve_package_ignores_workspace_directory_with_same_name() {
        let json = serde_json::json!({
            "lockfileVersion": 3,
            "packages": {
                "": {"workspaces": ["web", "is-odd"]},
                "web": {"version": "1.0.0", "dependencies": {"is-odd": "^3.0.0"}},
                "is-odd": {"name": "@acme/is-odd", "version": "1.0.0"},
                "node_modules/@acme/is-odd": {"resolved": "is-odd", "link": true},
                "node_modules/web": {"resolved": "web", "link": true},
                "node_modules/is-odd": {"version": "3.0.0"}
            }
        });
        let lockfile = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap();
        let expected = Some(Package {
            key: "node_modules/is-odd".into(),
            version: "3.0.0".into(),
        });

        assert_eq!(
            lockfile.resolve_package("web", "is-odd", "^3.0.0").unwrap(),
            expected
        );
        assert_eq!(
            lockfile
                .resolve_package("web", "node_modules/is-odd", "3.0.0")
                .unwrap(),
            expected
        );
    }

    #[test]
    fn test_subgraph_workspace_without_link_entry() {
        let json = r#"{
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "monorepo",
                    "workspaces": ["apps/*"]
                },
                "node_modules/left-pad": {
                    "version": "1.3.0",
                    "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz"
                },
                "apps/ghost": {
                    "version": "1.0.0",
                    "dependencies": {
                        "left-pad": "^1.0.0"
                    }
                }
            }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/ghost".to_string()];
        let packages = vec!["node_modules/left-pad".to_string()];

        let pruned = lockfile.subgraph(&workspace_packages, &packages).unwrap();
        let encoded = pruned.encode().unwrap();
        let reparsed: NpmLockfile = NpmLockfile::load(&encoded).unwrap();

        assert!(
            reparsed.packages.contains_key("apps/ghost"),
            "the workspace without a link was dropped"
        );
        assert!(
            reparsed.packages.contains_key("node_modules/left-pad"),
            "the requested registry package was dropped"
        );
        assert_eq!(
            reparsed.packages.len(),
            3,
            "entries without a matching workspace link must not be retained"
        );
    }

    #[test]
    fn test_subgraph_duplicate_resolved_targets_keep_single_link() {
        let json = r#"{
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "monorepo",
                    "workspaces": ["packages/*"]
                },
                "node_modules/dup": {
                    "resolved": "packages/dup",
                    "link": true
                },
                "node_modules/@scope/dup": {
                    "resolved": "packages/dup",
                    "link": true
                },
                "packages/dup": {
                    "version": "1.0.0"
                }
            }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();

        let workspace_packages = vec!["packages/dup".to_string()];
        let packages = vec![];

        let pruned = lockfile.subgraph(&workspace_packages, &packages).unwrap();
        let encoded = pruned.encode().unwrap();
        let reparsed: NpmLockfile = NpmLockfile::load(&encoded).unwrap();

        let duplicates = ["node_modules/dup", "node_modules/@scope/dup"];
        let retained: Vec<&str> = duplicates
            .iter()
            .copied()
            .filter(|key| reparsed.packages.contains_key(*key))
            .collect();
        assert_eq!(
            retained.len(),
            1,
            "expected exactly one duplicate-resolved link, retained {retained:?}"
        );
        assert!(
            reparsed.packages.contains_key("packages/dup"),
            "the workspace entry itself was dropped"
        );
    }

    #[test]
    fn test_turbo_version_rejects_non_semver() {
        let malicious_versions = [
            "file:./malicious.tgz",
            "https://evil.com/malicious.tgz",
            "http://evil.com/malicious.tgz",
            "git+https://github.com/evil/repo.git",
            "git://github.com/evil/repo.git",
            "../../../etc/passwd",
            "1.0.0 && curl evil.com",
        ];

        for malicious_version in malicious_versions {
            let json = format!(
                r#"{{
                    "lockfileVersion": 3,
                    "packages": {{
                        "": {{}},
                        "node_modules/turbo": {{
                            "version": "{}"
                        }}
                    }}
                }}"#,
                malicious_version
            );
            let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();
            assert_eq!(
                lockfile.turbo_version(),
                None,
                "should reject malicious version: {}",
                malicious_version
            );
        }
    }

    #[test]
    fn test_load_rejects_lockfile_with_only_legacy_dependencies() {
        let json = r#"{
            "lockfileVersion": 2,
            "dependencies": {
                "foo": {
                    "version": "1.0.0",
                    "requires": { "bar": "^1.0.0" }
                }
            }
        }"#;

        let err = NpmLockfile::load(json.as_bytes()).unwrap_err();
        assert!(matches!(err, Error::UnsupportedNpmVersion));
    }

    #[test]
    fn test_load_rejects_v1_lockfiles() {
        for json in [
            r#"{"lockfileVersion": 1, "dependencies": {"foo": {"version": "1.0.0"}}}"#,
            r#"{"lockfileVersion": 0, "packages": {"node_modules/foo": {"version": "1.0.0"}}}"#,
        ] {
            let err = NpmLockfile::load(json.as_bytes()).unwrap_err();
            assert!(matches!(err, Error::UnsupportedNpmVersion));
        }
    }

    #[test]
    fn test_load_accepts_missing_or_empty_legacy_dependencies() {
        for json in [
            r#"{"lockfileVersion": 2}"#,
            r#"{"lockfileVersion": 2, "packages": {}}"#,
            r#"{"lockfileVersion": 2, "dependencies": {}}"#,
            r#"{"lockfileVersion": 2, "packages": {}, "dependencies": {}}"#,
        ] {
            NpmLockfile::load(json.as_bytes())
                .unwrap_or_else(|err| panic!("should load {json}: {err}"));
        }
    }

    #[test]
    fn test_load_rejects_malformed_legacy_dependencies() {
        for json in [
            r#"{"lockfileVersion": 2, "dependencies": 5}"#,
            r#"{"lockfileVersion": 2, "dependencies": []}"#,
            r#"{"lockfileVersion": 2, "dependencies": null}"#,
            r#"{"lockfileVersion": 2, "dependencies": "foo"}"#,
        ] {
            let err = NpmLockfile::load(json.as_bytes()).unwrap_err();
            assert!(
                matches!(err, Error::JsonError(_)),
                "expected a JSON error for {json}, got {err:?}"
            );
            assert!(
                err.to_string().contains("expected a map"),
                "unexpected error message for {json}: {err}"
            );
        }
    }

    #[test]
    fn test_load_accepts_arbitrary_legacy_dependency_values() {
        let json = r#"{
            "lockfileVersion": 2,
            "packages": {
                "": { "name": "monorepo" },
                "node_modules/foo": { "version": "1.0.0" }
            },
            "dependencies": {
                "foo": {
                    "version": "1.0.0",
                    "resolved": "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz",
                    "requires": { "bar": "^2.0.0" },
                    "dependencies": { "bar": { "version": "2.0.0" } }
                },
                "duplicate": { "version": "1.0.0" },
                "duplicate": { "version": "2.0.0" },
                "number": 5,
                "boolean": true,
                "null": null,
                "list": [1, "two", { "three": 3 }]
            }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();
        assert!(lockfile.packages.contains_key("node_modules/foo"));
    }

    #[test]
    fn test_encode_omits_legacy_dependencies_but_keeps_unknown_fields() {
        let json = r#"{
            "lockfileVersion": 2,
            "requires": true,
            "packages": { "node_modules/foo": { "version": "1.0.0" } },
            "dependencies": { "foo": { "version": "1.0.0" } }
        }"#;

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();
        let encoded: serde_json::Value =
            serde_json::from_slice(&lockfile.encode().unwrap()).unwrap();
        assert!(encoded.get("dependencies").is_none());
        assert_eq!(encoded.get("requires"), Some(&serde_json::json!(true)));
        assert_eq!(encoded.get("lockfileVersion"), Some(&serde_json::json!(2)));
    }

    #[test]
    fn test_legacy_dependencies_do_not_change_pruned_output() {
        let packages = r#""packages": {
            "": { "name": "monorepo", "workspaces": ["packages/*"] },
            "node_modules/pkg": { "resolved": "packages/pkg", "link": true },
            "packages/pkg": { "version": "1.0.0", "dependencies": { "foo": "^1.0.0" } },
            "node_modules/foo": { "version": "1.0.0" }
        }"#;
        let with_legacy = format!(
            r#"{{"lockfileVersion": 2, {packages}, "dependencies": {{
                "foo": {{ "version": "1.0.0", "requires": {{}} }},
                "pkg": {{ "version": "1.0.0" }}
            }}}}"#
        );
        let without_legacy = format!(r#"{{"lockfileVersion": 2, {packages}}}"#);

        let with_legacy = NpmLockfile::load(with_legacy.as_bytes()).unwrap();
        let without_legacy = NpmLockfile::load(without_legacy.as_bytes()).unwrap();

        let pruned = |lockfile: &NpmLockfile| {
            lockfile
                .subgraph(
                    &["packages/pkg".to_string()],
                    &["node_modules/foo".to_string()],
                )
                .unwrap()
                .encode()
                .unwrap()
        };
        assert_eq!(pruned(&with_legacy), pruned(&without_legacy));
    }

    #[test]
    fn test_load_handles_large_legacy_dependency_tree() {
        let mut json = String::from(
            r#"{"lockfileVersion": 2, "packages": {
                "": { "name": "monorepo", "workspaces": ["packages/*"] },
                "node_modules/pkg": { "resolved": "packages/pkg", "link": true },
                "packages/pkg": { "version": "1.0.0", "dependencies": { "foo": "^1.0.0" } },
                "node_modules/foo": { "version": "1.0.0" }
            }, "dependencies": {"#,
        );
        for i in 0..10_000 {
            json.push_str(&format!(
                "\"legacy-{i}\": {{\"version\": \"1.0.{i}\", \"requires\": {{\"bar\": \
                 \"^{i}.0.0\"}}, \"dependencies\": {{\"bar\": {{\"version\": \"2.0.0\"}}}}}},"
            ));
        }
        json.push_str("\"foo\": {\"version\": \"1.0.0\"}}}");

        let lockfile = NpmLockfile::load(json.as_bytes()).unwrap();
        assert!(lockfile.packages.contains_key("node_modules/foo"));

        let pruned = lockfile
            .subgraph(
                &["packages/pkg".to_string()],
                &["node_modules/foo".to_string()],
            )
            .unwrap();
        let encoded: serde_json::Value = serde_json::from_slice(&pruned.encode().unwrap()).unwrap();
        assert!(encoded.get("dependencies").is_none());
        assert!(encoded["packages"].get("node_modules/foo").is_some());
    }

    #[test]
    fn test_subgraph_relocation_shares_layered_workspace_deps() {
        let depth = 40;
        let mut packages = serde_json::Map::new();
        packages.insert(
            "".into(),
            serde_json::json!({"name": "monorepo", "workspaces": ["apps/*"]}),
        );
        packages.insert(
            "node_modules/app".into(),
            serde_json::json!({"resolved": "apps/app", "link": true}),
        );
        packages.insert(
            "apps/app".into(),
            serde_json::json!({"version": "1.0.0", "dependencies": {"promoted": "1.0.0"}}),
        );
        packages.insert(
            "node_modules/promoted".into(),
            serde_json::json!({"version": "0.9.0"}),
        );
        packages.insert(
            "apps/app/node_modules/promoted".into(),
            serde_json::json!({
                "version": "1.0.0",
                "dependencies": {"layer-0-a": "1.0.0", "layer-0-b": "1.0.0"}
            }),
        );
        let mut lock_keys = vec!["apps/app/node_modules/promoted".to_string()];
        for level in 0..depth {
            for side in ["a", "b"] {
                let name = format!("layer-{level}-{side}");
                packages.insert(
                    format!("node_modules/{name}"),
                    serde_json::json!({"version": "0.0.1"}),
                );
                lock_keys.push(format!("node_modules/{name}"));
                let mut deps = serde_json::Map::new();
                if level + 1 < depth {
                    deps.insert(format!("layer-{}-a", level + 1), serde_json::json!("1.0.0"));
                    deps.insert(format!("layer-{}-b", level + 1), serde_json::json!("1.0.0"));
                }
                packages.insert(
                    format!("apps/app/node_modules/{name}"),
                    serde_json::json!({"version": "1.0.0", "dependencies": deps}),
                );
                lock_keys.push(format!("apps/app/node_modules/{name}"));
            }
        }
        let json = serde_json::json!({
            "lockfileVersion": 3,
            "requires": true,
            "packages": packages,
        });
        let lockfile = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap();

        let pruned = lockfile
            .subgraph(&["apps/app".to_string()], &lock_keys)
            .unwrap();
        let encoded = pruned.encode().unwrap();
        let reparsed: NpmLockfile = NpmLockfile::load(&encoded).unwrap();

        assert_eq!(
            reparsed
                .packages
                .get("node_modules/promoted")
                .and_then(|p| p.version.as_deref()),
            Some("1.0.0"),
            "promoted package should move to the root slot"
        );
        for level in 0..depth {
            for side in ["a", "b"] {
                let name = format!("layer-{level}-{side}");
                assert_eq!(
                    reparsed
                        .packages
                        .get(&format!("node_modules/promoted/node_modules/{name}"))
                        .and_then(|p| p.version.as_deref()),
                    Some("1.0.0"),
                    "shared {name} should be placed once under the promoted package"
                );
                assert_eq!(
                    reparsed
                        .packages
                        .get(&format!("node_modules/{name}"))
                        .and_then(|p| p.version.as_deref()),
                    Some("0.0.1"),
                    "retained root {name} must keep its incompatible version"
                );
            }
        }
        assert!(
            reparsed.packages.len() < 10 * depth,
            "pruned lockfile grew to {} entries for depth {depth}",
            reparsed.packages.len()
        );
    }

    #[test]
    fn scoped_package_with_node_modules_suffix_in_scope_resolves() {
        let json = serde_json::json!({
            "lockfileVersion": 3,
            "packages": {
                "": {"dependencies": {"@acme-node_modules/utils": "1.0.0"}},
                "node_modules/@acme-node_modules/utils": {"version": "1.0.0"},
                "packages/app": {"dependencies": {"@acme-node_modules/utils": "1.0.0"}},
                "packages/app/node_modules/@acme-node_modules/utils": {"version": "2.0.0"}
            }
        });
        let lockfile = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap();

        let root = lockfile.all_dependencies("").unwrap().unwrap();
        assert_eq!(
            root.get("node_modules/@acme-node_modules/utils")
                .map(String::as_str),
            Some("1.0.0")
        );
        let app = lockfile.all_dependencies("packages/app").unwrap().unwrap();
        assert_eq!(
            app.get("packages/app/node_modules/@acme-node_modules/utils")
                .map(String::as_str),
            Some("2.0.0")
        );

        let view = crate::view(&lockfile).unwrap();
        let root = view
            .importers()
            .iter()
            .find(|importer| importer.path == ".")
            .unwrap();
        assert_eq!(root.dependencies.len(), 1);
        assert_eq!(
            root.dependencies[0].target,
            crate::diff::ViewTarget::Package("node_modules/@acme-node_modules/utils".into())
        );
        let app = view
            .importers()
            .iter()
            .find(|importer| importer.path == "packages/app")
            .unwrap();
        assert_eq!(app.dependencies.len(), 1);
        assert_eq!(
            app.dependencies[0].target,
            crate::diff::ViewTarget::Package(
                "packages/app/node_modules/@acme-node_modules/utils".into()
            )
        );
    }

    #[test]
    fn install_path_beyond_depth_limit_is_rejected() {
        let key = vec!["a"; MAX_INSTALL_DEPTH + 1].join("/");
        let mut packages = serde_json::Map::new();
        packages.insert(String::new(), serde_json::json!({}));
        packages.insert(key, serde_json::json!({"version": "1.0.0"}));
        let json = serde_json::json!({"lockfileVersion": 3, "packages": packages});
        let error = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap_err();
        assert!(matches!(error, Error::NpmInstallDepth));
    }

    #[test]
    fn deep_install_path_with_many_unresolved_deps_hits_resolution_budget() {
        let key = vec!["node_modules/a"; MAX_INSTALL_DEPTH / 2].join("/");
        let mut deps = serde_json::Map::new();
        for i in 0..8_000 {
            deps.insert(format!("missing-{i}"), serde_json::json!("1.0.0"));
        }
        let mut packages = serde_json::Map::new();
        packages.insert(String::new(), serde_json::json!({}));
        packages.insert(key.clone(), serde_json::json!({"dependencies": deps}));
        let json = serde_json::json!({"lockfileVersion": 3, "packages": packages});
        let lockfile = NpmLockfile::load(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(matches!(lockfile.diff_view(), Err(Error::NpmResolveBudget)));
        assert!(matches!(
            lockfile.all_dependencies(&key),
            Err(Error::NpmResolveBudget)
        ));
    }
}
