use super::{prune::*, tasks::*, *};

/// The result of Go workspace discovery.
#[derive(Debug, Default)]
pub struct DiscoveredWorkspace {
    pub modules: Vec<GoModule>,
    pub(super) graph: String,
    pub(super) listed: Vec<GoListModule>,
    pub(super) prune: Option<GoPruneKnowledge>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct GoWorkJson {
    #[serde(default, rename = "Go")]
    go: String,
    #[serde(rename = "Toolchain")]
    toolchain: Option<String>,
    #[serde(rename = "Use")]
    use_: Option<Vec<GoWorkUse>>,
    #[serde(rename = "Replace")]
    replace: Option<Vec<GoModReplace>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct GoWorkUse {
    #[serde(rename = "DiskPath")]
    pub(super) disk_path: Option<String>,
    #[serde(rename = "ModulePath")]
    pub(super) module_path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GoModEditJson {
    #[serde(rename = "Module")]
    pub(super) module: Option<GoModModule>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct GoModModule {
    #[serde(rename = "Path")]
    pub(super) path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct GoModReplace {
    #[serde(rename = "Old")]
    old: GoModModuleRef,
    #[serde(rename = "New")]
    new: GoModModuleRef,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct GoModModuleRef {
    #[serde(rename = "Path")]
    path: Option<String>,
    #[serde(rename = "Version")]
    version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoListImports {
    #[serde(default, rename = "ImportPath")]
    import_path: String,
    #[serde(default, rename = "Name")]
    name: String,
    #[serde(default, rename = "Module")]
    module: Option<GoModModule>,
    #[serde(default, rename = "DepOnly")]
    dep_only: bool,
    #[serde(default, rename = "ForTest")]
    for_test: Option<String>,
    #[serde(default, rename = "Imports")]
    imports: Vec<String>,
    #[serde(default, rename = "TestImports")]
    test_imports: Vec<String>,
    #[serde(default, rename = "XTestImports")]
    x_test_imports: Vec<String>,
    #[serde(default, rename = "Error")]
    error: Option<serde_json::Value>,
}

pub(super) struct ModuleImports {
    pub(super) production: HashSet<String>,
    pub(super) tests: HashSet<String>,
    pub(super) providers: HashMap<String, String>,
    pub(super) incomplete: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct GoListPackage {
    #[serde(rename = "Dir")]
    directory: String,
    #[serde(rename = "Name")]
    name: String,
    #[serde(flatten)]
    details: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub(super) struct GoListModule {
    #[serde(rename = "Path")]
    pub(super) path: String,
    #[serde(default, rename = "Version")]
    pub(super) version: String,
    #[serde(default, rename = "Sum")]
    pub(super) sum: String,
    #[serde(default, rename = "GoModSum")]
    pub(super) go_mod_sum: String,
    #[serde(default, rename = "Main")]
    pub(super) main: bool,
    #[serde(rename = "Dir")]
    pub(super) directory: Option<String>,
    #[serde(rename = "Replace")]
    pub(super) replace: Option<Box<GoListModule>>,
}

#[derive(Debug)]
pub(super) struct GoEnvironment {
    pub(super) target_os: String,
    pub(super) build_cache: String,
    pub(super) module_cache: String,
    pub(super) fingerprint_values: BTreeMap<String, String>,
}

pub(super) fn run_go(
    repo_root: &AbsoluteSystemPath,
    args: &[&str],
    command: &'static str,
    probe_env: &ProbeEnv,
) -> Result<std::process::Output, Error> {
    probe_env
        .command("go", repo_root.as_std_path())
        .args(args)
        .current_dir(repo_root.as_std_path())
        // Go reports directories through `os.Getwd`, which keeps `$PWD`'s
        // spelling only when it names the working directory and otherwise
        // resolves symlinks. Pin it so reported paths share our spelling of a
        // repository reached through a symlink.
        .env("PWD", repo_root.as_std_path())
        .output()
        .map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                Error::GoExecutableNotFound { command }
            } else {
                Error::CommandSpawn { command, source }
            }
        })
}

pub(super) fn command_remediation(command: &str) -> &'static str {
    match command {
        "go work edit -json" => {
            "Repair the repository-root go.work with `go work edit` and `go work use`."
        }
        "go mod edit -json" => {
            "Repair the referenced go.mod and ensure it contains a `module` directive."
        }
        "go mod graph" | "go list -mod=readonly -m -json all" => {
            "Run `go mod tidy` in each workspace member, then `go work sync`, and commit \
             go.sum/go.work.sum."
        }
        _ => "Verify the Go installation and workspace configuration.",
    }
}

pub(super) fn go_work_json(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<GoWorkJson, Error> {
    let output = run_go(
        repo_root,
        &["work", "edit", "-json"],
        "go work edit -json",
        probe_env,
    )?;
    if !output.status.success() {
        return Err(Error::CommandFailed {
            command: "go work edit -json",
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            remediation: command_remediation("go work edit -json"),
        });
    }
    serde_json::from_slice(&output.stdout).map_err(|_source| Error::CommandParse {
        command: "go work edit -json",
        _source,
    })
}

pub(super) fn go_mod_edit_json(
    repo_root: &AbsoluteSystemPath,
    module_dir: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<GoModEditJson, Error> {
    let manifest = module_dir.join_component(GO_MOD);
    let output = run_go(
        repo_root,
        &["mod", "edit", "-json", manifest.as_str()],
        "go mod edit -json",
        probe_env,
    )?;
    if !output.status.success() {
        return Err(Error::CommandFailed {
            command: "go mod edit -json",
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            remediation: command_remediation("go mod edit -json"),
        });
    }
    serde_json::from_slice(&output.stdout).map_err(|_source| Error::CommandParse {
        command: "go mod edit -json",
        _source,
    })
}

pub(super) fn go_mod_graph(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<String, Error> {
    let output = run_go(repo_root, &["mod", "graph"], "go mod graph", probe_env)?;
    if !output.status.success() {
        return Err(Error::CommandFailed {
            command: "go mod graph",
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            remediation: command_remediation("go mod graph"),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) fn go_list_modules(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<Vec<GoListModule>, Error> {
    const COMMAND: &str = "go list -mod=readonly -m -json all";
    let output = run_go(
        repo_root,
        &["list", "-mod=readonly", "-m", "-json", "all"],
        COMMAND,
        probe_env,
    )?;
    if !output.status.success() {
        return Err(Error::CommandFailed {
            command: COMMAND,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            remediation: command_remediation(COMMAND),
        });
    }
    serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<GoListModule>()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_source| Error::CommandParse {
            command: COMMAND,
            _source,
        })
}

pub(super) fn normalize_checkout_path(repo_root: &AbsoluteSystemPath, value: &str) -> String {
    let native_root = repo_root.as_str().trim_end_matches(['/', '\\']);

    #[cfg(windows)]
    {
        // Go may report paths with either separator on Windows, and drive
        // letters are case-insensitive. Normalize separators before replacing
        // checkout roots while preserving the case of all non-root text.
        let slash_root = native_root.replace('\\', "/");
        let slash_value = value.replace('\\', "/");
        let folded_root = slash_root.to_ascii_lowercase();
        let folded_value = slash_value.to_ascii_lowercase();
        let mut normalized = String::with_capacity(slash_value.len());
        let mut copied = 0;
        for (index, _) in folded_value.match_indices(&folded_root) {
            normalized.push_str(&slash_value[copied..index]);
            normalized.push_str("$REPO");
            copied = index + slash_root.len();
        }
        normalized.push_str(&slash_value[copied..]);
        normalized
    }

    #[cfg(not(windows))]
    {
        value.replace(native_root, "$REPO")
    }
}

pub(super) fn normalized_go_toolchain_version(
    repo_root: &AbsoluteSystemPath,
    go_version: &str,
    values: &BTreeMap<String, String>,
) -> Result<String, Error> {
    let mut identity = values
        .iter()
        .map(|(name, value)| (name.clone(), normalize_checkout_path(repo_root, value)))
        .collect::<BTreeMap<_, _>>();
    identity.insert("go version".to_string(), go_version.trim().to_string());
    serde_json::to_string(&identity).map_err(Error::IdentitySerialize)
}

pub(super) fn go_toolchain_identity(
    repo_root: &AbsoluteSystemPath,
    environment: &GoEnvironment,
    probe_env: &ProbeEnv,
) -> Result<ExternalPackageIdentity, Error> {
    const COMMAND: &str = "go version";
    let output = run_go(repo_root, &["version"], COMMAND, probe_env)?;
    if !output.status.success() {
        return Err(Error::CommandFailed {
            command: COMMAND,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            remediation: command_remediation(COMMAND),
        });
    }
    Ok(ExternalPackageIdentity::new(
        "go",
        normalized_go_toolchain_version(
            repo_root,
            &String::from_utf8_lossy(&output.stdout),
            &environment.fingerprint_values,
        )?,
    )
    .with_human_name("go"))
}

pub(super) fn fingerprinted_go_environment(
    values: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, Error> {
    FINGERPRINTED_GO_ENV_VARS
        .iter()
        .map(|name| {
            values
                .get(*name)
                .cloned()
                .map(|value| ((*name).to_string(), value))
                .ok_or(Error::MissingEnvironmentVariable { name })
        })
        .collect()
}

pub(super) fn go_environment(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<GoEnvironment, Error> {
    const COMMAND: &str = "go env -json <fingerprinted variables>";
    let mut requested = FINGERPRINTED_GO_ENV_VARS.to_vec();
    requested.extend(["GOCACHE", "GOMODCACHE"]);
    requested.sort_unstable();
    requested.dedup();
    let args = ["env", "-json"]
        .into_iter()
        .chain(requested)
        .collect::<Vec<_>>();
    let output = run_go(repo_root, &args, COMMAND, probe_env)?;
    if !output.status.success() {
        return Err(Error::CommandFailed {
            command: COMMAND,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            remediation: command_remediation(COMMAND),
        });
    }
    let values: BTreeMap<String, String> =
        serde_json::from_slice(&output.stdout).map_err(|_source| Error::CommandParse {
            command: COMMAND,
            _source,
        })?;
    let value = |name: &'static str| {
        values
            .get(name)
            .cloned()
            .ok_or(Error::MissingEnvironmentVariable { name })
    };
    Ok(GoEnvironment {
        target_os: value("GOOS")?,
        build_cache: value("GOCACHE")?,
        module_cache: value("GOMODCACHE")?,
        fingerprint_values: fingerprinted_go_environment(&values)?,
    })
}

/// Whether `member_dir` traverses a symlink below the repository root.
/// A symlink in the root's own spelling is harmless; a member or intermediate
/// directory symlink is not followed by file hashing. Inspect the filesystem
/// rather than comparing canonical spellings, which can also differ only in
/// capitalization. Unreadable components count as resolving elsewhere.
pub(super) fn member_resolves_elsewhere(
    repo_root: &AbsoluteSystemPath,
    member_dir: &AbsoluteSystemPath,
) -> bool {
    let Ok(relative) = member_dir
        .as_std_path()
        .strip_prefix(repo_root.as_std_path())
    else {
        return true;
    };
    let mut current = repo_root.as_std_path().to_path_buf();
    for component in relative.components() {
        current.push(component);
        let Ok(metadata) = std::fs::symlink_metadata(&current) else {
            return true;
        };
        if metadata.file_type().is_symlink() {
            return true;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;

            // Junctions and other reparse points also require conservative
            // handling, even when FileType does not identify them as symlinks.
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return true;
            }
        }
    }
    false
}

/// A module's sole runnable package pattern and its module-root source inputs.
pub(super) type PackageInputs = (Option<String>, Option<HashSet<String>>);

pub(super) fn module_package_inputs(
    module_dir: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<PackageInputs, Error> {
    const COMMAND: &str = "go list -find -json ./...";

    let output = run_go(
        module_dir,
        &["list", "-find", "-json", "./..."],
        COMMAND,
        probe_env,
    )?;
    if !output.status.success() {
        return Ok((None, None));
    }

    parse_module_package_inputs(module_dir, &output.stdout)
}

pub(super) fn parse_module_package_inputs(
    module_dir: &AbsoluteSystemPath,
    stdout: &[u8],
) -> Result<PackageInputs, Error> {
    const COMMAND: &str = "go list -find -json ./...";

    let packages = serde_json::Deserializer::from_slice(stdout).into_iter::<GoListPackage>();
    let mut runnable = Vec::new();
    let mut root_source_inputs = Some(HashSet::new());
    let mut saw_root_package = false;
    for package in packages {
        let package = package.map_err(|_source| Error::CommandParse {
            command: COMMAND,
            _source,
        })?;
        let Ok(relative) = Path::new(&package.directory).strip_prefix(module_dir.as_std_path())
        else {
            return Ok((None, None));
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        if relative.is_empty() {
            saw_root_package = true;
            for (key, value) in &package.details {
                if !key.ends_with("Files") && !key.ends_with("EmbedPatterns") {
                    continue;
                }
                let Some(values) = value.as_array() else {
                    root_source_inputs = None;
                    continue;
                };
                for value in values {
                    let Some(value) = value.as_str() else {
                        root_source_inputs = None;
                        continue;
                    };
                    if key == "IgnoredGoFiles"
                        && std::fs::read_to_string(module_dir.join_component(value).as_std_path())
                            .map_or(true, |source| source.contains("//go:embed"))
                    {
                        // Task-level build tags can activate embeds that go list
                        // did not resolve. Do not guess their potential matches.
                        root_source_inputs = None;
                    }
                    let value = value.strip_prefix("all:").unwrap_or(value);
                    if key.ends_with("EmbedPatterns")
                        && !value.contains('/')
                        && value.contains(['*', '?', '[', '\\'])
                    {
                        root_source_inputs = None;
                    } else if let Some(inputs) = &mut root_source_inputs {
                        inputs.insert(value.to_string());
                    }
                }
            }
        }
        if package.name == "main" {
            runnable.push(if relative.is_empty() {
                ".".to_string()
            } else {
                format!("./{relative}")
            });
        }
    }
    if !saw_root_package
        && std::fs::read_dir(module_dir.as_std_path()).map_or(true, |mut entries| {
            entries.any(|entry| {
                entry.map_or(true, |entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "go")
                })
            })
        })
    {
        // Go omits packages whose files are all excluded by build constraints.
        // Task-level tags may activate their embeds; absence is not proof of
        // an empty source set. Directory read errors must also fail closed.
        root_source_inputs = None;
    }
    Ok((
        if runnable.len() == 1 {
            runnable.pop()
        } else {
            None
        },
        root_source_inputs,
    ))
}

/// Import paths used by a module's packages, including internal and external
/// test packages. `None` means Go could not produce a complete import list, so
/// callers must fall back to a conservative dependency closure.
pub(super) fn module_imports(
    module_dir: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Option<ModuleImports> {
    const COMMAND: &str = "go list -e -mod=readonly -deps -test \
                           -json=ImportPath,Name,Module,DepOnly,ForTest,Imports,TestImports,\
                           XTestImports,Error ./...";

    let output = run_go(
        module_dir,
        &[
            "list",
            "-e",
            "-mod=readonly",
            "-deps",
            "-test",
            "-json=ImportPath,Name,Module,DepOnly,ForTest,Imports,TestImports,XTestImports,Error",
            "./...",
        ],
        COMMAND,
        probe_env,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_module_imports(&output.stdout)
}

pub(super) fn parse_module_imports(stdout: &[u8]) -> Option<ModuleImports> {
    let packages = serde_json::Deserializer::from_slice(stdout).into_iter::<GoListImports>();
    let mut production = HashSet::new();
    let mut tests = HashSet::new();
    let mut providers = HashMap::new();
    let mut incomplete = false;
    for package in packages {
        let package = package.ok()?;
        // `go list -deps` emits an error-bearing placeholder for a dependency
        // that has not been generated yet. Keep imports from healthy packages
        // and mark the module incomplete for the conservative fallback.
        if package.error.is_some() {
            incomplete = true;
            continue;
        }
        let synthetic_test = package.for_test.is_some() || package.import_path.contains(" [");
        if synthetic_test {
            continue;
        }
        let synthetic_test_binary =
            package.name == "main" && package.import_path.ends_with(".test") && {
                let suffix = format!(" [{}]", package.import_path);
                package
                    .imports
                    .iter()
                    .any(|import| import.ends_with(&suffix))
            };
        if synthetic_test_binary {
            continue;
        }
        if let (Some(module), false) = (&package.module, package.import_path.is_empty()) {
            providers.insert(package.import_path, module.path.clone());
        }
        if !package.dep_only {
            production.extend(package.imports);
            tests.extend(package.test_imports);
            tests.extend(package.x_test_imports);
        }
    }
    Some(ModuleImports {
        production,
        tests,
        providers,
        incomplete,
    })
}

pub(super) fn tracked_source_files(
    repo_root: &AbsoluteSystemPath,
) -> Option<HashSet<AbsoluteSystemPathBuf>> {
    let output = Command::new("git")
        .args(["ls-files", "--cached", "-z", "--"])
        .current_dir(repo_root.as_std_path())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let paths = String::from_utf8(output.stdout).ok()?;
    Some(
        paths
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(|path| AbsoluteSystemPathBuf::from_unknown(repo_root, path))
            .collect(),
    )
}

pub(super) fn join_relative_path(
    base: &AbsoluteSystemPath,
    relative: &str,
) -> Result<AbsoluteSystemPathBuf, Error> {
    Ok(AbsoluteSystemPathBuf::from_unknown(base, relative))
}

pub(super) fn path_is_within_repository(
    repo_root: &AbsoluteSystemPath,
    path: &AbsoluteSystemPath,
) -> Result<bool, Error> {
    if !repo_root.contains(path) {
        return Ok(false);
    }
    if !path.exists() {
        return Ok(true);
    }
    let real_root = repo_root
        .to_realpath()
        .map_err(|source| Error::ModulePath {
            path: repo_root.to_string(),
            source,
        })?;
    let real_path = path.to_realpath().map_err(|source| Error::ModulePath {
        path: path.to_string(),
        source,
    })?;
    Ok(real_root.contains(&real_path))
}

pub(super) fn required_module_path<'a>(
    module: &'a GoModEditJson,
    manifest_path: &AbsoluteSystemPath,
) -> Result<&'a str, Error> {
    module
        .module
        .as_ref()
        .map(|module| module.path.as_str())
        .filter(|path| !path.is_empty())
        .ok_or_else(|| Error::MissingModulePath {
            path: manifest_path.to_string(),
        })
}

/// Reject any `go.work` that Go would pick over the root workspace for a
/// member.
///
/// Go uses the first `go.work` it finds walking up from the working directory,
/// so a secondary workspace only matters between the repository root and a
/// member, or inside a member's own module. A `go.work` anywhere else, such as
/// in a git worktree checked out under the repository, is never read for this
/// workspace.
pub(super) fn validate_single_workspace(
    repo_root: &AbsoluteSystemPath,
    member_dirs: &[AbsoluteSystemPathBuf],
) -> Result<(), Error> {
    let mut secondary = Vec::new();
    for member_dir in member_dirs {
        secondary.extend(
            member_dir
                .ancestors()
                .skip(1)
                .take_while(|dir| *dir != repo_root && repo_root.contains(dir))
                .map(|dir| dir.join_component(GO_WORK))
                .filter(|path| path.exists()),
        );
        secondary.extend(
            workspaces_under(member_dir)?
                .into_iter()
                .filter(|path| !is_in_nested_module(member_dir, path)),
        );
    }
    let root_workspace = repo_root.join_component(GO_WORK);
    secondary.retain(|path| path != &root_workspace);
    secondary.sort();
    if let Some(path) = secondary.into_iter().next() {
        return Err(Error::SecondaryWorkspace {
            path: path.to_string(),
        });
    }
    Ok(())
}

/// A `go.work` below another `go.mod` belongs to that nested module, which Go
/// excludes from the member's packages.
pub(super) fn is_in_nested_module(
    member_dir: &AbsoluteSystemPath,
    work_path: &AbsoluteSystemPath,
) -> bool {
    work_path
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != member_dir)
        .any(|dir| dir.join_component(GO_MOD).exists())
}

pub(super) fn workspaces_under(
    dir: &AbsoluteSystemPath,
) -> Result<Vec<AbsoluteSystemPathBuf>, Error> {
    let includes = ["**/go.work"]
        .into_iter()
        .map(str::parse)
        .collect::<Result<Vec<globwalk::ValidatedGlob>, _>>()
        .map_err(Error::WorkspaceGlob)?;
    let excludes = [
        "**/.git/**",
        "**/.turbo/**",
        "**/node_modules/**",
        "**/vendor/**",
    ]
    .into_iter()
    .map(str::parse)
    .collect::<Result<Vec<globwalk::ValidatedGlob>, _>>()
    .map_err(Error::WorkspaceGlob)?;
    Ok(
        globwalk::globwalk(dir, &includes, &excludes, globwalk::WalkType::Files)
            .map_err(Error::WorkspaceScan)?
            .into_iter()
            .collect(),
    )
}

pub(super) fn resolve_member_dir(
    repo_root: &AbsoluteSystemPath,
    disk_path: &str,
) -> Result<AbsoluteSystemPathBuf, Error> {
    let member = join_relative_path(repo_root, disk_path)?;
    if !path_is_within_repository(repo_root, &member)? {
        return Err(Error::MemberOutsideRepository {
            path: member.to_string(),
        });
    }
    Ok(member)
}

pub(super) fn module_path_without_version(dep: &str) -> &str {
    dep.split('@').next().unwrap_or(dep)
}

pub(super) fn local_replacement_target(
    repo_root: &AbsoluteSystemPath,
    module_dir: &AbsoluteSystemPath,
    module_path: &str,
    modules: &[GoModule],
    probe_env: &ProbeEnv,
) -> Result<Option<(String, String)>, Error> {
    if !module_path.starts_with('.') && !Path::new(module_path).is_absolute() {
        return Ok(None);
    }
    let resolved = join_relative_path(module_dir, module_path)?;
    if !path_is_within_repository(repo_root, &resolved)? {
        return Err(Error::OutsideRepositoryLocalModule {
            module_path: module_path.to_string(),
            manifest_path: resolved.join_component(GO_MOD).to_string(),
        });
    }
    if !resolved.join_component(GO_MOD).exists() {
        return Err(Error::MissingGoMod {
            path: resolved.to_string(),
        });
    }
    let resolved_module = go_mod_edit_json(repo_root, &resolved, probe_env)?;
    let resolved_module_path =
        required_module_path(&resolved_module, &resolved.join_component(GO_MOD))?.to_string();
    let resolved_directory = resolved.to_realpath()?;
    for module in modules {
        let Some(member_directory) = module.manifest_path.parent() else {
            continue;
        };
        if member_directory.to_realpath()? == resolved_directory {
            let directory = AnchoredSystemPathBuf::new(repo_root, member_directory)?
                .to_unix()
                .to_string();
            return Ok(Some((module.module_path.clone(), directory)));
        }
    }
    Err(Error::NonMemberLocalModule {
        module_path: resolved_module_path,
        manifest_path: resolved.join_component(GO_MOD).to_string(),
    })
}

pub(super) fn replacement_path(reference: &GoModModuleRef) -> Result<&str, Error> {
    reference
        .path
        .as_deref()
        .filter(|path| !path.is_empty())
        .ok_or_else(|| Error::MalformedReplacement {
            reason: "replacement module path is missing".to_string(),
        })
}

/// Resolve one import path to the workspace module that provides it. Workspace
/// member paths and local replacement targets both match on a module-path
/// prefix boundary, with the longest prefix winning.
pub(super) fn internal_target_for_import<'a>(
    import: &str,
    module_paths: &'a HashSet<String>,
    replacement_targets: &'a HashMap<String, String>,
    external_paths: &HashSet<String>,
) -> Option<&'a str> {
    let matches_prefix = |candidate: &str| {
        import == candidate
            || import
                .strip_prefix(candidate)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    let mut best: Option<(usize, &'a str, bool)> = None;
    for module_path in module_paths {
        if matches_prefix(module_path)
            && best.is_none_or(|(length, _, _)| module_path.len() > length)
        {
            best = Some((module_path.len(), module_path.as_str(), false));
        }
    }
    for (replacement_path, target) in replacement_targets {
        if matches_prefix(replacement_path)
            && best.is_none_or(|(length, _, _)| replacement_path.len() >= length)
        {
            best = Some((replacement_path.len(), target.as_str(), true));
        }
    }
    if external_paths.iter().any(|external| {
        matches_prefix(external)
            && best.is_none_or(|(length, _, replacement)| {
                external.len() > length || (external.len() == length && !replacement)
            })
    }) {
        return None;
    }
    best.map(|(_, target, _)| target)
}

/// Whether `from` already reaches `to` through task-ordering edges.
fn ordering_reaches(adjacency: &HashMap<String, HashSet<String>>, from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    let mut pending = vec![from];
    let mut seen = HashSet::new();
    while let Some(node) = pending.pop() {
        if !seen.insert(node) {
            continue;
        }
        let Some(dependencies) = adjacency.get(node) else {
            continue;
        };
        for dependency in dependencies {
            if dependency == to {
                return true;
            }
            pending.push(dependency.as_str());
        }
    }
    false
}

pub(super) fn relationships_from_mod_graph(
    graph: &str,
    module_paths: &HashSet<String>,
    replacement_targets: &HashMap<String, String>,
) -> Result<HashMap<String, Vec<Relationship>>, Error> {
    let mut relationships: HashMap<String, Vec<Relationship>> = HashMap::new();
    for line in graph.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (from, to) = line
            .split_once(' ')
            .ok_or_else(|| Error::MalformedModGraphLine {
                line: line.to_string(),
            })?;
        if !module_paths.contains(from) {
            continue;
        }
        let dependency = module_path_without_version(to);
        let internal = module_paths
            .contains(dependency)
            .then_some(dependency)
            .or_else(|| replacement_targets.get(dependency).map(String::as_str));
        if let Some(internal) = internal {
            relationships
                .entry(from.to_string())
                .or_default()
                .push(Relationship::internal(
                    package_name(internal),
                    DependencyKind::Production,
                ));
        }
    }
    Ok(relationships)
}

/// One member's Go command output, gathered outside the validation loop so
/// members can be probed at once.
pub(super) enum ImportsProbe {
    Incomplete,
    Complete(ModuleImports),
}

pub(super) struct MemberProbe {
    pub(super) manifest: Result<GoModEditJson, Error>,
    /// None when the member resolves elsewhere and its sources are never
    /// hashed.
    pub(super) package_inputs: Option<Result<PackageInputs, Error>>,
    pub(super) imports: ImportsProbe,
}

impl MemberProbe {
    pub(super) fn new(
        repo_root: &AbsoluteSystemPath,
        member_dir: &AbsoluteSystemPath,
        probe_env: &ProbeEnv,
    ) -> Self {
        let probeable = !member_resolves_elsewhere(repo_root, member_dir);
        let package_inputs = probeable.then(|| module_package_inputs(member_dir, probe_env));
        let imports = match module_imports(member_dir, probe_env) {
            Some(imports) => ImportsProbe::Complete(imports),
            None => ImportsProbe::Incomplete,
        };
        Self {
            manifest: go_mod_edit_json(repo_root, member_dir, probe_env),
            package_inputs,
            imports,
        }
    }
}

pub(super) fn resolve_workspace_member_dirs(
    repo_root: &AbsoluteSystemPath,
    uses: &[GoWorkUse],
) -> Result<Vec<AbsoluteSystemPathBuf>, Error> {
    if uses.is_empty() {
        return Err(Error::EmptyWorkspace);
    }
    let member_dirs = uses
        .iter()
        .map(|entry| match entry.disk_path.as_deref() {
            Some(disk_path) => resolve_member_dir(repo_root, disk_path),
            None => Err(Error::MalformedModGraphLine {
                line: "go.work Use entry is missing DiskPath".to_string(),
            }),
        })
        .collect::<Result<Vec<_>, _>>()?;
    validate_single_workspace(repo_root, &member_dirs)?;
    Ok(member_dirs)
}

pub(super) struct CollectedWorkspaceModules {
    pub(super) modules: Vec<GoModule>,
    pub(super) module_import_sets: Vec<ImportsProbe>,
    pub(super) package_directories: HashMap<String, String>,
    pub(super) member_paths: HashSet<String>,
}

pub(super) fn collect_discovered_modules(
    repo_root: &AbsoluteSystemPath,
    uses: Vec<GoWorkUse>,
    member_dirs: Vec<AbsoluteSystemPathBuf>,
    root_module_path: Option<&str>,
    probes: Vec<MemberProbe>,
    tracked_sources: Option<&HashSet<AbsoluteSystemPathBuf>>,
) -> Result<CollectedWorkspaceModules, Error> {
    let mut modules = Vec::new();
    let mut module_import_sets = Vec::new();
    let mut identities: HashMap<String, String> = HashMap::new();
    let mut package_directories = HashMap::new();
    let mut member_paths = HashSet::new();

    for ((entry, member_dir), probe) in uses.into_iter().zip(member_dirs).zip(probes) {
        if !member_dir.join_component(GO_MOD).exists() {
            return Err(Error::MissingGoMod {
                path: member_dir.to_string(),
            });
        }
        if member_dir.join_component("vendor").exists() {
            return Err(Error::VendoredModule {
                path: member_dir.join_component("vendor").to_string(),
            });
        }

        let MemberProbe {
            manifest,
            package_inputs,
            imports,
        } = probe;
        let module_json = manifest?;
        let module_path = match entry.module_path.filter(|path| !path.is_empty()) {
            Some(path) => path,
            None => {
                required_module_path(&module_json, &member_dir.join_component(GO_MOD))?.to_string()
            }
        };
        if package_name(&module_path) == GO_WORKSPACE_NAME {
            return Err(Error::WorkspaceNameCollision {
                name: GO_WORKSPACE_NAME.to_string(),
            });
        }
        if let Some(root_path) = root_module_path
            && root_path == module_path
        {
            return Err(Error::RootDefinitionCollision {
                path: member_dir.to_string(),
                module_path,
            });
        }
        if let Some(other_manifest) = identities.get(&module_path) {
            return Err(Error::DuplicateModuleIdentity {
                module_path,
                other_manifest: other_manifest.clone(),
            });
        }
        identities.insert(
            module_path.clone(),
            member_dir.join_component(GO_MOD).to_string(),
        );
        package_directories.insert(
            package_name(&module_path).to_string(),
            AnchoredSystemPathBuf::new(repo_root, &member_dir)?
                .to_unix()
                .to_string(),
        );
        member_paths.insert(module_path.clone());

        let (runnable_target, root_source_inputs) = match package_inputs {
            Some(package_inputs) => package_inputs?,
            None => (None, None),
        };
        let mut module = GoModule {
            module_path,
            manifest_path: member_dir.join_component(GO_MOD),
            relationships: Vec::new(),
            runnable_target,
            root_source_inputs,
        };
        if let Some(tracked) = tracked_sources {
            if let Some(name) = runnable_output_name(&module)
                && let Some(inputs) = &mut module.root_source_inputs
            {
                for name in [name.clone(), format!("{name}.exe")] {
                    if tracked.contains(&member_dir.join_component(&name)) {
                        inputs.insert(name);
                    }
                }
            }
        } else {
            module.root_source_inputs = None;
        }
        modules.push(module);
        module_import_sets.push(imports);
    }

    Ok(CollectedWorkspaceModules {
        modules,
        module_import_sets,
        package_directories,
        member_paths,
    })
}

pub(super) fn assign_module_relationships(
    modules: &mut [GoModule],
    graph: &str,
    member_paths: &HashSet<String>,
    replacement_targets: &HashMap<String, String>,
    external_paths: &HashSet<String>,
    module_import_sets: &mut [ImportsProbe],
) -> Result<(), Error> {
    let mut relationship_map =
        relationships_from_mod_graph(graph, member_paths, replacement_targets)?;
    for module in modules.iter_mut() {
        module.relationships = relationship_map
            .remove(&module.module_path)
            .unwrap_or_default();
    }
    let mut ordering_adjacency: HashMap<String, HashSet<String>> = HashMap::new();
    for module in modules.iter() {
        let source = module.package_name();
        for relationship in &module.relationships {
            if relationship.orders_tasks()
                && let RelationshipTarget::Internal(target) = relationship.target()
            {
                ordering_adjacency
                    .entry(source.to_string())
                    .or_default()
                    .insert(target.clone());
            }
        }
    }
    let mut module_order = (0..modules.len()).collect::<Vec<_>>();
    module_order.sort_by(|&left, &right| {
        modules[left]
            .package_name()
            .cmp(modules[right].package_name())
    });
    for index in module_order {
        let module = &mut modules[index];
        let imports = std::mem::replace(&mut module_import_sets[index], ImportsProbe::Incomplete);
        let source = module.package_name().to_string();
        let mut relationships = std::mem::take(&mut module.relationships);
        let mut seen = relationships
            .iter()
            .filter_map(|relationship| match relationship.target() {
                RelationshipTarget::Internal(target) => Some(target.clone()),
                RelationshipTarget::UnresolvedExternal { .. } => None,
            })
            .collect::<HashSet<_>>();
        match imports {
            ImportsProbe::Complete(imports) => {
                let ModuleImports {
                    production,
                    tests,
                    providers,
                    incomplete,
                } = imports;
                let resolve_import = |import: &str| -> Option<String> {
                    if let Some(provider) = providers.get(import) {
                        if let Some(target) = replacement_targets.get(provider) {
                            return Some(target.clone());
                        }
                        if member_paths.contains(provider) {
                            return Some(provider.clone());
                        }
                        return None;
                    }
                    internal_target_for_import(
                        import,
                        member_paths,
                        replacement_targets,
                        external_paths,
                    )
                    .map(str::to_owned)
                };
                for import in production {
                    let Some(target) = resolve_import(&import) else {
                        continue;
                    };
                    if target == module.module_path {
                        continue;
                    }
                    let name = package_name(&target).to_string();
                    if !seen.insert(name.clone()) {
                        continue;
                    }
                    if ordering_reaches(&ordering_adjacency, &name, &source) {
                        relationships.push(Relationship::internal_input(
                            name,
                            DependencyKind::Production,
                        ));
                    } else {
                        ordering_adjacency
                            .entry(source.clone())
                            .or_default()
                            .insert(name.clone());
                        relationships
                            .push(Relationship::internal(name, DependencyKind::Production));
                    }
                }
                for import in tests {
                    let Some(target) = resolve_import(&import) else {
                        continue;
                    };
                    if target == module.module_path {
                        continue;
                    }
                    let name = package_name(&target).to_string();
                    if seen.insert(name.clone()) {
                        relationships.push(Relationship::internal_input(
                            name,
                            DependencyKind::Development,
                        ));
                    }
                }
                if incomplete {
                    if member_paths.len() > 64 {
                        let name = GO_WORKSPACE_NAME.to_string();
                        if seen.insert(name.clone()) {
                            relationships.push(Relationship::internal_input(
                                name,
                                DependencyKind::Production,
                            ));
                        }
                    } else {
                        for other in member_paths {
                            if other == &module.module_path {
                                continue;
                            }
                            let name = package_name(other).to_string();
                            if seen.insert(name.clone()) {
                                relationships.push(Relationship::internal_input(
                                    name,
                                    DependencyKind::Production,
                                ));
                            }
                        }
                    }
                }
            }
            ImportsProbe::Incomplete => {
                if member_paths.len() > 64 {
                    let name = GO_WORKSPACE_NAME.to_string();
                    if seen.insert(name.clone()) {
                        relationships.push(Relationship::internal_input(
                            name,
                            DependencyKind::Production,
                        ));
                    }
                } else {
                    for other in member_paths {
                        if other == &module.module_path {
                            continue;
                        }
                        let name = package_name(other).to_string();
                        if seen.insert(name.clone()) {
                            relationships.push(Relationship::internal_input(
                                name,
                                DependencyKind::Production,
                            ));
                        }
                    }
                }
            }
        }
        relationships.sort_by(|left, right| left.declaration_name().cmp(right.declaration_name()));
        module.relationships = relationships;
    }
    Ok(())
}

/// Discover all Go modules listed by the repository-root `go.work`.
pub fn discover_workspace(repo_root: &AbsoluteSystemPath) -> Result<DiscoveredWorkspace, Error> {
    discover_workspace_with_env(repo_root, &ProbeEnv::default())
}

pub(super) fn discover_workspace_with_env(
    repo_root: &AbsoluteSystemPath,
    probe_env: &ProbeEnv,
) -> Result<DiscoveredWorkspace, Error> {
    let work_path = repo_root.join_component(GO_WORK);
    if !work_path.exists() {
        return Ok(DiscoveredWorkspace::default());
    }

    let work = go_work_json(repo_root, probe_env)?;
    let uses = work.use_.clone().ok_or(Error::EmptyWorkspace)?;
    let member_dirs = resolve_workspace_member_dirs(repo_root, &uses)?;

    let root_module_path = if repo_root.join_component(GO_MOD).exists() {
        let root_module = go_mod_edit_json(repo_root, repo_root, probe_env)?;
        Some(required_module_path(&root_module, &repo_root.join_component(GO_MOD))?.to_string())
    } else {
        None
    };

    let probes = {
        use rayon::prelude::*;

        member_dirs
            .par_iter()
            .map(|member_dir| MemberProbe::new(repo_root, member_dir, probe_env))
            .collect::<Vec<_>>()
    };

    let tracked_sources = tracked_source_files(repo_root);
    let CollectedWorkspaceModules {
        mut modules,
        mut module_import_sets,
        package_directories,
        member_paths,
    } = collect_discovered_modules(
        repo_root,
        uses,
        member_dirs,
        root_module_path.as_deref(),
        probes,
        tracked_sources.as_ref(),
    )?;

    // Go owns workspace precedence, version-specific replacements, and MVS.
    // Inactive or overridden member directives must not affect this graph.
    let listed = go_list_modules(repo_root, probe_env)?;
    let external_paths: HashSet<String> = listed
        .iter()
        .filter(|module| !member_paths.contains(&module.path))
        .map(|module| module.path.clone())
        .collect();
    let mut replacement_targets = HashMap::new();
    for selected in &listed {
        let Some(replacement) = &selected.replace else {
            continue;
        };
        if !replacement.version.is_empty() {
            continue;
        }
        let directory =
            replacement
                .directory
                .as_deref()
                .ok_or_else(|| Error::MalformedReplacement {
                    reason: format!(
                        "Go did not resolve the local replacement directory for {}",
                        selected.path
                    ),
                })?;
        if let Some((target, _)) =
            local_replacement_target(repo_root, repo_root, directory, &modules, probe_env)?
        {
            replacement_targets.insert(selected.path.clone(), target);
        }
    }
    let mut prune_replacements = Vec::new();
    for replacement in work.replace.unwrap_or_default() {
        let old_path = replacement_path(&replacement.old)?.to_string();
        let new_path = replacement_path(&replacement.new)?;
        let local = if replacement
            .new
            .version
            .as_deref()
            .unwrap_or_default()
            .is_empty()
        {
            local_replacement_target(repo_root, repo_root, new_path, &modules, probe_env)?
        } else {
            None
        };
        let (new_path, local_target) = match local {
            Some((target, directory)) => (
                format!("./{directory}"),
                Some(package_name(&target).to_string()),
            ),
            None => (new_path.to_string(), None),
        };
        prune_replacements.push(GoPruneReplacement {
            old_path,
            old_version: replacement
                .old
                .version
                .filter(|version| !version.is_empty()),
            new_path,
            new_version: replacement
                .new
                .version
                .filter(|version| !version.is_empty()),
            local_target,
        });
    }
    prune_replacements.sort_by(|left, right| {
        (
            &left.old_path,
            &left.old_version,
            &left.new_path,
            &left.new_version,
        )
            .cmp(&(
                &right.old_path,
                &right.old_version,
                &right.new_path,
                &right.new_version,
            ))
    });

    let graph = go_mod_graph(repo_root, probe_env)?;
    assign_module_relationships(
        &mut modules,
        &graph,
        &member_paths,
        &replacement_targets,
        &external_paths,
        &mut module_import_sets,
    )?;

    let relationships = modules
        .iter()
        .map(|module| {
            let dependencies = module
                .relationships
                .iter()
                .filter_map(|relationship| match relationship.target() {
                    RelationshipTarget::Internal(target) => Some(target.clone()),
                    RelationshipTarget::UnresolvedExternal { .. } => None,
                })
                .collect();
            (module.package_name().to_string(), dependencies)
        })
        .collect();
    let prune = GoPruneKnowledge {
        domain: PRUNE_DOMAIN.clone(),
        go: work.go,
        toolchain: work.toolchain,
        package_directories,
        relationships,
        replacements: prune_replacements,
    };

    Ok(DiscoveredWorkspace {
        modules,
        graph,
        listed,
        prune: Some(prune),
    })
}
