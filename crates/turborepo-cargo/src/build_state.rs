//! Group compatible Cargo invocations. sccache, not Turborepo, decides
//! whether each individual compiler invocation can reuse an entry.
use std::{collections::BTreeMap, fs, io, process::Command};

use sha2::{Digest, Sha256};
use turbopath::AbsoluteSystemPath;
use turborepo_repository::{
    task_contracts::CompilerCachePlan,
    toolchain::{ProbeEnv, TaskIOContext, TaskIOEnvironment},
};

use crate::{
    layout::cargo_output_layout,
    tasks::{CargoPackageDetails, CargoWorkspaceDetails},
};

pub(super) fn plan(
    root: &AbsoluteSystemPath,
    workspace: &CargoWorkspaceDetails,
    package: &CargoPackageDetails,
    task: &str,
    command: &Command,
    version: &str,
) -> Option<CompilerCachePlan> {
    let compiler = workspace.compiler.as_ref()?;
    if !workspace.internal_relationships_resolved {
        return None;
    }
    let mut args = command.get_args();
    let subcommand = args.next()?.to_str()?;
    if !matches!(subcommand, "test" | "build") {
        return None;
    }
    let flags = args
        .take_while(|arg| *arg != "--")
        .map(|a| a.to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    let mut offline = flags.iter().any(|a| a == "--offline" || a == "--frozen")
        || ProbeEnv::default()
            .var_os("CARGO_NET_OFFLINE")
            .is_some_and(|v| v == "true");
    let mut env = BTreeMap::new();
    for (name, value) in command.get_envs() {
        let name = name.to_str()?.to_ascii_uppercase();
        if name == "CARGO_NET_OFFLINE" && value.is_some_and(|v| v == "true") {
            offline = true;
        }
        if name.starts_with("SCCACHE_")
            || matches!(
                name.as_str(),
                "CARGO_BUILD_BUILD_DIR"
                    | "RUSTC_WRAPPER"
                    | "RUSTC_WORKSPACE_WRAPPER"
                    | "CARGO_BUILD_RUSTC_WRAPPER"
                    | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
            )
        {
            return None;
        }
        if crate::tasks::HASHED_ENV_VARS.contains(&name.as_str())
            || name.starts_with("CARGO_PROFILE_")
            || name.starts_with("CARGO_TARGET_")
            || matches!(
                name.as_str(),
                "CARGO_BUILD_TARGET_DIR" | "CARGO_BUILD_ARTIFACT_DIR"
            )
        {
            let value = value?.to_str()?;
            if value.contains("target-cpu=native") {
                return None;
            }
            env.insert(name, value.to_owned());
        }
    }
    let environment = TaskIOEnvironment::new(env.clone().into_iter().collect());
    for &marker in crate::tasks::incremental_ci_inputs(&environment) {
        if let Some((_, Some(value))) = command.get_envs().find(|(name, _)| *name == marker) {
            env.insert(marker.to_owned(), value.to_str()?.to_owned());
        }
    }
    // Inferred tests only accept harness arguments after `--`. Build commands
    // can also have user-supplied layout flags after the package selector.
    let build_flags = (subcommand == "build" && task == "build")
        .then(|| flags.get(1..))
        .flatten();
    let layout = cargo_output_layout(
        root,
        workspace,
        package,
        &TaskIOContext {
            task_args: build_flags,
            environment: &environment,
        },
    )?;
    let checkout = dunce::canonicalize(root.as_std_path()).ok()?;
    if layout.target.is_some() || layout.target_directory.as_std_path() != checkout.join("target") {
        return None;
    }
    // Cargo already has a faster local cache when the profile exists.
    let directory = layout.target_directory.join_component(&layout.profile);
    if directory.as_std_path().symlink_metadata().is_ok() {
        return None;
    }
    // The layout check already established the default target directory.
    // Its absolute path must not partition the archive by checkout.
    env.remove("CARGO_TARGET_DIR");
    let mut hash = Sha256::new();
    hash.update(
        serde_json::to_vec(&(
            "cargo-sccache-v1",
            version,
            compiler.as_ref(),
            workspace.host_target.as_deref()?,
            task,
            subcommand,
            flags,
            env,
        ))
        .ok()?,
    );
    for file in [
        "Cargo.lock",
        "Cargo.toml",
        ".cargo/config",
        ".cargo/config.toml",
    ] {
        match fs::read(root.as_std_path().join(file)) {
            Ok(bytes) => {
                if file.starts_with('.') {
                    let text = std::str::from_utf8(&bytes).ok()?;
                    if text.contains("target-cpu=native") {
                        return None;
                    }
                    let config = text.parse::<toml_edit::DocumentMut>().ok()?;
                    offline |= config
                        .get("net")
                        .and_then(|net| net.get("offline"))
                        .and_then(toml_edit::Item::as_bool)
                        == Some(true);
                    if config.get("build").is_some_and(|build| {
                        ["build-dir", "rustc-wrapper", "rustc-workspace-wrapper"]
                            .iter()
                            .any(|key| build.get(key).is_some())
                    }) {
                        return None;
                    }
                }
                hash.update(Sha256::digest(bytes));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && file.starts_with('.') => {
                hash.update([0; 32])
            }
            Err(_) => return None,
        }
    }
    Some(CompilerCachePlan {
        key: format!("{:x}", hash.finalize()),
        offline,
    })
}
