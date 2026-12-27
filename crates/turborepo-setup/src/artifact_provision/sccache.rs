//! A pinned compiler helper, not a repository tool. Never modify turbo.lock,
//! the active tool selection, or the user's PATH.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use turborepo_tool_install::{Reuse, UserStore};

use super::{ArtifactPlan, ArtifactTransport};
use crate::{
    lock::{self, Format, Installation, Platform, additional},
    mirror::Mirrors,
    source_policy::ToolDownloadPolicy,
};

pub const VERSION: &str = "0.16.0";

// SHA-256 of the release archives at https://github.com/mozilla/sccache/releases/tag/v0.16.0.
fn plan() -> Option<ArtifactPlan> {
    let (platform, target, digest) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => (
            Platform::MacosArm64,
            "aarch64-apple-darwin",
            "ded590cae2c72042c61178632906bef62d635fa20d45f8b22110a2241f430960",
        ),
        ("macos", "x86_64") => (
            Platform::MacosX64,
            "x86_64-apple-darwin",
            "f7dbd055db75a938ab1539f5316c5d08e73a1b94c40ab170ddcc617f5bf18343",
        ),
        ("linux", "aarch64") => (
            Platform::LinuxArm64Musl,
            "aarch64-unknown-linux-musl",
            "f73a5c39f96bb6ebb89cc7915cf182260d4cbf30765322c5e793d0fe8bd80784",
        ),
        ("linux", "x86_64") => (
            Platform::LinuxX64Musl,
            "x86_64-unknown-linux-musl",
            "aec995a83ad3dff3d14b6314e08858b7b73d35ca85a5bcf3d3a9ec07dee35588",
        ),
        _ => return None,
    };
    let root = format!("sccache-v{VERSION}-{target}");
    let archive = lock::Artifact {
        url: format!(
            "https://github.com/mozilla/sccache/releases/download/v{VERSION}/{root}.tar.gz"
        ),
        sha256: Some(digest.into()),
        sha512: None,
        format: Format::TarGz,
        alternates: BTreeMap::new(),
        root_prefix: Some(root),
        destination: None,
        executables: BTreeMap::from([("sccache".into(), "sccache".into())]),
    };
    let tool = lock::Tool {
        adapter: additional::ADAPTER.into(),
        version: VERSION.into(),
        declarations: Vec::new(),
        options: BTreeMap::new(),
        installation: Installation::Managed {
            artifacts: BTreeMap::from([(
                platform,
                BTreeMap::from([(additional::PART.into(), archive)]),
            )]),
        },
    };
    ArtifactPlan::for_tool("sccache", &tool, platform).ok()
}

/// Only the official, digest-pinned binary is eligible, never one found via
/// the task's PATH. A missing helper must not prevent a normal Cargo build.
pub async fn provision(
    repo: &Path,
    offline: bool,
) -> Result<Option<PathBuf>, Box<dyn std::error::Error + Send + Sync>> {
    let Some(plan) = plan() else {
        return Ok(None);
    };
    let store = if offline {
        let Some(store) = UserStore::existing(&UserStore::default_root()?, repo)? else {
            return Ok(None);
        };
        store
    } else {
        UserStore::locate(repo)?
    };
    let tool = plan.inventory_tool();
    if let Some(root) = store.sealed_tree(tool)? {
        return Ok(Some(root.join("sccache")));
    }
    if offline {
        return Ok(None);
    }
    let policy = ToolDownloadPolicy::inspect(repo)?;
    let transport = match Mirrors::configured(&Default::default())?.artifact {
        Some(mirror) => ArtifactTransport::mirrored(&policy, &mirror)?,
        None => ArtifactTransport::new(&policy, std::slice::from_ref(&plan))?,
    };
    let prepared =
        tokio::time::timeout(Duration::from_secs(10), plan.download(&transport)).await??;
    let session = store.begin_setup(repo, Reuse::Sealed)?;
    let root = session.ensure_tree(tool, |tool, path| prepared.stage(tool, path))?;
    Ok(Some(root.join("sccache")))
}
