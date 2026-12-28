use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use super::{BTreeSet, Map, PackageIndex, types::split_ident};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) enum Negatable {
    #[default]
    None,
    Single(String),
    Multiple(Vec<String>),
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
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value: Value = Value::deserialize(deserializer)?;

        match value {
            Value::String(s) => {
                // Treating "none" as special breaks wasm packages that use cpu="none"
                if let Some(stripped) = s.strip_prefix('!') {
                    Ok(Negatable::Negated(vec![stripped.to_string()]))
                } else {
                    Ok(Negatable::Single(s))
                }
            }
            Value::Array(arr) => {
                let platforms: Result<Vec<String>, _> = arr
                    .into_iter()
                    .map(|v| match v {
                        Value::String(s) => Ok(s),
                        _ => Err(serde::de::Error::invalid_type(
                            serde::de::Unexpected::Other("non-string in platform array"),
                            &"string",
                        )),
                    })
                    .collect();

                let platforms = platforms?;

                let has_negated = platforms.iter().any(|p| p.starts_with('!'));
                let has_non_negated = platforms.iter().any(|p| !p.starts_with('!'));

                if has_negated && has_non_negated {
                    // npm spec requires explicit allows to take precedence over denies
                    let allowed_platforms: Vec<String> = platforms
                        .into_iter()
                        .filter(|p| !p.starts_with('!'))
                        .collect();
                    Ok(Negatable::Multiple(allowed_platforms))
                } else if has_negated {
                    let negated_platforms: Vec<String> = platforms
                        .into_iter()
                        .filter_map(|p| p.strip_prefix('!').map(str::to_string))
                        .collect();
                    Ok(Negatable::Negated(negated_platforms))
                } else {
                    Ok(Negatable::Multiple(platforms))
                }
            }
            _ => Err(serde::de::Error::invalid_type(
                serde::de::Unexpected::Other("non-string/array for platform constraint"),
                &"string or array of strings",
            )),
        }
    }
}

impl Negatable {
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
    #[error("Bun lockfile install key exceeds depth limit")]
    InstallKeyDepth,
    #[error("Bun lockfile dependency resolution exceeded work budget")]
    ResolveBudget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockfileVersion {
    V0 = 0,
    V1 = 1,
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

#[derive(Debug, Deserialize, PartialEq, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum OverrideValue {
    Version(String),
    Nested(Map<String, Value>),
}

impl OverrideValue {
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

#[derive(Debug, Deserialize, Default, PartialEq, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PackageInfo {
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub(super) dependencies: Map<String, String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub(super) dev_dependencies: Map<String, String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub(super) optional_dependencies: Map<String, String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub(super) peer_dependencies: Map<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) optional_peers: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Negatable::is_none")]
    pub(super) os: Negatable,
    #[serde(default, skip_serializing_if = "Negatable::is_none")]
    pub(super) cpu: Negatable,
    #[serde(flatten)]
    pub(super) other: Map<String, Value>,
}
#[derive(Debug, Deserialize, PartialEq, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RootInfo {
    // A string or an object, like `bin` in package.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) bin: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) bin_dir: Option<String>,
}
impl PackageEntry {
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
