use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, MapAccess, SeqAccess, Visitor},
    ser::SerializeMap,
};
use serde_json::Value;

use super::{BTreeSet, Map, PackageIndex, types::split_ident};

/// Represents a platform constraint that can be either inclusive or exclusive.
/// This matches Bun's Negatable type for os/cpu/libc fields.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) enum Negatable {
    /// No constraint - package works on all platforms
    #[default]
    None,
    /// Single platform constraint
    Single(String),
    /// Multiple platform constraints (all must match)
    Multiple(Vec<String>),
    /// Negated constraints - package works on all platforms except these
    Negated(Vec<String>),
}

impl Serialize for Negatable {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Negatable::None => serializer.serialize_str("none"),
            Negatable::Single(platform) => serializer.serialize_str(platform),
            Negatable::Multiple(platforms) => platforms.serialize(serializer),
            Negatable::Negated(platforms) => {
                let negated_platforms: Vec<String> =
                    platforms.iter().map(|p| format!("!{p}")).collect();
                negated_platforms.serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for Negatable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NegatableVisitor;

        impl<'de> Visitor<'de> for NegatableVisitor {
            type Value = Negatable;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or array of strings")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(negatable_from_string(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(negatable_from_string(value))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut platforms = Vec::new();
                while let Some(platform) = seq.next_element::<String>()? {
                    platforms.push(platform);
                }
                Ok(negatable_from_platforms(platforms))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Err(invalid_platform_constraint())
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Err(invalid_platform_constraint())
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Err(invalid_platform_constraint())
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Err(invalid_platform_constraint())
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Err(invalid_platform_constraint())
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Err(invalid_platform_constraint())
            }

            fn visit_map<A: MapAccess<'de>>(self, _: A) -> Result<Self::Value, A::Error> {
                Err(invalid_platform_constraint())
            }
        }

        deserializer.deserialize_any(NegatableVisitor)
    }
}

fn invalid_platform_constraint<E: de::Error>() -> E {
    de::Error::invalid_type(
        de::Unexpected::Other("non-string/array for platform constraint"),
        &"string or array of strings",
    )
}

fn negatable_from_string(value: String) -> Negatable {
    // Treating "none" as special breaks wasm packages that use cpu="none"
    if let Some(stripped) = value.strip_prefix('!') {
        Negatable::Negated(vec![stripped.to_string()])
    } else {
        Negatable::Single(value)
    }
}

fn negatable_from_platforms(platforms: Vec<String>) -> Negatable {
    let has_negated = platforms.iter().any(|p| p.starts_with('!'));
    let has_non_negated = platforms.iter().any(|p| !p.starts_with('!'));

    if has_negated && has_non_negated {
        // npm spec requires explicit allows to take precedence over denies
        let allowed_platforms: Vec<String> = platforms
            .into_iter()
            .filter(|p| !p.starts_with('!'))
            .collect();
        Negatable::Multiple(allowed_platforms)
    } else if has_negated {
        // Strip '!' prefix to extract the blocked platforms
        let negated_platforms: Vec<String> = platforms
            .into_iter()
            .filter_map(|p| p.strip_prefix('!').map(str::to_string))
            .collect();
        Negatable::Negated(negated_platforms)
    } else {
        Negatable::Multiple(platforms)
    }
}

impl Negatable {
    /// Returns true if this is an empty/none constraint
    pub(crate) fn is_none(&self) -> bool {
        matches!(self, Negatable::None)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Failed to strip commas: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("{ident} had two entries with differing checksums: {sha1}, {sha2}")]
    MismatchedShas {
        ident: String,
        sha1: String,
        sha2: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockfileVersion {
    V0 = 0,
    V1 = 1,
    // V2 (Bun 1.4+) adds `configVersion` as a sibling top-level key (already
    // parsed for V1) and keeps the rest of the schema — workspaces, packages,
    // catalogs, overrides, patched dependencies — byte-compatible with V1.
    // No version-specific branches downstream need to fork on V2 vs V1; only
    // `resolve_package`'s workspace-direct optimization checks
    // `lockfile_version >= 1`, which V2 satisfies.
    V2 = 2,
    // V3 is stamped only when the `overrides` section contains nested rules,
    // i.e. object values (`"parent@range": { "child": "range", ".": "range" }`).
    // Everything else is identical to V2.
    V3 = 3,
}

impl LockfileVersion {
    pub(super) const LATEST: Self = Self::V3;

    pub(super) fn from_i32(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::V0),
            1 => Some(Self::V1),
            2 => Some(Self::V2),
            3 => Some(Self::V3),
            _ => None,
        }
    }

    pub(super) fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug)]
pub struct BunLockfile {
    pub(super) data: BunLockfileData,
    pub(super) index: PackageIndex,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BunLockfileData {
    pub(super) lockfile_version: i32,
    #[serde(default)]
    pub(super) config_version: Option<i32>,
    pub(super) workspaces: Map<String, WorkspaceEntry>,
    #[serde(default)]
    pub(super) trusted_dependencies: Vec<String>,
    #[serde(default)]
    pub(super) overrides: Map<String, OverrideValue>,
    #[serde(default)]
    pub(super) catalog: Map<String, String>,
    #[serde(default)]
    pub(super) catalogs: Map<String, Map<String, String>>,
    pub(super) packages: Map<String, PackageEntry>,
    #[serde(default)]
    pub(super) patched_dependencies: Map<String, String>,
}

/// A value in the top-level `overrides` section.
///
/// Flat rules are strings (`"lodash": "4.17.21"`). A rule can also be an
/// object scoping overrides to the dependencies of one parent package
/// (`"webpack@^4": { "terser": "4.8.1" }`); inside such an object the special
/// `"."` key is a flat rule for the parent itself. Bun stamps a lockfile
/// containing object rules as version 3 but accepts them at any version.
/// Nested rules are materialized by Bun as nested lockfile keys
/// (`webpack/terser`), which the regular resolution path already follows, so
/// turbo only needs to carry them through unchanged and apply the `"."` entry.
#[derive(Debug, PartialEq, Clone)]
pub(crate) enum OverrideValue {
    Version(String),
    Nested(Map<String, Value>),
}

impl Serialize for OverrideValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Version(version) => serializer.serialize_str(version),
            Self::Nested(rules) => rules.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for OverrideValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OverrideValueVisitor;

        impl<'de> Visitor<'de> for OverrideValueVisitor {
            type Value = OverrideValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or map")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(OverrideValue::Version(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(OverrideValue::Version(value))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut rules = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    rules.insert(key, map.next_value::<Value>()?);
                }
                Ok(OverrideValue::Nested(rules))
            }
        }

        deserializer.deserialize_any(OverrideValueVisitor)
    }
}

impl OverrideValue {
    /// The version to use for a dependency on the package named by this
    /// rule's key, if the rule specifies one.
    pub(super) fn version(&self) -> Option<&str> {
        match self {
            Self::Version(version) => Some(version),
            Self::Nested(rules) => rules.get(".").and_then(Value::as_str),
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceEntry {
    // Bun omits the root workspace's name when the root package.json has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) version: Option<String>,
    // `bin` is a string or an object; the installer links workspace bins from
    // the lockfile, so these must survive a prune.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) bin: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) bin_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dependencies: Option<Map<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dev_dependencies: Option<Map<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) optional_dependencies: Option<Map<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) peer_dependencies: Option<Map<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) optional_peers: Option<Vec<String>>,
}

#[derive(Debug, PartialEq, Clone)]
pub(crate) struct PackageEntry {
    pub(super) ident: String,
    pub(super) registry: Option<String>,
    // Present for all package types except root deps
    pub(super) info: Option<PackageInfo>,
    // Registry/tarball: integrity. Git/github: the `.bun-tag` string.
    pub(super) checksum: Option<String>,
    // Git/github only: the optional 4th element pinning the packed checkout.
    pub(super) integrity: Option<String>,
    pub(super) root: Option<RootInfo>,
}

#[derive(Debug, Default, PartialEq, Clone)]
pub(crate) struct PackageInfo {
    pub(super) dependencies: Map<String, String>,
    pub(super) dev_dependencies: Map<String, String>,
    pub(super) optional_dependencies: Map<String, String>,
    pub(super) peer_dependencies: Map<String, String>,
    pub(super) optional_peers: BTreeSet<String>,
    /// Operating system constraint for this package
    pub(super) os: Negatable,
    /// CPU architecture constraint for this package
    pub(super) cpu: Negatable,
    // We do not care about the rest here
    // the values here should be generic
    pub(super) other: Map<String, Value>,
}

impl Serialize for PackageInfo {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = self.other.len()
            + !self.dependencies.is_empty() as usize
            + !self.dev_dependencies.is_empty() as usize
            + !self.optional_dependencies.is_empty() as usize
            + !self.peer_dependencies.is_empty() as usize
            + !self.optional_peers.is_empty() as usize
            + !self.os.is_none() as usize
            + !self.cpu.is_none() as usize;
        let mut map = serializer.serialize_map(Some(len))?;
        if !self.dependencies.is_empty() {
            map.serialize_entry("dependencies", &self.dependencies)?;
        }
        if !self.dev_dependencies.is_empty() {
            map.serialize_entry("devDependencies", &self.dev_dependencies)?;
        }
        if !self.optional_dependencies.is_empty() {
            map.serialize_entry("optionalDependencies", &self.optional_dependencies)?;
        }
        if !self.peer_dependencies.is_empty() {
            map.serialize_entry("peerDependencies", &self.peer_dependencies)?;
        }
        if !self.optional_peers.is_empty() {
            map.serialize_entry("optionalPeers", &self.optional_peers)?;
        }
        if !self.os.is_none() {
            map.serialize_entry("os", &self.os)?;
        }
        if !self.cpu.is_none() {
            map.serialize_entry("cpu", &self.cpu)?;
        }
        for (key, value) in &self.other {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for PackageInfo {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PackageInfoVisitor;

        impl<'de> Visitor<'de> for PackageInfoVisitor {
            type Value = PackageInfo;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("struct PackageInfo")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut dependencies = None;
                let mut dev_dependencies = None;
                let mut optional_dependencies = None;
                let mut peer_dependencies = None;
                let mut optional_peers = None;
                let mut os = None;
                let mut cpu = None;
                let mut other = Map::new();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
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
                        "optionalDependencies" => {
                            if optional_dependencies.is_some() {
                                return Err(de::Error::duplicate_field("optionalDependencies"));
                            }
                            optional_dependencies = Some(map.next_value::<Map<String, String>>()?);
                        }
                        "peerDependencies" => {
                            if peer_dependencies.is_some() {
                                return Err(de::Error::duplicate_field("peerDependencies"));
                            }
                            peer_dependencies = Some(map.next_value::<Map<String, String>>()?);
                        }
                        "optionalPeers" => {
                            if optional_peers.is_some() {
                                return Err(de::Error::duplicate_field("optionalPeers"));
                            }
                            optional_peers = Some(map.next_value::<BTreeSet<String>>()?);
                        }
                        "os" => {
                            if os.is_some() {
                                return Err(de::Error::duplicate_field("os"));
                            }
                            os = Some(map.next_value::<Negatable>()?);
                        }
                        "cpu" => {
                            if cpu.is_some() {
                                return Err(de::Error::duplicate_field("cpu"));
                            }
                            cpu = Some(map.next_value::<Negatable>()?);
                        }
                        _ => {
                            other.insert(key, map.next_value::<Value>()?);
                        }
                    }
                }

                Ok(PackageInfo {
                    dependencies: dependencies.unwrap_or_default(),
                    dev_dependencies: dev_dependencies.unwrap_or_default(),
                    optional_dependencies: optional_dependencies.unwrap_or_default(),
                    peer_dependencies: peer_dependencies.unwrap_or_default(),
                    optional_peers: optional_peers.unwrap_or_default(),
                    os: os.unwrap_or_default(),
                    cpu: cpu.unwrap_or_default(),
                    other,
                })
            }
        }

        deserializer.deserialize_map(PackageInfoVisitor)
    }
}
#[derive(Debug, PartialEq, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RootInfo {
    // A string or an object, like `bin` in package.json.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) bin: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) bin_dir: Option<String>,
}
impl PackageEntry {
    // Extracts version from key
    pub(super) fn version(&self) -> &str {
        split_ident(&self.ident)
            .map(|(_, version)| version)
            .unwrap_or(&self.ident)
    }
}

impl PackageInfo {
    pub(crate) fn is_empty(&self) -> bool {
        self.dependencies.is_empty()
            && self.dev_dependencies.is_empty()
            && self.optional_dependencies.is_empty()
            && self.peer_dependencies.is_empty()
            && self.optional_peers.is_empty()
            && self.other.is_empty()
    }

    pub(crate) fn all_dependencies(&self) -> impl Iterator<Item = (&str, &str)> {
        [
            self.dependencies.iter(),
            self.dev_dependencies.iter(),
            self.optional_dependencies.iter(),
            self.peer_dependencies.iter(),
        ]
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.as_str(), v.as_str()))
    }
}
