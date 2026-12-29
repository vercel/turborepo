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

pub const VERSION: &str = "0.23.0";

// SHA-256 of the release archives at https://github.com/mozilla/sccache/releases/tag/v0.23.0.
fn plan() -> Option<ArtifactPlan> {
    let (platform, target, digest) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => (
            Platform::MacosArm64,
            "aarch64-apple-darwin",
            "7fb58b9f629842d2922912ba81ef27b06c41f32e2b5b44db389b4a98da55753b",
        ),
        ("macos", "x86_64") => (
            Platform::MacosX64,
            "x86_64-apple-darwin",
            "39bb185430daf7bb3fce6e1ddc5be4d97a1cb6824031818d29a1e10ebd1ebf37",
        ),
        ("linux", "aarch64") => (
            Platform::LinuxArm64Musl,
            "aarch64-unknown-linux-musl",
            "1fbb6f1e11cd2ffff123b448c45d4b436f79f308a7134a9f1bfb3f1138109007",
        ),
        ("linux", "x86_64") => (
            Platform::LinuxX64Musl,
            "x86_64-unknown-linux-musl",
            "14a7dbbc66390341a5107c442d01e2c79b384d9730eaa5e480c7fbb75133fecb",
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
