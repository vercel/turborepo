use std::{
    any::Any,
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use rustc_hash::FxHashMap;
use semver::Version;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor},
    ser::SerializeMap,
};
use turbopath::RelativeUnixPathBuf;

use super::{Error, LockfileVersion, SupportedLockfileVersion, dep_path::DepPath};

// A child module of `data` so it can construct the private lockfile structs.
// The file lives at `data_fast_parse.rs` instead of the default
// `data/fast_parse.rs` because the repo-root .gitignore ignores any path
// segment named `data`.
#[path = "data_fast_parse.rs"]
mod fast_parse;
#[path = "next/mod.rs"]
mod next;

type Map<K, V> = std::collections::BTreeMap<K, V>;

type Packages = BTreeMap<String, PackageSnapshot>;
type Snapshots = BTreeMap<String, PackageSnapshotV7>;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PnpmLockfile {
    lockfile_version: LockfileVersion,
    #[serde(skip)]
    cached_version: SupportedLockfileVersion,
    #[serde(skip)]
    leading_documents: Vec<serde_yaml_ng::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    settings: Option<LockfileSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalogs: Option<Map<String, Map<String, Dependency>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pnpmfile_checksum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    never_built_dependencies: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    only_built_dependencies: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ignored_optional_dependencies: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    overrides: Option<Map<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    package_extensions_checksum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    patched_dependencies: Option<Map<String, PatchFile>>,
    // Single-project lockfiles (a repo without workspaces, or every workspace
    // under `shared-workspace-lockfile=false`) store the project snapshot at
    // the root instead of under `importers["."]`. Lockfile 5.x (pnpm 6 and 7)
    // writes resolved versions as strings next to a `specifiers` map;
    // lockfile 6.0 (pnpm 8) writes `{specifier, version}` entries like an
    // importer. Lockfile 9.0 always writes `importers`. These fields are
    // normalized into an importer immediately after parsing.
    #[serde(default, skip_serializing)]
    specifiers: Option<Map<String, String>>,
    #[serde(default, skip_serializing)]
    dependencies: Option<Map<String, RootDependency>>,
    #[serde(default, rename = "optionalDependencies", skip_serializing)]
    optional_dependencies: Option<Map<String, RootDependency>>,
    #[serde(default, rename = "devDependencies", skip_serializing)]
    dev_dependencies: Option<Map<String, RootDependency>>,
    #[serde(default, rename = "dependenciesMeta", skip_serializing)]
    root_dependencies_meta: Option<Map<String, DependenciesMeta>>,
    #[serde(default)]
    importers: BTreeMap<String, ProjectSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    packages: Option<Packages>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshots: Option<Snapshots>,
    #[serde(skip)]
    dependency_index: FxHashMap<String, DepIndexEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<Map<String, String>>,
    #[serde(skip)]
    format: Format,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum Format {
    #[default]
    Suffixed,
    Next(std::sync::Arc<next::NextLockfile>),
    MergedNext,
}

/// Per-key lookup entry built once after parse so the hot resolution paths
/// (`has_package`, `package_version`, `all_dependencies`) are O(1) hash
/// probes instead of `BTreeMap` walks over long dependency-path keys.
///
/// `deps` stays a `BTreeMap` deliberately: its iteration order feeds the
/// closure walk and must be deterministic across processes.
#[derive(Debug, Default, PartialEq, Eq, Clone)]
struct DepIndexEntry {
    deps: BTreeMap<String, String>,
    in_packages: bool,
    in_snapshots: bool,
    version: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) enum PatchFile {
    PathAndHash {
        // This should be a RelativeUnixPathBuf, but since that might cause unnecessary
        // parse failures we wait until access to validate.
        path: String,
        hash: String,
    },
    Hash(String),
}

impl PatchFile {
    fn hash(&self) -> &str {
        match self {
            Self::PathAndHash { hash, .. } | Self::Hash(hash) => hash,
        }
    }

    fn path(&self) -> Option<&str> {
        match self {
            Self::PathAndHash { path, .. } => Some(path),
            Self::Hash(_) => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) struct ProjectSnapshot {
    dependencies: DependencyInfo,
    dependencies_meta: Option<Map<String, DependenciesMeta>>,
    publish_directory: Option<String>,
}

impl ProjectSnapshot {
    fn empty(is_v6: bool) -> Self {
        Self {
            dependencies: if is_v6 {
                DependencyInfo::V6 {
                    dependencies: None,
                    optional_dependencies: None,
                    dev_dependencies: None,
                }
            } else {
                DependencyInfo::PreV6 {
                    specifiers: None,
                    dependencies: None,
                    optional_dependencies: None,
                    dev_dependencies: None,
                }
            },
            dependencies_meta: None,
            publish_directory: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) enum DependencyInfo {
    PreV6 {
        specifiers: Option<Map<String, String>>,
        dependencies: Option<Map<String, String>>,
        optional_dependencies: Option<Map<String, String>>,
        dev_dependencies: Option<Map<String, String>>,
    },
    V6 {
        dependencies: Option<Map<String, Dependency>>,
        optional_dependencies: Option<Map<String, Dependency>>,
        dev_dependencies: Option<Map<String, Dependency>>,
    },
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone)]
pub(crate) struct Dependency {
    specifier: String,
    version: String,
}

/// One entry of a root-level dependency section in a single-project
/// lockfile. Lockfile 5.x stores the resolved version as a string, lockfile
/// 6.0 stores `{specifier, version}`.
#[derive(Debug, PartialEq, Eq, Clone)]
enum RootDependency {
    Version(String),
    Full(Dependency),
}

/// Convert one root dependency section of a single-project lockfile into the
/// importer representation for its version. `pick` accepts the entry shape
/// the version writes; any other shape is a hand-edited or corrupt file.
fn root_section<T>(
    section: &'static str,
    entries: Option<Map<String, RootDependency>>,
    version: &str,
    pick: impl Fn(RootDependency) -> Option<T>,
) -> Result<Option<Map<String, T>>, Error> {
    entries
        .map(|entries| {
            entries
                .into_iter()
                .map(|(name, entry)| match pick(entry) {
                    Some(value) => Ok((name, value)),
                    None => Err(Error::RootDependencyShape {
                        section,
                        name,
                        version: version.to_owned(),
                    }),
                })
                .collect()
        })
        .transpose()
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) struct PackageSnapshot {
    resolution: PackageResolution,
    id: Option<String>,

    name: Option<String>,
    version: Option<String>,

    // In lockfile v7, this portion of package is stored in the top level
    // `snapshots` map as opposed to being stored inline.
    snapshot: PackageSnapshotV7,

    patched: Option<bool>,

    other: Map<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PackageSnapshotV7 {
    #[serde(skip_serializing_if = "is_false", default)]
    optional: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    dependencies: Option<Map<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    optional_dependencies: Option<Map<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transitive_peer_dependencies: Option<Vec<String>>,
}

fn is_false(val: &bool) -> bool {
    !val
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone)]
pub(crate) struct DependenciesMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    injected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    patch: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) struct PackageResolution {
    // Type field, cannot use serde(tag) due to tarball having an empty type field
    // tarball -> none
    // directory -> 'directory'
    // git repository -> 'git'
    // runtime (pnpm devEngines download) -> 'variations'
    type_field: Option<String>,
    // Tarball fields
    integrity: Option<String>,
    tarball: Option<String>,
    // Directory fields
    directory: Option<String>,
    // Git repository fields
    repo: Option<String>,
    commit: Option<String>,
    // Catch-all for resolution shapes we don't model with dedicated fields.
    // The `runtime:` protocol (pnpm `devEngines.runtime` with
    // `onFail: "download"`) emits a `type: variations` resolution whose
    // `variants` list nests full per-platform binary resolutions. Without an
    // opaque passthrough here those fields would be silently dropped when the
    // pruned lockfile is re-serialized.
    other: Map<String, serde_yaml_ng::Value>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct LockfileSettings {
    auto_install_peers: Option<bool>,
    exclude_links_from_lockfile: Option<bool>,
    inject_workspace_packages: Option<bool>,
    dedupe_peers: Option<bool>,
    peers_suffix_max_length: Option<u32>,
    // Catch-all for settings we don't model with dedicated fields. pnpm
    // compares every key in this block against the active config, so with
    // `lockfile.includeResolutionSettings` (autoDedupe, dedupePeerDependents,
    // ...) dropping any of them makes `pnpm install --frozen-lockfile` on the
    // pruned output fail with ERR_PNPM_LOCKFILE_CONFIG_MISMATCH.
    other: Map<String, serde_yaml_ng::Value>,
}

impl Serialize for PatchFile {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::PathAndHash { path, hash } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("path", path)?;
                map.serialize_entry("hash", hash)?;
                map.end()
            }
            Self::Hash(hash) => serializer.serialize_str(hash),
        }
    }
}

impl<'de> Deserialize<'de> for PatchFile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PatchFileVisitor;

        impl<'de> Visitor<'de> for PatchFileVisitor {
            type Value = PatchFile;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or a map with path and hash")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(PatchFile::Hash(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(PatchFile::Hash(value))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut path = None;
                let mut hash = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "path" => {
                            if path.is_some() {
                                return Err(de::Error::duplicate_field("path"));
                            }
                            path = Some(map.next_value::<String>()?);
                        }
                        "hash" => {
                            if hash.is_some() {
                                return Err(de::Error::duplicate_field("hash"));
                            }
                            hash = Some(map.next_value::<String>()?);
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(PatchFile::PathAndHash {
                    path: path.ok_or_else(|| de::Error::missing_field("path"))?,
                    hash: hash.ok_or_else(|| de::Error::missing_field("hash"))?,
                })
            }
        }

        deserializer.deserialize_any(PatchFileVisitor)
    }
}

impl Serialize for ProjectSnapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut len =
            self.dependencies_meta.is_some() as usize + self.publish_directory.is_some() as usize;
        match &self.dependencies {
            DependencyInfo::PreV6 {
                specifiers,
                dependencies,
                optional_dependencies,
                dev_dependencies,
            } => {
                len += specifiers.is_some() as usize
                    + dependencies.is_some() as usize
                    + optional_dependencies.is_some() as usize
                    + dev_dependencies.is_some() as usize;
                let mut map = serializer.serialize_map(Some(len))?;
                if let Some(value) = specifiers {
                    map.serialize_entry("specifiers", value)?;
                }
                if let Some(value) = dependencies {
                    map.serialize_entry("dependencies", value)?;
                }
                if let Some(value) = optional_dependencies {
                    map.serialize_entry("optionalDependencies", value)?;
                }
                if let Some(value) = dev_dependencies {
                    map.serialize_entry("devDependencies", value)?;
                }
                self.serialize_project_tail(&mut map)?;
                map.end()
            }
            DependencyInfo::V6 {
                dependencies,
                optional_dependencies,
                dev_dependencies,
            } => {
                len += dependencies.is_some() as usize
                    + optional_dependencies.is_some() as usize
                    + dev_dependencies.is_some() as usize;
                let mut map = serializer.serialize_map(Some(len))?;
                if let Some(value) = dependencies {
                    map.serialize_entry("dependencies", value)?;
                }
                if let Some(value) = optional_dependencies {
                    map.serialize_entry("optionalDependencies", value)?;
                }
                if let Some(value) = dev_dependencies {
                    map.serialize_entry("devDependencies", value)?;
                }
                self.serialize_project_tail(&mut map)?;
                map.end()
            }
        }
    }
}

impl ProjectSnapshot {
    fn serialize_project_tail<S: SerializeMap>(&self, map: &mut S) -> Result<(), S::Error> {
        if let Some(value) = &self.dependencies_meta {
            map.serialize_entry("dependenciesMeta", value)?;
        }
        if let Some(value) = &self.publish_directory {
            map.serialize_entry("publishDirectory", value)?;
        }
        Ok(())
    }
}

struct MaybeString(Option<String>);

impl<'de> Deserialize<'de> for MaybeString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MaybeStringVisitor;

        impl<'de> Visitor<'de> for MaybeStringVisitor {
            type Value = MaybeString;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("any value")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(MaybeString(Some(value.to_owned())))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(MaybeString(Some(value)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                MaybeString::deserialize(deserializer)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeString(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_key::<IgnoredAny>()?.is_some() {
                    map.next_value::<IgnoredAny>()?;
                }
                Ok(MaybeString(None))
            }
        }

        deserializer.deserialize_any(MaybeStringVisitor)
    }
}

enum ParsedStringMap {
    Valid(Map<String, String>),
    Invalid,
}

impl<'de> Deserialize<'de> for ParsedStringMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ParsedStringMapVisitor;

        impl<'de> Visitor<'de> for ParsedStringMapVisitor {
            type Value = ParsedStringMap;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a map of strings")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut result = Map::new();
                let mut invalid = false;
                while let Some(key) = map.next_key::<MaybeString>()? {
                    let value = map.next_value::<MaybeString>()?;
                    match (key.0, value.0) {
                        (Some(key), Some(value)) => {
                            result.insert(key, value);
                        }
                        _ => invalid = true,
                    }
                }
                Ok(if invalid {
                    ParsedStringMap::Invalid
                } else {
                    ParsedStringMap::Valid(result)
                })
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ParsedStringMap::Invalid)
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ParsedStringMap::Invalid)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ParsedStringMap::Invalid)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ParsedStringMap::Invalid)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ParsedStringMap::Invalid)
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ParsedStringMap::Invalid)
            }

            fn visit_string<E: de::Error>(self, _: String) -> Result<Self::Value, E> {
                Ok(ParsedStringMap::Invalid)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(ParsedStringMap::Invalid)
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                ParsedStringMap::deserialize(deserializer)
            }
        }

        deserializer.deserialize_any(ParsedStringMapVisitor)
    }
}

enum ParsedDepValue {
    String(String),
    Dependency(Dependency),
    Invalid,
}

impl<'de> Deserialize<'de> for ParsedDepValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ParsedDepValueVisitor;

        impl<'de> Visitor<'de> for ParsedDepValueVisitor {
            type Value = ParsedDepValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or dependency map")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(ParsedDepValue::String(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(ParsedDepValue::String(value))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut specifier = None;
                let mut version = None;
                let mut invalid = false;
                while let Some(key) = map.next_key::<MaybeString>()? {
                    match key.0.as_deref() {
                        Some("specifier") => {
                            let value = map.next_value::<MaybeString>()?;
                            if specifier.is_some() {
                                invalid = true;
                            } else if let Some(value) = value.0 {
                                specifier = Some(value);
                            } else {
                                invalid = true;
                            }
                        }
                        Some("version") => {
                            let value = map.next_value::<MaybeString>()?;
                            if version.is_some() {
                                invalid = true;
                            } else if let Some(value) = value.0 {
                                version = Some(value);
                            } else {
                                invalid = true;
                            }
                        }
                        _ => {
                            if key.0.is_none() {
                                invalid = true;
                            }
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                match (invalid, specifier, version) {
                    (false, Some(specifier), Some(version)) => {
                        Ok(ParsedDepValue::Dependency(Dependency {
                            specifier,
                            version,
                        }))
                    }
                    _ => Ok(ParsedDepValue::Invalid),
                }
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ParsedDepValue::Invalid)
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ParsedDepValue::Invalid)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ParsedDepValue::Invalid)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ParsedDepValue::Invalid)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ParsedDepValue::Invalid)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(ParsedDepValue::Invalid)
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                ParsedDepValue::deserialize(deserializer)
            }
        }

        deserializer.deserialize_any(ParsedDepValueVisitor)
    }
}

enum ParsedDepSection {
    Empty,
    Strings(Map<String, String>),
    Structured(Map<String, Dependency>),
    Invalid,
}

impl<'de> Deserialize<'de> for ParsedDepSection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ParsedDepSectionVisitor;

        impl<'de> Visitor<'de> for ParsedDepSectionVisitor {
            type Value = ParsedDepSection;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a dependency map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut strings = Map::new();
                let mut structured = Map::new();
                let mut saw_strings = false;
                let mut saw_structured = false;
                let mut invalid = false;
                while let Some(key) = map.next_key::<MaybeString>()? {
                    let value = map.next_value::<ParsedDepValue>()?;
                    let Some(key) = key.0 else {
                        invalid = true;
                        continue;
                    };
                    match value {
                        ParsedDepValue::String(value) => {
                            saw_strings = true;
                            strings.insert(key, value);
                        }
                        ParsedDepValue::Dependency(value) => {
                            saw_structured = true;
                            structured.insert(key, value);
                        }
                        ParsedDepValue::Invalid => invalid = true,
                    }
                }
                Ok(if invalid || (saw_strings && saw_structured) {
                    ParsedDepSection::Invalid
                } else if saw_structured {
                    ParsedDepSection::Structured(structured)
                } else if saw_strings {
                    ParsedDepSection::Strings(strings)
                } else {
                    ParsedDepSection::Empty
                })
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ParsedDepSection::Invalid)
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ParsedDepSection::Invalid)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ParsedDepSection::Invalid)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ParsedDepSection::Invalid)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ParsedDepSection::Invalid)
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ParsedDepSection::Invalid)
            }

            fn visit_string<E: de::Error>(self, _: String) -> Result<Self::Value, E> {
                Ok(ParsedDepSection::Invalid)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(ParsedDepSection::Invalid)
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                ParsedDepSection::deserialize(deserializer)
            }
        }

        deserializer.deserialize_any(ParsedDepSectionVisitor)
    }
}

impl<'de> Deserialize<'de> for ProjectSnapshot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ProjectSnapshotVisitor;

        impl<'de> Visitor<'de> for ProjectSnapshotVisitor {
            type Value = ProjectSnapshot;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("struct ProjectSnapshot")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut specifiers = None;
                let mut seen_specifiers = false;
                let mut dependencies = None;
                let mut seen_dependencies = false;
                let mut optional_dependencies = None;
                let mut seen_optional_dependencies = false;
                let mut dev_dependencies = None;
                let mut seen_dev_dependencies = false;
                let mut dependencies_meta = None;
                let mut seen_dependencies_meta = false;
                let mut publish_directory = None;
                let mut seen_publish_directory = false;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "specifiers" => {
                            if seen_specifiers {
                                return Err(de::Error::duplicate_field("specifiers"));
                            }
                            seen_specifiers = true;
                            specifiers = map.next_value::<Option<ParsedStringMap>>()?;
                        }
                        "dependencies" => {
                            if seen_dependencies {
                                return Err(de::Error::duplicate_field("dependencies"));
                            }
                            seen_dependencies = true;
                            dependencies = map.next_value::<Option<ParsedDepSection>>()?;
                        }
                        "optionalDependencies" => {
                            if seen_optional_dependencies {
                                return Err(de::Error::duplicate_field("optionalDependencies"));
                            }
                            seen_optional_dependencies = true;
                            optional_dependencies = map.next_value::<Option<ParsedDepSection>>()?;
                        }
                        "devDependencies" => {
                            if seen_dev_dependencies {
                                return Err(de::Error::duplicate_field("devDependencies"));
                            }
                            seen_dev_dependencies = true;
                            dev_dependencies = map.next_value::<Option<ParsedDepSection>>()?;
                        }
                        "dependenciesMeta" => {
                            if seen_dependencies_meta {
                                return Err(de::Error::duplicate_field("dependenciesMeta"));
                            }
                            seen_dependencies_meta = true;
                            dependencies_meta =
                                map.next_value::<Option<Map<String, DependenciesMeta>>>()?;
                        }
                        "publishDirectory" => {
                            if seen_publish_directory {
                                return Err(de::Error::duplicate_field("publishDirectory"));
                            }
                            seen_publish_directory = true;
                            publish_directory = map.next_value::<Option<String>>()?;
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                let specifiers_valid = !matches!(specifiers, Some(ParsedStringMap::Invalid));
                let sections_ok = |allow_strings: bool| {
                    [&dependencies, &optional_dependencies, &dev_dependencies]
                        .into_iter()
                        .all(|section| match section {
                            None => true,
                            Some(ParsedDepSection::Empty) => true,
                            Some(ParsedDepSection::Strings(_)) => allow_strings,
                            Some(ParsedDepSection::Structured(_)) => !allow_strings,
                            Some(ParsedDepSection::Invalid) => false,
                        })
                };
                let pre_v6_ok = specifiers_valid && sections_ok(true);
                let v6_ok = sections_ok(false);

                let dependencies = if pre_v6_ok {
                    let to_strings = |section| match section {
                        None => None,
                        Some(ParsedDepSection::Empty) => Some(Map::new()),
                        Some(ParsedDepSection::Strings(map)) => Some(map),
                        _ => None,
                    };
                    let specifiers = match specifiers {
                        Some(ParsedStringMap::Valid(map)) => Some(map),
                        _ => None,
                    };
                    DependencyInfo::PreV6 {
                        specifiers,
                        dependencies: to_strings(dependencies),
                        optional_dependencies: to_strings(optional_dependencies),
                        dev_dependencies: to_strings(dev_dependencies),
                    }
                } else if v6_ok {
                    let to_structured = |section| match section {
                        None => None,
                        Some(ParsedDepSection::Empty) => Some(Map::new()),
                        Some(ParsedDepSection::Structured(map)) => Some(map),
                        _ => None,
                    };
                    DependencyInfo::V6 {
                        dependencies: to_structured(dependencies),
                        optional_dependencies: to_structured(optional_dependencies),
                        dev_dependencies: to_structured(dev_dependencies),
                    }
                } else {
                    return Err(de::Error::custom(
                        "data did not match any variant of untagged enum DependencyInfo",
                    ));
                };

                Ok(ProjectSnapshot {
                    dependencies,
                    dependencies_meta,
                    publish_directory,
                })
            }
        }

        deserializer.deserialize_map(ProjectSnapshotVisitor)
    }
}

impl Serialize for PackageSnapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = 1
            + self.id.is_some() as usize
            + self.name.is_some() as usize
            + self.version.is_some() as usize
            + self.snapshot.optional as usize
            + self.snapshot.dependencies.is_some() as usize
            + self.snapshot.optional_dependencies.is_some() as usize
            + self.snapshot.transitive_peer_dependencies.is_some() as usize
            + self.patched.is_some() as usize
            + self.other.len();
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("resolution", &self.resolution)?;
        if let Some(value) = &self.id {
            map.serialize_entry("id", value)?;
        }
        if let Some(value) = &self.name {
            map.serialize_entry("name", value)?;
        }
        if let Some(value) = &self.version {
            map.serialize_entry("version", value)?;
        }
        if self.snapshot.optional {
            map.serialize_entry("optional", &true)?;
        }
        if let Some(value) = &self.snapshot.dependencies {
            map.serialize_entry("dependencies", value)?;
        }
        if let Some(value) = &self.snapshot.optional_dependencies {
            map.serialize_entry("optionalDependencies", value)?;
        }
        if let Some(value) = &self.snapshot.transitive_peer_dependencies {
            map.serialize_entry("transitivePeerDependencies", value)?;
        }
        if let Some(value) = &self.patched {
            map.serialize_entry("patched", value)?;
        }
        for (key, value) in &self.other {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for PackageSnapshot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PackageSnapshotVisitor;

        impl<'de> Visitor<'de> for PackageSnapshotVisitor {
            type Value = PackageSnapshot;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("struct PackageSnapshot")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut resolution = None;
                let mut id = None;
                let mut name = None;
                let mut version = None;
                let mut optional = None;
                let mut dependencies = None;
                let mut optional_dependencies = None;
                let mut transitive_peer_dependencies = None;
                let mut patched = None;
                let mut other = Map::new();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "resolution" => {
                            if resolution.is_some() {
                                return Err(de::Error::duplicate_field("resolution"));
                            }
                            resolution = Some(map.next_value::<PackageResolution>()?);
                        }
                        "id" => {
                            if id.is_some() {
                                return Err(de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value::<Option<String>>()?);
                        }
                        "name" => {
                            if name.is_some() {
                                return Err(de::Error::duplicate_field("name"));
                            }
                            name = Some(map.next_value::<Option<String>>()?);
                        }
                        "version" => {
                            if version.is_some() {
                                return Err(de::Error::duplicate_field("version"));
                            }
                            version = Some(map.next_value::<Option<String>>()?);
                        }
                        "optional" => {
                            if optional.is_some() {
                                return Err(de::Error::duplicate_field("optional"));
                            }
                            optional = Some(map.next_value::<bool>()?);
                        }
                        "dependencies" => {
                            if dependencies.is_some() {
                                return Err(de::Error::duplicate_field("dependencies"));
                            }
                            dependencies = Some(map.next_value::<Option<Map<String, String>>>()?);
                        }
                        "optionalDependencies" => {
                            if optional_dependencies.is_some() {
                                return Err(de::Error::duplicate_field("optionalDependencies"));
                            }
                            optional_dependencies =
                                Some(map.next_value::<Option<Map<String, String>>>()?);
                        }
                        "transitivePeerDependencies" => {
                            if transitive_peer_dependencies.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "transitivePeerDependencies",
                                ));
                            }
                            transitive_peer_dependencies =
                                Some(map.next_value::<Option<Vec<String>>>()?);
                        }
                        "patched" => {
                            if patched.is_some() {
                                return Err(de::Error::duplicate_field("patched"));
                            }
                            patched = Some(map.next_value::<Option<bool>>()?);
                        }
                        _ => {
                            other.insert(key, map.next_value::<serde_yaml_ng::Value>()?);
                        }
                    }
                }

                Ok(PackageSnapshot {
                    resolution: resolution.ok_or_else(|| de::Error::missing_field("resolution"))?,
                    id: id.unwrap_or(None),
                    name: name.unwrap_or(None),
                    version: version.unwrap_or(None),
                    snapshot: PackageSnapshotV7 {
                        optional: optional.unwrap_or(false),
                        dependencies: dependencies.unwrap_or(None),
                        optional_dependencies: optional_dependencies.unwrap_or(None),
                        transitive_peer_dependencies: transitive_peer_dependencies.unwrap_or(None),
                    },
                    patched: patched.unwrap_or(None),
                    other,
                })
            }
        }

        deserializer.deserialize_map(PackageSnapshotVisitor)
    }
}

impl Serialize for PackageResolution {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = self.type_field.is_some() as usize
            + self.integrity.is_some() as usize
            + self.tarball.is_some() as usize
            + self.directory.is_some() as usize
            + self.repo.is_some() as usize
            + self.commit.is_some() as usize
            + self.other.len();
        let mut map = serializer.serialize_map(Some(len))?;
        if let Some(value) = &self.type_field {
            map.serialize_entry("type", value)?;
        }
        if let Some(value) = &self.integrity {
            map.serialize_entry("integrity", value)?;
        }
        if let Some(value) = &self.tarball {
            map.serialize_entry("tarball", value)?;
        }
        if let Some(value) = &self.directory {
            map.serialize_entry("directory", value)?;
        }
        if let Some(value) = &self.repo {
            map.serialize_entry("repo", value)?;
        }
        if let Some(value) = &self.commit {
            map.serialize_entry("commit", value)?;
        }
        for (key, value) in &self.other {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for PackageResolution {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PackageResolutionVisitor;

        impl<'de> Visitor<'de> for PackageResolutionVisitor {
            type Value = PackageResolution;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("struct PackageResolution")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut type_field = None;
                let mut integrity = None;
                let mut tarball = None;
                let mut directory = None;
                let mut repo = None;
                let mut commit = None;
                let mut other = Map::new();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            if type_field.is_some() {
                                return Err(de::Error::duplicate_field("type"));
                            }
                            type_field = Some(map.next_value::<Option<String>>()?);
                        }
                        "integrity" => {
                            if integrity.is_some() {
                                return Err(de::Error::duplicate_field("integrity"));
                            }
                            integrity = Some(map.next_value::<Option<String>>()?);
                        }
                        "tarball" => {
                            if tarball.is_some() {
                                return Err(de::Error::duplicate_field("tarball"));
                            }
                            tarball = Some(map.next_value::<Option<String>>()?);
                        }
                        "directory" => {
                            if directory.is_some() {
                                return Err(de::Error::duplicate_field("directory"));
                            }
                            directory = Some(map.next_value::<Option<String>>()?);
                        }
                        "repo" => {
                            if repo.is_some() {
                                return Err(de::Error::duplicate_field("repo"));
                            }
                            repo = Some(map.next_value::<Option<String>>()?);
                        }
                        "commit" => {
                            if commit.is_some() {
                                return Err(de::Error::duplicate_field("commit"));
                            }
                            commit = Some(map.next_value::<Option<String>>()?);
                        }
                        _ => {
                            other.insert(key, map.next_value::<serde_yaml_ng::Value>()?);
                        }
                    }
                }

                Ok(PackageResolution {
                    type_field: type_field.unwrap_or(None),
                    integrity: integrity.unwrap_or(None),
                    tarball: tarball.unwrap_or(None),
                    directory: directory.unwrap_or(None),
                    repo: repo.unwrap_or(None),
                    commit: commit.unwrap_or(None),
                    other,
                })
            }
        }

        deserializer.deserialize_map(PackageResolutionVisitor)
    }
}

impl Serialize for LockfileSettings {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = 2
            + self.inject_workspace_packages.is_some() as usize
            + self.dedupe_peers.is_some() as usize
            + self.peers_suffix_max_length.is_some() as usize
            + self.other.len();
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("autoInstallPeers", &self.auto_install_peers)?;
        map.serialize_entry(
            "excludeLinksFromLockfile",
            &self.exclude_links_from_lockfile,
        )?;
        if let Some(value) = &self.inject_workspace_packages {
            map.serialize_entry("injectWorkspacePackages", value)?;
        }
        if let Some(value) = &self.dedupe_peers {
            map.serialize_entry("dedupePeers", value)?;
        }
        if let Some(value) = &self.peers_suffix_max_length {
            map.serialize_entry("peersSuffixMaxLength", value)?;
        }
        for (key, value) in &self.other {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for LockfileSettings {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LockfileSettingsVisitor;

        impl<'de> Visitor<'de> for LockfileSettingsVisitor {
            type Value = LockfileSettings;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("struct LockfileSettings")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut auto_install_peers = None;
                let mut exclude_links_from_lockfile = None;
                let mut inject_workspace_packages = None;
                let mut dedupe_peers = None;
                let mut peers_suffix_max_length = None;
                let mut other = Map::new();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "autoInstallPeers" => {
                            if auto_install_peers.is_some() {
                                return Err(de::Error::duplicate_field("autoInstallPeers"));
                            }
                            auto_install_peers = Some(map.next_value::<Option<bool>>()?);
                        }
                        "excludeLinksFromLockfile" => {
                            if exclude_links_from_lockfile.is_some() {
                                return Err(de::Error::duplicate_field("excludeLinksFromLockfile"));
                            }
                            exclude_links_from_lockfile = Some(map.next_value::<Option<bool>>()?);
                        }
                        "injectWorkspacePackages" => {
                            if inject_workspace_packages.is_some() {
                                return Err(de::Error::duplicate_field("injectWorkspacePackages"));
                            }
                            inject_workspace_packages = Some(map.next_value::<Option<bool>>()?);
                        }
                        "dedupePeers" => {
                            if dedupe_peers.is_some() {
                                return Err(de::Error::duplicate_field("dedupePeers"));
                            }
                            dedupe_peers = Some(map.next_value::<Option<bool>>()?);
                        }
                        "peersSuffixMaxLength" => {
                            if peers_suffix_max_length.is_some() {
                                return Err(de::Error::duplicate_field("peersSuffixMaxLength"));
                            }
                            peers_suffix_max_length = Some(map.next_value::<Option<u32>>()?);
                        }
                        _ => {
                            other.insert(key, map.next_value::<serde_yaml_ng::Value>()?);
                        }
                    }
                }

                Ok(LockfileSettings {
                    auto_install_peers: auto_install_peers.unwrap_or(None),
                    exclude_links_from_lockfile: exclude_links_from_lockfile.unwrap_or(None),
                    inject_workspace_packages: inject_workspace_packages.unwrap_or(None),
                    dedupe_peers: dedupe_peers.unwrap_or(None),
                    peers_suffix_max_length: peers_suffix_max_length.unwrap_or(None),
                    other,
                })
            }
        }

        deserializer.deserialize_map(LockfileSettingsVisitor)
    }
}

impl<'de> Deserialize<'de> for RootDependency {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RootDependencyVisitor;

        impl<'de> Visitor<'de> for RootDependencyVisitor {
            type Value = RootDependency;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or dependency map")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(RootDependency::Version(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(RootDependency::Version(value))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                Dependency::deserialize(de::value::MapAccessDeserializer::new(map))
                    .map(RootDependency::Full)
            }
        }

        deserializer.deserialize_any(RootDependencyVisitor)
    }
}

impl PnpmLockfile {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, crate::Error> {
        if next::declares_next_format(bytes) {
            return next::NextLockfile::read(bytes);
        }
        // Machine-generated pnpm lockfiles parse on a fast event-driven path
        // (~2x the scanner throughput of the serde path). Inputs outside its
        // supported YAML subset — and malformed inputs — return `None` and
        // take the serde path below, which either handles them (e.g. multi-
        // document lockfiles) or reports a proper error.
        if let Some(mut this) = fast_parse::parse(bytes) {
            this.cached_version = this.compute_version();
            this.build_dependency_index();
            return Ok(this);
        }

        tracing::debug!("pnpm lockfile outside fast-parse subset; using serde path");
        Self::from_bytes_via_serde(bytes)
    }

    /// The serde-based parse path. Handles everything the fast path doesn't
    /// (multi-document lockfiles, exotic YAML) and produces proper errors
    /// for malformed input. Also serves as the correctness oracle for the
    /// fast path in tests.
    fn from_bytes_via_serde(bytes: &[u8]) -> Result<Self, crate::Error> {
        let mut documents = serde_yaml_ng::Deserializer::from_slice(bytes).peekable();
        let mut leading_documents = Vec::new();

        while let Some(document) = documents.next() {
            if documents.peek().is_some() {
                leading_documents.push(serde_yaml_ng::Value::deserialize(document)?);
                continue;
            }

            let mut this: Self = Self::deserialize(document)?;
            this.leading_documents = leading_documents;
            this.normalize_single_project_lockfile()?;
            this.cached_version = this.compute_version();
            this.build_dependency_index();
            return Ok(this);
        }

        let mut this: Self = serde_yaml_ng::from_slice(bytes)?;
        this.normalize_single_project_lockfile()?;
        this.cached_version = this.compute_version();
        this.build_dependency_index();
        Ok(this)
    }

    fn normalize_single_project_lockfile(&mut self) -> Result<(), Error> {
        if !self.importers.is_empty() {
            return Ok(());
        }

        let has_root_project = self.specifiers.is_some()
            || self.dependencies.is_some()
            || self.optional_dependencies.is_some()
            || self.dev_dependencies.is_some()
            || self.root_dependencies_meta.is_some();
        if !has_root_project {
            return Ok(());
        }

        let version = &self.lockfile_version.version;
        let dependencies = if self.is_v6() {
            let full = |entry| match entry {
                RootDependency::Full(dependency) => Some(dependency),
                RootDependency::Version(_) => None,
            };
            DependencyInfo::V6 {
                dependencies: root_section(
                    "dependencies",
                    self.dependencies.take(),
                    version,
                    full,
                )?,
                optional_dependencies: root_section(
                    "optionalDependencies",
                    self.optional_dependencies.take(),
                    version,
                    full,
                )?,
                dev_dependencies: root_section(
                    "devDependencies",
                    self.dev_dependencies.take(),
                    version,
                    full,
                )?,
            }
        } else {
            let resolved = |entry| match entry {
                RootDependency::Version(version) => Some(version),
                RootDependency::Full(_) => None,
            };
            DependencyInfo::PreV6 {
                specifiers: self.specifiers.take(),
                dependencies: root_section(
                    "dependencies",
                    self.dependencies.take(),
                    version,
                    resolved,
                )?,
                optional_dependencies: root_section(
                    "optionalDependencies",
                    self.optional_dependencies.take(),
                    version,
                    resolved,
                )?,
                dev_dependencies: root_section(
                    "devDependencies",
                    self.dev_dependencies.take(),
                    version,
                    resolved,
                )?,
            }
        };

        self.importers.insert(
            ".".to_string(),
            ProjectSnapshot {
                dependencies,
                dependencies_meta: self.root_dependencies_meta.take(),
                publish_directory: None,
            },
        );
        Ok(())
    }

    /// Merge per-workspace lockfiles into this lockfile.
    ///
    /// When pnpm is configured with `shared-workspace-lockfile=false`, each
    /// workspace gets its own `pnpm-lock.yaml` with only `"."` as an importer.
    /// This method takes those per-workspace lockfiles and merges their
    /// importers, packages, and snapshots into a single lockfile that
    /// turborepo can work with.
    ///
    /// `workspace_lockfiles` is a list of `(workspace_path, lockfile_bytes)`
    /// where `workspace_path` is the workspace's relative path from the
    /// repo root (e.g. "apps/web"). Conflicting package and snapshot keys
    /// are taken from the lexicographically first workspace path.
    pub fn merge_per_workspace_lockfiles(
        &mut self,
        workspace_lockfiles: &[(&str, &[u8])],
    ) -> Result<(), crate::Error> {
        // Workspace discovery order is nondeterministic. Since duplicate keys keep
        // the first value, sort before merging so identical inputs hash identically.
        let mut workspace_lockfiles = workspace_lockfiles.to_vec();
        workspace_lockfiles.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(b.1)));
        for (workspace_path, bytes) in workspace_lockfiles {
            let ws_lockfile = PnpmLockfile::from_bytes(bytes)?;
            if !matches!(ws_lockfile.format, Format::Suffixed) {
                self.format = Format::MergedNext;
            }

            // Re-key the "." importer to the workspace's relative path
            for (key, snapshot) in ws_lockfile.importers {
                let new_key = if key == "." {
                    workspace_path.to_string()
                } else {
                    key
                };
                self.importers.insert(new_key, snapshot);
            }

            // Merge packages
            if let Some(ws_packages) = ws_lockfile.packages {
                let packages = self.packages.get_or_insert_with(BTreeMap::new);
                for (key, pkg) in ws_packages {
                    packages.entry(key).or_insert(pkg);
                }
            }

            // Merge snapshots
            if let Some(ws_snapshots) = ws_lockfile.snapshots {
                let snapshots = self.snapshots.get_or_insert_with(BTreeMap::new);
                for (key, snap) in ws_snapshots {
                    snapshots.entry(key).or_insert(snap);
                }
            }
        }

        if !matches!(self.format, Format::Suffixed) {
            self.format = Format::MergedNext;
        }
        // Rebuild the dependency index after merging
        self.build_dependency_index();

        Ok(())
    }

    /// Same bytes as `serde_yaml_ng::to_string(self)`, with the large
    /// top-level sections serialized concurrently.
    ///
    /// The document is a block mapping whose entries are emitted at column
    /// zero, and serde_yaml_ng disables line wrapping, so each top-level entry
    /// serializes independently of the others: the document is the
    /// concatenation of single-entry documents in field order. The one piece
    /// of cross-entry state is libyaml's open-ended marker (`...` after a
    /// keep-chomped block scalar), so any section other than the last that
    /// ends with it falls back to the single-pass serializer.
    fn to_yaml(&self) -> Result<String, serde_yaml_ng::Error> {
        self.to_yaml_chunked(YAML_CHUNK_MIN_ENTRIES)
    }

    fn to_yaml_chunked(&self, chunk_min_entries: usize) -> Result<String, serde_yaml_ng::Error> {
        // Mirrors `PnpmLockfile`'s serialized fields up to `importers`, in
        // declaration order. The exhaustive destructuring below makes adding a
        // field to `PnpmLockfile` a compile error here until it is placed.
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Head<'a> {
            lockfile_version: &'a LockfileVersion,
            #[serde(skip_serializing_if = "Option::is_none")]
            settings: Option<&'a LockfileSettings>,
            #[serde(skip_serializing_if = "Option::is_none")]
            catalogs: Option<&'a Map<String, Map<String, Dependency>>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            pnpmfile_checksum: Option<&'a String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            never_built_dependencies: Option<&'a Vec<String>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            only_built_dependencies: Option<&'a Vec<String>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            ignored_optional_dependencies: Option<&'a Vec<String>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            overrides: Option<&'a Map<String, String>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            package_extensions_checksum: Option<&'a String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            patched_dependencies: Option<&'a Map<String, PatchFile>>,
        }
        #[derive(Serialize)]
        struct ImportersSection<'a> {
            importers: &'a BTreeMap<String, ProjectSnapshot>,
        }
        #[derive(Serialize)]
        struct TimeSection<'a> {
            time: &'a Map<String, String>,
        }

        let PnpmLockfile {
            lockfile_version,
            cached_version: _,
            leading_documents: _,
            settings,
            catalogs,
            pnpmfile_checksum,
            never_built_dependencies,
            only_built_dependencies,
            ignored_optional_dependencies,
            overrides,
            package_extensions_checksum,
            patched_dependencies,
            // Not serialized (normalized into `importers` after parsing).
            specifiers: _,
            dependencies: _,
            optional_dependencies: _,
            dev_dependencies: _,
            root_dependencies_meta: _,
            importers,
            packages,
            snapshots,
            dependency_index: _,
            time,
            format: _,
        } = self;

        let head = Head {
            lockfile_version,
            settings: settings.as_ref(),
            catalogs: catalogs.as_ref(),
            pnpmfile_checksum: pnpmfile_checksum.as_ref(),
            never_built_dependencies: never_built_dependencies.as_ref(),
            only_built_dependencies: only_built_dependencies.as_ref(),
            ignored_optional_dependencies: ignored_optional_dependencies.as_ref(),
            overrides: overrides.as_ref(),
            package_extensions_checksum: package_extensions_checksum.as_ref(),
            patched_dependencies: patched_dependencies.as_ref(),
        };
        let ((head, importers), (packages, snapshots)) = rayon::join(
            || {
                rayon::join(
                    || serde_yaml_ng::to_string(&head),
                    || serde_yaml_ng::to_string(&ImportersSection { importers }),
                )
            },
            || {
                rayon::join(
                    || {
                        packages
                            .as_ref()
                            .map(|packages| {
                                map_section_yaml("packages", packages, chunk_min_entries)
                            })
                            .transpose()
                    },
                    || {
                        snapshots
                            .as_ref()
                            .map(|snapshots| {
                                map_section_yaml("snapshots", snapshots, chunk_min_entries)
                            })
                            .transpose()
                    },
                )
            },
        );
        let time = time
            .as_ref()
            .map(|time| serde_yaml_ng::to_string(&TimeSection { time }))
            .transpose()?;
        let sections: Vec<String> = [Some(head?), Some(importers?), packages?, snapshots?, time]
            .into_iter()
            .flatten()
            .collect();

        let self_contained = sections.split_last().is_some_and(|(_, rest)| {
            rest.iter()
                .all(|section| section.ends_with('\n') && !section.ends_with("\n...\n"))
        });
        if !self_contained {
            return serde_yaml_ng::to_string(self);
        }
        Ok(sections.concat())
    }

    fn build_dependency_index(&mut self) {
        let capacity = self.snapshots.as_ref().map_or(0, |s| s.len())
            + self.packages.as_ref().map_or(0, |p| p.len());
        let mut index: FxHashMap<String, DepIndexEntry> =
            FxHashMap::with_capacity_and_hasher(capacity, Default::default());
        if let Some(snapshots) = &self.snapshots {
            for (key, snapshot) in snapshots {
                let entry = index.entry(key.clone()).or_default();
                entry.deps = snapshot.dependencies();
                entry.in_snapshots = true;
            }
        }
        if let Some(packages) = &self.packages {
            for (key, package) in packages {
                let entry = index.entry(key.clone()).or_default();
                // Snapshot dependency maps take priority, matching the
                // previous insert-then-or_insert construction order.
                if !entry.in_snapshots {
                    entry.deps = package.snapshot.dependencies();
                }
                entry.in_packages = true;
                entry.version = package.version.clone();
            }
        }
        self.dependency_index = index;
    }

    fn get_packages(&self, key: &str) -> Option<&PackageSnapshot> {
        self.packages
            .as_ref()
            .and_then(|packages| packages.get(key))
    }

    fn package_key_for_snapshot(&self, snapshot_key: &str) -> Result<String, crate::Error> {
        let dp = DepPath::parse(self.version(), snapshot_key).map_err(Error::from)?;
        Ok(self.format_key(dp.name, dp.version))
    }

    fn has_package(&self, key: &str) -> bool {
        let Some(entry) = self.dependency_index.get(key) else {
            return false;
        };
        match self.version() {
            SupportedLockfileVersion::V5 | SupportedLockfileVersion::V6 => entry.in_packages,
            SupportedLockfileVersion::V7AndV9 => entry.in_snapshots,
        }
    }

    fn package_version(&self, key: &str) -> Option<&str> {
        let entry = self.dependency_index.get(key)?;
        if !entry.in_packages {
            return None;
        }
        entry.version.as_deref()
    }

    /// Reconstruct the workspace -> (name -> specifier) map from importer
    /// entries. Production callers derive this from package.jsons; tests
    /// use the importers so lockfile fixtures are self-contained.
    #[cfg(test)]
    pub(crate) fn test_workspaces(&self) -> std::collections::HashMap<String, Map<String, String>> {
        self.importers
            .iter()
            .map(|(path, importer)| {
                let mut deps = Map::new();
                for name in importer.dependencies.all_dependency_names() {
                    if let Some((specifier, _)) = importer.dependencies.find_resolution(name) {
                        deps.insert(name.to_string(), specifier.to_string());
                    }
                }
                (path.clone(), deps)
            })
            .collect()
    }

    fn get_workspace(&self, workspace_path: &str) -> Result<&ProjectSnapshot, crate::Error> {
        let key = match workspace_path {
            // For pnpm, the root is named "."
            "" => ".",
            k => k,
        };
        self.importers
            .get(key)
            .ok_or_else(|| crate::Error::MissingWorkspace(workspace_path.into()))
    }

    fn is_v6(&self) -> bool {
        // With lockfile v6+ the lockfile version is stored as a string
        matches!(self.lockfile_version.format, super::VersionFormat::String)
    }

    fn version(&self) -> SupportedLockfileVersion {
        self.cached_version
    }

    fn compute_version(&self) -> SupportedLockfileVersion {
        if !matches!(self.format, Format::Suffixed) {
            return SupportedLockfileVersion::V7AndV9;
        }
        if matches!(self.lockfile_version.format, super::VersionFormat::Float) {
            return SupportedLockfileVersion::V5;
        }
        match self.lockfile_version.version.as_str() {
            "7.0" | "9.0" => SupportedLockfileVersion::V7AndV9,
            _ => SupportedLockfileVersion::V6,
        }
    }

    fn format_key(&self, name: &str, version: &str) -> String {
        let mut buf = String::with_capacity(name.len() + version.len() + 2);
        self.format_key_into(&mut buf, name, version);
        buf
    }

    fn format_key_into(&self, buf: &mut String, name: &str, version: &str) {
        buf.clear();
        match self.cached_version {
            SupportedLockfileVersion::V5 => {
                buf.push('/');
                buf.push_str(name);
                buf.push('/');
                buf.push_str(version);
            }
            SupportedLockfileVersion::V6 => {
                buf.push('/');
                buf.push_str(name);
                buf.push('@');
                buf.push_str(version);
            }
            SupportedLockfileVersion::V7AndV9 => {
                buf.push_str(name);
                buf.push('@');
                buf.push_str(version);
            }
        }
    }

    fn has_package_by_parts(&self, name: &str, version: &str, key_buf: &mut String) -> bool {
        self.format_key_into(key_buf, name, version);
        self.has_package(key_buf)
    }

    // Extracts the version from a dependency path
    fn extract_version<'a>(&self, key: &'a str) -> Result<Cow<'a, str>, Error> {
        let dp = DepPath::parse(self.version(), key)?;
        // If there's a suffix, the suffix gets included as part of the version
        // so we can track patch file changes
        if let Some(suffix) = dp.peer_suffix {
            let sep = match self.is_v6() {
                true => "",
                false => "_",
            };
            Ok(format!("{}{}{}", dp.version, sep, suffix).into())
        } else {
            Ok(dp.version.into())
        }
    }

    // Returns the version override if there's an override for a package
    fn apply_overrides<'a>(&'a self, name: &str, specifier: &'a str) -> &'a str {
        self.overrides
            .as_ref()
            .and_then(|o| o.get(name))
            .map(|s| s.as_str())
            .unwrap_or(specifier)
    }

    fn resolve_specifier<'a>(
        &'a self,
        workspace_path: &str,
        name: &str,
        specifier: &'a str,
        key_buf: &mut String,
    ) -> Result<Option<&'a str>, crate::Error> {
        let importer = self.get_workspace(workspace_path)?;
        Ok(self.resolution_ladder(
            importer.dependencies.find_resolution(name),
            name,
            specifier,
            key_buf,
        ))
    }

    /// The specifier-resolution decision ladder, parameterized over the
    /// importer's `(specifier, version)` entry for `name` (if any). Shared
    /// by workspace-scoped resolution and the global transitive-edge
    /// resolver, which evaluates it against every distinct importer entry
    /// to prove workspace independence.
    fn resolution_ladder<'a>(
        &'a self,
        resolution: Option<(&'a str, &'a str)>,
        name: &str,
        specifier: &'a str,
        key_buf: &mut String,
    ) -> Option<&'a str> {
        let Some((resolved_specifier, resolved_version)) = resolution else {
            return self
                .has_package_by_parts(name, specifier, key_buf)
                .then_some(specifier);
        };

        let override_specifier = self.apply_overrides(name, specifier);

        // Prefer the original specifier if it already matches a snapshot,
        // so overrides don't corrupt resolved peer-dep variants.
        if override_specifier != specifier && self.has_package_by_parts(name, specifier, key_buf) {
            return Some(specifier);
        }

        if resolved_specifier == override_specifier {
            Some(resolved_version)
        } else if self.has_package_by_parts(name, specifier, key_buf) {
            Some(specifier)
        } else if self.has_package_by_parts(name, resolved_version, key_buf) {
            // pnpm can rewrite `specifier` to an override's range while
            // `version` stays the installed package version, with its peer
            // suffix when present.
            Some(resolved_version)
        } else if self.has_package_by_parts(name, override_specifier, key_buf) {
            Some(override_specifier)
        } else {
            None
        }
    }

    /// Catalog snapshots describe resolved importer references, not the full
    /// workspace catalog configuration. Retaining snapshots for removed
    /// importers makes frozen installs fail when pnpm prunes that
    /// configuration.
    fn prune_catalogs(
        &self,
        importers: &BTreeMap<String, ProjectSnapshot>,
    ) -> Option<Map<String, Map<String, Dependency>>> {
        let catalogs = self.catalogs.as_ref()?;
        let mut referenced = BTreeSet::new();
        for importer in importers.values() {
            let DependencyInfo::V6 {
                dependencies,
                optional_dependencies,
                dev_dependencies,
            } = &importer.dependencies
            else {
                continue;
            };
            for (name, dependency) in dependencies
                .iter()
                .flatten()
                .chain(optional_dependencies.iter().flatten())
                .chain(dev_dependencies.iter().flatten())
            {
                if let Some(catalog) = dependency.specifier.strip_prefix("catalog:") {
                    let catalog = catalog.trim();
                    let catalog = if catalog.is_empty() {
                        "default"
                    } else {
                        catalog
                    };
                    referenced.insert((catalog, name.as_str()));
                }
            }
        }

        let pruned: Map<_, _> = catalogs
            .iter()
            .filter_map(|(catalog, entries)| {
                let entries: Map<_, _> = entries
                    .iter()
                    .filter(|(name, _)| referenced.contains(&(catalog.as_str(), name.as_str())))
                    .map(|(name, entry)| (name.clone(), entry.clone()))
                    .collect();
                (!entries.is_empty()).then(|| (catalog.clone(), entries))
            })
            .collect();
        (!pruned.is_empty()).then_some(pruned)
    }

    fn prune_patches(
        &self,
        patches: &Map<String, PatchFile>,
        pruned_packages: &Packages,
    ) -> Result<Map<String, PatchFile>, Error> {
        let mut pruned_patches = Map::new();
        for dependency in pruned_packages.keys() {
            let dp = DepPath::parse(self.version(), dependency.as_str())?;

            let hash_matches = |patch: &PatchFile| {
                // In V7 patch hash isn't included in packages key, so no need to check
                matches!(self.version(), SupportedLockfileVersion::V7AndV9)
                    || dp.patch_hash() == Some(patch.hash())
            };

            let patch_key = format!("{}@{}", dp.name, dp.version);
            if let Some(patch) = patches.get(&patch_key).filter(|patch| hash_matches(patch)) {
                pruned_patches.insert(patch_key, patch.clone());
                continue;
            }

            if let Some((range_key, patch)) = Self::find_version_range_patch(patches, &dp)
                && hash_matches(patch)
            {
                pruned_patches.insert(range_key.clone(), patch.clone());
                continue;
            }

            let version_less_key = dp.name.to_string();
            if let Some(patch) = patches.get(&version_less_key) {
                pruned_patches.insert(version_less_key, patch.clone());
            }
        }
        Ok(pruned_patches)
    }

    /// pnpm allows patch keys to target a semver range, e.g. `foo@^2.0.0` or
    /// `foo@<=2.1.0`. Returns the first patch whose range matches the
    /// dependency's version.
    fn find_version_range_patch<'a>(
        patches: &'a Map<String, PatchFile>,
        dp: &DepPath,
    ) -> Option<(&'a String, &'a PatchFile)> {
        let version = Version::parse(dp.version).ok()?;
        patches.iter().find(|(key, _)| {
            let Some(range) = key
                .strip_prefix(dp.name)
                .and_then(|rest| rest.strip_prefix('@'))
            else {
                return false;
            };
            // A bare version key is an exact match in pnpm (handled by the
            // direct lookup above), not a caret range like VersionReq would
            // treat it.
            if Version::parse(range).is_ok() {
                return false;
            }
            semver::VersionReq::parse(range).is_ok_and(|req| req.matches(&version))
        })
    }

    // Create a projection of all fields in the lockfile that could affect all
    // workspaces
    fn global_fields(&self) -> GlobalFields<'_> {
        // Lockfile v7/v9 snapshot keys carry `(patch_hash=...)` for every
        // patched package, and those keys are the identities compared per
        // workspace. Adding, removing, or editing a patch therefore already
        // changes exactly the workspaces that resolve the patched package, so
        // the patch map does not need to invalidate every workspace.
        let patched_dependencies = match self.version() {
            SupportedLockfileVersion::V7AndV9 => None,
            SupportedLockfileVersion::V5 | SupportedLockfileVersion::V6 => {
                self.patched_dependencies.as_ref()
            }
        };
        GlobalFields {
            version: &self.lockfile_version,
            checksum: self.package_extensions_checksum.as_deref(),
            patched_dependencies,
            settings: self.settings.as_ref(),
            leading_documents: &self.leading_documents,
        }
    }

    fn subgraph_suffixed(
        &self,
        workspace_packages: &[String],
        packages: &[String],
    ) -> Result<Self, crate::Error> {
        let mut importers: BTreeMap<_, _> = self
            .importers
            .iter()
            .filter(|(key, _)| key.as_str() == "." || workspace_packages.contains(key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        // Workspace packages with no dependencies may be absent from the
        // original lockfile's importers. pnpm requires every workspace package
        // to have an importer entry (even if empty) for --frozen-lockfile to
        // succeed, so we backfill any that are missing.
        let empty_snapshot = ProjectSnapshot::empty(self.is_v6());
        for pkg in workspace_packages {
            importers
                .entry(pkg.clone())
                .or_insert_with(|| empty_snapshot.clone());
        }

        let (mut pruned_packages, mut pruned_snapshots) =
            self.pruned_packages_and_snapshots(packages)?;

        let inject_all = self
            .settings
            .as_ref()
            .and_then(|s| s.inject_workspace_packages)
            .unwrap_or(false);

        // Importers are preserved verbatim, so their full dependency closures must be
        // retained to keep the pruned lockfile valid for frozen installs.
        for importer in importers.values() {
            for dependency in importer.dependencies.all_dependency_names() {
                let Some((_, version)) = importer.dependencies.find_resolution(dependency) else {
                    continue;
                };

                let key = self.format_key(dependency, version);
                self.retain_package(&key, &mut pruned_packages, &mut pruned_snapshots)?;
            }

            let injected_deps: Vec<_> = importer
                .dependencies
                .all_dependency_names()
                .filter(|dep| {
                    let per_dep_injected = importer
                        .dependencies_meta
                        .as_ref()
                        .and_then(|meta| meta.get(*dep))
                        .and_then(|m| m.injected)
                        .unwrap_or(false);
                    per_dep_injected || inject_all
                })
                .collect();

            for dependency in injected_deps {
                let Some((_, version)) = importer.dependencies.find_resolution(dependency) else {
                    continue;
                };

                // Injected workspace deps with file: protocol have entries in
                // packages/snapshots. link: deps do not.
                if !version.starts_with("file:") {
                    continue;
                }

                let key = self.format_key(dependency, version);
                let package_key = if self.snapshots.is_some() {
                    self.package_key_for_snapshot(&key)?
                } else {
                    key.clone()
                };

                if let Some(entry) = self.get_packages(&package_key) {
                    pruned_packages.insert(package_key, entry.clone());
                }

                if let Some(snapshots) = self.snapshots.as_ref()
                    && let Some(snapshot) = snapshots.get(&key)
                {
                    if let Some(ref mut pruned_snaps) = pruned_snapshots {
                        pruned_snaps.insert(key.clone(), snapshot.clone());
                    }

                    // Include transitive deps of the injected package.
                    // dependencies() returns (name, version) pairs where
                    // version is the bare resolved version (e.g. "3.0.1"),
                    // so we must construct the full key via format_key.
                    for (dep_name, dep_version) in snapshot.dependencies() {
                        let dep_key = self.format_key(&dep_name, &dep_version);
                        if let Some(snap) = snapshots.get(&dep_key)
                            && let Some(ref mut pruned_snaps) = pruned_snapshots
                        {
                            pruned_snaps
                                .entry(dep_key.clone())
                                .or_insert_with(|| snap.clone());
                        }
                        let dp = DepPath::parse(self.version(), &dep_key).ok();
                        let pkg_key = dp
                            .map(|dp| self.format_key(dp.name, dp.version))
                            .unwrap_or(dep_key);
                        if let Some(pkg) = self.get_packages(&pkg_key) {
                            pruned_packages
                                .entry(pkg_key)
                                .or_insert_with(|| pkg.clone());
                        }
                    }
                }
            }
        }

        let patches = self
            .patched_dependencies
            .as_ref()
            .map(|patches| self.prune_patches(patches, &pruned_packages))
            .transpose()?;

        let catalogs = self.prune_catalogs(&importers);
        let mut pruned = Self {
            leading_documents: self.leading_documents.clone(),
            importers,
            packages: match pruned_packages.is_empty() {
                false => Some(pruned_packages),
                true => None,
            },
            lockfile_version: self.lockfile_version.clone(),
            cached_version: self.cached_version,
            never_built_dependencies: self.never_built_dependencies.clone(),
            only_built_dependencies: self.only_built_dependencies.clone(),
            ignored_optional_dependencies: self.ignored_optional_dependencies.clone(),
            overrides: self.overrides.clone(),
            package_extensions_checksum: self.package_extensions_checksum.clone(),
            patched_dependencies: patches,
            specifiers: None,
            dependencies: None,
            optional_dependencies: None,
            dev_dependencies: None,
            root_dependencies_meta: None,
            snapshots: pruned_snapshots,
            dependency_index: FxHashMap::default(),
            time: None,
            settings: self.settings.clone(),
            pnpmfile_checksum: self.pnpmfile_checksum.clone(),
            catalogs,
            format: Format::Suffixed,
        };
        // The pruned lockfile must be queryable like a parsed one
        // (has_package/all_dependencies consult the index).
        pruned.build_dependency_index();
        Ok(pruned)
    }

    fn pruned_packages_and_snapshots(
        &self,
        packages: &[String],
    ) -> Result<(Packages, Option<Snapshots>), crate::Error> {
        let mut pruned_packages = BTreeMap::new();
        if let Some(snapshots) = self.snapshots.as_ref() {
            let mut pruned_snapshots = Some(BTreeMap::new());
            for package in packages {
                if !snapshots.contains_key(package.as_str()) {
                    return Err(crate::Error::MissingPackage(package.clone()));
                }

                let package_key = self.package_key_for_snapshot(package.as_str())?;
                if self.get_packages(&package_key).is_none() {
                    return Err(crate::Error::MissingPackage(package_key));
                }

                self.retain_package(package, &mut pruned_packages, &mut pruned_snapshots)?;
            }

            return Ok((pruned_packages, pruned_snapshots));
        }

        for package in packages {
            let entry = self
                .get_packages(package.as_str())
                .ok_or_else(|| crate::Error::MissingPackage(package.clone()))?;
            pruned_packages.insert(package.clone(), entry.clone());
        }
        Ok((pruned_packages, None))
    }

    fn retain_package(
        &self,
        key: &str,
        pruned_packages: &mut Packages,
        pruned_snapshots: &mut Option<Snapshots>,
    ) -> Result<(), crate::Error> {
        if let Some(snapshots) = self.snapshots.as_ref() {
            let Some(snapshot) = snapshots.get(key) else {
                return Ok(());
            };

            if let Some(pruned_snapshots) = pruned_snapshots.as_mut() {
                // Already retained: this is a revisit through another
                // dependency edge, closure key, or importer. Checking first
                // avoids cloning the snapshot only to replace an identical
                // copy (most visits are revisits).
                if pruned_snapshots.contains_key(key) {
                    return Ok(());
                }
                pruned_snapshots.insert(key.to_string(), snapshot.clone());
            }

            let package_key = self.package_key_for_snapshot(key)?;
            if let Some(package) = self.get_packages(&package_key) {
                pruned_packages
                    .entry(package_key)
                    .or_insert_with(|| package.clone());
            }

            for (dep_name, dep_version) in snapshot.dependencies() {
                let dep_key = if self.has_package(&dep_version) {
                    dep_version
                } else {
                    self.format_key(&dep_name, &dep_version)
                };
                self.retain_package(&dep_key, pruned_packages, pruned_snapshots)?;
            }

            return Ok(());
        }

        if let Some(package) = self.get_packages(key) {
            pruned_packages
                .entry(key.to_string())
                .or_insert_with(|| package.clone());
        }

        Ok(())
    }
}

/// A top-level map section with fewer than twice this many entries is
/// serialized in one piece; larger ones in about
/// `rayon::current_num_threads()` chunks.
const YAML_CHUNK_MIN_ENTRIES: usize = 256;

/// Same bytes as serializing `name: map` as one entry of the root mapping.
///
/// Large maps are split into chunks that serialize concurrently as root-level
/// mappings and are then nested under `name:` by indenting every line two
/// spaces. With line wrapping disabled, libyaml's output for a mapping entry
/// depends on its depth only through indentation, except for block scalars
/// (whose blank lines carry no indentation) and the open-ended `...` marker.
/// A chunk containing either falls back to serializing the whole map in one
/// piece.
fn map_section_yaml<V: Serialize + Sync>(
    name: &str,
    map: &BTreeMap<String, V>,
    chunk_min_entries: usize,
) -> Result<String, serde_yaml_ng::Error> {
    use rayon::prelude::*;

    let single = || serde_yaml_ng::to_string(&BTreeMap::from([(name, map)]));
    let chunk_count = rayon::current_num_threads();
    if map.len() < chunk_min_entries.max(1) * 2 || chunk_count < 2 {
        return single();
    }
    let entries: Vec<(&String, &V)> = map.iter().collect();
    let chunks = entries
        .par_chunks(entries.len().div_ceil(chunk_count))
        .map(|chunk| serde_yaml_ng::to_string(&MapEntries(chunk)))
        .collect::<Result<Vec<_>, _>>()?;

    let mut output = String::with_capacity(chunks.iter().map(|c| c.len() + c.len() / 8).sum());
    output.push_str(name);
    output.push_str(":\n");
    for chunk in &chunks {
        if !chunk.ends_with('\n') || chunk.ends_with("\n...\n") {
            return single();
        }
        for line in chunk.split_terminator('\n') {
            if line.is_empty() || is_block_scalar_header(line) {
                return single();
            }
            output.push_str("  ");
            output.push_str(line);
            output.push('\n');
        }
    }
    Ok(output)
}

/// Whether `line` may end with a block scalar header (`|`, `>-`, `|2+`, ...).
/// Conservative: a plain scalar that happens to end the same way also matches,
/// which only costs the chunked fast path.
fn is_block_scalar_header(line: &str) -> bool {
    let trimmed = line.trim_end_matches(|c: char| c.is_ascii_digit() || c == '-' || c == '+');
    trimmed.ends_with('|') || trimmed.ends_with('>')
}

/// A slice of map entries serialized as a mapping, with the same events as
/// serializing the `BTreeMap` they came from.
struct MapEntries<'a, V>(&'a [(&'a String, &'a V)]);

impl<V: Serialize> Serialize for MapEntries<'_, V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().copied())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct GlobalFields<'a> {
    version: &'a LockfileVersion,
    checksum: Option<&'a str>,
    patched_dependencies: Option<&'a BTreeMap<String, PatchFile>>,
    settings: Option<&'a LockfileSettings>,
    leading_documents: &'a [serde_yaml_ng::Value],
}

impl crate::Lockfile for PnpmLockfile {
    fn resolve_package(
        &self,
        workspace_path: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<crate::Package>, crate::Error> {
        // Check if version is a key
        if self.has_package(version) {
            let extracted_version = self.extract_version(version)?;
            return Ok(Some(crate::Package {
                key: version.into(),
                version: extracted_version.into(),
            }));
        }

        let mut key_buf = String::with_capacity(name.len() + version.len() + 2);

        let Some(resolved_version) =
            self.resolve_specifier(workspace_path, name, version, &mut key_buf)?
        else {
            return Ok(None);
        };

        self.format_key_into(&mut key_buf, name, resolved_version);

        if self.has_package(&key_buf) {
            let version = self
                .package_version(&key_buf)
                .unwrap_or(resolved_version)
                .to_owned();
            Ok(Some(crate::Package {
                key: key_buf,
                version,
            }))
        } else if self.has_package(resolved_version) {
            let version = self.package_version(resolved_version).map_or_else(
                || {
                    self.extract_version(resolved_version)
                        .map(|s| s.to_string())
                },
                |version| Ok(version.to_string()),
            )?;
            Ok(Some(crate::Package {
                key: resolved_version.to_string(),
                version,
            }))
        } else {
            Ok(None)
        }
    }

    fn all_dependencies(
        &self,
        key: &str,
    ) -> Result<
        Option<std::borrow::Cow<'_, std::collections::BTreeMap<String, String>>>,
        crate::Error,
    > {
        Ok(self
            .dependency_index
            .get(key)
            .map(|entry| std::borrow::Cow::Borrowed(&entry.deps)))
    }

    fn subgraph(
        &self,
        workspace_packages: &[String],
        packages: &[String],
    ) -> Result<Box<dyn crate::Lockfile>, crate::Error> {
        let kept = self.subgraph_suffixed(workspace_packages, packages)?;
        match &self.format {
            Format::Suffixed => Ok(Box::new(kept)),
            Format::Next(next) => Ok(Box::new(next.prune(&kept)?)),
            Format::MergedNext => Ok(Box::new(Self {
                format: Format::MergedNext,
                ..kept
            })),
        }
    }

    fn encode(&self) -> Result<Vec<u8>, crate::Error> {
        match &self.format {
            Format::Suffixed => {}
            Format::Next(next) => return Ok(next.encode()),
            Format::MergedNext => return Err(super::NextFormatError::Merged.into()),
        }
        if self.leading_documents.is_empty() {
            return Ok(self.to_yaml()?.into_bytes());
        }

        let mut output = String::new();
        for document in &self.leading_documents {
            output.push_str("---\n");
            output.push_str(&serde_yaml_ng::to_string(document)?);
        }
        output.push_str("---\n");
        output.push_str(&self.to_yaml()?);
        Ok(output.into_bytes())
    }

    fn patches(&self) -> Result<Vec<RelativeUnixPathBuf>, crate::Error> {
        let mut patches = self
            .patched_dependencies
            .iter()
            .flatten()
            .filter_map(|(_, patch)| patch.path())
            .map(RelativeUnixPathBuf::new)
            .collect::<Result<Vec<_>, turbopath::PathError>>()?;
        patches.sort();
        Ok(patches)
    }

    fn patch_keys(&self) -> Vec<String> {
        self.patched_dependencies
            .iter()
            .flat_map(|patches| patches.keys().cloned())
            .collect()
    }

    fn global_change(&self, other: &dyn crate::Lockfile) -> bool {
        let any_other = other as &dyn Any;
        if let Some(other) = any_other.downcast_ref::<Self>() {
            self.global_fields() != other.global_fields()
        } else {
            true
        }
    }

    fn changed_overrides(&self, previous: &dyn crate::Lockfile) -> Vec<crate::ChangedOverride> {
        let Some(previous) = (previous as &dyn Any).downcast_ref::<Self>() else {
            return Vec::new();
        };
        let empty = Map::new();
        let current = self.overrides.as_ref().unwrap_or(&empty);
        let previous = previous.overrides.as_ref().unwrap_or(&empty);
        let mut changed = Vec::new();
        for selector in current.keys().chain(previous.keys()) {
            let (before, after) = (previous.get(selector), current.get(selector));
            if before == after {
                continue;
            }
            let rule = parse_override_selector(selector);
            // An alias (`npm:other@1.0.0`) installs `other`, so consumers
            // reach it under that name rather than the selector's target.
            for alias in [before, after]
                .into_iter()
                .flatten()
                .filter_map(|value| value.strip_prefix("npm:"))
            {
                changed.push(crate::ChangedOverride {
                    parent: rule.parent.clone(),
                    target: override_spec_name(alias).to_string(),
                });
            }
            changed.push(rule);
        }
        changed.sort();
        changed.dedup();
        changed
    }

    fn package_name<'a>(&self, key: &'a str) -> Option<&'a str> {
        DepPath::parse(self.version(), key)
            .ok()
            .map(|dep_path| dep_path.name)
    }

    fn turbo_version(&self) -> Option<String> {
        let turbo_version = self
            .importers
            .values()
            // Look through all of the workspace packages for a turbo dependency
            // grab the first one we find.
            .find_map(|project| project.dependencies.turbo_version())?;
        // pnpm versions can include peer dependency suffixes like "1.4.6_peer_suffix"
        // or peer deps in parens like "1.4.6(react@18.2.0)".
        // Extract the base semver part for validation.
        let base_version = turbo_version
            .split(['_', '('])
            .next()
            .unwrap_or(turbo_version);
        Version::parse(base_version).ok()?;
        Some(turbo_version.to_owned())
    }

    fn format_version(&self) -> Option<String> {
        Some(self.lockfile_version.version.clone())
    }

    fn human_name(&self, package: &crate::Package) -> Option<String> {
        match self.version() {
            SupportedLockfileVersion::V7AndV9 => {
                // For v7/v9 the key is already the human-readable identity, so a
                // `human_name` here would just duplicate it. `display_name()`
                // falls back to the key when `human_name` is absent, while the
                // resolution fingerprint hashes only `(key, version)`.
                None
            }
            SupportedLockfileVersion::V5 => {
                let key = package.key.strip_prefix('/')?;
                let (name, version) = key.rsplit_once('/')?;
                Some(format!("{name}@{version}"))
            }
            SupportedLockfileVersion::V6 => Some(package.key.strip_prefix('/')?.to_owned()),
        }
    }

    fn transitive_edge_resolver(&self) -> Option<Box<dyn crate::TransitiveEdgeResolver + '_>> {
        let any_workspace = self.importers.keys().next()?;
        // Importer entries are the only workspace-varying input to
        // `resolution_ladder`. Group the distinct `(specifier, version)`
        // entries per dependency name so the resolver can prove (per edge)
        // that every importer resolves it identically.
        let mut importer_entries: rustc_hash::FxHashMap<&str, Vec<(&str, &str)>> =
            rustc_hash::FxHashMap::default();
        for importer in self.importers.values() {
            for name in importer.dependencies.all_dependency_names() {
                if let Some(entry) = importer.dependencies.find_resolution(name) {
                    let entries = importer_entries.entry(name).or_default();
                    if !entries.contains(&entry) {
                        entries.push(entry);
                    }
                }
            }
        }
        Some(Box::new(PnpmEdgeResolver {
            lockfile: self,
            any_workspace,
            importer_entries,
        }))
    }
}

/// Proves per-edge workspace independence for the shared closure DP.
///
/// pnpm resolution consults the importer only through
/// `find_resolution(name)` inside [`PnpmLockfile::resolution_ladder`]. An
/// edge's resolution is therefore uniform across workspaces iff the ladder
/// produces the same outcome for the no-entry case and for every distinct
/// importer entry for that name. When it does, the edge resolves through
/// the ordinary `resolve_package` path with an arbitrary importer, so the
/// fast path shares the exact production resolution code.
struct PnpmEdgeResolver<'a> {
    lockfile: &'a PnpmLockfile,
    any_workspace: &'a str,
    importer_entries: rustc_hash::FxHashMap<&'a str, Vec<(&'a str, &'a str)>>,
}

impl crate::TransitiveEdgeResolver for PnpmEdgeResolver<'_> {
    fn resolve_edge(
        &self,
        name: &str,
        version: &str,
    ) -> Result<crate::TransitiveEdgeResolution, crate::Error> {
        // `resolve_package`'s key short-circuit never consults the
        // importer; the ladder only needs checking when it misses.
        if !self.lockfile.has_package(version)
            && let Some(entries) = self.importer_entries.get(name)
        {
            let mut key_buf = String::new();
            let agnostic = self
                .lockfile
                .resolution_ladder(None, name, version, &mut key_buf);
            for &(specifier, resolved) in entries {
                let outcome = self.lockfile.resolution_ladder(
                    Some((specifier, resolved)),
                    name,
                    version,
                    &mut key_buf,
                );
                if outcome != agnostic {
                    return Ok(crate::TransitiveEdgeResolution::WorkspaceSensitive);
                }
            }
        }
        Ok(crate::TransitiveEdgeResolution::Global(
            crate::Lockfile::resolve_package(self.lockfile, self.any_workspace, name, version)?,
        ))
    }
}

impl DependencyInfo {
    // Given a dependency will find the specifier and resolved version that
    // appear in the importer object
    pub(crate) fn find_resolution(&self, dependency: &str) -> Option<(&str, &str)> {
        match self {
            DependencyInfo::PreV6 {
                specifiers,
                dependencies,
                optional_dependencies,
                dev_dependencies,
            } => {
                let specifier = specifiers.as_ref().and_then(|s| s.get(dependency))?;
                let version = Self::get_resolution(dependencies, dependency)
                    .or_else(|| Self::get_resolution(dev_dependencies, dependency))
                    .or_else(|| Self::get_resolution(optional_dependencies, dependency))?;
                Some((specifier, version))
            }
            DependencyInfo::V6 {
                dependencies,
                optional_dependencies,
                dev_dependencies,
            } => Self::get_resolution(dependencies, dependency)
                .or_else(|| Self::get_resolution(dev_dependencies, dependency))
                .or_else(|| Self::get_resolution(optional_dependencies, dependency))
                .map(Dependency::as_tuple),
        }
    }

    fn get_resolution<'a, V>(maybe_map: &'a Option<Map<String, V>>, key: &str) -> Option<&'a V> {
        maybe_map.as_ref().and_then(|maybe_map| maybe_map.get(key))
    }

    fn all_dependency_names(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        match self {
            DependencyInfo::PreV6 {
                dependencies,
                optional_dependencies,
                dev_dependencies,
                ..
            } => Box::new(
                dependencies
                    .iter()
                    .flatten()
                    .chain(optional_dependencies.iter().flatten())
                    .chain(dev_dependencies.iter().flatten())
                    .map(|(k, _)| k.as_str()),
            ),
            DependencyInfo::V6 {
                dependencies,
                optional_dependencies,
                dev_dependencies,
            } => Box::new(
                dependencies
                    .iter()
                    .flatten()
                    .chain(optional_dependencies.iter().flatten())
                    .chain(dev_dependencies.iter().flatten())
                    .map(|(k, _)| k.as_str()),
            ),
        }
    }

    fn turbo_version(&self) -> Option<&str> {
        let (_specifier, version) = self.find_resolution("turbo")?;
        Some(version)
    }
}

impl Dependency {
    fn as_tuple(&self) -> (&str, &str) {
        let Dependency { specifier, version } = self;
        (specifier, version)
    }
}

impl PackageSnapshotV7 {
    pub(crate) fn dependencies(&self) -> BTreeMap<String, String> {
        let mut combined = BTreeMap::new();

        if let Some(dependencies) = &self.dependencies {
            combined.extend(
                dependencies
                    .iter()
                    .map(|(name, version)| (name.clone(), version.clone())),
            );
        }

        if let Some(optional_dependencies) = &self.optional_dependencies {
            combined.extend(
                optional_dependencies
                    .iter()
                    .map(|(name, version)| (name.clone(), version.clone())),
            );
        }

        combined
    }
}

/// The package name in `name` or `name@range`, scoped or not.
fn override_spec_name(spec: &str) -> &str {
    let start = usize::from(spec.starts_with('@'));
    spec[start..]
        .find('@')
        .map_or(spec, |at| &spec[..start + at])
}

/// Splits a pnpm override selector (`target`, `target@range`,
/// `parent>target`, `@scope/parent@range>@scope/target@range`) into its
/// parent and target package names. Version ranges are dropped, so a rule
/// is treated as applying to every version of its target.
fn parse_override_selector(selector: &str) -> crate::ChangedOverride {
    let name = override_spec_name;
    // A `>` right after `@` starts a version range (`parent@>1>target`), not
    // the parent separator.
    let separator = selector
        .match_indices('>')
        .map(|(index, _)| index)
        .find(|&index| index > 0 && !selector[..index].ends_with('@'));
    match separator {
        Some(index) => crate::ChangedOverride {
            parent: Some(name(&selector[..index]).to_string()),
            target: name(&selector[index + 1..]).to_string(),
        },
        None => crate::ChangedOverride {
            parent: None,
            target: name(selector).to_string(),
        },
    }
}

impl PnpmLockfile {
    pub(crate) fn diff_view(&self) -> crate::diff::LockfileView {
        use crate::diff::{
            LockfileView, ViewCatalogEntry, ViewDepKind, ViewEdge, ViewFlags, ViewImporter,
            ViewMeta, ViewPackage, ViewPlatform, ViewTarget, join_importer_path, pnpm_patch_hash,
            split_name_at, strip_paren_suffix,
        };

        let major_v6 = self
            .lockfile_version
            .version
            .split('.')
            .next()
            .and_then(|m| m.parse::<u32>().ok())
            .is_none_or(|m| m < 9);
        let normalize_id = |raw: &str| raw.strip_prefix('/').unwrap_or(raw).to_string();

        fn ref_to_id(name: &str, reference: &str, major_v6: bool) -> String {
            if major_v6 {
                if let Some(r) = reference.strip_prefix('/') {
                    return r.to_string();
                }
                let before_paren = strip_paren_suffix(reference);
                if reference.starts_with("file:") || before_paren.contains('/') {
                    reference.to_string()
                } else {
                    format!("{name}@{reference}")
                }
            } else {
                if reference.starts_with('@') {
                    return reference.to_string();
                }
                let Some(at) = reference.find('@') else {
                    return format!("{name}@{reference}");
                };
                let colon = reference.find(':');
                let paren = reference.find('(');
                if colon.is_none_or(|c| at < c) && paren.is_none_or(|p| at < p) {
                    reference.to_string()
                } else {
                    format!("{name}@{reference}")
                }
            }
        }

        let resolve_ref = |base: &str, name: &str, reference: &str| -> ViewTarget {
            if let Some(rel) = reference.strip_prefix("link:") {
                return ViewTarget::Importer(join_importer_path(base, rel));
            }
            if reference.is_empty() {
                return ViewTarget::Unresolved(String::new());
            }
            if self.has_package(reference) {
                return ViewTarget::Package(normalize_id(reference));
            }
            let formatted = self.format_key(name, reference);
            if self.has_package(&formatted) {
                return ViewTarget::Package(normalize_id(&formatted));
            }
            ViewTarget::Package(normalize_id(&ref_to_id(name, reference, major_v6)))
        };

        let parse_name_version = |raw: &str| -> (String, String) {
            let without_peers = strip_paren_suffix(raw);
            if major_v6 {
                let input = if raw.starts_with('/') {
                    raw.to_string()
                } else {
                    format!("/{}", without_peers)
                };
                if let Ok(dp) = DepPath::parse(self.version(), &input) {
                    return (dp.name.to_string(), dp.version.to_string());
                }
            } else if let Ok(dp) = DepPath::parse(self.version(), raw) {
                return (dp.name.to_string(), dp.version.to_string());
            }
            match split_name_at(without_peers) {
                Some((name, version)) => (name.to_string(), version.to_string()),
                None => (without_peers.to_string(), String::new()),
            }
        };

        let yaml_strings = |value: Option<&serde_yaml_ng::Value>| -> Vec<String> {
            match value {
                Some(serde_yaml_ng::Value::String(s)) => vec![s.clone()],
                Some(serde_yaml_ng::Value::Sequence(seq)) => seq
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            }
        };

        let package_from_snapshot = |id: &str,
                                     snapshot: &PackageSnapshotV7,
                                     info: Option<&PackageSnapshot>|
         -> ViewPackage {
            let (mut name, mut version) = parse_name_version(id);
            let mut integrity = None;
            let mut resolution = None;
            let mut platform = ViewPlatform::default();
            let mut flags = ViewFlags::default();
            if let Some(info) = info {
                if let Some(n) = &info.name {
                    name = n.clone();
                }
                if let Some(v) = &info.version {
                    version = v.clone();
                }
                integrity = info.resolution.integrity.clone();
                resolution = if let Some(t) = &info.resolution.tarball {
                    Some(t.clone())
                } else if let Some(d) = &info.resolution.directory {
                    Some(format!("directory:{d}"))
                } else if let Some(repo) = &info.resolution.repo {
                    Some(format!(
                        "git+{repo}#{}",
                        info.resolution.commit.as_deref().unwrap_or("")
                    ))
                } else if let Some(t) = &info.resolution.type_field {
                    let path = info
                        .resolution
                        .other
                        .get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    Some(format!("{t}:{path}"))
                } else {
                    None
                };
                platform = ViewPlatform {
                    os: yaml_strings(info.other.get("os")),
                    cpu: yaml_strings(info.other.get("cpu")),
                    libc: yaml_strings(info.other.get("libc")),
                };
                flags.optional = info.snapshot.optional
                    || info
                        .other
                        .get("optional")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                flags.dev = info
                    .other
                    .get("dev")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            }
            flags.optional |= snapshot.optional;
            let mut pkg = ViewPackage::new(id, name, version);
            pkg.integrity = integrity;
            pkg.resolution = resolution;
            pkg.platform = platform;
            pkg.flags = flags;
            pkg.patch = pnpm_patch_hash(id).map(str::to_string);
            for (section, kind) in [
                (&snapshot.dependencies, ViewDepKind::Prod),
                (&snapshot.optional_dependencies, ViewDepKind::Optional),
            ] {
                for (dep_name, reference) in section.iter().flatten() {
                    pkg.dependencies.push(ViewEdge {
                        name: dep_name.clone(),
                        kind,
                        target: resolve_ref(".", dep_name, reference),
                        specifier: None,
                    });
                }
            }
            pkg
        };

        let mut packages = Vec::new();
        if let Some(snapshots) = &self.snapshots {
            let mut covered = std::collections::BTreeSet::new();
            for (key, snapshot) in snapshots {
                let package_key = self
                    .package_key_for_snapshot(key)
                    .unwrap_or_else(|_| key.clone());
                covered.insert(package_key.clone());
                let info = self.get_packages(&package_key);
                packages.push(package_from_snapshot(&normalize_id(key), snapshot, info));
            }
            if let Some(entries) = &self.packages {
                for (key, info) in entries {
                    if covered.contains(key) {
                        continue;
                    }
                    packages.push(package_from_snapshot(
                        &normalize_id(key),
                        &PackageSnapshotV7 {
                            optional: false,
                            dependencies: None,
                            optional_dependencies: None,
                            transitive_peer_dependencies: None,
                        },
                        Some(info),
                    ));
                }
            }
        } else if let Some(entries) = &self.packages {
            for (key, info) in entries {
                packages.push(package_from_snapshot(
                    &normalize_id(key),
                    &info.snapshot,
                    Some(info),
                ));
            }
        }

        let mut importers = Vec::new();
        for (path, importer) in &self.importers {
            let mut imp = ViewImporter::new(path);
            let sections = |kind: ViewDepKind,
                            entries: Vec<(String, Option<String>, String)>,
                            imp: &mut ViewImporter| {
                for (name, specifier, reference) in entries {
                    imp.dependencies.push(ViewEdge {
                        name: name.clone(),
                        kind,
                        target: resolve_ref(&imp.path, &name, &reference),
                        specifier,
                    });
                }
            };
            match &importer.dependencies {
                DependencyInfo::PreV6 {
                    specifiers,
                    dependencies,
                    optional_dependencies,
                    dev_dependencies,
                } => {
                    let collect = |map: &Option<Map<String, String>>| {
                        map.iter()
                            .flatten()
                            .map(|(name, reference)| {
                                (
                                    name.clone(),
                                    specifiers.as_ref().and_then(|s| s.get(name).cloned()),
                                    reference.clone(),
                                )
                            })
                            .collect::<Vec<_>>()
                    };
                    sections(ViewDepKind::Prod, collect(dependencies), &mut imp);
                    sections(ViewDepKind::Dev, collect(dev_dependencies), &mut imp);
                    sections(
                        ViewDepKind::Optional,
                        collect(optional_dependencies),
                        &mut imp,
                    );
                }
                DependencyInfo::V6 {
                    dependencies,
                    optional_dependencies,
                    dev_dependencies,
                } => {
                    let collect = |map: &Option<Map<String, Dependency>>| {
                        map.iter()
                            .flatten()
                            .map(|(name, dep)| {
                                (
                                    name.clone(),
                                    Some(dep.specifier.clone()),
                                    dep.version.clone(),
                                )
                            })
                            .collect::<Vec<_>>()
                    };
                    sections(ViewDepKind::Prod, collect(dependencies), &mut imp);
                    sections(ViewDepKind::Dev, collect(dev_dependencies), &mut imp);
                    sections(
                        ViewDepKind::Optional,
                        collect(optional_dependencies),
                        &mut imp,
                    );
                }
            }
            importers.push(imp);
        }

        let mut meta = ViewMeta::default();
        if let Some(overrides) = &self.overrides {
            meta.overrides = overrides.clone();
        }
        if let Some(catalogs) = &self.catalogs {
            for (catalog, entries) in catalogs {
                let m = entries
                    .iter()
                    .map(|(name, dep)| {
                        (
                            name.clone(),
                            ViewCatalogEntry {
                                specifier: dep.specifier.clone(),
                                version: dep.version.clone(),
                            },
                        )
                    })
                    .collect();
                meta.catalogs.insert(catalog.clone(), m);
            }
        }
        if let Some(patched) = &self.patched_dependencies {
            for (selector, patch) in patched {
                meta.patched_dependencies
                    .insert(selector.clone(), patch.hash().to_string());
            }
        }
        LockfileView::from_parts(packages, importers, Default::default(), meta)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::Lockfile;

    fn assert_to_yaml_matches_serde(lockfile: &PnpmLockfile, context: &str) {
        let expected = serde_yaml_ng::to_string(lockfile).unwrap();
        assert_eq!(
            lockfile.to_yaml().unwrap(),
            expected,
            "sectioned encode diverged for {context}"
        );
        // Force chunking on every map with at least two entries.
        assert_eq!(
            lockfile.to_yaml_chunked(1).unwrap(),
            expected,
            "chunked encode diverged for {context}"
        );
    }

    #[test]
    fn test_to_yaml_matches_single_pass_on_fixtures() {
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lockfile-tests/fixtures");
        let mut checked = 0;
        for entry in std::fs::read_dir(&fixtures).unwrap() {
            let path = entry.unwrap().path().join("pnpm-lock.yaml");
            let Ok(contents) = std::fs::read(&path) else {
                continue;
            };
            let lockfile = PnpmLockfile::from_bytes(&contents).unwrap();
            if !matches!(lockfile.format, Format::Suffixed) {
                continue;
            }
            assert_to_yaml_matches_serde(&lockfile, &path.display().to_string());

            // Pruned lockfiles take the same path through `encode`.
            let workspaces: Vec<String> = lockfile
                .importers
                .keys()
                .filter(|key| key.as_str() != ".")
                .cloned()
                .collect();
            let closures =
                crate::all_transitive_closures(&lockfile, lockfile.test_workspaces(), true)
                    .unwrap();
            let mut packages: Vec<String> = closures
                .values()
                .flatten()
                .map(|package| package.key.clone())
                .collect();
            packages.sort();
            packages.dedup();
            let pruned = lockfile.subgraph(&workspaces, &packages).unwrap();
            let pruned = (pruned.as_ref() as &dyn Any)
                .downcast_ref::<PnpmLockfile>()
                .unwrap();
            assert_to_yaml_matches_serde(pruned, &format!("pruned {}", path.display()));
            checked += 1;
        }
        assert!(checked > 0, "expected pnpm fixtures");
    }

    #[test]
    fn test_to_yaml_chunked_falls_back_on_block_scalar() {
        // Block scalars' blank lines carry no indentation, so a chunk holding
        // one can't be re-indented; the map must serialize in one piece.
        let yaml = r#"lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      a:
        specifier: ^1.0.0
        version: 1.0.0
packages:
  a@1.0.0:
    resolution: {integrity: sha512-a}
    deprecated: "first\n\nsecond"
  b@1.0.0:
    resolution: {integrity: sha512-b}
  c@1.0.0:
    resolution: {integrity: sha512-c}
  d@1.0.0:
    resolution: {integrity: sha512-d}
snapshots:
  a@1.0.0: {}
  b@1.0.0: {}
  c@1.0.0: {}
  d@1.0.0: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
        assert_to_yaml_matches_serde(&lockfile, "block scalar in chunked map");
        let encoded = lockfile.to_yaml_chunked(1).unwrap();
        assert!(encoded.contains("deprecated: |-"), "{encoded}");
        assert!(encoded.contains("\n\n"), "{encoded}");
        assert!(is_block_scalar_header("    deprecated: |-"));
        assert!(is_block_scalar_header("- >2+"));
        assert!(!is_block_scalar_header("    engines: {node: '>=14'}"));
    }

    #[test]
    fn test_to_yaml_falls_back_on_open_ended_section() {
        // A trailing keep-chomped block scalar makes libyaml end a standalone
        // `packages` document with `...`; that section is not self-contained,
        // so the sectioned encode must produce the single-pass output.
        let yaml = r#"lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      a:
        specifier: ^1.0.0
        version: 1.0.0
packages:
  a@1.0.0:
    resolution: {integrity: sha512-a}
    deprecated: "trailing\n\n"
snapshots:
  a@1.0.0: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
        assert_to_yaml_matches_serde(&lockfile, "open-ended section");
        let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();
        assert!(encoded.contains("deprecated: |+"), "{encoded}");
    }

    #[test]
    fn test_subgraph_prunes_catalog_snapshots_by_importer_reference() {
        let yaml = r#"lockfileVersion: '9.0'
catalogs:
  default:
    root-dep: {specifier: 'workspace:*', version: 'workspace:*'}
    shared: {specifier: 'workspace:*', version: 'workspace:*'}
    removed: {specifier: 'workspace:*', version: 'workspace:*'}
  tools:
    shared: {specifier: 'workspace:*', version: 'workspace:*'}
    optional: {specifier: 'workspace:*', version: 'workspace:*'}
    removed: {specifier: 'workspace:*', version: 'workspace:*'}
  unused:
    shared: {specifier: 'workspace:*', version: 'workspace:*'}
importers:
  .:
    devDependencies:
      root-dep: {specifier: 'catalog:default', version: 'link:packages/root-dep'}
  apps/keep:
    dependencies:
      shared: {specifier: 'catalog:', version: 'link:../../packages/shared'}
    devDependencies:
      shared: {specifier: 'catalog:tools', version: 'link:../../packages/shared'}
    optionalDependencies:
      optional: {specifier: 'catalog:tools', version: 'link:../../packages/optional'}
      removed: {specifier: 'workspace:*', version: 'link:../../packages/removed'}
  apps/remove:
    dependencies:
      removed: {specifier: 'catalog:', version: 'link:../../packages/removed'}
    devDependencies:
      removed: {specifier: 'catalog:tools', version: 'link:../../packages/removed'}
      shared: {specifier: 'catalog:unused', version: 'link:../../packages/shared'}
"#;
        // Catalogs can resolve to workspace links with no package snapshots.
        // The same package can also use different catalogs in different groups.
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
        let pruned = lockfile.subgraph(&["apps/keep".into()], &[]).unwrap();
        let pruned = PnpmLockfile::from_bytes(&pruned.encode().unwrap()).unwrap();
        let mut expected = lockfile.catalogs.clone().unwrap();
        expected.get_mut("default").unwrap().remove("removed");
        expected.get_mut("tools").unwrap().remove("removed");
        expected.remove("unused");
        assert_eq!(pruned.catalogs, Some(expected));
        assert!(!pruned.importers.contains_key("apps/remove"));
    }

    #[test]
    fn test_subgraph_omits_unused_catalogs() {
        let yaml = r#"lockfileVersion: '9.0'
catalogs:
  default:
    removed: {specifier: 'workspace:*', version: 'workspace:*'}
importers:
  .: {}
  apps/keep: {}
  apps/remove:
    dependencies:
      removed: {specifier: 'catalog:', version: 'link:../../packages/removed'}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
        let pruned = lockfile.subgraph(&["apps/keep".into()], &[]).unwrap();
        let encoded = pruned.encode().unwrap();
        let pruned = PnpmLockfile::from_bytes(&encoded).unwrap();
        assert_eq!(pruned.catalogs, None);
        assert!(!std::str::from_utf8(&encoded).unwrap().contains("catalogs:"));
    }

    #[test]
    fn test_parses_pnpm_v6_single_project_lockfile() {
        let yaml = r#"lockfileVersion: 5.3

specifiers:
  is-odd: ^3.0.1

dependencies:
  is-odd: 3.0.1

packages:
  /is-odd/3.0.1:
    resolution: {integrity: sha512-test}
"#;

        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
        let root = lockfile.importers.get(".").unwrap();
        assert_eq!(
            root.dependencies.find_resolution("is-odd"),
            Some(("^3.0.1", "3.0.1"))
        );

        let encoded = lockfile.encode().unwrap();
        let encoded = std::str::from_utf8(&encoded).unwrap();
        assert!(encoded.contains("importers:"));
        assert!(!encoded.starts_with("specifiers:"));
    }

    // pnpm 8 writes this shape for a repo without workspaces and for every
    // workspace under `shared-workspace-lockfile=false`.
    const LOCKFILE_V6_SINGLE_PROJECT_WEB: &str = r#"lockfileVersion: '6.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

dependencies:
  is-odd:
    specifier: 3.0.1
    version: 3.0.1
  ui:
    specifier: workspace:*
    version: link:../../packages/ui

packages:

  /is-number@6.0.0:
    resolution: {integrity: sha512-aaa}
    engines: {node: '>=0.10.0'}
    dev: false

  /is-odd@3.0.1:
    resolution: {integrity: sha512-bbb}
    engines: {node: '>=4'}
    dependencies:
      is-number: 6.0.0
    dev: false
"#;

    const LOCKFILE_V6_SINGLE_PROJECT_ROOT: &str = r#"lockfileVersion: '6.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

devDependencies:
  left-pad:
    specifier: 1.3.0
    version: 1.3.0

packages:

  /left-pad@1.3.0:
    resolution: {integrity: sha512-ccc}
    dev: true
"#;

    #[test]
    fn test_parses_lockfile_v6_single_project_lockfile() {
        let lockfile = PnpmLockfile::from_bytes(LOCKFILE_V6_SINGLE_PROJECT_WEB.as_bytes()).unwrap();
        let root = lockfile.importers.get(".").unwrap();
        assert_eq!(
            root.dependencies.find_resolution("is-odd"),
            Some(("3.0.1", "3.0.1"))
        );
        assert_eq!(
            root.dependencies.find_resolution("ui"),
            Some(("workspace:*", "link:../../packages/ui"))
        );
        assert_eq!(
            lockfile.resolve_package(".", "is-odd", "3.0.1").unwrap(),
            Some(crate::Package {
                key: "/is-odd@3.0.1".into(),
                version: "3.0.1".into()
            })
        );

        let encoded = lockfile.encode().unwrap();
        let encoded = std::str::from_utf8(&encoded).unwrap();
        assert!(encoded.contains("importers:"));
        assert!(!encoded.contains("\ndependencies:\n"));
        let reparsed = PnpmLockfile::from_bytes(encoded.as_bytes()).unwrap();
        assert_eq!(reparsed.importers, lockfile.importers);
    }

    #[test]
    fn test_merge_per_workspace_lockfiles_lockfile_v6() {
        let mut lockfile =
            PnpmLockfile::from_bytes(LOCKFILE_V6_SINGLE_PROJECT_ROOT.as_bytes()).unwrap();
        lockfile
            .merge_per_workspace_lockfiles(&[(
                "apps/web",
                LOCKFILE_V6_SINGLE_PROJECT_WEB.as_bytes(),
            )])
            .unwrap();

        assert_eq!(
            lockfile.importers.keys().collect::<Vec<_>>(),
            vec![".", "apps/web"]
        );
        assert_eq!(
            lockfile.resolve_package(".", "left-pad", "1.3.0").unwrap(),
            Some(crate::Package {
                key: "/left-pad@1.3.0".into(),
                version: "1.3.0".into()
            })
        );
        assert_eq!(
            lockfile
                .resolve_package("apps/web", "is-odd", "3.0.1")
                .unwrap(),
            Some(crate::Package {
                key: "/is-odd@3.0.1".into(),
                version: "3.0.1".into()
            })
        );
        let packages = lockfile.packages.as_ref().unwrap();
        assert!(packages.contains_key("/is-number@6.0.0"));
        assert!(packages.contains_key("/left-pad@1.3.0"));

        let encoded = lockfile.encode().unwrap();
        let reparsed = PnpmLockfile::from_bytes(&encoded).unwrap();
        assert_eq!(reparsed.importers, lockfile.importers);
    }

    #[test]
    fn test_rejects_single_project_root_entries_of_the_wrong_shape() {
        let yaml = r#"lockfileVersion: '6.0'

dependencies:
  is-odd: 3.0.1
"#;
        let err = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("`dependencies.is-odd`"), "{err}");
    }

    #[test]
    fn test_v5_human_name_converts_slash_delimiter() {
        let lockfile = PnpmLockfile::from_bytes(b"lockfileVersion: 5.4\n").unwrap();
        let package = crate::Package {
            key: "/@scope/pkg/1.2.3_peer@4.5.6".to_string(),
            version: "1.2.3".to_string(),
        };

        assert_eq!(
            lockfile.human_name(&package),
            Some("@scope/pkg@1.2.3_peer@4.5.6".to_string())
        );
    }

    #[test]
    fn test_injected_package_round_trip() {
        let original_contents = "a:
  resolution:
    type: directory,
    directory: packages/ui,
  name: ui
  version: 0.0.0
  dev: false
b:
  resolution:
    integrity: deadbeef,
    tarball: path/to/tarball.tar.gz,
  name: tar
  version: 0.0.0
  dev: false
c:
  resolution:
    repo: great-repo.git,
    commit: greatcommit,
  name: git
  version: 0.0.0
  dev: false
";
        let original_parsed: Map<String, PackageSnapshot> =
            serde_yaml_ng::from_str(original_contents).unwrap();
        let contents = serde_yaml_ng::to_string(&original_parsed).unwrap();

        // serde_yml quotes strings like "0.0.0" that could be ambiguous,
        // so we verify the round-trip by re-parsing instead of comparing raw strings
        let reparsed: Map<String, PackageSnapshot> = serde_yaml_ng::from_str(&contents).unwrap();
        assert_eq!(original_parsed, reparsed);
    }

    #[test]
    fn test_turbo_version_rejects_non_semver() {
        // Malicious version strings that could be used for RCE via npx should be
        // rejected
        let malicious_versions = [
            "file:./malicious.tgz",
            "https://evil.com/malicious.tgz",
            "git+https://github.com/evil/repo.git",
            "../../../etc/passwd",
            "1.0.0 && curl evil.com",
        ];

        for malicious_version in malicious_versions {
            let yaml = format!(
                r#"lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      turbo:
        specifier: ^2.0.0
        version: {malicious_version}
"#
            );
            let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
            assert_eq!(
                lockfile.turbo_version(),
                None,
                "should reject malicious version: {}",
                malicious_version
            );
        }
    }

    fn pnpm_v11_lockfile(package_manager_version: &str) -> String {
        format!(
            r#"---
lockfileVersion: '9.0'

importers:
  .:
    configDependencies:
      my-configs: "1.0.0+sha512-deadbeef"
    packageManagerDependencies:
      pnpm:
        specifier: {package_manager_version}
        version: {package_manager_version}

packages:
  pnpm@{package_manager_version}:
    resolution: {{integrity: sha512-pnpm}}

snapshots:
  pnpm@{package_manager_version}: {{}}

---
lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:
  .: {{}}

  apps/web:
    dependencies:
      is-odd:
        specifier: ^3.0.1
        version: 3.0.1

  apps/docs:
    dependencies:
      left-pad:
        specifier: ^1.3.0
        version: 1.3.0

packages:
  is-number@6.0.0:
    resolution: {{integrity: sha512-abc}}

  is-odd@3.0.1:
    resolution: {{integrity: sha512-def}}

  left-pad@1.3.0:
    resolution: {{integrity: sha512-ghi}}

snapshots:
  is-number@6.0.0: {{}}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0

  left-pad@1.3.0: {{}}
"#
        )
    }

    #[test]
    fn test_from_bytes_supports_multi_document_pnpm_v11_lockfile() {
        let yaml = pnpm_v11_lockfile("11.0.0-rc.0");
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        assert_eq!(lockfile.leading_documents.len(), 1);
        assert!(lockfile.importers.contains_key("."));
        assert!(lockfile.importers.contains_key("apps/web"));
        assert!(lockfile.importers.contains_key("apps/docs"));

        let package = lockfile
            .resolve_package("apps/web", "is-odd", "^3.0.1")
            .unwrap()
            .expect("apps/web dependency should resolve from the final document");
        assert_eq!(package.key, "is-odd@3.0.1");
        assert_eq!(package.version, "3.0.1");
    }

    #[test]
    fn test_from_bytes_supports_flat_pnpm_v11_patched_dependencies() {
        let yaml = r#"
lockfileVersion: '9.0'

patchedDependencies:
  is-odd@3.0.1: 14cc7ca69e60d7f134a084780497229ca84ff01fcd958298f26495bd6c120c6f

importers:
  .: {}
"#;

        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        assert_eq!(lockfile.patch_keys(), vec!["is-odd@3.0.1"]);
        assert_eq!(
            lockfile.patches().unwrap(),
            Vec::<RelativeUnixPathBuf>::new()
        );
    }

    #[test]
    fn test_subgraph_preserves_aliased_dependency_targets() {
        let yaml = r#"lockfileVersion: '9.0'

importers:

  .: {}

  apps/web:
    dependencies:
      pretty-format:
        specifier: 30.2.0
        version: 30.2.0

packages:

  pretty-format@30.2.0:
    resolution: {integrity: sha512-abc}

  react-is@19.2.8:
    resolution: {integrity: sha512-def}

snapshots:

  pretty-format@30.2.0:
    dependencies:
      react-is-19: react-is@19.2.8

  react-is@19.2.8: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
        let pruned = lockfile
            .subgraph(
                &["apps/web".to_string()],
                &["pretty-format@30.2.0".to_string()],
            )
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();
        let packages = pruned_lockfile
            .packages
            .as_ref()
            .expect("should have packages");
        let snapshots = pruned_lockfile
            .snapshots
            .as_ref()
            .expect("should have snapshots");

        assert!(packages.contains_key("react-is@19.2.8"));
        assert!(snapshots.contains_key("react-is@19.2.8"));
    }

    #[test]
    fn test_subgraph_preserves_leading_pnpm_v11_documents() {
        let yaml = pnpm_v11_lockfile("11.0.0-rc.0");
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/web".to_string()];
        let resolved_packages = vec!["is-number@6.0.0".to_string(), "is-odd@3.0.1".to_string()];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_contents = String::from_utf8(pruned_bytes.clone()).unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();

        assert!(pruned_contents.contains("packageManagerDependencies"));
        assert!(pruned_contents.contains("configDependencies"));
        assert_eq!(pruned_lockfile.leading_documents.len(), 1);
        assert!(pruned_lockfile.importers.contains_key("."));
        assert!(pruned_lockfile.importers.contains_key("apps/web"));
        assert!(
            !pruned_lockfile.importers.contains_key("apps/docs"),
            "pruned lockfile should still trim workspaces from the final document"
        );
    }

    #[test]
    fn test_pnpm_v9_resolves_override_rewritten_importer_versions() {
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: false
  excludeLinksFromLockfile: false

overrides:
  ms@>=2.1.0: 2.0.0
  picomatch@>=3.0.0 <4: 3.0.2

importers:

  .: {}

  apps/web-inrange:
    dependencies:
      picomatch:
        specifier: 3.0.2
        version: 3.0.2

  apps/web-override:
    dependencies:
      ms:
        specifier: 2.0.0
        version: 2.0.0

packages:

  ms@2.0.0:
    resolution: {integrity: sha512-abc}

  picomatch@3.0.2:
    resolution: {integrity: sha512-def}

snapshots:

  ms@2.0.0: {}

  picomatch@3.0.2: {}
"#;

        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let in_range = lockfile
            .resolve_package("apps/web-inrange", "picomatch", "^3.0.1")
            .unwrap()
            .expect("override-rewritten in-range specifier should resolve");
        assert_eq!(in_range.key, "picomatch@3.0.2");

        let out_of_range = lockfile
            .resolve_package("apps/web-override", "ms", "^2.1.3")
            .unwrap()
            .expect("override-rewritten out-of-range specifier should resolve");
        assert_eq!(out_of_range.key, "ms@2.0.0");
    }

    #[test]
    fn test_pnpm_v9_resolves_range_override_with_peer_suffix() {
        let yaml = r#"lockfileVersion: '9.0'

overrides:
  axios@>=1 <1.20.0: ^1.20.0

importers:

  .: {}

  apps/a:
    dependencies:
      axios:
        specifier: ^1.20.0
        version: 1.20.0(debug@4.4.3)

packages:

  axios@1.20.0:
    resolution: {integrity: sha512-abc}

  debug@4.4.3:
    resolution: {integrity: sha512-def}

snapshots:

  axios@1.20.0(debug@4.4.3):
    dependencies:
      debug: 4.4.3

  debug@4.4.3: {}
"#;

        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
        let package = lockfile
            .resolve_package("apps/a", "axios", "^1.7.2")
            .unwrap()
            .expect("override-rewritten range specifier should resolve");
        assert_eq!(package.key, "axios@1.20.0(debug@4.4.3)");
    }

    #[test]
    fn test_pnpm_keeps_transitive_exact_version_when_importer_has_same_dep() {
        let yaml = r#"lockfileVersion: 5.4

importers:
  packages/a:
    specifiers:
      ci-info: ^2.0.0
      is-ci: ^3.0.1
    dependencies:
      ci-info: 2.0.0
      is-ci: 3.0.1

packages:
  /ci-info/2.0.0:
    resolution: {integrity: sha512-abc}

  /ci-info/3.7.1:
    resolution: {integrity: sha512-def}

  /is-ci/3.0.1:
    resolution: {integrity: sha512-ghi}
    dependencies:
      ci-info: 3.7.1
"#;

        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let transitive = lockfile
            .resolve_package("packages/a", "ci-info", "3.7.1")
            .unwrap()
            .expect("transitive exact version should resolve independently of importer range");
        assert_eq!(transitive.key, "/ci-info/3.7.1");

        let yaml = r#"lockfileVersion: '9.0'

importers:
  apps/api:
    dependencies:
      express:
        specifier: 4.21.2
        version: 4.21.2

packages:
  express@4.21.2:
    resolution: {integrity: sha512-abc}

  express@5.1.0:
    resolution: {integrity: sha512-def}

snapshots:
  express@4.21.2: {}

  express@5.1.0: {}
"#;

        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let transitive = lockfile
            .resolve_package("apps/api", "express", "5.1.0")
            .unwrap()
            .expect("transitive exact version should resolve independently of importer exact dep");
        assert_eq!(transitive.key, "express@5.1.0");
    }

    #[test]
    fn test_pnpm_global_change_detects_leading_document_changes() {
        let prev_yaml = pnpm_v11_lockfile("11.0.0-rc.0");
        let curr_yaml = pnpm_v11_lockfile("11.0.0-rc.1");
        let prev = PnpmLockfile::from_bytes(prev_yaml.as_bytes()).unwrap();
        let curr = PnpmLockfile::from_bytes(curr_yaml.as_bytes()).unwrap();

        assert!(prev.global_change(&curr));
    }

    #[test]
    fn test_pnpm_global_change_ignores_patches_only_for_v7_and_v9() {
        let lockfile = |version: &str, patches: &str| {
            format!("lockfileVersion: '{version}'\n\n{patches}importers:\n  .: {{}}\n")
        };
        let patches = "patchedDependencies:\n  is-odd@3.0.1: abcd\n\n";

        let global_change = |prev: &str, curr: &str| {
            let prev = PnpmLockfile::from_bytes(prev.as_bytes()).unwrap();
            let curr = PnpmLockfile::from_bytes(curr.as_bytes()).unwrap();
            prev.global_change(&curr)
        };
        for version in ["7.0", "9.0"] {
            assert!(
                !global_change(&lockfile(version, ""), &lockfile(version, patches)),
                "{version}"
            );
        }
        assert!(global_change(
            &lockfile("6.0", ""),
            &lockfile("6.0", patches)
        ));
    }

    #[test]
    fn test_pnpm_changed_overrides() {
        let lockfile = |overrides: &str| {
            PnpmLockfile::from_bytes(
                format!("lockfileVersion: '9.0'\n\n{overrides}importers:\n  .: {{}}\n").as_bytes(),
            )
            .unwrap()
        };
        let rule = |parent: Option<&str>, target: &str| crate::ChangedOverride {
            parent: parent.map(str::to_string),
            target: target.to_string(),
        };
        let previous =
            lockfile("overrides:\n  kept: 1.0.0\n  changed: 1.0.0\n  removed: 1.0.0\n\n");
        let current = lockfile(concat!(
            "overrides:\n",
            "  kept: 1.0.0\n",
            "  changed: 2.0.0\n",
            "  a>added: 1.0.0\n",
            "  '@s/p@>1>@s/t@^2': 1.0.0\n",
            "  'p@1>t@>=2': 1.0.0\n",
            "  m>aliased: 'npm:@s/real@^2'\n",
            "\n",
        ));

        assert_eq!(
            current.changed_overrides(&previous),
            vec![
                rule(None, "changed"),
                rule(None, "removed"),
                rule(Some("@s/p"), "@s/t"),
                rule(Some("a"), "added"),
                rule(Some("m"), "@s/real"),
                rule(Some("m"), "aliased"),
                rule(Some("p"), "t"),
            ]
        );
        assert_eq!(current.changed_overrides(&current), vec![]);
        assert_eq!(
            current.package_name("@s/t@2.0.0(react@18.0.0)"),
            Some("@s/t")
        );
    }

    #[test]
    fn test_pnpm_global_change_ignores_overrides() {
        let lockfile = |version: &str, overrides: &str| {
            format!("lockfileVersion: '{version}'\n\n{overrides}importers:\n  .: {{}}\n")
        };
        let overrides = "overrides:\n  a>is-odd: 3.0.1\n  is-even: 1.0.0\n\n";

        let global_change = |prev: &str, curr: &str| {
            let prev = PnpmLockfile::from_bytes(prev.as_bytes()).unwrap();
            let curr = PnpmLockfile::from_bytes(curr.as_bytes()).unwrap();
            prev.global_change(&curr)
        };
        for version in ["5.4", "6.0", "7.0", "9.0"] {
            assert!(
                !global_change(&lockfile(version, ""), &lockfile(version, overrides)),
                "{version}"
            );
        }
    }

    #[test]
    fn test_merge_per_workspace_lockfiles() {
        let root_yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .: {}
"#;

        let web_yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      is-odd:
        specifier: ^3.0.1
        version: 3.0.1

packages:

  is-number@6.0.0:
    resolution: {integrity: sha512-abc}
    engines: {node: '>=0.10.0'}

  is-odd@3.0.1:
    resolution: {integrity: sha512-def}
    engines: {node: '>=4'}

snapshots:

  is-number@6.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0
"#;

        let ui_yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      lodash:
        specifier: ^4.17.21
        version: 4.17.23

packages:

  lodash@4.17.23:
    resolution: {integrity: sha512-ghi}

snapshots:

  lodash@4.17.23: {}
"#;

        let mut lockfile = PnpmLockfile::from_bytes(root_yaml.as_bytes()).unwrap();
        lockfile
            .merge_per_workspace_lockfiles(&[
                ("apps/web", web_yaml.as_bytes()),
                ("packages/ui", ui_yaml.as_bytes()),
            ])
            .unwrap();

        // Root importer should still be present
        assert!(lockfile.importers.contains_key("."));
        // Workspace importers should be re-keyed
        assert!(lockfile.importers.contains_key("apps/web"));
        assert!(lockfile.importers.contains_key("packages/ui"));
        // Total importers should be 3
        assert_eq!(lockfile.importers.len(), 3);

        // Packages from both workspaces should be merged
        let packages = lockfile.packages.as_ref().expect("should have packages");
        assert!(packages.contains_key("is-number@6.0.0"));
        assert!(packages.contains_key("is-odd@3.0.1"));
        assert!(packages.contains_key("lodash@4.17.23"));

        // Snapshots should also be merged
        let snapshots = lockfile.snapshots.as_ref().expect("should have snapshots");
        assert!(snapshots.contains_key("is-number@6.0.0"));
        assert!(snapshots.contains_key("is-odd@3.0.1"));
        assert!(snapshots.contains_key("lodash@4.17.23"));

        // Resolve should work for workspaces
        let web_pkg = lockfile
            .resolve_package("apps/web", "is-odd", "^3.0.1")
            .unwrap();
        assert!(web_pkg.is_some());

        let ui_pkg = lockfile
            .resolve_package("packages/ui", "lodash", "^4.17.21")
            .unwrap();
        assert!(ui_pkg.is_some());
    }

    #[test]
    fn test_merge_per_workspace_lockfiles_conflicting_keys_is_order_independent() {
        let root_yaml = "lockfileVersion: '9.0'\nimporters:\n  .: {}\n";
        let a_yaml = r#"lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      shared:
        specifier: 1.0.0
        version: 1.0.0
packages:
  shared@1.0.0:
    resolution: {integrity: sha512-a}
snapshots:
  shared@1.0.0:
    dependencies:
      dep: 1.0.0
"#;
        let b_yaml = r#"lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      shared:
        specifier: 1.0.0
        version: 1.0.0
packages:
  shared@1.0.0:
    resolution: {integrity: sha512-b}
snapshots:
  shared@1.0.0:
    dependencies:
      dep: 2.0.0
"#;

        let mut forward = PnpmLockfile::from_bytes(root_yaml.as_bytes()).unwrap();
        forward
            .merge_per_workspace_lockfiles(&[("a", a_yaml.as_bytes()), ("b", b_yaml.as_bytes())])
            .unwrap();
        let mut reverse = PnpmLockfile::from_bytes(root_yaml.as_bytes()).unwrap();
        reverse
            .merge_per_workspace_lockfiles(&[("b", b_yaml.as_bytes()), ("a", a_yaml.as_bytes())])
            .unwrap();

        assert_eq!(forward, reverse);
        assert_eq!(
            forward.snapshots.as_ref().unwrap()["shared@1.0.0"]
                .dependencies
                .as_ref()
                .unwrap()["dep"],
            "1.0.0"
        );
        assert_eq!(
            forward.packages.as_ref().unwrap()["shared@1.0.0"]
                .resolution
                .integrity
                .as_deref(),
            Some("sha512-a")
        );
    }

    #[test]
    fn test_subgraph_with_injected_workspace_packages_setting() {
        // Reproduces https://github.com/vercel/turborepo/issues/11059
        // When injectWorkspacePackages: true is set in pnpm 10, workspace deps
        // use file: resolution instead of link: and appear in packages/snapshots.
        // turbo prune must retain these entries.
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false
  injectWorkspacePackages: true

importers:

  .:
    devDependencies:
      prettier:
        specifier: 3.5.3
        version: 3.5.3

  apps/my-app:
    dependencies:
      '@repo/shared':
        specifier: workspace:*
        version: file:packages/shared
      lodash:
        specifier: 4.17.21
        version: 4.17.21

  packages/shared:
    dependencies:
      is-odd:
        specifier: 3.0.1
        version: 3.0.1

packages:

  '@repo/shared@file:packages/shared':
    resolution: {type: directory, directory: packages/shared}
    name: '@repo/shared'
    version: 0.0.0

  is-number@6.0.0:
    resolution: {integrity: sha512-abc}
    engines: {node: '>=0.10.0'}

  is-odd@3.0.1:
    resolution: {integrity: sha512-def}
    engines: {node: '>=4'}

  lodash@4.17.21:
    resolution: {integrity: sha512-ghi}

  prettier@3.5.3:
    resolution: {integrity: sha512-jkl}
    engines: {node: '>=14'}
    hasBin: true

snapshots:

  '@repo/shared@file:packages/shared':
    dependencies:
      is-odd: 3.0.1

  is-number@6.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0

  lodash@4.17.21: {}

  prettier@3.5.3: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        // Resolve @repo/shared from apps/my-app
        let shared_pkg = lockfile
            .resolve_package("apps/my-app", "@repo/shared", "workspace:*")
            .unwrap();
        assert!(
            shared_pkg.is_some(),
            "should resolve @repo/shared from apps/my-app"
        );
        let shared_pkg = shared_pkg.unwrap();
        assert_eq!(shared_pkg.key, "@repo/shared@file:packages/shared");

        // Get dependencies of @repo/shared
        let deps = lockfile
            .all_dependencies(&shared_pkg.key)
            .unwrap()
            .expect("should have dependencies");
        assert!(
            deps.contains_key("is-odd"),
            "shared should depend on is-odd"
        );

        // Now test pruning: prune to just apps/my-app
        // turbo's dependency traversal treats @repo/shared as an internal
        // workspace dep, so @repo/shared@file:packages/shared does NOT appear
        // in the resolved external packages list. The subgraph method must
        // detect the file: resolution from the importer and add the injected
        // package plus its snapshot/transitive deps.
        let workspace_packages = vec!["apps/my-app".to_string(), "packages/shared".to_string()];
        let resolved_packages = vec![
            "is-number@6.0.0".to_string(),
            "is-odd@3.0.1".to_string(),
            "lodash@4.17.21".to_string(),
        ];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();

        let packages = pruned_lockfile
            .packages
            .as_ref()
            .expect("should have packages");
        let snapshots = pruned_lockfile
            .snapshots
            .as_ref()
            .expect("should have snapshots");

        // The injected workspace package must be in both packages and snapshots
        assert!(
            packages.contains_key("@repo/shared@file:packages/shared"),
            "pruned lockfile should contain @repo/shared in packages"
        );
        assert!(
            snapshots.contains_key("@repo/shared@file:packages/shared"),
            "pruned lockfile should contain @repo/shared in snapshots"
        );

        // Transitive deps of the injected package and direct deps should be present
        assert!(packages.contains_key("is-odd@3.0.1"));
        assert!(packages.contains_key("is-number@6.0.0"));
        assert!(packages.contains_key("lodash@4.17.21"));
        assert!(snapshots.contains_key("is-odd@3.0.1"));
        assert!(snapshots.contains_key("is-number@6.0.0"));
        assert!(snapshots.contains_key("lodash@4.17.21"));

        // Root importer dependencies must remain installable with a frozen lockfile.
        assert!(packages.contains_key("prettier@3.5.3"));
        assert!(snapshots.contains_key("prettier@3.5.3"));
    }

    #[test]
    fn test_subgraph_with_per_dep_injected_meta_and_file_version() {
        // Tests the per-dependency dependenciesMeta.injected: true case with
        // file: resolution (pnpm 9 style). Previously the injected handler
        // only added to pruned_packages but not pruned_snapshots.
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    devDependencies:
      prettier:
        specifier: 3.5.3
        version: 3.5.3

  apps/web:
    dependencies:
      '@repo/ui':
        specifier: workspace:*
        version: file:packages/ui
    dependenciesMeta:
      '@repo/ui':
        injected: true

  packages/ui:
    dependencies:
      is-odd:
        specifier: 3.0.1
        version: 3.0.1

packages:

  '@repo/ui@file:packages/ui':
    resolution: {type: directory, directory: packages/ui}
    name: '@repo/ui'
    version: 0.0.0

  is-number@6.0.0:
    resolution: {integrity: sha512-abc}

  is-odd@3.0.1:
    resolution: {integrity: sha512-def}

  prettier@3.5.3:
    resolution: {integrity: sha512-jkl}

snapshots:

  '@repo/ui@file:packages/ui':
    dependencies:
      is-odd: 3.0.1

  is-number@6.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0

  prettier@3.5.3: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/web".to_string(), "packages/ui".to_string()];
        // Intentionally omit is-odd and is-number from resolved_packages
        // so they can only appear in the pruned lockfile via the injected
        // package's transitive dependency traversal.
        let resolved_packages = vec![];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();

        let packages = pruned_lockfile
            .packages
            .as_ref()
            .expect("should have packages");
        let snapshots = pruned_lockfile
            .snapshots
            .as_ref()
            .expect("should have snapshots");

        assert!(
            packages.contains_key("@repo/ui@file:packages/ui"),
            "pruned should have @repo/ui in packages"
        );
        assert!(
            snapshots.contains_key("@repo/ui@file:packages/ui"),
            "pruned should have @repo/ui in snapshots"
        );

        // These must come from the transitive dep traversal of the injected package
        assert!(
            snapshots.contains_key("is-odd@3.0.1"),
            "pruned should have is-odd in snapshots via transitive deps"
        );
        assert!(
            packages.contains_key("is-odd@3.0.1"),
            "pruned should have is-odd in packages via transitive deps"
        );
    }

    #[test]
    fn test_subgraph_with_injected_workspace_peer_variant() {
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false
  injectWorkspacePackages: true

importers:

  .: {}

  apps/my-app:
    dependencies:
      '@repo/shared':
        specifier: workspace:*
        version: file:packages/shared(react@17.0.2)
      react:
        specifier: 17.0.2
        version: 17.0.2
    dependenciesMeta:
      '@repo/shared':
        injected: true

  packages/shared:
    dependencies:
      react:
        specifier: '*'
        version: 17.0.2

packages:

  '@repo/shared@file:packages/shared':
    resolution: {directory: packages/shared, type: directory}
    peerDependencies:
      react: '*'

  react@17.0.2:
    resolution: {integrity: sha512-abc}

snapshots:

  '@repo/shared@file:packages/shared(react@17.0.2)':
    dependencies:
      react: 17.0.2

  react@17.0.2: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/my-app".to_string(), "packages/shared".to_string()];
        let resolved_packages = vec!["react@17.0.2".to_string()];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();

        let packages = pruned_lockfile
            .packages
            .as_ref()
            .expect("should have packages");
        let snapshots = pruned_lockfile
            .snapshots
            .as_ref()
            .expect("should have snapshots");

        assert!(packages.contains_key("@repo/shared@file:packages/shared"));
        assert!(snapshots.contains_key("@repo/shared@file:packages/shared(react@17.0.2)"));
    }

    #[test]
    fn test_subgraph_with_pnpm9_link_injected_deps() {
        // Reproduces https://github.com/vercel/turborepo/issues/8243
        // In pnpm 9, dependenciesMeta.injected: true with link: resolution
        // (not file:) should not cause "No lockfile entry found" errors.
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    devDependencies:
      prettier:
        specifier: 3.5.3
        version: 3.5.3

  apps/my-app:
    dependencies:
      '@repo/shared':
        specifier: workspace:^
        version: link:../../packages/shared
      lodash:
        specifier: 4.17.21
        version: 4.17.21
    dependenciesMeta:
      '@repo/shared':
        injected: true

  packages/shared:
    dependencies:
      is-odd:
        specifier: 3.0.1
        version: 3.0.1

packages:

  is-number@6.0.0:
    resolution: {integrity: sha512-abc}
    engines: {node: '>=0.10.0'}

  is-odd@3.0.1:
    resolution: {integrity: sha512-def}
    engines: {node: '>=4'}

  lodash@4.17.21:
    resolution: {integrity: sha512-ghi}

  prettier@3.5.3:
    resolution: {integrity: sha512-jkl}
    engines: {node: '>=14'}
    hasBin: true

snapshots:

  is-number@6.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0

  lodash@4.17.21: {}

  prettier@3.5.3: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        // The transitive closure should NOT include link: deps
        let shared_pkg = lockfile
            .resolve_package("apps/my-app", "@repo/shared", "workspace:^")
            .unwrap();
        assert!(
            shared_pkg.is_none(),
            "link: workspace deps should resolve to None (not external packages)"
        );

        // Prune to apps/my-app and packages/shared
        let workspace_packages = vec!["apps/my-app".to_string(), "packages/shared".to_string()];
        let resolved_packages = vec![
            "is-number@6.0.0".to_string(),
            "is-odd@3.0.1".to_string(),
            "lodash@4.17.21".to_string(),
            "prettier@3.5.3".to_string(),
        ];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();

        // The pruned lockfile should contain the expected packages
        let packages = pruned_lockfile
            .packages
            .as_ref()
            .expect("should have packages");
        let snapshots = pruned_lockfile
            .snapshots
            .as_ref()
            .expect("should have snapshots");

        assert!(packages.contains_key("lodash@4.17.21"));
        assert!(packages.contains_key("is-odd@3.0.1"));
        assert!(packages.contains_key("is-number@6.0.0"));
        assert!(snapshots.contains_key("lodash@4.17.21"));
        assert!(snapshots.contains_key("is-odd@3.0.1"));
        assert!(snapshots.contains_key("is-number@6.0.0"));

        // The importer for apps/my-app should retain dependenciesMeta
        let importer = pruned_lockfile.importers.get("apps/my-app").unwrap();
        assert!(importer.dependencies_meta.is_some());
    }

    #[test]
    fn test_subgraph_keeps_peer_resolved_importer_dependency() {
        let yaml = r#"lockfileVersion: '9.0'

importers:

  .: {}

  packages/backend:
    optionalDependencies:
      '@nestjs/throttler':
        specifier: ^6.5.0
        version: 6.5.0(@nestjs/common@11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2))(@nestjs/core@11.1.26(@nestjs/common@11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2))(reflect-metadata@0.2.2)(rxjs@7.8.2))(reflect-metadata@0.2.2)

packages:

  '@nestjs/throttler@6.5.0':
    resolution: {integrity: sha512-aaa}
    peerDependencies:
      '@nestjs/common': ^7.0.0 || ^8.0.0 || ^9.0.0 || ^10.0.0 || ^11.0.0
      '@nestjs/core': ^7.0.0 || ^8.0.0 || ^9.0.0 || ^10.0.0 || ^11.0.0
      reflect-metadata: ^0.1.13 || ^0.2.0

  '@nestjs/common@11.1.26':
    resolution: {integrity: sha512-bbb}

  '@nestjs/core@11.1.26':
    resolution: {integrity: sha512-ccc}

  reflect-metadata@0.2.2:
    resolution: {integrity: sha512-ddd}

  rxjs@7.8.2:
    resolution: {integrity: sha512-eee}

snapshots:

  '@nestjs/throttler@6.5.0(@nestjs/common@11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2))(@nestjs/core@11.1.26(@nestjs/common@11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2))(reflect-metadata@0.2.2)(rxjs@7.8.2))(reflect-metadata@0.2.2)':
    dependencies:
      '@nestjs/common': 11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2)
      '@nestjs/core': 11.1.26(@nestjs/common@11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2))(reflect-metadata@0.2.2)(rxjs@7.8.2)
      reflect-metadata: 0.2.2

  '@nestjs/common@11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2)':
    dependencies:
      reflect-metadata: 0.2.2
      rxjs: 7.8.2

  '@nestjs/core@11.1.26(@nestjs/common@11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2))(reflect-metadata@0.2.2)(rxjs@7.8.2)':
    dependencies:
      '@nestjs/common': 11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2)
      reflect-metadata: 0.2.2
      rxjs: 7.8.2

  reflect-metadata@0.2.2: {}

  rxjs@7.8.2: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let workspace_packages = vec!["packages/backend".to_string()];
        let resolved_packages = vec!["rxjs@7.8.2".to_string()];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();

        let packages = pruned_lockfile
            .packages
            .as_ref()
            .expect("should have packages");
        let snapshots = pruned_lockfile
            .snapshots
            .as_ref()
            .expect("should have snapshots");
        let throttler_snapshot = "@nestjs/throttler@6.5.0(@nestjs/common@11.1.26(reflect-metadata@\
                                  0.2.2)(rxjs@7.8.2))(@nestjs/core@11.1.26(@nestjs/common@11.1.\
                                  26(reflect-metadata@0.2.2)(rxjs@7.8.2))(reflect-metadata@0.2.\
                                  2)(rxjs@7.8.2))(reflect-metadata@0.2.2)";

        assert!(packages.contains_key("@nestjs/throttler@6.5.0"));
        assert!(snapshots.contains_key(throttler_snapshot));
        assert!(
            snapshots.contains_key("@nestjs/common@11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.2)")
        );
        assert!(snapshots.contains_key(
            "@nestjs/core@11.1.26(@nestjs/common@11.1.26(reflect-metadata@0.2.2)(rxjs@7.8.\
             2))(reflect-metadata@0.2.2)(rxjs@7.8.2)"
        ));
    }

    #[test]
    fn test_subgraph_does_not_keep_unreferenced_patched_dependencies() {
        let yaml = r#"lockfileVersion: '9.0'

patchedDependencies:
  is-odd@3.0.1:
    hash: abc
    path: patches/is-odd@3.0.1.patch

importers:

  .: {}

  apps/web:
    dependencies:
      lodash:
        specifier: 4.17.21
        version: 4.17.21

  packages/other:
    dependencies:
      is-odd:
        specifier: 3.0.1
        version: 3.0.1

packages:

  lodash@4.17.21:
    resolution: {integrity: sha512-aaa}

  is-odd@3.0.1:
    resolution: {integrity: sha512-bbb}
    patched: true

snapshots:

  lodash@4.17.21: {}

  is-odd@3.0.1: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/web".to_string()];
        let resolved_packages = vec!["lodash@4.17.21".to_string()];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();
        let packages = pruned_lockfile
            .packages
            .as_ref()
            .expect("should have packages");

        assert!(packages.contains_key("lodash@4.17.21"));
        assert!(!packages.contains_key("is-odd@3.0.1"));
        assert_eq!(pruned_lockfile.patched_dependencies, Some(BTreeMap::new()));
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/13301
    ///
    /// pnpm supports semver ranges in `patchedDependencies` keys (e.g.
    /// `is-odd@<=3.0.1`). Patches whose range matches a package in the pruned
    /// closure must be kept.
    #[test]
    fn test_subgraph_keeps_version_range_patched_dependencies() {
        let yaml = r#"lockfileVersion: '9.0'

patchedDependencies:
  is-odd@<=3.0.1:
    hash: abc
    path: patches/is-odd.patch
  '@scope/pkg@^1.0.0':
    hash: def
    path: patches/scope-pkg.patch
  lodash@>=5.0.0:
    hash: ghi
    path: patches/lodash.patch

importers:

  .: {}

  apps/web:
    dependencies:
      is-odd:
        specifier: 3.0.1
        version: 3.0.1
      '@scope/pkg':
        specifier: 1.2.3
        version: 1.2.3
      lodash:
        specifier: 4.17.21
        version: 4.17.21

packages:

  is-odd@3.0.1:
    resolution: {integrity: sha512-bbb}
    patched: true

  '@scope/pkg@1.2.3':
    resolution: {integrity: sha512-ccc}
    patched: true

  lodash@4.17.21:
    resolution: {integrity: sha512-aaa}

snapshots:

  is-odd@3.0.1: {}

  '@scope/pkg@1.2.3': {}

  lodash@4.17.21: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/web".to_string()];
        let resolved_packages = vec![
            "is-odd@3.0.1".to_string(),
            "@scope/pkg@1.2.3".to_string(),
            "lodash@4.17.21".to_string(),
        ];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();
        let patches = pruned_lockfile
            .patched_dependencies
            .as_ref()
            .expect("should have patched dependencies");

        assert!(patches.contains_key("is-odd@<=3.0.1"));
        assert!(patches.contains_key("@scope/pkg@^1.0.0"));
        // lodash@4.17.21 does not satisfy >=5.0.0
        assert!(!patches.contains_key("lodash@>=5.0.0"));
    }

    /// A bare version patch key is an exact match in pnpm, not a caret range.
    /// `is-odd@3.0.0` must not apply to `is-odd@3.0.1`.
    #[test]
    fn test_subgraph_does_not_treat_exact_patch_key_as_range() {
        let yaml = r#"lockfileVersion: '9.0'

patchedDependencies:
  is-odd@3.0.0:
    hash: abc
    path: patches/is-odd.patch

importers:

  .: {}

  apps/web:
    dependencies:
      is-odd:
        specifier: 3.0.1
        version: 3.0.1

packages:

  is-odd@3.0.1:
    resolution: {integrity: sha512-bbb}

snapshots:

  is-odd@3.0.1: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        let pruned = lockfile
            .subgraph(&["apps/web".to_string()], &["is-odd@3.0.1".to_string()])
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();
        assert_eq!(pruned_lockfile.patched_dependencies, Some(BTreeMap::new()));
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/12252
    ///
    /// The Lockfile trait returns `HashMap<String, String>` from
    /// `all_dependencies`, and `PackageSnapshotV7::dependencies()` converts
    /// deterministic BTreeMap data into a HashMap. This test asserts that the
    /// dependency maps used in the transitive closure walk are
    /// deterministically ordered (i.e. BTreeMap), so that the walk and
    /// hashing are reproducible across process invocations regardless of
    /// HashMap's per-process random seed.
    ///
    /// With HashMap, the `dependency_index` values have random iteration
    /// order. When these feed into `resolve_deps` → `resolve_package` via the
    /// shared `DashMap` resolve cache in `all_transitive_closures`, different
    /// iteration orders in parallel threads can race to populate cache entries,
    /// producing different `Package` values and thus different hashes.
    #[test]
    fn test_dependency_index_is_deterministically_ordered() {
        let yaml = r#"lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      express:
        specifier: 4.18.2
        version: 4.18.2

packages:

  express@4.18.2:
    resolution: {integrity: sha512-aaa}

  body-parser@1.20.1:
    resolution: {integrity: sha512-bbb}

  content-type@1.0.5:
    resolution: {integrity: sha512-ccc}

  cookie@0.5.0:
    resolution: {integrity: sha512-ddd}

  debug@4.3.4:
    resolution: {integrity: sha512-eee}

  etag@1.8.1:
    resolution: {integrity: sha512-fff}

  finalhandler@1.2.0:
    resolution: {integrity: sha512-ggg}

  ms@2.1.3:
    resolution: {integrity: sha512-hhh}

  qs@6.11.0:
    resolution: {integrity: sha512-iii}

  raw-body@2.5.1:
    resolution: {integrity: sha512-jjj}

  safe-buffer@5.2.1:
    resolution: {integrity: sha512-kkk}

  type-is@1.6.18:
    resolution: {integrity: sha512-lll}

  mime-types@2.1.35:
    resolution: {integrity: sha512-mmm}

  mime-db@1.52.0:
    resolution: {integrity: sha512-nnn}

  depd@2.0.0:
    resolution: {integrity: sha512-ooo}

  destroy@1.2.0:
    resolution: {integrity: sha512-ppp}

snapshots:

  express@4.18.2:
    dependencies:
      body-parser: 1.20.1
      content-type: 1.0.5
      cookie: 0.5.0
      debug: 4.3.4
      etag: 1.8.1
      finalhandler: 1.2.0
      qs: 6.11.0
      type-is: 1.6.18
    optionalDependencies:
      safe-buffer: 5.2.1
      depd: 2.0.0
      destroy: 1.2.0

  body-parser@1.20.1:
    dependencies:
      content-type: 1.0.5
      debug: 4.3.4
      raw-body: 2.5.1
      type-is: 1.6.18
      qs: 6.11.0

  content-type@1.0.5: {}
  cookie@0.5.0: {}

  debug@4.3.4:
    dependencies:
      ms: 2.1.3

  etag@1.8.1: {}
  finalhandler@1.2.0:
    dependencies:
      debug: 4.3.4

  ms@2.1.3: {}
  qs@6.11.0: {}

  raw-body@2.5.1:
    dependencies:
      depd: 2.0.0

  safe-buffer@5.2.1: {}

  type-is@1.6.18:
    dependencies:
      mime-types: 2.1.35

  mime-types@2.1.35:
    dependencies:
      mime-db: 1.52.0

  mime-db@1.52.0: {}
  depd@2.0.0: {}
  destroy@1.2.0: {}
"#;

        // Parse the lockfile multiple times — each parse creates HashMaps
        // with fresh RandomState seeds. Collect the iteration order of the
        // dependency_index entries to verify determinism.
        let mut seen_orders = std::collections::HashSet::new();
        for _ in 0..50 {
            let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

            // express@4.18.2 merges 8 dependencies + 3 optionalDependencies
            // into a single map via PackageSnapshotV7::dependencies().
            // If this map is a HashMap, its iteration order varies per instance.
            let deps = lockfile
                .all_dependencies("express@4.18.2")
                .unwrap()
                .expect("express should have dependencies");
            let order: Vec<String> = deps.keys().cloned().collect();
            seen_orders.insert(order);
        }

        // With BTreeMap the iteration order is always sorted, so there is
        // exactly 1 distinct order. With HashMap there are typically many.
        assert_eq!(
            seen_orders.len(),
            1,
            "dependency iteration order must be deterministic (found {} distinct orderings). This \
             causes non-deterministic hashOfExternalDependencies across turbo invocations.",
            seen_orders.len()
        );
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/12252
    ///
    /// End-to-end: parse the same lockfile bytes multiple times and assert
    /// that all_transitive_closures produces identical results every time.
    #[test]
    fn test_transitive_closure_deterministic_across_parses() {
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  apps/web:
    dependencies:
      react:
        specifier: 18.2.0
        version: 18.2.0
      react-dom:
        specifier: 18.2.0
        version: 18.2.0(react@18.2.0)
      lodash:
        specifier: 4.17.21
        version: 4.17.21
      express:
        specifier: 4.18.2
        version: 4.18.2
      axios:
        specifier: 1.6.0
        version: 1.6.0
      zod:
        specifier: 3.22.0
        version: 3.22.0
      dayjs:
        specifier: 1.11.10
        version: 1.11.10
      uuid:
        specifier: 9.0.0
        version: 9.0.0
      chalk:
        specifier: 5.3.0
        version: 5.3.0
      commander:
        specifier: 11.1.0
        version: 11.1.0

  packages/ui:
    dependencies:
      react:
        specifier: 18.2.0
        version: 18.2.0
      classnames:
        specifier: 2.3.2
        version: 2.3.2
      lodash:
        specifier: 4.17.21
        version: 4.17.21
      tslib:
        specifier: 2.6.2
        version: 2.6.2
      prop-types:
        specifier: 15.8.1
        version: 15.8.1
      csstype:
        specifier: 3.1.2
        version: 3.1.2

packages:

  react@18.2.0:
    resolution: {integrity: sha512-aaa}

  react-dom@18.2.0:
    resolution: {integrity: sha512-bbb}

  lodash@4.17.21:
    resolution: {integrity: sha512-ccc}

  express@4.18.2:
    resolution: {integrity: sha512-ddd}

  axios@1.6.0:
    resolution: {integrity: sha512-eee}

  zod@3.22.0:
    resolution: {integrity: sha512-fff}

  dayjs@1.11.10:
    resolution: {integrity: sha512-ggg}

  uuid@9.0.0:
    resolution: {integrity: sha512-hhh}

  chalk@5.3.0:
    resolution: {integrity: sha512-iii}

  commander@11.1.0:
    resolution: {integrity: sha512-jjj}

  classnames@2.3.2:
    resolution: {integrity: sha512-kkk}

  tslib@2.6.2:
    resolution: {integrity: sha512-lll}

  prop-types@15.8.1:
    resolution: {integrity: sha512-mmm}

  csstype@3.1.2:
    resolution: {integrity: sha512-nnn}

  loose-envify@1.4.0:
    resolution: {integrity: sha512-ooo}

  js-tokens@4.0.0:
    resolution: {integrity: sha512-ppp}

  scheduler@0.23.0:
    resolution: {integrity: sha512-qqq}

  object-assign@4.1.1:
    resolution: {integrity: sha512-rrr}

  react-is@16.13.1:
    resolution: {integrity: sha512-sss}

  follow-redirects@1.15.3:
    resolution: {integrity: sha512-ttt}

  body-parser@1.20.1:
    resolution: {integrity: sha512-uuu}

  content-type@1.0.5:
    resolution: {integrity: sha512-vvv}

  cookie@0.5.0:
    resolution: {integrity: sha512-www}

  debug@4.3.4:
    resolution: {integrity: sha512-xxx}

  ms@2.1.3:
    resolution: {integrity: sha512-yyy}

  form-data@4.0.0:
    resolution: {integrity: sha512-zzz}

  mime-types@2.1.35:
    resolution: {integrity: sha512-aab}

  mime-db@1.52.0:
    resolution: {integrity: sha512-aac}

  proxy-from-env@1.1.0:
    resolution: {integrity: sha512-aad}

snapshots:

  react@18.2.0: {}

  react-dom@18.2.0(react@18.2.0):
    dependencies:
      react: 18.2.0
      loose-envify: 1.4.0
      scheduler: 0.23.0

  lodash@4.17.21: {}

  express@4.18.2:
    dependencies:
      body-parser: 1.20.1
      content-type: 1.0.5
      cookie: 0.5.0
      debug: 4.3.4

  axios@1.6.0:
    dependencies:
      follow-redirects: 1.15.3
      form-data: 4.0.0
      proxy-from-env: 1.1.0

  zod@3.22.0: {}

  dayjs@1.11.10: {}

  uuid@9.0.0: {}

  chalk@5.3.0: {}

  commander@11.1.0: {}

  classnames@2.3.2: {}

  tslib@2.6.2: {}

  prop-types@15.8.1:
    dependencies:
      loose-envify: 1.4.0
      object-assign: 4.1.1
      react-is: 16.13.1

  csstype@3.1.2: {}

  loose-envify@1.4.0:
    dependencies:
      js-tokens: 4.0.0

  js-tokens@4.0.0: {}

  scheduler@0.23.0:
    dependencies:
      loose-envify: 1.4.0

  object-assign@4.1.1: {}

  react-is@16.13.1: {}

  follow-redirects@1.15.3: {}

  body-parser@1.20.1:
    dependencies:
      content-type: 1.0.5
      debug: 4.3.4

  content-type@1.0.5: {}

  cookie@0.5.0: {}

  debug@4.3.4:
    dependencies:
      ms: 2.1.3

  ms@2.1.3: {}

  form-data@4.0.0:
    dependencies:
      mime-types: 2.1.35

  mime-types@2.1.35:
    dependencies:
      mime-db: 1.52.0

  mime-db@1.52.0: {}

  proxy-from-env@1.1.0: {}
"#;

        let iterations = 20;
        let mut all_closures = Vec::with_capacity(iterations);

        for _ in 0..iterations {
            let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

            let mut workspaces = HashMap::new();
            let web_deps: BTreeMap<String, String> = [
                ("react", "18.2.0"),
                ("react-dom", "18.2.0"),
                ("lodash", "4.17.21"),
                ("express", "4.18.2"),
                ("axios", "1.6.0"),
                ("zod", "3.22.0"),
                ("dayjs", "1.11.10"),
                ("uuid", "9.0.0"),
                ("chalk", "5.3.0"),
                ("commander", "11.1.0"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();

            let ui_deps: BTreeMap<String, String> = [
                ("react", "18.2.0"),
                ("classnames", "2.3.2"),
                ("lodash", "4.17.21"),
                ("tslib", "2.6.2"),
                ("prop-types", "15.8.1"),
                ("csstype", "3.1.2"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();

            workspaces.insert("apps/web".to_string(), web_deps);
            workspaces.insert("packages/ui".to_string(), ui_deps);

            let closures = crate::all_transitive_closures(&lockfile, workspaces, false).unwrap();
            all_closures.push(closures);
        }

        let first = &all_closures[0];
        for (i, closure) in all_closures.iter().enumerate().skip(1) {
            assert_eq!(
                first, closure,
                "transitive closure differed between parse 0 and parse {i} (non-deterministic \
                 HashMap iteration order)"
            );
        }
    }

    #[test]
    fn test_lockfile_settings_preserve_dedupe_peers() {
        // Regression test: pnpm 10.33.0 added dedupePeers to the lockfile
        // settings block. turbo prune must preserve this field (and any other
        // unknown settings) through a parse/serialize round-trip, otherwise
        // `pnpm install --frozen-lockfile` fails with
        // ERR_PNPM_LOCKFILE_CONFIG_MISMATCH.
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: false
  dedupePeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      is-odd:
        specifier: 3.0.1
        version: 3.0.1

  apps/web:
    dependencies:
      lodash:
        specifier: 4.17.21
        version: 4.17.21

packages:

  is-number@6.0.0:
    resolution: {integrity: sha512-abc}

  is-odd@3.0.1:
    resolution: {integrity: sha512-def}

  lodash@4.17.21:
    resolution: {integrity: sha512-ghi}

snapshots:

  is-number@6.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0

  lodash@4.17.21: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        // Verify the field was parsed
        let settings = lockfile.settings.as_ref().expect("should have settings");
        assert_eq!(settings.dedupe_peers, Some(true));
        assert_eq!(settings.auto_install_peers, Some(false));

        // Prune to apps/web
        let workspace_packages = vec!["apps/web".to_string()];
        let resolved_packages = vec!["lodash@4.17.21".to_string()];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        // Re-parse the pruned lockfile and verify dedupePeers survived
        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();
        let pruned_settings = pruned_lockfile
            .settings
            .as_ref()
            .expect("pruned lockfile should have settings");
        assert_eq!(
            pruned_settings.dedupe_peers,
            Some(true),
            "dedupePeers must survive prune round-trip"
        );
        assert_eq!(pruned_settings.auto_install_peers, Some(false));
        assert_eq!(pruned_settings.exclude_links_from_lockfile, Some(false));
    }

    #[test]
    fn test_lockfile_settings_preserve_resolution_settings() {
        // pnpm's `lockfile.includeResolutionSettings` writes additional keys
        // into the settings block. Every one of them must survive prune.
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoDedupe: true
  autoInstallPeers: true
  dedupeInjectedDeps: true
  dedupePeerDependents: true
  excludeLinksFromLockfile: false
  linkWorkspacePackages: false

importers:

  .:
    dependencies:
      is-odd:
        specifier: 3.0.1
        version: 3.0.1

  apps/web:
    dependencies:
      lodash:
        specifier: 4.17.21
        version: 4.17.21

packages:

  is-number@6.0.0:
    resolution: {integrity: sha512-abc}

  is-odd@3.0.1:
    resolution: {integrity: sha512-def}

  lodash@4.17.21:
    resolution: {integrity: sha512-ghi}

snapshots:

  is-number@6.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0

  lodash@4.17.21: {}
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();
        assert_eq!(
            lockfile,
            PnpmLockfile::from_bytes_via_serde(yaml.as_bytes()).unwrap()
        );

        let pruned = lockfile
            .subgraph(&["apps/web".to_string()], &["lodash@4.17.21".to_string()])
            .unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned.encode().unwrap()).unwrap();
        let settings = pruned_lockfile
            .settings
            .as_ref()
            .expect("pruned lockfile should have settings");

        assert_eq!(settings.auto_install_peers, Some(true));
        assert_eq!(settings.exclude_links_from_lockfile, Some(false));
        for (key, expected) in [
            ("autoDedupe", true),
            ("dedupeInjectedDeps", true),
            ("dedupePeerDependents", true),
            ("linkWorkspacePackages", false),
        ] {
            assert_eq!(
                settings.other.get(key),
                Some(&serde_yaml_ng::Value::Bool(expected)),
                "{key} must survive prune round-trip"
            );
        }
    }

    #[test]
    fn test_subgraph_backfills_importers_and_retains_root_dependencies() {
        // Workspace packages with no dependencies may be absent from the
        // lockfile's importers section. The pruned lockfile must still include
        // them so that pnpm --frozen-lockfile doesn't consider the lockfile
        // out of date.
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    devDependencies:
      '@repo/config':
        specifier: workspace:*
        version: link:packages/config
      is-odd:
        specifier: ^3.0.1
        version: 3.0.1

packages:

  is-number@6.0.0:
    resolution: {integrity: sha512-abc}

  is-odd@3.0.1:
    resolution: {integrity: sha512-def}

snapshots:

  is-number@6.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0
"#;
        let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap();

        // packages/config is NOT in the importers section
        assert!(
            !lockfile.importers.contains_key("packages/config"),
            "fixture must not have packages/config in importers"
        );

        let workspace_packages = vec!["packages/config".to_string()];
        // Root devDependencies are not part of the selected workspace's closure.
        let resolved_packages = vec![];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();

        // The pruned lockfile must contain an importer entry for
        // packages/config even though the original didn't have one.
        assert!(
            pruned_lockfile.importers.contains_key("packages/config"),
            "pruned lockfile must backfill missing workspace importer"
        );

        // The backfilled entry should be empty (no deps).
        let importer = pruned_lockfile.importers.get("packages/config").unwrap();
        assert_eq!(
            importer.dependencies.all_dependency_names().count(),
            0,
            "backfilled importer should have no dependencies"
        );

        // Root importer should still be present.
        assert!(pruned_lockfile.importers.contains_key("."));

        let packages = pruned_lockfile
            .packages
            .as_ref()
            .expect("should retain root dependency packages");
        let snapshots = pruned_lockfile
            .snapshots
            .as_ref()
            .expect("should retain root dependency snapshots");
        for dependency in ["is-odd@3.0.1", "is-number@6.0.0"] {
            assert!(
                packages.contains_key(dependency),
                "should retain {dependency} package"
            );
            assert!(
                snapshots.contains_key(dependency),
                "should retain {dependency} snapshot"
            );
        }
    }

    // A lockfile using pnpm's `runtime:` protocol (devEngines.runtime with
    // onFail: "download"). The root importer references `node@runtime:22.0.0`,
    // which pnpm records with a `type: variations` resolution whose `variants`
    // list nests full per-platform binary resolutions.
    // Reproduces https://github.com/vercel/turborepo/issues/13403
    const PNPM_RUNTIME_LOCKFILE: &str = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    devDependencies:
      node:
        specifier: runtime:22.0.0
        version: runtime:22.0.0

  apps/web:
    dependencies:
      is-odd:
        specifier: 3.0.1
        version: 3.0.1

packages:

  is-number@6.0.0:
    resolution: {integrity: sha512-abc}
    engines: {node: '>=0.10.0'}

  is-odd@3.0.1:
    resolution: {integrity: sha512-def}
    engines: {node: '>=4'}

  node@runtime:22.0.0:
    resolution:
      type: variations
      variants:
        - resolution:
            archive: tarball
            bin:
              node: bin/node
            integrity: sha256-6pbTSc+qZ6qHzuqj5bUskWf3rDAv2NH/Fi0HhencB4U=
            type: binary
            url: https://nodejs.org/download/release/v22.0.0/node-v22.0.0-darwin-arm64.tar.gz
          targets:
            - cpu: arm64
              os: darwin
        - resolution:
            archive: tarball
            bin:
              node: bin/node
            integrity: sha256-HTVHImvn5ZrO7lx9Aan4/BjeZ+AVxaFdjPOFtuAtBis=
            type: binary
            url: https://nodejs.org/download/release/v22.0.0/node-v22.0.0-linux-arm64.tar.gz
          targets:
            - cpu: arm64
              os: linux
        - resolution:
            archive: zip
            bin:
              node: node.exe
            integrity: sha256-N2Ehz0a9PAJcXmetrhkK/14l0zoLWPvA2GUtczULOPA=
            prefix: node-v22.0.0-win-arm64
            type: binary
            url: https://nodejs.org/download/release/v22.0.0/node-v22.0.0-win-arm64.zip
          targets:
            - cpu: arm64
              os: win32
    version: 22.0.0
    hasBin: true

snapshots:

  is-number@6.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0

  node@runtime:22.0.0: {}
"#;

    #[test]
    fn test_runtime_resolution_variants_round_trip() {
        // The `type: variations` resolution with its nested `variants` list
        // must survive a parse -> serialize round-trip. Without an opaque
        // passthrough the `variants` array is silently dropped.
        let lockfile = PnpmLockfile::from_bytes(PNPM_RUNTIME_LOCKFILE.as_bytes()).unwrap();
        let encoded = lockfile.encode().unwrap();
        let contents = String::from_utf8(encoded.clone()).unwrap();

        assert!(
            contents.contains("type: variations"),
            "resolution type should be preserved"
        );
        assert!(
            contents.contains("variants:"),
            "the variants list must not be dropped"
        );
        assert!(
            contents.contains("node-v22.0.0-linux-arm64.tar.gz"),
            "nested variant resolutions must be preserved"
        );

        // Re-parsing yields an identical lockfile (full structural fidelity).
        let reparsed = PnpmLockfile::from_bytes(&encoded).unwrap();
        assert_eq!(lockfile, reparsed);
    }

    #[test]
    fn test_subgraph_preserves_runtime_package_and_snapshot() {
        // `turbo prune` must keep the `node@runtime:22.0.0` package and
        // snapshot entries. pnpm synthesizes them from devEngines.runtime, so
        // they are not part of turbo's package graph and never appear in the
        // resolved closure passed to `subgraph`; only the importer reference
        // is preserved. Dropping the entries leaves the pruned lockfile
        // inconsistent and breaks `pnpm install --frozen-lockfile`.
        let lockfile = PnpmLockfile::from_bytes(PNPM_RUNTIME_LOCKFILE.as_bytes()).unwrap();

        let workspace_packages = vec!["apps/web".to_string()];
        let resolved_packages = vec!["is-number@6.0.0".to_string(), "is-odd@3.0.1".to_string()];
        let pruned = lockfile
            .subgraph(&workspace_packages, &resolved_packages)
            .unwrap();

        let pruned_bytes = pruned.encode().unwrap();
        let pruned_contents = String::from_utf8(pruned_bytes.clone()).unwrap();
        let pruned_lockfile = PnpmLockfile::from_bytes(&pruned_bytes).unwrap();

        let packages = pruned_lockfile
            .packages
            .as_ref()
            .expect("should have packages");
        let snapshots = pruned_lockfile
            .snapshots
            .as_ref()
            .expect("should have snapshots");

        assert!(
            packages.contains_key("node@runtime:22.0.0"),
            "pruned lockfile must retain node@runtime:22.0.0 in packages"
        );
        assert!(
            snapshots.contains_key("node@runtime:22.0.0"),
            "pruned lockfile must retain node@runtime:22.0.0 in snapshots"
        );

        // The importer reference and the retained package must stay in sync.
        assert!(
            pruned_contents.contains("runtime:22.0.0"),
            "importer runtime reference should be preserved"
        );
        assert!(
            pruned_contents.contains("variants:"),
            "the retained runtime package must keep its variants list"
        );

        // Regular closure packages are still pruned normally.
        assert!(packages.contains_key("is-odd@3.0.1"));
        assert!(packages.contains_key("is-number@6.0.0"));
    }
}
