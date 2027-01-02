use std::{
    collections::{BTreeMap, HashMap, HashSet},
    str::FromStr,
};

use either::Either;
use globwalk::{ValidatedGlob, WalkType};
use itertools::Itertools;
use thiserror::Error;
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, RelativeUnixPathBuf};
use turborepo_env::{DetailedMap, EnvironmentVariableMap, get_global_hashable_env_vars};
use turborepo_hash::{GlobalHashable, TurboHash};
use turborepo_repository::{
    change_mapper::ROOT_GITATTRIBUTES,
    package_graph::PackageTaskContext,
    package_manager::{self, JsPackageManager},
    repo_files::RepoFiles,
    toolchain::RootDependencyInputs,
};
use turborepo_scm::SCM;
use turborepo_types::EnvMode;

pub const GLOBAL_CACHE_KEY: &str = "I can’t see ya, but I know you’re here";

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Env(#[from] turborepo_env::Error),
    #[error(transparent)]
    Globwalk(#[from] globwalk::WalkError),
    #[error("Invalid glob for globwalking: {0}")]
    Glob(#[from] globwalk::GlobError),
    #[error(transparent)]
    Scm(#[from] turborepo_scm::Error),
    #[error(transparent)]
    PackageManager(#[from] turborepo_repository::package_manager::Error),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
}

/// What the run's configuration declares about the global hash.
#[derive(Debug, Clone, Copy)]
pub struct GlobalConfig<'a> {
    /// Root `engines`. Hashed, so a changed engine requirement invalidates
    /// every cache entry.
    pub root_engines: &'a BTreeMap<String, String>,
    /// `globalEnv` as declared in the root config.
    pub env: &'a [String],
    /// `globalPassThroughEnv` as declared in the root config.
    pub pass_through_env: Option<&'a [String]>,
    pub env_mode: EnvMode,
    pub framework_inference: bool,
    /// Whether `futureFlags.globalConfiguration` is enabled. Included in the
    /// hash so that toggling the flag deterministically invalidates caches.
    pub global_configuration: bool,
}

/// Every input of the global hash.
///
/// Collected once per run by [`GlobalInputs::collect`], then hashed for the
/// run's cache key, used to build the environment tasks inherit, and reported
/// in the run summary. All three read this one value, so they cannot disagree
/// about which inputs a run hashed.
#[derive(Debug)]
pub struct GlobalInputs {
    pub global_cache_key: String,
    pub global_file_hash_map: HashMap<RelativeUnixPathBuf, String>,
    /// Absent in single package mode.
    pub root_external_dependencies_hash: Option<String>,
    pub root_internal_dependencies_hash: Option<String>,
    /// Absent when the root declares no `engines`.
    pub engines: Option<BTreeMap<String, String>>,
    /// `globalEnv` as declared.
    pub env: Vec<String>,
    /// The variables `globalEnv` matched in the run's environment.
    pub resolved_env_vars: DetailedMap,
    /// `globalPassThroughEnv`, or `None` in loose mode where pass-throughs are
    /// not part of the hash.
    pub pass_through_env: Option<Vec<String>>,
    pub env_mode: EnvMode,
    pub framework_inference: bool,
    pub global_configuration: bool,
}

/// Intermediate result from `collect_global_file_hash_inputs`. Contains the
/// expensive-to-compute parts of the global hash that are independent of the
/// root external/internal dependency hashes. This allows callers to run this
/// work concurrently with external/internal deps hash computation.
pub struct GlobalFileHashInputs {
    pub global_file_hash_map: HashMap<RelativeUnixPathBuf, String>,
    pub global_hashable_env_vars: DetailedMap,
}

#[expect(clippy::too_many_arguments)]
#[expect(
    clippy::result_large_err,
    reason = "retain structured global-hash errors"
)]
pub fn collect_global_file_hash_inputs(
    root_path: &AbsoluteSystemPath,
    package_manager: Option<&JsPackageManager>,
    resolution_file_fallback: &[AbsoluteSystemPathBuf],
    global_file_dependencies: &[String],
    env_at_execution_start: &EnvironmentVariableMap,
    global_env: &[String],
    hasher: &SCM,
    repo_files: &RepoFiles,
) -> Result<GlobalFileHashInputs, Error> {
    let global_hashable_env_vars =
        get_global_hashable_env_vars(env_at_execution_start, global_env)?;

    debug!(
        "global hash env vars {:?}",
        global_hashable_env_vars.all.names()
    );

    let mut discovered_global_deps = collect_global_deps(
        package_manager,
        root_path,
        global_file_dependencies,
        repo_files,
    )?;

    let gitattributes_path = root_path.join_component(ROOT_GITATTRIBUTES);
    if gitattributes_path.exists() {
        discovered_global_deps.insert(gitattributes_path);
    }

    let discovered_global_deps_paths = discovered_global_deps
        .iter()
        .map(|p| root_path.anchor(p).map_err(Error::from))
        .collect::<Result<Vec<_>, _>>()?;
    let resolution_file_fallback_paths = resolution_file_fallback
        .iter()
        .map(|p| root_path.anchor(p).map_err(Error::from))
        .collect::<Result<Vec<_>, _>>()?;

    let mut global_file_hash_map = hasher
        .hash_discovered_files(root_path, discovered_global_deps_paths.iter())?
        .into_iter()
        .map(|(k, v)| (k, String::from(v)))
        .collect::<HashMap<_, _>>();
    global_file_hash_map.extend(
        hasher
            .hash_files(root_path, resolution_file_fallback_paths.iter())?
            .into_iter()
            .map(|(k, v)| (k, String::from(v))),
    );

    Ok(GlobalFileHashInputs {
        global_file_hash_map,
        global_hashable_env_vars,
    })
}

#[expect(
    clippy::result_large_err,
    reason = "retain structured global-hash errors"
)]
fn collect_global_deps(
    package_manager: Option<&JsPackageManager>,
    root_path: &AbsoluteSystemPath,
    global_file_dependencies: &[String],
    repo_files: &RepoFiles,
) -> Result<HashSet<AbsoluteSystemPathBuf>, Error> {
    if global_file_dependencies.is_empty() {
        return Ok(HashSet::new());
    }
    let workspace_exclusions = match package_manager {
        Some(package_manager) => match package_manager.get_workspace_globs(root_path, repo_files) {
            Ok(globs) => globs.raw_exclusions,
            Err(package_manager::Error::Workspace(_)) => {
                package_manager.get_default_exclusions().collect()
            }
            Err(err) => {
                debug!("no workspace globs found");
                return Err(err.into());
            }
        },
        None => Vec::new(),
    };
    let (raw_inclusions, raw_exclusions): (Vec<_>, Vec<_>) = global_file_dependencies
        .iter()
        .partition_map(|glob| match glob.strip_prefix('!') {
            None => Either::Left(glob.as_str()),
            Some(exclusion) => Either::Right(exclusion),
        });
    let exclusions = workspace_exclusions
        .iter()
        .map(|s| s.as_str())
        .chain(raw_exclusions.iter().copied())
        .map(ValidatedGlob::from_str)
        .collect::<Result<Vec<_>, _>>()?;

    #[cfg(not(windows))]
    let inclusions = raw_inclusions
        .iter()
        .map(|i| ValidatedGlob::from_str(i))
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(windows)]
    let inclusions: Vec<ValidatedGlob> = global_file_dependencies
        .iter()
        .map(|s| ValidatedGlob::from_str(&s.replace(":", "")))
        .collect::<Result<Vec<_>, _>>()?;

    Ok(globwalk::globwalk(
        root_path,
        &inclusions,
        &exclusions,
        WalkType::Files,
    )?)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlobalHashes {
    inherited: String,
    not_inherited: String,
}

impl GlobalHashes {
    pub fn for_task(&self, context: &PackageTaskContext<'_>) -> &str {
        match context.root_dependency_inputs() {
            RootDependencyInputs::Inherited => &self.inherited,
            RootDependencyInputs::NotInherited => &self.not_inherited,
        }
    }
}

#[cfg(test)]
pub(crate) static TEST_GLOBAL_HASHES: std::sync::LazyLock<GlobalHashes> =
    std::sync::LazyLock::new(|| GlobalHashes {
        inherited: "global-hash".to_string(),
        not_inherited: "global-hash".to_string(),
    });

impl GlobalInputs {
    /// Collects the global inputs once, from what the run resolved.
    pub fn collect(
        file_inputs: GlobalFileHashInputs,
        root_internal_dependencies_hash: Option<String>,
        root_external_dependencies_hash: Option<String>,
        global_cache_key: String,
        config: GlobalConfig<'_>,
    ) -> Self {
        let pass_through_env = match config.env_mode {
            EnvMode::Loose => None,
            EnvMode::Strict => config.pass_through_env.map(|env| env.to_vec()),
        };

        Self {
            global_cache_key,
            global_file_hash_map: file_inputs.global_file_hash_map,
            root_external_dependencies_hash,
            root_internal_dependencies_hash,
            engines: (!config.root_engines.is_empty()).then(|| config.root_engines.clone()),
            env: config.env.to_vec(),
            resolved_env_vars: file_inputs.global_hashable_env_vars,
            pass_through_env,
            env_mode: config.env_mode,
            framework_inference: config.framework_inference,
            global_configuration: config.global_configuration,
        }
    }

    /// The environment tasks inherit from the run's global configuration.
    pub fn task_env(
        &self,
        env_at_execution_start: &EnvironmentVariableMap,
    ) -> Result<EnvironmentVariableMap, turborepo_env::Error> {
        let mut env = env_at_execution_start
            .from_wildcards(self.pass_through_env.as_deref().unwrap_or_default())?;
        env.union(&self.resolved_env_vars.all);
        Ok(env)
    }

    #[tracing::instrument(skip_all)]
    pub fn calculate_global_hashes(&self) -> GlobalHashes {
        GlobalHashes {
            inherited: self.hash_with_root_dependencies(
                self.root_internal_dependencies_hash.as_deref(),
                self.root_external_dependencies_hash.as_deref(),
            ),
            not_inherited: self.hash_with_root_dependencies(None, None),
        }
    }

    fn hash_with_root_dependencies(
        &self,
        root_internal_dependencies_hash: Option<&str>,
        root_external_dependencies_hash: Option<&str>,
    ) -> String {
        let engines = self
            .engines
            .iter()
            .flatten()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();

        let global_hashable = GlobalHashable {
            global_cache_key: &self.global_cache_key,
            global_file_hash_map: &self.global_file_hash_map,
            root_external_dependencies_hash,
            root_internal_dependencies_hash,
            engines,
            env: &self.env,
            resolved_env_vars: self.resolved_env_vars.all.to_hashable(),
            pass_through_env: self.pass_through_env.as_deref().unwrap_or_default(),
            env_mode: self.env_mode,
            framework_inference: self.framework_inference,
            global_configuration: self.global_configuration,
        };

        global_hashable.hash()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use turbopath::{AbsoluteSystemPathBuf, RelativeUnixPathBuf};
    use turborepo_env::{DetailedMap, EnvironmentVariableMap};
    use turborepo_repository::{package_manager::JsPackageManager, repo_files::RepoFiles};
    use turborepo_scm::SCM;
    use turborepo_types::EnvMode;

    use super::{
        GlobalConfig, GlobalFileHashInputs, GlobalInputs, collect_global_deps,
        collect_global_file_hash_inputs,
    };

    #[test]
    fn test_absolute_path() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        root.join_component("package.json")
            .create_with_contents("{}")
            .unwrap();

        let env_var_map = EnvironmentVariableMap::default();
        let fallback = [root.join_component("package.json")];
        #[cfg(windows)]
        let file_deps = ["C:\\some\\path".to_string()];
        #[cfg(not(windows))]
        let file_deps = ["/some/path".to_string()];
        let result = collect_global_file_hash_inputs(
            &root,
            Some(&JsPackageManager::pnpm()),
            &fallback,
            &file_deps,
            &env_var_map,
            &[],
            &SCM::new(&root),
            &RepoFiles::new(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_collect_only_yields_files() {
        let tmp = tempfile::tempdir().unwrap();

        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let src = root.join_component("src");

        root.join_component("package.json")
            .create_with_contents("{}")
            .unwrap();
        root.join_component("empty-folder")
            .create_dir_all()
            .unwrap();

        src.create_dir_all().unwrap();
        src.join_component("index.js")
            .create_with_contents("console.log('hello world');")
            .unwrap();
        src.join_component("index.test.js")
            .create_with_contents("")
            .unwrap();

        let global_file_dependencies = vec!["**".to_string()];
        let results = collect_global_deps(
            Some(&JsPackageManager::berry()),
            &root,
            &global_file_dependencies,
            &RepoFiles::new(),
        )
        .unwrap();

        assert_eq!(results.len(), 3, "{:?}", results);
    }

    fn file_inputs() -> GlobalFileHashInputs {
        GlobalFileHashInputs {
            global_file_hash_map: HashMap::from([(
                RelativeUnixPathBuf::new("turbo.json").unwrap(),
                "file-hash".to_string(),
            )]),
            global_hashable_env_vars: DetailedMap::default(),
        }
    }

    fn root_engines() -> BTreeMap<String, String> {
        BTreeMap::from([("node".to_string(), ">=18".to_string())])
    }

    fn global_inputs(
        env_mode: EnvMode,
        pass_through_env: Option<&[String]>,
        root_engines: &BTreeMap<String, String>,
    ) -> GlobalInputs {
        GlobalInputs::collect(
            file_inputs(),
            None,
            None,
            "cache-key".to_string(),
            GlobalConfig {
                root_engines,
                env: &[],
                pass_through_env,
                env_mode,
                framework_inference: false,
                global_configuration: false,
            },
        )
    }

    #[test]
    fn loose_mode_drops_pass_through_env_from_the_hash_and_the_task_env() {
        assert_eq!(EnvMode::default(), EnvMode::Strict);

        let root_engines = root_engines();
        let pass_through_env = ["SECRET".to_string()];
        let empty_pass_through: [String; 0] = [];
        let loose = global_inputs(EnvMode::Loose, Some(&pass_through_env), &root_engines);
        let loose_empty = global_inputs(EnvMode::Loose, Some(&empty_pass_through), &root_engines);
        let loose_none = global_inputs(EnvMode::Loose, None, &root_engines);
        assert_eq!(loose.pass_through_env, None);

        let env_at_execution_start =
            EnvironmentVariableMap::from(HashMap::from([("SECRET".to_string(), "1".to_string())]));
        assert!(
            !loose
                .task_env(&env_at_execution_start)
                .unwrap()
                .contains_key("SECRET"),
            "loose mode does not pass SECRET through to tasks"
        );
        assert_eq!(
            loose.calculate_global_hashes(),
            loose_none.calculate_global_hashes(),
            "a loose run hashes the same whether or not globalPassThroughEnv is declared"
        );
        assert_eq!(
            loose_empty.calculate_global_hashes(),
            loose_none.calculate_global_hashes(),
            "an empty globalPassThroughEnv hashes the same as omitting it in loose mode"
        );

        let strict = global_inputs(EnvMode::Strict, Some(&pass_through_env), &root_engines);
        let strict_empty = global_inputs(EnvMode::Strict, Some(&empty_pass_through), &root_engines);
        let strict_none = global_inputs(EnvMode::Strict, None, &root_engines);
        assert_eq!(
            strict.pass_through_env.as_deref(),
            Some(&pass_through_env[..])
        );
        assert_eq!(
            strict
                .task_env(&env_at_execution_start)
                .unwrap()
                .get("SECRET"),
            Some(&"1".to_string()),
            "strict mode passes SECRET through to tasks"
        );
        assert_eq!(
            strict_empty.calculate_global_hashes(),
            strict_none.calculate_global_hashes(),
            "an empty globalPassThroughEnv hashes the same as omitting it in strict mode"
        );
        assert_ne!(
            strict.calculate_global_hashes(),
            strict_none.calculate_global_hashes(),
            "a strict run hashes the declared pass-throughs"
        );
    }

    #[test]
    fn root_engines_change_the_global_hash() {
        let declared = global_inputs(EnvMode::Strict, None, &root_engines());
        assert_eq!(declared.engines, Some(root_engines()));

        let unset = global_inputs(EnvMode::Strict, None, &BTreeMap::new());
        assert_eq!(unset.engines, None);
        assert_ne!(
            unset.calculate_global_hashes(),
            declared.calculate_global_hashes(),
            "a root that declares engines hashes differently"
        );
    }
}
