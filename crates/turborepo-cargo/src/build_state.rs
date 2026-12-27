//! Warm a missing Cargo build directory without restoring any workspace code.
//! Cargo still performs the build and checks the fingerprints. Unknown layouts
//! and units that depend on anything we cannot restore are cold builds.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use turbopath::AbsoluteSystemPath;
use turborepo_repository::{
    task_contracts::{BuildState, BuildStateSource},
    toolchain::{TaskIOContext, TaskIOEnvironment},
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
) -> Option<BuildState> {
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
    let mut env = BTreeMap::new();
    for (name, value) in command.get_envs() {
        let name = name.to_str()?.to_ascii_uppercase();
        if crate::tasks::HASHED_ENV_VARS.contains(&name.as_str())
            || name.starts_with("CARGO_PROFILE_")
            || name.starts_with("CARGO_TARGET_")
            || matches!(
                name.as_str(),
                "CARGO_BUILD_TARGET_DIR" | "CARGO_BUILD_ARTIFACT_DIR"
            )
        {
            if matches!(
                name.as_str(),
                "CARGO_BUILD_BUILD_DIR"
                    | "RUSTC_WRAPPER"
                    | "RUSTC_WORKSPACE_WRAPPER"
                    | "CARGO_BUILD_RUSTC_WRAPPER"
                    | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
            ) {
                return None;
            }
            env.insert(name, value?.to_str()?.to_owned());
        }
    }
    let environment = TaskIOEnvironment::new(env.clone().into_iter().collect());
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
    if layout.target.is_some()
        || layout.target_directory.as_std_path()
            != dunce::canonicalize(root.as_std_path()).ok()?.join("target")
    {
        return None;
    }
    let directory = layout.target_directory.join_component(&layout.profile);
    if directory.as_std_path().symlink_metadata().is_ok() {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(
        serde_json::to_vec(&(
            "cargo-libraries-v1",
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
                    let config = std::str::from_utf8(&bytes)
                        .ok()?
                        .parse::<toml_edit::DocumentMut>()
                        .ok()?;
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
    Some(BuildState {
        key: format!("{:x}", hash.finalize()),
        directory,
        files: libraries,
    })
}

#[derive(Deserialize)]
struct Fingerprint {
    rustflags: Vec<String>,
    deps: Vec<(u64, String, bool, u64)>,
}

struct Unit {
    deps: Vec<u64>,
    files: Vec<PathBuf>,
}

fn dirs(path: &Path) -> io::Result<Vec<PathBuf>> {
    if !path.symlink_metadata()?.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            paths.push(entry.path());
        }
    }
    Ok(paths)
}

// Cargo 1.100 moved each unit's outputs and fingerprint into build/<pkg>/<id>.
fn libraries(profile: &Path, source: BuildStateSource) -> io::Result<Vec<PathBuf>> {
    let mut units = HashMap::new();
    let legacy = profile.join(".fingerprint");
    if legacy.try_exists()? {
        for fp in dirs(&legacy)? {
            if let Some(id) = fp
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.rsplit_once('-'))
                .filter(|(name, _)| crate::is_valid_crate_name(name))
                .map(|(_, id)| id)
            {
                read_unit(profile, &fp, &profile.join("deps"), id, source, &mut units);
            }
        }
    } else {
        for pkg in dirs(&profile.join("build"))? {
            if !pkg
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(crate::is_valid_crate_name)
            {
                continue;
            }
            for unit in dirs(&pkg)? {
                if let Some(id) = unit.file_name().and_then(|s| s.to_str()) {
                    read_unit(
                        profile,
                        &unit.join("fingerprint"),
                        &unit.join("out"),
                        id,
                        source,
                        &mut units,
                    );
                }
            }
        }
    }
    // Cargo encodes each direct dependency's fingerprint in the unit JSON.
    // Take only the closed subset: a missing build script, proc macro, native
    // link, workspace source or unrecognized unit excludes all its dependents.
    let mut included = HashSet::new();
    loop {
        let before = included.len();
        for (&id, unit) in &units {
            if unit.deps.iter().all(|dep| included.contains(dep)) {
                included.insert(id);
            }
        }
        if included.len() == before {
            break;
        }
    }
    Ok(units
        .into_iter()
        .filter(|(id, _)| included.contains(id))
        .flat_map(|(_, u)| u.files)
        .collect())
}

fn read_unit(
    profile: &Path,
    fp: &Path,
    out: &Path,
    id: &str,
    source: BuildStateSource,
    units: &mut HashMap<u64, Unit>,
) -> Option<()> {
    if id.len() != 16
        || !id.bytes().all(|b| b.is_ascii_hexdigit())
        || !fp.symlink_metadata().ok()?.is_dir()
        || !out.symlink_metadata().ok()?.is_dir()
    {
        return None;
    }
    let name = fs::read_dir(fp)
        .ok()?
        .filter_map(Result::ok)
        .find_map(|entry| {
            let filename = entry.file_name();
            let name = filename.to_str()?.strip_prefix("lib-")?;
            (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
                .then(|| name.to_string())
        })?;
    let token = fp.join(format!("lib-{name}"));
    let dep = fp.join(format!("dep-lib-{name}"));
    let json = token.with_extension("json");
    let mut files = vec![
        token.clone(),
        dep.clone(),
        out.join(format!("lib{name}-{id}.rlib")),
        out.join(format!("lib{name}-{id}.rmeta")),
    ];
    if fp.ends_with("fingerprint") {
        files.push(token.with_extension("timestamp"));
    }
    if !files
        .iter()
        .all(|file| file.symlink_metadata().is_ok_and(|m| m.is_file()))
    {
        return None;
    }
    // Cargo dep-info v1: empty file list and empty environment list. Path
    // packages always track their sources. Never transport the raw .d file
    // or diagnostic JSON; they can contain local paths and environment values.
    if fs::read(dep).ok()? != b"\x01\0\0\0\xff\x01\0\0\0\0\0\0\0\0" {
        return None;
    }
    // Cargo writes the u64 as little-endian hex, but the dependency list
    // in the diagnostic JSON represents that same fingerprint as a number.
    let hex = fs::read_to_string(token).ok()?;
    if hex.len() != 16 {
        return None;
    }
    let fingerprint = u64::from_str_radix(&hex, 16).ok()?.swap_bytes();
    let deps = match source {
        BuildStateSource::BuildDirectory => {
            if !json.symlink_metadata().ok()?.is_file() {
                return None;
            }
            let info: Fingerprint = serde_json::from_slice(&fs::read(json).ok()?).ok()?;
            // A host triple does not identify the CPU of the build machine.
            if info
                .rustflags
                .iter()
                .any(|flag| flag.contains("target-cpu=native"))
            {
                return None;
            }
            info.deps.into_iter().map(|d| d.3).collect()
        }
        // Only complete units are allowed in the archive. The dependency
        // closure was computed before stripping the diagnostic JSON.
        BuildStateSource::CacheArchive => Vec::new(),
    };
    let files = files
        .into_iter()
        .map(|p| p.strip_prefix(profile).ok().map(Path::to_owned))
        .collect::<Option<_>>()?;
    units.insert(fingerprint, Unit { deps, files });
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_self_contained_libraries_survive_both_cargo_layouts() {
        for legacy in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let unit = |n: u64, dependency: Option<u64>| {
                let id = format!("{n:016x}");
                let dir = root.join(format!("build/pkg{n}/{id}"));
                let (fp, out) = if legacy {
                    (
                        root.join(format!(".fingerprint/pkg{n}-{id}")),
                        root.join("deps"),
                    )
                } else {
                    (dir.join("fingerprint"), dir.join("out"))
                };
                fs::create_dir_all(&fp).unwrap();
                fs::create_dir_all(&out).unwrap();
                let deps = dependency
                    .map(|d| (0, "dep", false, d))
                    .into_iter()
                    .collect::<Vec<_>>();
                fs::write(
                    fp.join("lib-x.json"),
                    serde_json::json!({"deps":deps, "rustflags":[]}).to_string(),
                )
                .unwrap();
                fs::write(fp.join("lib-x"), format!("{:016x}", n.swap_bytes())).unwrap();
                fs::write(fp.join("dep-lib-x"), b"\x01\0\0\0\xff\x01\0\0\0\0\0\0\0\0").unwrap();
                fs::write(fp.join("lib-x.timestamp"), "").unwrap();
                for ext in ["rlib", "rmeta", "d", "so"] {
                    fs::write(out.join(format!("libx-{id}.{ext}")), "").unwrap();
                }
                fp
            };
            let leaf = unit(1, None);
            unit(2, Some(1));
            unit(3, Some(99));
            unit(4, Some(3));
            let native = unit(6, None);
            fs::write(
                native.join("lib-x.json"),
                r#"{"deps":[],"rustflags":["-Ctarget-cpu=native"]}"#,
            )
            .unwrap();
            let local = unit(5, None);
            fs::write(local.join("dep-lib-x"), "src/lib.rs").unwrap();
            let files = libraries(root, BuildStateSource::BuildDirectory).unwrap();
            assert_eq!(files.len(), if legacy { 8 } else { 10 });
            assert!(files.iter().all(|p| !matches!(
                p.extension().and_then(|s| s.to_str()),
                Some("json" | "d" | "so")
            )));
            fs::remove_file(leaf.join("lib-x")).unwrap();
            assert!(
                libraries(root, BuildStateSource::BuildDirectory)
                    .unwrap()
                    .is_empty()
            );
        }
    }
}
