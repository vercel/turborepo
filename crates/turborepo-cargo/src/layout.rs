use std::io;

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_repository::toolchain::{self, ProbeEnv};

use crate::{
    CARGO_TOML,
    metadata::{Deliverable, DeliverableKind},
    tasks::{CargoPackageDetails, CargoWorkspaceDetails, join_prefix},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CargoTargetPlatform {
    Unix,
    Apple,
    WindowsMsvc,
    WindowsGnu,
}

pub(super) fn target_platform(target: &str) -> Option<CargoTargetPlatform> {
    if target.is_empty()
        || !target
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    let parts: Vec<&str> = target.split('-').collect();
    if parts.contains(&"windows") {
        return if parts.contains(&"msvc") {
            Some(CargoTargetPlatform::WindowsMsvc)
        } else if parts.iter().any(|part| matches!(*part, "gnu" | "gnullvm")) {
            Some(CargoTargetPlatform::WindowsGnu)
        } else {
            None
        };
    }
    if parts.contains(&"apple") && parts.contains(&"darwin") {
        return Some(CargoTargetPlatform::Apple);
    }
    parts
        .iter()
        .any(|part| {
            matches!(
                *part,
                "linux"
                    | "android"
                    | "freebsd"
                    | "netbsd"
                    | "openbsd"
                    | "dragonfly"
                    | "solaris"
                    | "illumos"
            )
        })
        .then_some(CargoTargetPlatform::Unix)
}

pub(super) fn deliverable_basename(
    deliverable: &Deliverable,
    platform: CargoTargetPlatform,
) -> String {
    let name = &deliverable.name;
    match (deliverable.kind, platform) {
        (
            DeliverableKind::Bin,
            CargoTargetPlatform::WindowsMsvc | CargoTargetPlatform::WindowsGnu,
        ) => format!("{name}.exe"),
        (DeliverableKind::Bin, _) => name.clone(),
        (DeliverableKind::Cdylib, CargoTargetPlatform::Apple) => format!("lib{name}.dylib"),
        (
            DeliverableKind::Cdylib,
            CargoTargetPlatform::WindowsMsvc | CargoTargetPlatform::WindowsGnu,
        ) => format!("{name}.dll"),
        (DeliverableKind::Cdylib, CargoTargetPlatform::Unix) => format!("lib{name}.so"),
        (DeliverableKind::Staticlib, CargoTargetPlatform::WindowsMsvc) => format!("{name}.lib"),
        (DeliverableKind::Staticlib, _) => format!("lib{name}.a"),
    }
}

pub(super) fn deliverable_output_paths(
    target_directory: &str,
    target: Option<&str>,
    profile: &str,
    platform: CargoTargetPlatform,
    deliverables: &[Deliverable],
) -> Vec<String> {
    let mut directory = target_directory.to_string();
    if let Some(target) = target {
        directory = join_prefix(&directory, target);
    }
    directory = join_prefix(&directory, profile);
    deliverables
        .iter()
        .map(|deliverable| join_prefix(&directory, &deliverable_basename(deliverable, platform)))
        .collect()
}

fn set_once(slot: &mut Option<String>, value: String) -> Option<()> {
    if slot.is_some() || value.is_empty() {
        return None;
    }
    *slot = Some(value);
    Some(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CargoOutputArguments {
    pub(super) profile: String,
    pub(super) target: Option<String>,
    pub(super) target_directory: Option<String>,
}

pub(super) fn cargo_output_arguments(args: &[String]) -> Option<CargoOutputArguments> {
    let mut release = false;
    let mut profile = None;
    let mut target = None;
    let mut target_directory = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let separate_value = |index: &mut usize| {
            *index += 1;
            args.get(*index)
                .cloned()
                .filter(|value| !value.is_empty() && !value.starts_with('-'))
        };
        match arg.as_str() {
            "-r" | "--release" if !release => release = true,
            "-r" | "--release" => return None,
            "--profile" => set_once(&mut profile, separate_value(&mut index)?)?,
            "--target" => set_once(&mut target, separate_value(&mut index)?)?,
            "--target-dir" => set_once(&mut target_directory, separate_value(&mut index)?)?,
            "--features" | "-F" | "--jobs" | "-j" | "--color" | "--message-format" => {
                separate_value(&mut index)?;
            }
            "-q"
            | "-v"
            | "--quiet"
            | "--verbose"
            | "--future-incompat-report"
            | "--keep-going"
            | "--all-features"
            | "--no-default-features"
            | "--timings"
            | "--ignore-rust-version"
            | "--locked"
            | "--offline"
            | "--frozen" => {}
            _ if arg.starts_with("--profile=") => {
                set_once(&mut profile, arg["--profile=".len()..].to_string())?
            }
            _ if arg.starts_with("--target=") => {
                set_once(&mut target, arg["--target=".len()..].to_string())?
            }
            _ if arg.starts_with("--target-dir=") => set_once(
                &mut target_directory,
                arg["--target-dir=".len()..].to_string(),
            )?,
            _ if [
                "--features=",
                "--jobs=",
                "--color=",
                "--message-format=",
                "--timings=",
            ]
            .iter()
            .any(|prefix| {
                arg.strip_prefix(prefix)
                    .is_some_and(|value| !value.is_empty())
            }) => {}
            _ if arg.len() > 2
                && (arg.starts_with("-F")
                    || arg.starts_with("-j")
                    || (arg.starts_with('-') && arg[1..].bytes().all(|byte| byte == b'v'))) => {}
            _ => return None,
        }
        index += 1;
    }
    if release && profile.is_some() {
        return None;
    }
    let profile = if release {
        "release".to_string()
    } else {
        match profile.as_deref() {
            None | Some("dev" | "test") => "debug".to_string(),
            Some("release" | "bench") => "release".to_string(),
            Some(profile)
                if profile
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')) =>
            {
                profile.to_string()
            }
            Some(_) => return None,
        }
    };
    Some(CargoOutputArguments {
        profile,
        target,
        target_directory,
    })
}

fn contains_glob_syntax(value: &str) -> bool {
    value
        .bytes()
        .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b']' | b'{' | b'}'))
}

pub(super) fn normalize_target_directory(
    repo_root: &AbsoluteSystemPath,
    target_directory: &AbsoluteSystemPath,
) -> Option<AbsoluteSystemPathBuf> {
    let real_repo_root = dunce::canonicalize(repo_root.as_std_path()).ok()?;
    let mut existing_ancestor = target_directory.as_std_path();
    let mut missing_components = Vec::new();
    while !existing_ancestor.exists() {
        missing_components.push(existing_ancestor.file_name()?.to_os_string());
        existing_ancestor = existing_ancestor.parent()?;
    }
    let mut normalized = dunce::canonicalize(existing_ancestor).ok()?;
    if !normalized.starts_with(real_repo_root) {
        return None;
    }
    normalized.extend(missing_components.into_iter().rev());
    AbsoluteSystemPathBuf::new(normalized.to_str()?.to_string()).ok()
}

#[cfg(test)]
pub(super) fn target_directory_within_repo(
    repo_root: &AbsoluteSystemPath,
    target_directory: &AbsoluteSystemPath,
) -> bool {
    normalize_target_directory(repo_root, target_directory).is_some()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CargoOutputLayout {
    pub(super) profile: String,
    pub(super) target: Option<String>,
    pub(super) target_directory: AbsoluteSystemPathBuf,
}

pub(super) fn cargo_output_layout(
    repo_root: &AbsoluteSystemPath,
    workspace: &CargoWorkspaceDetails,
    package: &CargoPackageDetails,
    context: &toolchain::TaskIOContext<'_>,
) -> Option<CargoOutputLayout> {
    let environment = context.environment;
    let profile_dir_name = environment.iter().any(|(name, _)| {
        let name = name.to_ascii_uppercase();
        name.starts_with("CARGO_PROFILE_") && name.ends_with("_DIR_NAME")
    });

    if package.manifest_alters_output_layout
        || workspace.repository_config_alters_output_layout
        || workspace.repository_config_untracked
        || workspace.external_config_present
        || workspace.manifest_alters_profile_dirs
        || environment.get("RUSTC").is_some()
        || environment.get("CARGO_BUILD_RUSTC").is_some()
        || environment.get("CARGO_BUILD_TARGET_DIR").is_some()
        || environment.get("CARGO_BUILD_ARTIFACT_DIR").is_some()
        || profile_dir_name
    {
        return None;
    }

    let arguments = context
        .task_args
        .map_or_else(|| cargo_output_arguments(&[]), cargo_output_arguments)?;
    let target = arguments
        .target
        .or_else(|| environment.get("CARGO_BUILD_TARGET").map(str::to_string));
    if target
        .as_ref()
        .is_some_and(|target| !workspace.supported_targets.contains(target))
    {
        return None;
    }

    let target_directory = if let Some(configured) = arguments
        .target_directory
        .or_else(|| environment.get("CARGO_TARGET_DIR").map(str::to_string))
    {
        if contains_glob_syntax(&configured) {
            return None;
        }
        let path = std::path::Path::new(&configured);
        if path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
        {
            return None;
        }
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            repo_root.as_std_path().join(path)
        };
        AbsoluteSystemPathBuf::new(path.to_str()?.to_string()).ok()?
    } else {
        workspace.target_directory.clone()
    };
    if contains_glob_syntax(target_directory.as_str()) {
        return None;
    }
    let target_directory = normalize_target_directory(repo_root, &target_directory)?;

    Some(CargoOutputLayout {
        profile: arguments.profile,
        target,
        target_directory,
    })
}

pub(super) fn manifest_alters_profile_dirs(repo_root: &AbsoluteSystemPath) -> bool {
    let Ok(contents) = repo_root.join_component(CARGO_TOML).read_to_string() else {
        return true;
    };
    let Ok(manifest) = contents.parse::<toml::Table>() else {
        return true;
    };
    manifest
        .get("profile")
        .and_then(toml::Value::as_table)
        .is_some_and(|profiles| {
            profiles.values().any(|profile| {
                profile
                    .as_table()
                    .is_some_and(|profile| profile.contains_key("dir-name"))
            })
        })
}

#[derive(Debug, Default)]
pub(super) struct CargoConfigInfluence {
    pub(super) repository_alters_output_layout: bool,
    pub(super) repository_config_untracked: bool,
    pub(super) external_present: bool,
}

fn path_contains_symlink(repo_root: &AbsoluteSystemPath, path: &std::path::Path) -> bool {
    let Ok(relative) = path.strip_prefix(repo_root.as_std_path()) else {
        return true;
    };
    let mut current = repo_root.as_std_path().to_path_buf();
    if std::fs::symlink_metadata(&current)
        .map_or(true, |metadata| metadata.file_type().is_symlink())
    {
        return true;
    }
    for component in relative.components() {
        current.push(component);
        if std::fs::symlink_metadata(&current)
            .map_or(true, |metadata| metadata.file_type().is_symlink())
        {
            return true;
        }
    }
    false
}

fn config_alters_output_layout(
    repo_root: &AbsoluteSystemPath,
    path: &std::path::Path,
) -> Option<(bool, bool)> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some((true, true)),
    }
    let has_symlink = path_contains_symlink(repo_root, path);
    let contained = dunce::canonicalize(repo_root.as_std_path())
        .ok()
        .zip(dunce::canonicalize(path).ok())
        .is_some_and(|(root, config)| config.starts_with(root));
    if !contained {
        return Some((true, true));
    }
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(_) => return Some((true, has_symlink)),
    };
    let config = match contents.parse::<toml::Table>() {
        Ok(config) => config,
        Err(_) => return Some((true, has_symlink)),
    };
    let build = config.get("build").and_then(toml::Value::as_table);
    // Cargo metadata reports the effective target-dir as an absolute path, so
    // that key is resolved separately with repository containment checks.
    let profile_dir_name = config
        .get("profile")
        .and_then(toml::Value::as_table)
        .is_some_and(|profiles| {
            profiles.values().any(|profile| {
                profile
                    .as_table()
                    .is_some_and(|profile| profile.contains_key("dir-name"))
            })
        });
    let includes = config.contains_key("include");
    Some((
        build.is_some_and(|build| {
            ["target", "rustc", "artifact-dir"]
                .iter()
                .any(|key| build.contains_key(*key))
        }) || profile_dir_name
            || includes,
        has_symlink || includes,
    ))
}

#[derive(Debug, Default)]
pub(super) struct CargoHomeEnvironment {
    pub(super) cargo_home: Option<std::ffi::OsString>,
    pub(super) user_profile: Option<std::ffi::OsString>,
    pub(super) home: Option<std::ffi::OsString>,
}

impl CargoHomeEnvironment {
    pub(super) fn from_probe_env(probe_env: &ProbeEnv) -> Self {
        // `var_os` preserves non-UTF-8 values and follows Windows' case-insensitive
        // lookup, while letting managed activation override `CARGO_HOME`.
        Self {
            cargo_home: probe_env.var_os("CARGO_HOME"),
            user_profile: probe_env.var_os("USERPROFILE"),
            home: probe_env.var_os("HOME"),
        }
    }
}

pub(super) fn cargo_home_candidates(
    repo_root: &AbsoluteSystemPath,
    environment: &CargoHomeEnvironment,
    windows: bool,
) -> Vec<std::path::PathBuf> {
    if let Some(cargo_home) = environment.cargo_home.as_deref() {
        let cargo_home = std::path::Path::new(cargo_home);
        return vec![if cargo_home.is_absolute() {
            cargo_home.to_path_buf()
        } else {
            repo_root.as_std_path().join(cargo_home)
        }];
    }

    let mut candidates = Vec::new();
    if windows && let Some(user_profile) = environment.user_profile.as_deref() {
        candidates.push(std::path::Path::new(user_profile).join(".cargo"));
    }
    if let Some(home) = environment.home.as_deref() {
        let home = std::path::Path::new(home).join(".cargo");
        if !candidates.contains(&home) {
            candidates.push(home);
        }
    }
    candidates
}

pub(super) fn cargo_config_influence(
    repo_root: &AbsoluteSystemPath,
    environment: &CargoHomeEnvironment,
) -> CargoConfigInfluence {
    let repository_cargo = repo_root.as_std_path().join(".cargo");
    let mut influence = CargoConfigInfluence::default();
    for name in ["config.toml", "config"] {
        if let Some((alters_output_layout, untracked)) =
            config_alters_output_layout(repo_root, &repository_cargo.join(name))
        {
            influence.repository_alters_output_layout |= alters_output_layout;
            influence.repository_config_untracked |= untracked;
        }
    }

    influence.external_present = external_config_present(repo_root, environment);
    influence
}

/// Cargo also loads ancestor and home configuration outside the repository.
/// Only check presence: those files can contain private registry settings.
pub fn has_external_cargo_config(repo_root: &AbsoluteSystemPath, env: &ProbeEnv) -> bool {
    external_config_present(repo_root, &CargoHomeEnvironment::from_probe_env(env))
}

fn external_config_present(
    repo_root: &AbsoluteSystemPath,
    environment: &CargoHomeEnvironment,
) -> bool {
    let repository_cargo = repo_root.as_std_path().join(".cargo");
    let ancestor_cargo_homes = repo_root
        .as_std_path()
        .ancestors()
        .skip(1)
        .map(|ancestor| ancestor.join(".cargo"));
    let cargo_homes = cargo_home_candidates(repo_root, environment, cfg!(windows));
    for cargo_home in ancestor_cargo_homes.chain(cargo_homes) {
        if cargo_home == repository_cargo {
            continue;
        }
        for name in ["config.toml", "config"] {
            match std::fs::symlink_metadata(cargo_home.join(name)) {
                Ok(_) => return true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return true,
            }
        }
    }
    false
}
