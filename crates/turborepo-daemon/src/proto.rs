//! Daemon protocol types.
//!
//! The wire format is JSON frames (see `crate::rpc`). These types mirror the
//! historical protobuf messages and stay assignable/serializable directly.

use serde::{Deserialize, Serialize};

/// The version of the protocol that this library implements.
///
/// Changes are driven by the server changing its implementation.
///
/// Guideline for bumping the daemon protocol version:
/// - Bump the major version if making backwards incompatible changes.
/// - Bump the minor version if adding new features, such that clients can
///   mandate at least some set of features on the target server.
/// - Bump the patch version if making backwards compatible bug fixes.
pub const VERSION: &str = "4.0.0";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HelloRequest {
    pub version: String,
    pub session_id: String,
    pub supported_version_range: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HelloResponse {}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ShutdownRequest {}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ShutdownResponse {}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StatusRequest {}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatusResponse {
    pub daemon_status: Option<DaemonStatus>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonStatus {
    pub log_file: String,
    pub uptime_msec: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DiscoverPackagesRequest {}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverPackagesResponse {
    pub scopes: Vec<RepositoryScope>,
    pub workspace_roots: Vec<RepositoryWorkspaceRoot>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepositoryScope {
    pub name: String,
    pub toolchain: String,
    pub manifest_path: String,
    pub tasks: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepositoryWorkspaceRoot {
    pub toolchain: String,
    pub kind: String,
    pub path: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum VersionRange {
    /// Default to match old behaviour. Requires exact string match,
    /// performing no compatibility checks.
    #[default]
    Exact = 0,
    /// The Major and Minor version must match, and the Patch version
    /// must be greater than or equal to the client's Patch version.
    Patch = 1,
    /// The Major version must match, and the Minor version must be
    /// greater than or equal to the client's Minor version.
    Minor = 2,
    /// The Major version must match. This is the most lenient check.
    Major = 3,
}

impl From<VersionRange> for i32 {
    fn from(value: VersionRange) -> i32 {
        value as i32
    }
}

impl TryFrom<i32> for VersionRange {
    type Error = i32;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Exact),
            1 => Ok(Self::Patch),
            2 => Ok(Self::Minor),
            3 => Ok(Self::Major),
            other => Err(other),
        }
    }
}
