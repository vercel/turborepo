use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use serde::Serialize;
use serde_json::{Map, Value};
use turborepo_package_manager::Family;

use super::{
    ConversionError, ConversionErrorKind, ConversionEvent, ConversionEventKind, ConversionOptions,
    Project, path_to_string,
};

/// One lockfile transformation a host performs after the pure repository
/// changes. Commands belong to the host; their selection and ordering are the
/// repository policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum LockfileStep {
    RemoveFile {
        path: String,
    },
    RunCommand {
        program: String,
        args: Vec<String>,
    },
    RunCommandToFile {
        program: String,
        args: Vec<String>,
        output_path: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OperationOutput {
    pub events: Vec<ConversionEvent>,
    pub steps: Vec<LockfileStep>,
}

impl OperationOutput {
    pub fn events(events: Vec<ConversionEvent>) -> Self {
        Self {
            events,
            steps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManagerSpecInfo {
    pub lock: String,
    pub keep_from: Vec<String>,
    pub convert_from: Vec<String>,
    pub workspace_config: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkspaceConfigKind {
    PackageJson,
    Pnpm,
    Vlt,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LockfileAction {
    Keep,
    Remove,
    ImportToPnpm,
    BunToYarn,
    BunToPnpm,
}

struct ManagerSpec {
    lock: &'static str,
    workspace_config: WorkspaceConfigKind,
    keep_from: &'static [Family],
    convert_from: &'static [Family],
}

fn spec(family: Family) -> ManagerSpec {
    match family {
        Family::Aube => ManagerSpec {
            lock: "package-lock.json",
            workspace_config: WorkspaceConfigKind::PackageJson,
            keep_from: &[Family::Npm, Family::Nub, Family::Aube],
            convert_from: &[],
        },
        Family::Bun => ManagerSpec {
            lock: "bun.lock",
            workspace_config: WorkspaceConfigKind::PackageJson,
            keep_from: &[Family::Bun],
            convert_from: &[],
        },
        Family::Npm => ManagerSpec {
            lock: "package-lock.json",
            workspace_config: WorkspaceConfigKind::PackageJson,
            keep_from: &[Family::Npm],
            convert_from: &[],
        },
        Family::Nub => ManagerSpec {
            lock: "nub.lock",
            workspace_config: WorkspaceConfigKind::PackageJson,
            keep_from: &[Family::Npm, Family::Nub, Family::Aube],
            convert_from: &[],
        },
        Family::Pnpm => ManagerSpec {
            lock: "pnpm-lock.yaml",
            workspace_config: WorkspaceConfigKind::Pnpm,
            keep_from: &[Family::Pnpm],
            convert_from: &[Family::Npm, Family::Yarn, Family::Bun],
        },
        Family::Vlt => ManagerSpec {
            lock: "vlt-lock.json",
            workspace_config: WorkspaceConfigKind::Vlt,
            keep_from: &[Family::Vlt],
            convert_from: &[],
        },
        Family::Yarn => ManagerSpec {
            lock: "yarn.lock",
            workspace_config: WorkspaceConfigKind::PackageJson,
            keep_from: &[Family::Yarn],
            convert_from: &[Family::Bun],
        },
    }
}

pub fn manager_specs() -> Vec<(String, ManagerSpecInfo)> {
    Family::ALL
        .into_iter()
        .map(|family| {
            let manager = spec(family);
            (
                family.name().to_string(),
                ManagerSpecInfo {
                    lock: manager.lock.to_string(),
                    keep_from: manager
                        .keep_from
                        .iter()
                        .map(|family| family.name().to_string())
                        .collect(),
                    convert_from: manager
                        .convert_from
                        .iter()
                        .map(|family| family.name().to_string())
                        .collect(),
                    workspace_config: match manager.workspace_config {
                        WorkspaceConfigKind::PackageJson => "package.json".to_string(),
                        WorkspaceConfigKind::Pnpm => "pnpm-workspace.yaml".to_string(),
                        WorkspaceConfigKind::Vlt => "vlt.json".to_string(),
                    },
                },
            )
        })
        .collect()
}

fn lockfile_action(target: Family, source: Family) -> LockfileAction {
    let manager = spec(target);
    if manager.keep_from.contains(&source) {
        return LockfileAction::Keep;
    }
    if manager.convert_from.contains(&source) {
        return match (target, source) {
            (Family::Pnpm, Family::Bun) => LockfileAction::BunToPnpm,
            (Family::Pnpm, Family::Npm | Family::Yarn) => LockfileAction::ImportToPnpm,
            (Family::Yarn, Family::Bun) => LockfileAction::BunToYarn,
            _ => LockfileAction::Remove,
        };
    }
    LockfileAction::Remove
}

pub fn create(
    project: &Project,
    target: Family,
    version: Option<&str>,
    options: ConversionOptions,
) -> Result<OperationOutput, ConversionError> {
    let has_workspaces = project.has_workspaces();
    if target == Family::Bun && !is_compatible_with_bun_workspaces(&project.workspace_data.globs) {
        return Err(ConversionError::new(
            ConversionErrorKind::BunWorkspaceGlobError,
            "Unable to convert project to bun - workspace globs unsupported",
        ));
    }

    let mut events = Vec::new();
    events.push(ConversionEvent::new(
        ConversionEventKind::MainStep,
        main_step(target, "create", project, has_workspaces),
    ));

    let mut package_json = load_package_json(&project.paths.root)?;
    events.push(ConversionEvent::new(ConversionEventKind::RootHeader, ""));
    events.push(ConversionEvent::new(
        ConversionEventKind::RootStep,
        format!(
            "adding \"devEngines.packageManager\" field to {}",
            relative_display(&project.paths.root, &project.paths.package_json)
        ),
    ));
    set_package_manager_declaration(&mut package_json, target, version);

    let manager = spec(target);
    if manager.workspace_config == WorkspaceConfigKind::PackageJson && has_workspaces {
        events.push(ConversionEvent::new(
            ConversionEventKind::RootStep,
            format!(
                "adding \"workspaces\" field to {}",
                relative_display(&project.paths.root, &project.paths.package_json)
            ),
        ));
        package_json.insert(
            "workspaces".to_string(),
            Value::Array(
                project
                    .workspace_data
                    .globs
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }

    if !options.dry {
        write_json_file(
            Path::new(&project.paths.package_json),
            &Value::Object(package_json.clone()),
        )?;
    }

    if has_workspaces {
        match manager.workspace_config {
            WorkspaceConfigKind::PackageJson => {}
            WorkspaceConfigKind::Pnpm => {
                events.push(ConversionEvent::new(
                    ConversionEventKind::RootStep,
                    "adding \"pnpm-workspace.yaml\"",
                ));
                if !options.dry {
                    let contents = format!(
                        "packages:\n{}",
                        project
                            .workspace_data
                            .globs
                            .iter()
                            .map(|glob| format!("  - \"{glob}\""))
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                    let path = Path::new(&project.paths.root).join("pnpm-workspace.yaml");
                    fs::write(&path, contents).map_err(io_error)?;
                }
            }
            WorkspaceConfigKind::Vlt => {
                let vlt_path = Path::new(&project.paths.root).join("vlt.json");
                let vlt_path_string = path_to_string(&vlt_path);
                if project.paths.workspace_config.as_deref() != Some(vlt_path_string.as_str()) {
                    events.push(ConversionEvent::new(
                        ConversionEventKind::RootStep,
                        "adding \"workspaces\" field to \"vlt.json\"",
                    ));
                    if !options.dry {
                        let mut vlt = get_vlt_json(&project.paths.root)?;
                        vlt.insert(
                            "workspaces".to_string(),
                            Value::Array(
                                project
                                    .workspace_data
                                    .globs
                                    .iter()
                                    .cloned()
                                    .map(Value::String)
                                    .collect(),
                            ),
                        );
                        write_vlt_json_safe(&project.paths.root, &vlt)?;
                    }
                }
            }
        }

        update_dependencies(
            project,
            &WorkspaceTarget {
                root: project.paths.root.clone(),
                package_json: project.paths.package_json.clone(),
            },
            target,
            &mut events,
            options,
        )?;

        events.push(ConversionEvent::new(
            ConversionEventKind::WorkspaceHeader,
            "",
        ));
        for workspace in &project.workspace_data.workspaces {
            update_dependencies(
                project,
                &WorkspaceTarget {
                    root: workspace.paths.root.clone(),
                    package_json: workspace.paths.package_json.clone(),
                },
                target,
                &mut events,
                options,
            )?;
        }
    }

    Ok(OperationOutput::events(events))
}

pub fn remove(
    project: &Project,
    source: Family,
    options: ConversionOptions,
) -> Result<OperationOutput, ConversionError> {
    let has_workspaces = project.has_workspaces();
    let mut events = vec![ConversionEvent::new(
        ConversionEventKind::MainStep,
        main_step(source, "remove", project, has_workspaces),
    )];

    let mut package_json = load_package_json(&project.paths.root)?;
    let manager = spec(source);

    match manager.workspace_config {
        WorkspaceConfigKind::PackageJson => {
            if has_workspaces {
                events.push(ConversionEvent::new(
                    ConversionEventKind::SubStep,
                    format!(
                        "removing \"workspaces\" field in {} root \"package.json\"",
                        project.name
                    ),
                ));
                package_json.remove("workspaces");
            }
        }
        WorkspaceConfigKind::Pnpm => {
            if has_workspaces
                && let Some(workspace_config) = project.paths.workspace_config.as_ref()
            {
                events.push(ConversionEvent::new(
                    ConversionEventKind::SubStep,
                    "removing \"pnpm-workspace.yaml\"",
                ));
                if !options.dry {
                    remove_file_force(Path::new(workspace_config))?;
                }
            }
        }
        WorkspaceConfigKind::Vlt => {
            if has_workspaces {
                let vlt_path = Path::new(&project.paths.root).join("vlt.json");
                let vlt_path_string = path_to_string(&vlt_path);
                if project.paths.workspace_config.as_deref() == Some(vlt_path_string.as_str()) {
                    events.push(ConversionEvent::new(
                        ConversionEventKind::SubStep,
                        "removing \"workspaces\" field in \"vlt.json\"",
                    ));
                    if !options.dry {
                        let mut vlt = get_vlt_json(&project.paths.root)?;
                        vlt.remove("workspaces");
                        if !vlt.is_empty() {
                            write_vlt_json_safe(&project.paths.root, &vlt)?;
                        } else {
                            remove_vlt_json_safe(&project.paths.root)?;
                        }
                    }
                } else if let Some(workspace_config) = project.paths.workspace_config.as_ref() {
                    let name = Path::new(workspace_config)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    events.push(ConversionEvent::new(
                        ConversionEventKind::SubStep,
                        format!("removing \"{name}\""),
                    ));
                    if !options.dry {
                        remove_file_force(Path::new(workspace_config))?;
                    }
                }

                events.push(ConversionEvent::new(
                    ConversionEventKind::SubStep,
                    format!(
                        "removing \"workspaces\" field in {} root \"package.json\"",
                        project.name
                    ),
                ));
                package_json.remove("workspaces");
            }
        }
    }

    events.push(ConversionEvent::new(
        ConversionEventKind::SubStep,
        format!(
            "removing {} package manager declarations in {} root \"package.json\"",
            source.name(),
            project.name
        ),
    ));
    remove_package_manager_declaration(&mut package_json, source);

    if !options.dry {
        write_json_file(
            Path::new(&project.paths.package_json),
            &Value::Object(package_json),
        )?;
        events.push(ConversionEvent::new(
            ConversionEventKind::SubStep,
            "removing \"node_modules\"",
        ));
        let mut directories = vec![project.paths.node_modules.clone()];
        directories.extend(
            project
                .workspace_data
                .workspaces
                .iter()
                .map(|workspace| workspace.paths.node_modules.clone()),
        );
        for directory in directories {
            remove_dir_all_force(Path::new(&directory)).map_err(|_| {
                ConversionError::new(
                    ConversionErrorKind::ErrorRemovingNodeModules,
                    "Failed to remove node_modules",
                )
            })?;
        }
    }

    Ok(OperationOutput::events(events))
}

pub fn clean(
    project: &Project,
    options: ConversionOptions,
) -> Result<OperationOutput, ConversionError> {
    let events = vec![ConversionEvent::new(
        ConversionEventKind::SubStep,
        format!(
            "removing {}",
            relative_display(&project.paths.root, &project.paths.lockfile)
        ),
    )];
    if !options.dry {
        remove_file_force(Path::new(&project.paths.lockfile))?;
    }
    Ok(OperationOutput::events(events))
}

pub fn convert_lock(
    project: &Project,
    target: Family,
    options: ConversionOptions,
) -> Result<OperationOutput, ConversionError> {
    let source = project.package_manager;
    let action = lockfile_action(target, source);
    if action == LockfileAction::Keep {
        return Ok(OperationOutput::default());
    }

    let mut output = OperationOutput::default();
    let manager = spec(target);
    let lockfile = &project.paths.lockfile;
    let log = || {
        ConversionEvent::new(
            ConversionEventKind::SubStep,
            format!(
                "converting {} to {}",
                relative_display(&project.paths.root, lockfile),
                manager.lock
            ),
        )
    };

    match action {
        LockfileAction::Keep => {}
        LockfileAction::Remove => {
            if !options.dry {
                output.steps.push(LockfileStep::RemoveFile {
                    path: lockfile.clone(),
                });
            }
        }
        LockfileAction::ImportToPnpm => {
            output.events.push(log());
            append_import_to_pnpm(&mut output.steps, project, options);
        }
        LockfileAction::BunToYarn => {
            output.events.push(log());
            append_bun_to_yarn(&mut output.steps, project, options);
        }
        LockfileAction::BunToPnpm => {
            output.events.push(log());
            append_bun_to_yarn(&mut output.steps, project, options);
            // The bun conversion removes the source lockfile before pnpm import
            // can see it, mirroring `@turbo/workspaces`' existing behavior.
            if !options.dry {
                output.steps.push(LockfileStep::RemoveFile {
                    path: super::join_path(Path::new(&project.paths.root), "yarn.lock"),
                });
            }
        }
    }

    Ok(output)
}

fn append_import_to_pnpm(
    steps: &mut Vec<LockfileStep>,
    project: &Project,
    options: ConversionOptions,
) {
    let lockfile = Path::new(&project.paths.lockfile);
    if !options.dry && lockfile.exists() {
        steps.push(LockfileStep::RunCommand {
            program: "pnpm".to_string(),
            args: vec!["import".to_string()],
        });
        steps.push(LockfileStep::RemoveFile {
            path: project.paths.lockfile.clone(),
        });
    }
}

fn append_bun_to_yarn(
    steps: &mut Vec<LockfileStep>,
    project: &Project,
    options: ConversionOptions,
) {
    let lockfile = Path::new(&project.paths.lockfile);
    if options.dry || !lockfile.exists() {
        return;
    }
    if lockfile.file_name().and_then(|name| name.to_str()) == Some("bun.lockb") {
        steps.push(LockfileStep::RunCommandToFile {
            program: "bun".to_string(),
            args: vec!["bun.lockb".to_string()],
            output_path: super::join_path(Path::new(&project.paths.root), "yarn.lock"),
        });
    }
    steps.push(LockfileStep::RemoveFile {
        path: project.paths.lockfile.clone(),
    });
}

struct WorkspaceTarget {
    root: String,
    package_json: String,
}

fn update_dependencies(
    project: &Project,
    workspace: &WorkspaceTarget,
    target: Family,
    events: &mut Vec<ConversionEvent>,
    options: ConversionOptions,
) -> Result<(), ConversionError> {
    let skip = matches!(target, Family::Yarn | Family::Npm | Family::Bun)
        && matches!(
            project.package_manager,
            Family::Yarn | Family::Npm | Family::Bun
        );
    if skip {
        return Ok(());
    }

    let mut package_json = load_package_json(&workspace.root)?;
    let groups = [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ];
    let mut stats: Vec<(&str, Vec<String>)> = Vec::new();

    for group in groups {
        let Some(dependencies) = package_json.get_mut(group).and_then(Value::as_object_mut) else {
            continue;
        };
        let mut updated = Vec::new();
        for (name, value) in dependencies.iter_mut() {
            if !project
                .workspace_data
                .workspaces
                .iter()
                .any(|workspace| workspace.name == *name)
            {
                continue;
            }
            let Some(current) = value.as_str() else {
                continue;
            };
            if current.is_empty() {
                continue;
            }
            let version = current.strip_prefix("workspace:").unwrap_or(current);
            let next = if matches!(target, Family::Pnpm | Family::Vlt) {
                format!("workspace:{version}")
            } else {
                version.to_string()
            };
            *value = Value::String(next);
            updated.push(name.clone());
        }
        stats.push((group, updated));
    }

    let changes: Vec<String> = stats
        .iter()
        .filter(|(_, updated)| !updated.is_empty())
        .map(|(group, updated)| format!("{} {group}", updated.len()))
        .collect();
    let location = format!(
        "./{}",
        relative_display(&project.paths.root, &workspace.package_json)
    );
    let message = if changes.is_empty() {
        format!("no workspace dependencies found in {location}")
    } else if changes.len() == 1 {
        format!("updating {} in {location}", changes[0])
    } else {
        let mut line = String::from("updating");
        for (index, change) in changes.iter().enumerate() {
            if index + 1 == changes.len() {
                line.push_str(&format!("and {change} in {location}"));
            } else {
                line.push_str(&format!(" {change}, "));
            }
        }
        line
    };
    events.push(ConversionEvent::new(
        ConversionEventKind::WorkspaceStep,
        message,
    ));

    if !options.dry {
        write_json_file(
            Path::new(&workspace.package_json),
            &Value::Object(package_json),
        )?;
    }
    Ok(())
}

fn main_step(family: Family, action: &str, project: &Project, has_workspaces: bool) -> String {
    let verb = if action == "remove" {
        "Removing"
    } else {
        "Adding"
    };
    let places = if action == "remove" { "from" } else { "to" };
    let workspaces = if has_workspaces { "workspaces " } else { "" };
    format!(
        "{verb} {} {workspaces}{places} {}",
        family.name(),
        project.name
    )
}

fn is_compatible_with_bun_workspaces(globs: &[String]) -> bool {
    globs.iter().all(|glob| {
        if glob.contains('*') {
            if glob.contains("**") {
                return false;
            }
            let without_last = glob
                .rsplit_once('/')
                .map(|(prefix, _)| prefix)
                .unwrap_or_default();
            if without_last.contains('*') {
                return false;
            }
        }
        !['!', '[', ']', '{', '}']
            .iter()
            .any(|character| glob.contains(*character))
    })
}

fn load_package_json(workspace_root: &str) -> Result<Map<String, Value>, ConversionError> {
    let path = Path::new(workspace_root).join("package.json");
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ConversionError::new(
                ConversionErrorKind::PackageJsonMissing,
                format!("no \"package.json\" found at {workspace_root}"),
            ));
        }
        Err(error) => {
            return Err(ConversionError::new(
                ConversionErrorKind::Unknown,
                format!("unexpected error reading \"package.json\" at {workspace_root}: {error}"),
            ));
        }
    };
    let value: Value = serde_json::from_str(&contents).map_err(|_| {
        ConversionError::new(
            ConversionErrorKind::PackageJsonParseError,
            format!("failed to parse \"package.json\" at {workspace_root}"),
        )
    })?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(ConversionError::new(
            ConversionErrorKind::PackageJsonParseError,
            format!("failed to parse \"package.json\" at {workspace_root}"),
        )),
    }
}

fn write_json_file(path: &Path, value: &Value) -> Result<(), ConversionError> {
    let mut serialized = serde_json::to_string_pretty(value).map_err(|error| {
        ConversionError::new(
            ConversionErrorKind::Unknown,
            format!("unable to serialize {}: {error}", path_to_string(path)),
        )
    })?;
    serialized.push('\n');
    fs::write(path, serialized).map_err(io_error)?;
    Ok(())
}

fn normalize_version(version: &str) -> String {
    let trimmed = version.trim();
    let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
    match node_semver::Version::parse(stripped) {
        Ok(parsed) => parsed
            .to_string()
            .split('+')
            .next()
            .unwrap_or_default()
            .to_string(),
        Err(_) => version.to_string(),
    }
}

fn set_package_manager_declaration(
    package_json: &mut Map<String, Value>,
    family: Family,
    version: Option<&str>,
) {
    package_json.remove("packageManager");
    let mut dev_engines = match package_json.remove("devEngines") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let mut declaration = Map::new();
    declaration.insert("name".to_string(), Value::String(family.name().to_string()));
    if let Some(version) = version {
        declaration.insert(
            "version".to_string(),
            Value::String(normalize_version(version)),
        );
    }
    dev_engines.insert("packageManager".to_string(), Value::Object(declaration));
    package_json.insert("devEngines".to_string(), Value::Object(dev_engines));
}

fn remove_package_manager_declaration(package_json: &mut Map<String, Value>, family: Family) {
    if let Some(Value::String(declaration)) = package_json.get("packageManager")
        && !declaration.starts_with('_')
        && let Some((manager, version)) = declaration.rsplit_once('@')
        && !manager.is_empty()
        && !version.is_empty()
        && Family::parse(manager) == Some(family)
    {
        package_json.remove("packageManager");
    }

    if let Some(Value::Object(dev_engines)) = package_json.get_mut("devEngines")
        && let Some(Value::Object(package_manager)) = dev_engines.get("packageManager")
        && let Some(Value::String(name)) = package_manager.get("name")
        && let Some(Value::String(_version)) = package_manager.get("version")
        && Family::parse(name) == Some(family)
    {
        dev_engines.remove("packageManager");
    }
}

fn get_vlt_json(workspace_root: &str) -> Result<Map<String, Value>, ConversionError> {
    let path = Path::new(workspace_root).join("vlt.json");
    match read_vlt_raw(&path) {
        Ok(Some(Value::Object(map))) => Ok(map),
        Ok(Some(_)) | Ok(None) => Ok(Map::new()),
        Err(_) => Err(ConversionError::new(
            ConversionErrorKind::VltWorkspaceParseError,
            format!("failed to parse {}", path_to_string(&path)),
        )),
    }
}

fn read_vlt_raw(path: &Path) -> Result<Option<Value>, String> {
    let max_bytes = 10 * 1024 * 1024usize;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(format!(
                "Refusing to read symlinked vlt config: {}",
                path_to_string(path)
            ));
        }
        Err(error) => return Err(error.to_string()),
    };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err(format!(
            "vlt config must be a regular file: {}",
            path_to_string(path)
        ));
    }
    let mut bytes = Vec::new();
    use std::io::Read;
    std::io::Read::by_ref(&mut file)
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "vlt config exceeds maximum size of {max_bytes} bytes: {}",
            path_to_string(path)
        ));
    }
    let contents = String::from_utf8(bytes).map_err(|error| error.to_string())?;
    serde_json::from_str(&contents)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn assert_safe_vlt_config_path(
    workspace_root: &str,
    target_path: &Path,
) -> Result<(), ConversionError> {
    let root = Path::new(workspace_root);
    let relative = target_path.strip_prefix(root).map_err(|_| {
        ConversionError::new(
            ConversionErrorKind::VltWorkspaceParseError,
            format!(
                "Refusing to modify vlt.json outside workspace root: {}",
                path_to_string(target_path)
            ),
        )
    })?;
    if relative.as_os_str().is_empty() || relative.starts_with("..") {
        return Err(ConversionError::new(
            ConversionErrorKind::VltWorkspaceParseError,
            format!(
                "Refusing to modify vlt.json outside workspace root: {}",
                path_to_string(target_path)
            ),
        ));
    }
    let root_metadata = fs::symlink_metadata(root).map_err(io_error)?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(ConversionError::new(
            ConversionErrorKind::VltWorkspaceParseError,
            format!(
                "Refusing to modify vlt.json under non-directory or symlinked root: \
                 {workspace_root}"
            ),
        ));
    }
    let mut cursor = root.to_path_buf();
    for segment in relative.components() {
        cursor.push(segment);
        match fs::symlink_metadata(&cursor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ConversionError::new(
                    ConversionErrorKind::VltWorkspaceParseError,
                    format!("Refusing to follow symlink at {}", path_to_string(&cursor)),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(())
}

fn read_existing_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = fs::symlink_metadata(path).ok()?;
        if metadata.is_file() {
            return Some(metadata.permissions().mode() & 0o777);
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_vlt_json_safe(
    workspace_root: &str,
    vlt_json: &Map<String, Value>,
) -> Result<(), ConversionError> {
    let root = Path::new(workspace_root);
    let target = root.join("vlt.json");
    assert_safe_vlt_config_path(workspace_root, &target)?;

    let existing_mode = read_existing_mode(&target);
    let fallback_mode = read_existing_mode(&root.join("package.json")).map(|mode| mode & 0o666);
    let target_mode = existing_mode.or(fallback_mode).unwrap_or(0o600);

    let mut serialized =
        serde_json::to_string_pretty(&Value::Object(vlt_json.clone())).map_err(|error| {
            ConversionError::new(
                ConversionErrorKind::Unknown,
                format!("unable to serialize vlt.json: {error}"),
            )
        })?;
    serialized.push('\n');

    let temp_name = format!(
        ".vlt.json.turbo-tmp-{}-{:016x}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let temp_path = root.join(temp_name);

    let write_result = (|| -> Result<(), io::Error> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut options = OpenOptions::new();
            options
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW);
            let mut file = options.open(&temp_path)?;
            file.write_all(serialized.as_bytes())?;
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(target_mode))?;
            drop(file);
        }
        #[cfg(not(unix))]
        {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            let mut file = options.open(&temp_path)?;
            file.write_all(serialized.as_bytes())?;
            drop(file);
        }
        assert_safe_vlt_config_path(workspace_root, &target)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.message))?;
        fs::rename(&temp_path, &target)
    })();

    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(io_error(error));
    }
    Ok(())
}

fn remove_vlt_json_safe(workspace_root: &str) -> Result<(), ConversionError> {
    let target = Path::new(workspace_root).join("vlt.json");
    assert_safe_vlt_config_path(workspace_root, &target)?;
    remove_file_force(&target)?;
    Ok(())
}

fn remove_file_force(path: &Path) -> Result<(), ConversionError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn remove_dir_all_force(path: &Path) -> Result<(), io::Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            match fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        }
        Ok(_) => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn relative_display(root: &str, path: &str) -> String {
    let root = Path::new(root);
    let path = Path::new(path);
    path.strip_prefix(root)
        .map(|relative| relative.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

fn io_error(error: io::Error) -> ConversionError {
    ConversionError::new(ConversionErrorKind::Unknown, error.to_string())
}
