//! TurboJson loading utilities
//!
//! This module provides utilities for reading turbo.json files from disk,
//! including strategies for loading turbo.json in different contexts (single
//! package, workspace, etc.).

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use tracing::debug;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath};
use turborepo_errors::Spanned;
use turborepo_fixed_map::FixedMap;
use turborepo_repository::package_graph::PackageName;
use turborepo_task_id::TaskName;
use turborepo_types::EnvMode;
pub use turborepo_types::{CONFIG_FILE, CONFIG_FILE_JSONC};

use crate::{Error, FutureFlags, Pipeline, RawTaskDefinition, RootConfig, TurboJson};

/// Below this many packages, preloading turbo.json files runs on the calling
/// thread. Fanning a handful of loads out across the rayon pool wakes every
/// worker, and each then allocates in its own memory region, which costs more
/// than the loads themselves.
const PARALLEL_PRELOAD_MIN_PACKAGES: usize = 32;

/// Path to the config file that will be used to store the trace results
/// (relative to repo root)
pub const TASK_ACCESS_CONFIG_PATH: [&str; 2] = [".turbo", "traced-config.json"];

/// Errors specific to TurboJson loading operations.
///
/// These errors are returned by `TurboJsonLoader` and wrap the underlying
/// `turborepo_turbo_json::Error` type plus loader-specific errors.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum LoaderError {
    /// Error from the turbo.json parsing layer
    #[error(transparent)]
    #[diagnostic(transparent)]
    TurboJson(#[from] Error),

    /// Cannot load turbo.json for this package in single package mode
    #[error("Cannot load turbo.json for {0} in single package mode.")]
    InvalidTurboJsonLoad(PackageName),
}

impl LoaderError {
    /// Returns true if this error indicates that no turbo.json file was found.
    pub fn is_no_turbo_json(&self) -> bool {
        matches!(self, LoaderError::TurboJson(Error::NoTurboJSON))
    }
}

/// Trait for types that can update/enrich a TurboJson after loading.
///
/// This allows external code (like MicrofrontendsConfigs in
/// turborepo-microfrontends-config) to modify TurboJson structures without
/// requiring this crate to depend on those types directly.
pub trait TurboJsonUpdater: std::fmt::Debug + Send + Sync {
    /// Update a TurboJson for a given package.
    ///
    /// This method is called after the TurboJson has been loaded from disk.
    /// It can modify the TurboJson to add additional configuration (e.g.,
    /// microfrontend-specific tasks) or return an error.
    ///
    /// # Arguments
    /// * `package_name` - The name of the package being loaded
    /// * `turbo_json` - The result of loading the turbo.json (may be Ok or Err)
    ///
    /// # Returns
    /// The potentially modified TurboJson, or an error
    fn update_turbo_json(
        &self,
        package_name: &PackageName,
        turbo_json: Result<TurboJson, LoaderError>,
    ) -> Result<TurboJson, LoaderError>;
}

/// A helper structure configured with all settings related to reading a
/// `turbo.json` file from disk.
#[derive(Debug, Clone)]
pub struct TurboJsonReader {
    repo_root: AbsoluteSystemPathBuf,
    root_config: Option<RootConfig>,
}

impl TurboJsonReader {
    /// Create a new TurboJsonReader with the given repo root
    pub fn new(repo_root: AbsoluteSystemPathBuf) -> Self {
        Self {
            repo_root,
            root_config: None,
        }
    }

    /// Supply a previously loaded root configuration so root reads reuse the
    /// parsed value and package reads inherit its future flags without
    /// re-reading the root file from disk.
    pub fn with_root_config(mut self, root_config: Option<RootConfig>) -> Self {
        self.root_config = root_config;
        self
    }

    /// Returns the loaded root configuration, if one was supplied.
    pub fn root_config(&self) -> Option<&RootConfig> {
        self.root_config.as_ref()
    }

    /// Returns the effective future flags from the loaded root configuration,
    /// or defaults when none was supplied.
    pub fn future_flags(&self) -> FutureFlags {
        self.root_config
            .as_ref()
            .map(RootConfig::future_flags)
            .unwrap_or_default()
    }

    fn root_config_at(&self, path: &AbsoluteSystemPath) -> Option<&RootConfig> {
        self.root_config.as_ref().filter(|root| &*root.path == path)
    }

    /// Read a turbo.json file from the given path
    ///
    /// # Arguments
    /// * `path` - The path to the turbo.json file
    /// * `is_root` - Whether this is a root turbo.json (affects schema
    ///   validation)
    ///
    /// # Returns
    /// * `Ok(Some(TurboJson))` - Successfully read and parsed the file
    /// * `Ok(None)` - File does not exist
    /// * `Err(Error)` - Error reading or parsing the file
    pub fn read(
        &self,
        path: &AbsoluteSystemPath,
        is_root: bool,
    ) -> Result<Option<TurboJson>, Error> {
        self.read_with_root_check_and_flags(path, || is_root, self.future_flags())
    }

    #[cfg(test)]
    fn read_with_root_check(
        &self,
        path: &AbsoluteSystemPath,
        is_root: impl FnOnce() -> bool,
    ) -> Result<Option<TurboJson>, Error> {
        self.read_with_root_check_and_flags(path, is_root, self.future_flags())
    }

    fn read_with_root_check_and_flags(
        &self,
        path: &AbsoluteSystemPath,
        is_root: impl FnOnce() -> bool,
        inherited_future_flags: FutureFlags,
    ) -> Result<Option<TurboJson>, Error> {
        if let Some(root_config) = self.root_config_at(path) {
            if is_root() {
                return TurboJson::try_from(root_config).map(Some);
            }
            return TurboJson::read_with_root_check(
                &self.repo_root,
                path,
                || false,
                inherited_future_flags,
            );
        }
        TurboJson::read_with_root_check(&self.repo_root, path, is_root, inherited_future_flags)
    }

    /// Get the repo root path
    pub fn repo_root(&self) -> &AbsoluteSystemPath {
        &self.repo_root
    }
}

/// Represents where to look for a turbo.json file
#[derive(Debug, Clone)]
pub enum TurboJsonPath<'a> {
    /// Look for turbo.json/turbo.jsonc in this directory
    Dir(&'a AbsoluteSystemPath),
    /// Only use this specific file path (does not need to be named turbo.json)
    File(&'a AbsoluteSystemPath),
}

/// Load a turbo.json from a path, handling both turbo.json and turbo.jsonc
///
/// This function handles the logic of:
/// - Looking for both turbo.json and turbo.jsonc in a directory
/// - Erroring if both exist
/// - Returning the appropriate one if only one exists
pub fn load_from_path(
    reader: &TurboJsonReader,
    turbo_json_path: TurboJsonPath,
    is_root: bool,
) -> Result<TurboJson, Error> {
    load_from_path_with_root_check(reader, turbo_json_path, || is_root)
}

fn load_from_path_with_root_check(
    reader: &TurboJsonReader,
    turbo_json_path: TurboJsonPath,
    is_root: impl Fn() -> bool,
) -> Result<TurboJson, Error> {
    load_from_path_with_root_check_and_flags(
        reader,
        turbo_json_path,
        is_root,
        reader.future_flags(),
    )
}

fn load_from_path_with_root_check_and_flags(
    reader: &TurboJsonReader,
    turbo_json_path: TurboJsonPath,
    is_root: impl Fn() -> bool,
    inherited_future_flags: FutureFlags,
) -> Result<TurboJson, Error> {
    // Both candidates must use the same schema, with at most one root check.
    let root_check = OnceLock::new();
    let is_root = || *root_check.get_or_init(&is_root);
    let result = match turbo_json_path {
        TurboJsonPath::Dir(turbo_json_dir_path) => {
            let turbo_json_path = turbo_json_dir_path.join_component(CONFIG_FILE);
            let turbo_jsonc_path = turbo_json_dir_path.join_component(CONFIG_FILE_JSONC);

            // Load both turbo.json and turbo.jsonc
            let turbo_json = reader.read_with_root_check_and_flags(
                &turbo_json_path,
                is_root,
                inherited_future_flags,
            );
            let turbo_jsonc = reader.read_with_root_check_and_flags(
                &turbo_jsonc_path,
                is_root,
                inherited_future_flags,
            );

            select_turbo_json(turbo_json_dir_path, turbo_json, turbo_jsonc)
        }
        TurboJsonPath::File(turbo_json_path) => {
            reader.read_with_root_check_and_flags(turbo_json_path, is_root, inherited_future_flags)
        }
    };

    // Handle errors or success
    match result {
        // There was an error, and we don't have any chance of recovering
        Err(e) => Err(e),
        Ok(None) => Err(Error::NoTurboJSON),
        // We're not synthesizing anything and there was no error, we're done
        Ok(Some(turbo)) => Ok(turbo),
    }
}

/// Helper for selecting the correct turbo.json read result when both
/// turbo.json and turbo.jsonc might exist
fn select_turbo_json(
    turbo_json_dir_path: &AbsoluteSystemPath,
    turbo_json: Result<Option<TurboJson>, Error>,
    turbo_jsonc: Result<Option<TurboJson>, Error>,
) -> Result<Option<TurboJson>, Error> {
    tracing::debug!(
        "path: {}, turbo_json: {:?}, turbo_jsonc: {:?}",
        turbo_json_dir_path.as_str(),
        turbo_json.as_ref().map(|v| v.as_ref().map(|_| ())),
        turbo_jsonc.as_ref().map(|v| v.as_ref().map(|_| ()))
    );
    match (turbo_json, turbo_jsonc) {
        // If both paths contain valid turbo.json error
        (Ok(Some(_)), Ok(Some(_))) => Err(Error::MultipleTurboConfigs {
            directory: turbo_json_dir_path.to_string(),
        }),
        // If turbo.json is valid and turbo.jsonc is missing or invalid, use turbo.json
        (Ok(Some(turbo_json)), Ok(None)) | (Ok(Some(turbo_json)), Err(_)) => Ok(Some(turbo_json)),
        // If turbo.jsonc is valid and turbo.json is missing or invalid, use turbo.jsonc
        (Ok(None), Ok(Some(turbo_jsonc))) | (Err(_), Ok(Some(turbo_jsonc))) => {
            Ok(Some(turbo_jsonc))
        }
        // If neither are present, then choose nothing
        (Ok(None), Ok(None)) => Ok(None),
        // If only one has an error return the failure
        (Err(e), Ok(None)) | (Ok(None), Err(e)) => Err(e),
        // If both fail then just return error for `turbo.json`
        (Err(e), Err(_)) => Err(e),
    }
}

/// Internal enum representing where to look for a turbo.json file during
/// loading
enum LoadTurboJsonPath<'a> {
    // Look for a turbo.json in this directory
    Dir(&'a AbsoluteSystemPath),
    // Only use this path as a source for turbo.json
    // Does not need to have filename of turbo.json
    File(&'a AbsoluteSystemPath),
}

/// Structure for loading TurboJson structures.
/// Depending on the strategy used, TurboJson might not correspond to a
/// `turbo.json` file.
#[derive(Debug, Clone)]
pub struct TurboJsonLoader {
    reader: TurboJsonReader,
    // None records a missing file only for workspaces without an updater.
    cache: FixedMap<PackageName, Option<TurboJson>>,
    strategy: Strategy,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
enum Strategy {
    SinglePackage {
        root_turbo_json: AbsoluteSystemPathBuf,
        root_scripts: Vec<String>,
    },
    Workspace {
        // Map of package names to their package specific turbo.json
        packages: HashMap<PackageName, AbsoluteSystemPathBuf>,
        // Scoped to this loader, so watch rebuilds resolve the root again.
        physical_repo_root: OnceLock<Option<AbsoluteSystemPathBuf>>,
        // Effective future flags inherited by package configs, initialized from
        // the supplied RootConfig or populated once the root file is read.
        root_future_flags: OnceLock<FutureFlags>,
        updater: Option<Arc<dyn TurboJsonUpdater>>,
    },
    WorkspaceNoTurboJson {
        // Map of package names to their scripts
        packages: HashMap<PackageName, Vec<String>>,
        updater: Option<Arc<dyn TurboJsonUpdater>>,
    },
    TaskAccess {
        root_turbo_json: AbsoluteSystemPathBuf,
        root_scripts: Vec<String>,
    },
    Noop,
}

impl TurboJsonLoader {
    /// Create a loader that will load turbo.json files throughout the workspace
    pub fn workspace<'a>(
        reader: TurboJsonReader,
        root_turbo_json_path: AbsoluteSystemPathBuf,
        package_directories: impl Iterator<Item = (PackageName, &'a AnchoredSystemPath)>,
    ) -> Self {
        Self::workspace_with_optional_updater(
            reader,
            root_turbo_json_path,
            package_directories,
            None,
        )
    }

    /// Create a loader that will load turbo.json files throughout the workspace
    /// with a custom updater for enriching loaded TurboJsons.
    pub fn workspace_with_updater<'a>(
        reader: TurboJsonReader,
        root_turbo_json_path: AbsoluteSystemPathBuf,
        package_directories: impl Iterator<Item = (PackageName, &'a AnchoredSystemPath)>,
        updater: impl TurboJsonUpdater + 'static,
    ) -> Self {
        Self::workspace_with_optional_updater(
            reader,
            root_turbo_json_path,
            package_directories,
            Some(Arc::new(updater)),
        )
    }

    fn workspace_with_optional_updater<'a>(
        reader: TurboJsonReader,
        root_turbo_json_path: AbsoluteSystemPathBuf,
        package_directories: impl Iterator<Item = (PackageName, &'a AnchoredSystemPath)>,
        updater: Option<Arc<dyn TurboJsonUpdater>>,
    ) -> Self {
        let repo_root = reader.repo_root();
        let packages =
            package_turbo_json_dirs(repo_root, root_turbo_json_path, package_directories);
        let root_future_flags = OnceLock::new();
        if let Some(root_config) = reader.root_config() {
            let _ = root_future_flags.set(root_config.future_flags());
        }
        Self {
            reader,
            cache: FixedMap::new(packages.keys().cloned()),
            strategy: Strategy::Workspace {
                packages,
                physical_repo_root: OnceLock::new(),
                root_future_flags,
                updater,
            },
        }
    }

    /// Create a loader that will construct turbo.json structures based on
    /// workspace `package.json`s.
    pub fn workspace_no_turbo_json<'a>(
        reader: TurboJsonReader,
        package_directories: impl Iterator<Item = (PackageName, &'a AnchoredSystemPath)>,
        package_scripts: HashMap<PackageName, Vec<String>>,
    ) -> Self {
        Self::workspace_no_turbo_json_with_optional_updater(
            reader,
            package_directories,
            package_scripts,
            None,
        )
    }

    /// Create a loader that will construct turbo.json structures based on
    /// workspace `package.json`s, with a custom updater.
    pub fn workspace_no_turbo_json_with_updater<'a>(
        reader: TurboJsonReader,
        package_directories: impl Iterator<Item = (PackageName, &'a AnchoredSystemPath)>,
        package_scripts: HashMap<PackageName, Vec<String>>,
        updater: impl TurboJsonUpdater + 'static,
    ) -> Self {
        Self::workspace_no_turbo_json_with_optional_updater(
            reader,
            package_directories,
            package_scripts,
            Some(Arc::new(updater)),
        )
    }

    fn workspace_no_turbo_json_with_optional_updater<'a>(
        reader: TurboJsonReader,
        package_directories: impl Iterator<Item = (PackageName, &'a AnchoredSystemPath)>,
        package_scripts: HashMap<PackageName, Vec<String>>,
        updater: Option<Arc<dyn TurboJsonUpdater>>,
    ) -> Self {
        let packages = workspace_package_scripts(package_directories, package_scripts);
        Self {
            reader,
            cache: FixedMap::new(packages.keys().cloned()),
            strategy: Strategy::WorkspaceNoTurboJson { packages, updater },
        }
    }

    /// Create a loader that will load a root turbo.json or synthesize one if
    /// the file doesn't exist
    pub fn single_package(
        reader: TurboJsonReader,
        root_turbo_json: AbsoluteSystemPathBuf,
        root_scripts: Vec<String>,
    ) -> Self {
        Self {
            reader,
            cache: FixedMap::new(Some(PackageName::Root).into_iter()),
            strategy: Strategy::SinglePackage {
                root_turbo_json,
                root_scripts,
            },
        }
    }

    /// Create a loader for task access tracing
    pub fn task_access(
        reader: TurboJsonReader,
        root_turbo_json: AbsoluteSystemPathBuf,
        root_scripts: Vec<String>,
    ) -> Self {
        Self {
            reader,
            cache: FixedMap::new(Some(PackageName::Root).into_iter()),
            strategy: Strategy::TaskAccess {
                root_turbo_json,
                root_scripts,
            },
        }
    }

    /// Create a loader that will only return provided turbo.jsons and will
    /// never hit the file system.
    /// Primarily intended for testing
    pub fn noop(turbo_jsons: HashMap<PackageName, TurboJson>) -> Self {
        let cache = FixedMap::from_iter(
            turbo_jsons
                .into_iter()
                .map(|(key, value)| (key, Some(Some(value)))),
        );
        // This never gets read from so we populate it with root
        let repo_root = match AbsoluteSystemPath::new(if cfg!(windows) { "C:\\" } else { "/" }) {
            Ok(path) => path.to_owned(),
            Err(_) => unreachable!("platform root path should be absolute"),
        };
        Self {
            reader: TurboJsonReader::new(repo_root),
            cache,
            strategy: Strategy::Noop,
        }
    }

    /// Load a turbo.json for a given package.
    ///
    /// Successful loads and missing workspace configs without an updater are
    /// cached for this loader's lifetime. Construct a fresh loader after
    /// changes.
    pub fn load(&self, package: &PackageName) -> Result<&TurboJson, LoaderError> {
        if let Ok(Some(turbo_json)) = self.cache.get(package) {
            return turbo_json
                .as_ref()
                .ok_or(LoaderError::TurboJson(Error::NoTurboJSON));
        }
        let turbo_json = self.uncached_load(package)?;
        self.cache
            .insert(package, Some(turbo_json))
            .ok()
            .and_then(Option::as_ref)
            .ok_or(LoaderError::TurboJson(Error::NoTurboJSON))
    }

    /// Pre-warm the cache by loading all package turbo.json files, in parallel
    /// unless there are only a few packages. Errors are silently ignored — the
    /// next sequential `load()` call will report them. This is purely an
    /// optimization to overlap I/O and parsing.
    pub fn preload_all(&self) {
        use rayon::prelude::*;

        let packages: Vec<PackageName> = match &self.strategy {
            Strategy::Workspace { packages, .. } => {
                // Warm root first when no RootConfig was supplied so parallel
                // package loads reuse its parsed future flags without a second
                // root read.
                if self.reader.root_config().is_none() && packages.contains_key(&PackageName::Root)
                {
                    let _ = self.load(&PackageName::Root);
                    packages
                        .keys()
                        .filter(|pkg| *pkg != &PackageName::Root)
                        .cloned()
                        .collect()
                } else {
                    packages.keys().cloned().collect()
                }
            }
            Strategy::WorkspaceNoTurboJson { packages, .. } => packages.keys().cloned().collect(),
            _ => return,
        };

        if packages.len() < PARALLEL_PRELOAD_MIN_PACKAGES {
            for pkg in &packages {
                let _ = self.load(pkg);
            }
        } else {
            packages.par_iter().for_each(|pkg| {
                let _ = self.load(pkg);
            });
        }
    }

    /// Pre-warm the cache by loading the given packages' turbo.json files, in
    /// parallel unless there are only a few packages. Errors are silently
    /// ignored — the next sequential `load()` call will report them. Like
    /// `preload_all`, this is purely an optimization to overlap I/O and
    /// parsing, scoped to the provided packages; anything else loads lazily
    /// on demand.
    pub fn preload_packages(&self, packages: impl IntoIterator<Item = PackageName>) {
        use rayon::prelude::*;

        let packages: Vec<PackageName> = match &self.strategy {
            Strategy::Workspace { .. } | Strategy::WorkspaceNoTurboJson { .. } => {
                packages.into_iter().collect()
            }
            _ => return,
        };

        if packages.len() < PARALLEL_PRELOAD_MIN_PACKAGES {
            for pkg in &packages {
                let _ = self.load(pkg);
            }
        } else {
            packages.par_iter().for_each(|pkg| {
                let _ = self.load(pkg);
            });
        }
    }

    fn uncached_load(&self, package: &PackageName) -> Result<TurboJson, LoaderError> {
        let reader = &self.reader;
        match &self.strategy {
            Strategy::SinglePackage {
                root_scripts,
                root_turbo_json,
            } => {
                if !matches!(package, PackageName::Root) {
                    Err(LoaderError::InvalidTurboJsonLoad(package.clone()))
                } else {
                    load_from_root_scripts(reader, root_turbo_json, root_scripts)
                }
            }
            Strategy::Workspace {
                packages,
                physical_repo_root,
                root_future_flags,
                updater,
            } => {
                let turbo_json_path = packages
                    .get(package)
                    .ok_or(LoaderError::TurboJson(Error::NoTurboJSON))?;
                // Check if this package is at the repo root. This can happen when
                // the workspace definition includes "." as a package. In that case,
                // the package's turbo.json would be the root turbo.json, so we
                // should treat it as root to use the correct schema.
                // We use to_realpath() to resolve symlinks so that a symlinked
                // package pointing to the repo root is also detected correctly.
                // Defer both realpath calls until a config has been read. Missing
                // configs need neither package nor root canonicalization.
                let is_root = || {
                    package == &PackageName::Root
                        || turbo_json_path
                            .to_realpath()
                            .ok()
                            .as_ref()
                            .zip(
                                physical_repo_root
                                    .get_or_init(|| reader.repo_root().to_realpath().ok())
                                    .as_ref(),
                            )
                            .map(|(pkg_real, root_real)| pkg_real == root_real)
                            .unwrap_or(false)
                };
                let turbo_json = if package == &PackageName::Root {
                    let loaded = load_turbo_json_from_file(
                        reader,
                        LoadTurboJsonPath::File(turbo_json_path),
                        is_root,
                        reader.future_flags(),
                    );
                    if let Ok(root_json) = &loaded {
                        let _ = root_future_flags.set(root_json.future_flags);
                    }
                    loaded
                } else {
                    let inherited_flags = *root_future_flags.get_or_init(|| {
                        if let Ok(Some(Some(root))) = self.cache.get(&PackageName::Root) {
                            return root.future_flags;
                        }
                        packages
                            .get(&PackageName::Root)
                            .and_then(|root_path| {
                                RootConfig::read(reader.repo_root(), root_path)
                                    .ok()
                                    .flatten()
                            })
                            .map(|root| root.future_flags())
                            .unwrap_or_default()
                    });
                    load_turbo_json_from_file(
                        reader,
                        LoadTurboJsonPath::Dir(turbo_json_path),
                        is_root,
                        inherited_flags,
                    )
                    .map(|mut config| {
                        // A named scope located at repo_root parses with the root
                        // schema, but still inherits future flags from the
                        // selected root configuration (e.g. --root-turbo-json).
                        config.future_flags = inherited_flags;
                        config
                    })
                };
                if let Some(updater) = updater {
                    // Updaters may synthesize a config from a missing file or fail
                    // independently. Do not cache their errors or bypass retries.
                    updater.update_turbo_json(package, turbo_json)
                } else {
                    if matches!(&turbo_json, Err(err) if err.is_no_turbo_json()) {
                        let _ = self.cache.insert(package, None);
                    }
                    turbo_json
                }
            }
            Strategy::WorkspaceNoTurboJson { packages, updater } => {
                let script_names = packages
                    .get(package)
                    .ok_or(LoaderError::TurboJson(Error::NoTurboJSON))?;
                let turbo_json = if matches!(package, PackageName::Root) {
                    root_turbo_json_from_scripts(script_names)
                } else {
                    workspace_turbo_json_from_scripts(script_names)
                };
                if matches!(package, PackageName::Root) {
                    // The root has no parent configuration; the workspace
                    // updater could make the proxy owner extend itself.
                    turbo_json
                } else if let Some(updater) = updater {
                    updater.update_turbo_json(package, turbo_json)
                } else {
                    turbo_json
                }
            }
            Strategy::TaskAccess {
                root_scripts,
                root_turbo_json,
            } => {
                if !matches!(package, PackageName::Root) {
                    Err(LoaderError::InvalidTurboJsonLoad(package.clone()))
                } else {
                    load_task_access_trace_turbo_json(reader, root_turbo_json, root_scripts)
                }
            }
            Strategy::Noop => Err(LoaderError::TurboJson(Error::NoTurboJSON)),
        }
    }
}

/// Map all packages in the package graph to their dirs that contain a
/// turbo.json
fn package_turbo_json_dirs<'a>(
    repo_root: &AbsoluteSystemPath,
    root_turbo_json_path: AbsoluteSystemPathBuf,
    package_directories: impl Iterator<Item = (PackageName, &'a AnchoredSystemPath)>,
) -> HashMap<PackageName, AbsoluteSystemPathBuf> {
    let mut package_turbo_jsons = HashMap::new();
    package_turbo_jsons.insert(PackageName::Root, root_turbo_json_path);
    package_turbo_jsons.extend(package_directories.filter_map(|(package, directory)| {
        if package == PackageName::Root {
            None
        } else {
            Some((package, repo_root.resolve(directory)))
        }
    }));
    package_turbo_jsons
}

/// Combine authoritative package/scope identities with the temporary
/// package.json script compatibility projection. Scopes without package.json
/// scripts (for example aggregate scopes) remain loadable with an empty task
/// map. Root remains loadable for root configuration synthesis, but callers
/// control whether it participates in engine scope enumeration.
fn workspace_package_scripts<'a>(
    package_directories: impl Iterator<Item = (PackageName, &'a AnchoredSystemPath)>,
    mut package_scripts: HashMap<PackageName, Vec<String>>,
) -> HashMap<PackageName, Vec<String>> {
    let mut packages = HashMap::new();
    packages.insert(
        PackageName::Root,
        package_scripts
            .remove(&PackageName::Root)
            .unwrap_or_default(),
    );
    packages.extend(package_directories.filter_map(|(package, _)| {
        if package == PackageName::Root {
            None
        } else {
            let scripts = package_scripts.remove(&package).unwrap_or_default();
            Some((package, scripts))
        }
    }));
    packages
}

fn load_turbo_json_from_file(
    reader: &TurboJsonReader,
    turbo_json_path: LoadTurboJsonPath,
    is_root: impl Fn() -> bool,
    inherited_future_flags: FutureFlags,
) -> Result<TurboJson, LoaderError> {
    let path = match turbo_json_path {
        LoadTurboJsonPath::Dir(path) => TurboJsonPath::Dir(path),
        LoadTurboJsonPath::File(path) => TurboJsonPath::File(path),
    };
    load_from_path_with_root_check_and_flags(reader, path, is_root, inherited_future_flags)
        .map_err(LoaderError::TurboJson)
}

fn load_from_root_scripts(
    reader: &TurboJsonReader,
    turbo_json_path: &AbsoluteSystemPath,
    root_scripts: &[String],
) -> Result<TurboJson, LoaderError> {
    let mut turbo_json = match reader.read(turbo_json_path, true) {
        Ok(Some(mut turbo_json)) => {
            let mut pipeline = Pipeline::default();
            for (task_name, task_definition) in turbo_json.tasks {
                if task_name.is_package_task() {
                    let (span, text) = task_definition.span_and_text("turbo.json");

                    return Err(LoaderError::TurboJson(
                        Error::PackageTaskInSinglePackageMode {
                            task_id: task_name.to_string(),
                            span,
                            text,
                        },
                    ));
                }

                pipeline.insert(task_name.into_root_task(), task_definition);
            }

            turbo_json.tasks = pipeline;

            turbo_json
        }
        Ok(None) => TurboJson::default(),
        Err(e) => {
            return Err(LoaderError::TurboJson(e));
        }
    };

    for script_name in root_scripts {
        insert_synthesized_root_task(&mut turbo_json, script_name);
    }

    Ok(turbo_json)
}

fn insert_synthesized_root_task(turbo_json: &mut TurboJson, script_name: &str) {
    let task_name = TaskName::from(script_name);
    if !turbo_json.has_task(&task_name) {
        let task_name = task_name.into_root_task();
        // Explicitly set cache to Some(false) in this definition
        // so we can pretend it was set on purpose. That way it
        // won't get clobbered by the merge function.
        turbo_json.tasks.insert(
            task_name,
            Spanned::new(RawTaskDefinition {
                cache: Some(Spanned::new(false)),
                ..RawTaskDefinition::default()
            }),
        );
    }
}

fn root_turbo_json_from_scripts(scripts: &[String]) -> Result<TurboJson, LoaderError> {
    let mut turbo_json = TurboJson::default();
    for script in scripts {
        let task_name = TaskName::from(script.as_str()).into_root_task();
        turbo_json.tasks.insert(
            task_name,
            Spanned::new(RawTaskDefinition {
                cache: Some(Spanned::new(false)),
                env_mode: Some(Spanned::new(EnvMode::Loose)),
                ..Default::default()
            }),
        );
    }
    Ok(turbo_json)
}

fn workspace_turbo_json_from_scripts(scripts: &[String]) -> Result<TurboJson, LoaderError> {
    let mut turbo_json = TurboJson {
        extends: Spanned::new(vec!["//".to_owned()]),
        ..TurboJson::default()
    };
    for script in scripts {
        let task_name = TaskName::from(script.clone());
        turbo_json.tasks.insert(
            task_name,
            Spanned::new(RawTaskDefinition {
                cache: Some(Spanned::new(false)),
                env_mode: Some(Spanned::new(EnvMode::Loose)),
                ..Default::default()
            }),
        );
    }
    Ok(turbo_json)
}

fn load_task_access_trace_turbo_json(
    reader: &TurboJsonReader,
    turbo_json_path: &AbsoluteSystemPath,
    root_scripts: &[String],
) -> Result<TurboJson, LoaderError> {
    let trace_json_path = reader.repo_root().join_components(&TASK_ACCESS_CONFIG_PATH);
    let turbo_from_trace = reader.read(&trace_json_path, true);

    // check the zero config case (turbo trace file, but no turbo.json file)
    if let Ok(Some(turbo_from_trace)) = turbo_from_trace
        && reader.root_config_at(turbo_json_path).is_none()
        && !turbo_json_path.exists()
    {
        debug!("Using turbo.json synthesized from trace file");
        return Ok(turbo_from_trace);
    }
    load_from_root_scripts(reader, turbo_json_path, root_scripts)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use insta::assert_snapshot;
    use tempfile::tempdir;
    use test_case::test_case;
    use turbopath::AnchoredSystemPathBuf;
    use turborepo_repository::package_json::PackageJson;

    use super::*;

    /// Return a package directory anchored to the repository root.
    fn package_directory(repo_root: &AbsoluteSystemPath, pkg_path: &Path) -> AnchoredSystemPathBuf {
        let relative_path = pkg_path
            .strip_prefix(repo_root.as_std_path())
            .unwrap_or(pkg_path);
        AnchoredSystemPathBuf::try_from(relative_path.to_str().unwrap()).unwrap()
    }

    // =========================================================================
    // Basic load_from_path tests
    // =========================================================================

    #[test]
    fn test_load_from_path_with_both_files() {
        let tmp_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned());

        // Create both turbo.json and turbo.jsonc
        let turbo_json_path = repo_root.join_component(CONFIG_FILE);
        let turbo_jsonc_path = repo_root.join_component(CONFIG_FILE_JSONC);

        fs::write(&turbo_json_path, "{}").unwrap();
        fs::write(&turbo_jsonc_path, "{}").unwrap();

        // Should error when both files exist
        let result = load_from_path(&reader, TurboJsonPath::Dir(repo_root), true);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            Error::MultipleTurboConfigs { .. }
        ));
    }

    #[test]
    fn test_load_from_path_with_only_turbo_json() {
        let tmp_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned());

        // Create only turbo.json
        let turbo_json_path = repo_root.join_component(CONFIG_FILE);
        fs::write(&turbo_json_path, "{}").unwrap();

        let result = load_from_path(&reader, TurboJsonPath::Dir(repo_root), true);
        assert!(result.is_ok());
    }

    #[test]
    fn test_load_from_path_with_only_turbo_jsonc() {
        let tmp_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned());

        // Create only turbo.jsonc
        let turbo_jsonc_path = repo_root.join_component(CONFIG_FILE_JSONC);
        fs::write(&turbo_jsonc_path, "{}").unwrap();

        let result = load_from_path(&reader, TurboJsonPath::Dir(repo_root), true);
        assert!(result.is_ok());
    }

    #[test]
    fn test_load_from_path_no_file() {
        let tmp_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned());

        let result = load_from_path(&reader, TurboJsonPath::Dir(repo_root), true);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::NoTurboJSON));
    }

    #[test_case(true; "enabled")]
    #[test_case(false; "disabled")]
    fn test_experimental_setup_is_inherited_from_root(enabled: bool) {
        let tmp_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();
        let root_path = repo_root.join_component(CONFIG_FILE);
        fs::write(
            &root_path,
            format!(r#"{{"futureFlags":{{"experimentalSetup":{enabled}}},"tasks":{{}}}}"#),
        )
        .unwrap();
        let root = RootConfig::read(repo_root, &root_path).unwrap().unwrap();
        assert_eq!(root.future_flags().experimental_setup, enabled);
        let reader = TurboJsonReader::new(repo_root.to_owned()).with_root_config(Some(root));
        let package_dir = repo_root.join_components(&["packages", "web"]);
        package_dir.create_dir_all().unwrap();
        let package_path = package_dir.join_component(CONFIG_FILE);
        fs::write(&package_path, r#"{"extends":["//"],"tasks":{"build":{}}}"#).unwrap();

        let config = reader.read(&package_path, false).unwrap().unwrap();
        assert_eq!(config.future_flags.experimental_setup, enabled);
        assert!(config.tasks.contains_key(&TaskName::from("build")));

        // A package cannot override the root flag, even to the same value.
        for override_value in [true, false] {
            fs::write(
                &package_path,
                format!(
                    r#"{{"extends":["//"],"futureFlags":{{"experimentalSetup":{override_value}}}}}"#
                ),
            )
            .unwrap();
            assert!(matches!(
                reader.read(&package_path, false),
                Err(Error::Parse(_))
            ));
        }
    }

    #[test]
    fn test_loader_error_is_no_turbo_json() {
        let err = LoaderError::TurboJson(Error::NoTurboJSON);
        assert!(err.is_no_turbo_json());

        let err = LoaderError::InvalidTurboJsonLoad(PackageName::from("test"));
        assert!(!err.is_no_turbo_json());
    }

    // =========================================================================
    // TurboJsonLoader tests
    // =========================================================================

    /// Helper to create TurboJson with global_deps set
    fn turbo_json_with_global_deps(deps: Vec<String>) -> TurboJson {
        TurboJson {
            global_deps: deps,
            ..TurboJson::default()
        }
    }

    /// Helper to create TurboJson with global_pass_through_env set
    fn turbo_json_with_pass_through_env(env: Vec<String>) -> TurboJson {
        TurboJson {
            global_pass_through_env: Some(env),
            ..TurboJson::default()
        }
    }

    #[test_case(r"{}", TurboJson::default() ; "empty")]
    #[test_case(
        r#"{ "globalDependencies": ["tsconfig.json", "jest.config.ts"] }"#,
        turbo_json_with_global_deps(vec!["jest.config.ts".to_string(), "tsconfig.json".to_string()])
    ; "global dependencies (sorted)")]
    #[test_case(
        r#"{ "globalPassThroughEnv": ["GITHUB_TOKEN", "AWS_SECRET_KEY"] }"#,
        turbo_json_with_pass_through_env(vec!["AWS_SECRET_KEY".to_string(), "GITHUB_TOKEN".to_string()])
    )]
    #[test_case(r#"{ "//": "A comment"}"#, TurboJson::default() ; "faux comment")]
    #[test_case(r#"{ "//": "A comment", "//": "Another comment" }"#, TurboJson::default() ; "two faux comments")]
    fn test_get_root_turbo_no_synthesizing(
        turbo_json_content: &str,
        expected_turbo_json: TurboJson,
    ) {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_turbo_json = repo_root.join_component("turbo.json");
        fs::write(&root_turbo_json, turbo_json_content).unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace(reader, root_turbo_json, std::iter::empty());

        let mut turbo_json = loader.load(&PackageName::Root).unwrap().clone();

        turbo_json.clear_metadata();
        assert_eq!(turbo_json, expected_turbo_json);
    }

    const ROOT_WITH_BUILD_CACHE: &str = r#"{
            "tasks": {
                "build": {
                    "cache": true
                }
            }
        }"#;

    /// Helper to create TurboJson with tasks set
    fn turbo_json_with_tasks(tasks: Pipeline) -> TurboJson {
        TurboJson {
            tasks,
            ..TurboJson::default()
        }
    }

    #[test_case(
        None,
        PackageJson {
             scripts: [("build".to_string(), Spanned::new("echo build".to_string()))].into_iter().collect(),
             ..PackageJson::default()
        },
        turbo_json_with_tasks(Pipeline([(
            "//#build".into(),
            Spanned::new(RawTaskDefinition {
                cache: Some(Spanned::new(false)),
                ..RawTaskDefinition::default()
            })
          )].into_iter().collect()
        ))
    )]
    #[test_case(
        Some(ROOT_WITH_BUILD_CACHE),
        PackageJson {
             scripts: [("test".to_string(), Spanned::new("echo test".to_string()))].into_iter().collect(),
             ..PackageJson::default()
        },
        turbo_json_with_tasks(Pipeline([(
            "//#build".into(),
            Spanned::new(RawTaskDefinition {
                cache: Some(
                    Spanned::new(true)
                        .with_range(81..85)
                        .with_path("turbo.json".into())
                        .with_text(ROOT_WITH_BUILD_CACHE)
                ),
                ..RawTaskDefinition::default()
            }).with_range(50..103)
        ),
        (
            "//#test".into(),
            Spanned::new(RawTaskDefinition {
                 cache: Some(Spanned::new(false)),
                ..RawTaskDefinition::default()
            })
        )].into_iter().collect()))
    )]
    fn test_get_root_turbo_with_synthesizing(
        turbo_json_content: Option<&str>,
        root_package_json: PackageJson,
        expected_turbo_json: TurboJson,
    ) {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_turbo_json = repo_root.join_component(CONFIG_FILE);

        if let Some(content) = turbo_json_content {
            fs::write(&root_turbo_json, content).unwrap();
        }

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let root_scripts: Vec<_> = root_package_json.scripts.keys().cloned().collect();
        let loader = TurboJsonLoader::single_package(reader, root_turbo_json, root_scripts);
        let mut turbo_json = loader.load(&PackageName::Root).unwrap().clone();
        turbo_json.clear_metadata();
        for task_definition in turbo_json.tasks.values_mut() {
            task_definition.path = None;
            task_definition.text = None;
        }
        assert_eq!(turbo_json, expected_turbo_json);
    }

    #[test]
    fn test_single_package_loading_non_root() {
        let junk_path = AbsoluteSystemPath::new(if cfg!(windows) {
            "C:\\never\\loaded"
        } else {
            "/never/loaded"
        })
        .unwrap();
        let non_root = PackageName::from("some-pkg");
        let reader = TurboJsonReader::new(junk_path.to_owned());
        let single_loader =
            TurboJsonLoader::single_package(reader.clone(), junk_path.to_owned(), Vec::new());
        let task_access_loader =
            TurboJsonLoader::task_access(reader, junk_path.to_owned(), Vec::new());

        for loader in [single_loader, task_access_loader] {
            let result = loader.load(&non_root);
            assert!(result.is_err());
            let err = result.unwrap_err();
            assert!(
                matches!(err, LoaderError::InvalidTurboJsonLoad(_)),
                "expected {err} to be InvalidTurboJsonLoad"
            );
        }
    }

    #[test]
    fn test_single_package_rejects_package_tasks() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_turbo_json = repo_root.join_component(CONFIG_FILE);
        root_turbo_json
            .create_with_contents(r#"{"tasks": {"build": {}, "my-app#build": {}}}"#)
            .unwrap();

        let loader = TurboJsonLoader::single_package(
            TurboJsonReader::new(repo_root.to_owned()),
            root_turbo_json,
            vec!["build".to_string()],
        );
        let err = loader.load(&PackageName::Root).unwrap_err();
        assert!(
            matches!(
                &err,
                LoaderError::TurboJson(Error::PackageTaskInSinglePackageMode { task_id, .. })
                    if task_id == "my-app#build"
            ),
            "expected PackageTaskInSinglePackageMode, got {err:?}"
        );
    }

    #[test]
    fn test_workspace_turbo_json_loading() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_turbo_json = repo_root.join_component("turbo.json");
        root_turbo_json
            .create_with_contents(r#"{"tasks": {}}"#)
            .unwrap();

        let a_turbo_json_dir = repo_root.join_components(&["packages", "a"]);
        a_turbo_json_dir.create_dir_all().unwrap();

        let pkg_a_dir = package_directory(repo_root, a_turbo_json_dir.as_std_path());

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace(
            reader,
            root_turbo_json,
            vec![(PackageName::from("a"), &*pkg_a_dir)].into_iter(),
        );
        let result = loader.load(&PackageName::from("a"));
        assert!(
            result.unwrap_err().is_no_turbo_json(),
            "expected parsing to fail with missing turbo.json"
        );

        let a_turbo_json = a_turbo_json_dir.join_component("turbo.json");
        a_turbo_json
            .create_with_contents(r#"{"extends": ["//"], "tasks": {"build": {}}}"#)
            .unwrap();

        // Missing configs are cached for the run; watch rebuilds use a fresh loader.
        let loader = TurboJsonLoader::workspace(
            TurboJsonReader::new(repo_root.to_owned()),
            repo_root.join_component(CONFIG_FILE),
            [(PackageName::from("a"), &*pkg_a_dir)].into_iter(),
        );
        let turbo_json = loader.load(&PackageName::from("a")).unwrap();
        assert_eq!(turbo_json.tasks.len(), 1);
    }

    #[test]
    fn test_aggregate_config_uses_authoritative_directory() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_turbo_json = repo_root.join_component(CONFIG_FILE);
        root_turbo_json
            .create_with_contents(r#"{"tasks": {}}"#)
            .unwrap();

        // An aggregate's native definition need not be package.json and may
        // live below its execution directory. The loader receives the scope
        // directory directly instead of deriving it from that manifest.
        let aggregate_dir = repo_root.join_component("workspace");
        aggregate_dir.create_dir_all().unwrap();
        aggregate_dir
            .join_component(CONFIG_FILE)
            .create_with_contents(r#"{"extends":["//"],"tasks":{"check":{}}}"#)
            .unwrap();
        let authoritative_dir = AnchoredSystemPathBuf::from_raw("workspace").unwrap();

        let loader = TurboJsonLoader::workspace(
            TurboJsonReader::new(repo_root.to_owned()),
            root_turbo_json,
            std::iter::once((PackageName::from("cargo-workspace"), &*authoritative_dir)),
        );

        let config = loader.load(&PackageName::from("cargo-workspace")).unwrap();
        assert!(config.tasks.contains_key(&TaskName::from("check")));
    }

    #[test]
    fn test_turbo_json_caching() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_turbo_json = repo_root.join_component("turbo.json");
        root_turbo_json
            .create_with_contents(r#"{"tasks": {}}"#)
            .unwrap();

        let a_turbo_json_dir = repo_root.join_components(&["packages", "a"]);
        a_turbo_json_dir.create_dir_all().unwrap();
        let a_turbo_json = a_turbo_json_dir.join_component("turbo.json");

        let pkg_a_dir = package_directory(repo_root, a_turbo_json_dir.as_std_path());

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace(
            reader,
            root_turbo_json,
            vec![(PackageName::from("a"), &*pkg_a_dir)].into_iter(),
        );
        a_turbo_json
            .create_with_contents(r#"{"extends": ["//"], "tasks": {"build": {}}}"#)
            .unwrap();

        let turbo_json = loader.load(&PackageName::from("a")).unwrap();
        assert_eq!(turbo_json.tasks.len(), 1);
        a_turbo_json.remove().unwrap();
        // Should still succeed due to caching
        assert!(loader.load(&PackageName::from("a")).is_ok());
    }

    #[test]
    fn test_no_turbo_json() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();

        let package_scripts = HashMap::from([
            (
                PackageName::Root,
                vec!["build".to_owned(), "lint".to_owned(), "test".to_owned()],
            ),
            (
                PackageName::from("pkg-a"),
                vec!["build".to_owned(), "lint".to_owned(), "special".to_owned()],
            ),
        ]);
        let pkg_a_dir = AnchoredSystemPathBuf::from_raw("packages/pkg-a").unwrap();

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace_no_turbo_json(
            reader,
            vec![(PackageName::from("pkg-a"), &*pkg_a_dir)].into_iter(),
            package_scripts,
        );

        {
            let root_json = loader.load(&PackageName::Root).unwrap();
            for task_name in ["//#build", "//#lint", "//#test"] {
                if let Some(def) = root_json.tasks.get(&TaskName::from(task_name)) {
                    assert_eq!(
                        def.cache.as_ref().map(|cache| *cache.as_inner()),
                        Some(false)
                    );
                } else {
                    panic!("didn't find {task_name}");
                }
            }
        }

        {
            let pkg_a_json = loader.load(&PackageName::from("pkg-a")).unwrap();
            for task_name in ["build", "lint", "special"] {
                if let Some(def) = pkg_a_json.tasks.get(&TaskName::from(task_name)) {
                    assert_eq!(
                        def.cache.as_ref().map(|cache| *cache.as_inner()),
                        Some(false)
                    );
                } else {
                    panic!("didn't find {task_name}");
                }
            }
        }
        // Should get no turbo.json error if package wasn't declared
        let goose_err = loader.load(&PackageName::from("goose")).unwrap_err();
        assert!(goose_err.is_no_turbo_json());
    }

    #[test]
    fn test_no_turbo_json_keeps_aggregate_scope_without_scripts() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let aggregate_dir = AnchoredSystemPathBuf::from_raw("workspace").unwrap();
        let loader = TurboJsonLoader::workspace_no_turbo_json(
            TurboJsonReader::new(repo_root.to_owned()),
            std::iter::once((PackageName::from("cargo-workspace"), &*aggregate_dir)),
            HashMap::new(),
        );

        let aggregate = loader.load(&PackageName::from("cargo-workspace")).unwrap();
        assert!(aggregate.tasks.is_empty());
        assert_eq!(aggregate.extends.as_inner(), &["//"]);

        // Root configuration synthesis remains available independently of
        // whether an authoritative root JavaScript scope was supplied.
        assert!(loader.load(&PackageName::Root).is_ok());
    }

    #[test_case(None, None, 0 ; "both missing")]
    #[test_case(Some("{}"), None, 1 ; "json only")]
    #[test_case(None, Some("{}"), 1 ; "jsonc only")]
    #[test_case(Some("{}"), Some("{}"), 1 ; "both valid")]
    #[test_case(Some("invalid json"), None, 1 ; "json parse error")]
    #[test_case(None, Some("invalid jsonc"), 1 ; "jsonc parse error")]
    #[test_case(Some("invalid json"), Some("invalid jsonc"), 1 ; "both invalid")]
    #[test_case(Some("invalid json"), Some("{}"), 1 ; "valid jsonc wins")]
    #[test_case(Some("{}"), Some("invalid jsonc"), 1 ; "valid json wins")]
    fn test_deferred_root_check_selection(
        json: Option<&str>,
        jsonc: Option<&str>,
        expected_checks: usize,
    ) {
        use std::cell::Cell;

        let tmp_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned());
        for (name, contents) in [(CONFIG_FILE, json), (CONFIG_FILE_JSONC, jsonc)] {
            if let Some(contents) = contents {
                fs::write(repo_root.join_component(name), contents).unwrap();
            }
        }
        let checks = Cell::new(0);
        let result = load_from_path_with_root_check(&reader, TurboJsonPath::Dir(repo_root), || {
            checks.set(checks.get() + 1);
            true
        });
        assert_eq!(checks.get(), expected_checks);
        // Compare against independently read/parsed candidates to retain the
        // exact selection and diagnostic behavior, including invalid siblings.
        // Parse errors capture backtraces, so compare their stable diagnostics
        // rather than the call-site-dependent backtrace frames.
        let expected = select_turbo_json(
            repo_root,
            reader.read(&repo_root.join_component(CONFIG_FILE), true),
            reader.read(&repo_root.join_component(CONFIG_FILE_JSONC), true),
        )
        .and_then(|config| config.ok_or(Error::NoTurboJSON));
        let comparable = |result: Result<TurboJson, Error>| {
            result.map_err(|error| match error {
                Error::Parse(error) => format!("{:?}", error.diagnostics),
                error => format!("{error:?}"),
            })
        };
        assert_eq!(comparable(result), comparable(expected));
    }

    #[test]
    fn test_read_failure_skips_root_check() {
        let tmp_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned());
        let path = repo_root.join_component(CONFIG_FILE);
        assert!(
            reader
                .read_with_root_check(&path, || panic!("missing file must not classify root"))
                .unwrap()
                .is_none()
        );
        path.create_dir_all().unwrap();
        let result =
            reader.read_with_root_check(&path, || panic!("failed read must not classify root"));
        assert!(result.is_err());
        assert_eq!(
            format!("{result:?}"),
            format!("{:?}", reader.read(&path, true))
        );
    }

    #[test]
    fn test_load_from_file_with_both_files_error_message() {
        let tmp_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(tmp_dir.path()).unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned());

        // Create both turbo.json and turbo.jsonc
        let turbo_json_path = repo_root.join_component(CONFIG_FILE);
        let turbo_jsonc_path = repo_root.join_component(CONFIG_FILE_JSONC);

        turbo_json_path.create_with_contents("{}").unwrap();
        turbo_jsonc_path.create_with_contents("{}").unwrap();

        // Test load_turbo_json_from_file with turbo.json path
        let result = load_turbo_json_from_file(
            &reader,
            LoadTurboJsonPath::Dir(repo_root),
            || true,
            FutureFlags::default(),
        );

        // The function should return an error when both files exist
        assert!(result.is_err());
        let mut err = result.unwrap_err();
        // Override tmpdir so we can snapshot the error message
        if let LoaderError::TurboJson(Error::MultipleTurboConfigs { directory }) = &mut err {
            *directory = "some-dir".to_owned()
        }
        assert_snapshot!(err, @r"
        Found both turbo.json and turbo.jsonc in the same directory: some-dir
        Remove either turbo.json or turbo.jsonc so there is only one.
        ");
    }

    #[test]
    fn test_context_aware_parsing() {
        // Test that the reader correctly determines root vs package contexts
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();

        // Create a root turbo.json with root-only fields
        let root_turbo_json = repo_root.join_component("turbo.json");
        root_turbo_json
            .create_with_contents(
                r#"{
            "globalEnv": ["NODE_ENV"],
            "tasks": {"build": {}}
        }"#,
            )
            .unwrap();

        // Create a package turbo.json with extends
        let pkg_dir = repo_root.join_components(&["packages", "foo"]);
        pkg_dir.create_dir_all().unwrap();
        let pkg_turbo_json = pkg_dir.join_component("turbo.json");
        pkg_turbo_json
            .create_with_contents(
                r#"{
            "extends": ["//"],
            "tasks": {"test": {}}
        }"#,
            )
            .unwrap();

        let reader = TurboJsonReader::new(repo_root.to_owned());

        // Reading root turbo.json should work with globalEnv
        let root_result = reader.read(&root_turbo_json, true);
        assert!(root_result.is_ok());
        let root_json = root_result.unwrap().unwrap();
        assert!(!root_json.global_env.is_empty());

        // Reading package turbo.json should work with extends
        let pkg_result = reader.read(&pkg_turbo_json, false);
        assert!(pkg_result.is_ok());
        let pkg_json = pkg_result.unwrap().unwrap();
        assert!(!pkg_json.extends.is_empty());

        // Now test invalid cases
        // Root turbo.json with extends should fail
        root_turbo_json
            .create_with_contents(
                r#"{
            "extends": ["//"],
            "tasks": {"build": {}}
        }"#,
            )
            .unwrap();
        let invalid_root = reader.read(&root_turbo_json, true);
        assert!(invalid_root.is_err());

        // Package turbo.json with globalEnv should fail
        pkg_turbo_json
            .create_with_contents(
                r#"{
            "globalEnv": ["NODE_ENV"],
            "tasks": {"test": {}}
        }"#,
            )
            .unwrap();
        let invalid_pkg = reader.read(&pkg_turbo_json, false);
        assert!(invalid_pkg.is_err());
    }

    #[test]
    fn test_invalid_workspace_turbo_json() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_turbo_json = repo_root.join_component("turbo.json");
        root_turbo_json
            .create_with_contents(r#"{"tasks": {}}"#)
            .unwrap();

        let a_turbo_json_dir = repo_root.join_components(&["packages", "a"]);
        a_turbo_json_dir.create_dir_all().unwrap();
        let a_turbo_json = a_turbo_json_dir.join_component("turbo.json");
        a_turbo_json
            .create_with_contents(r#"{"extends": ["//"], "tasks": {"build": {"lol": true}}}"#)
            .unwrap();

        let pkg_a_dir = package_directory(repo_root, a_turbo_json_dir.as_std_path());

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace(
            reader,
            root_turbo_json,
            vec![(PackageName::from("a"), &*pkg_a_dir)].into_iter(),
        );
        let result = loader.load(&PackageName::from("a"));
        assert!(
            matches!(result.unwrap_err(), LoaderError::TurboJson(_)),
            "expected parsing to fail due to unknown key"
        );
    }

    #[test]
    fn test_package_at_repo_root_uses_root_schema() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();

        // Create a root turbo.json WITHOUT extends (valid for root, invalid for
        // package)
        let root_turbo_json = repo_root.join_component("turbo.json");
        root_turbo_json
            .create_with_contents(
                r#"{
                "tasks": {
                    "build": {},
                    "test": { "cache": false }
                }
            }"#,
            )
            .unwrap();

        // Create a package that lives at the repo root
        // This simulates `pnpm-workspace.yaml` containing "." as a package
        let pkg_my_app_dir = package_directory(repo_root, repo_root.as_std_path());

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace(
            reader,
            root_turbo_json,
            vec![(PackageName::from("my-app"), &*pkg_my_app_dir)].into_iter(),
        );

        let root_result = loader.load(&PackageName::Root);
        assert!(
            root_result.is_ok(),
            "Loading root turbo.json for Root package should succeed: {:?}",
            root_result.err()
        );

        let pkg_result = loader.load(&PackageName::from("my-app"));
        assert!(
            pkg_result.is_ok(),
            "Loading root turbo.json for package at repo root should succeed: {:?}",
            pkg_result.err()
        );

        // Verify both loaded the same config
        let root_json = root_result.unwrap();
        let pkg_json = pkg_result.unwrap();
        assert_eq!(
            root_json.tasks.len(),
            pkg_json.tasks.len(),
            "Both should have the same tasks"
        );
    }

    #[test]
    fn test_package_at_repo_root_allows_root_only_fields() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();

        let root_turbo_json = repo_root.join_component("turbo.json");
        root_turbo_json
            .create_with_contents(
                r#"{
                "globalEnv": ["NODE_ENV", "CI"],
                "tasks": {
                    "build": {}
                }
            }"#,
            )
            .unwrap();

        let pkg_my_app_dir = package_directory(repo_root, repo_root.as_std_path());

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace(
            reader,
            root_turbo_json,
            vec![(PackageName::from("my-app"), &*pkg_my_app_dir)].into_iter(),
        );

        let pkg_result = loader.load(&PackageName::from("my-app"));
        assert!(
            pkg_result.is_ok(),
            "Package at repo root should allow root-only fields like globalEnv: {:?}",
            pkg_result.err()
        );

        // Verify globalEnv was parsed
        let pkg_json = pkg_result.unwrap();
        assert!(
            !pkg_json.global_env.is_empty(),
            "globalEnv should be parsed for package at repo root"
        );
    }

    /// Test that regular packages (not at repo root) use package schema.
    /// A package turbo.json with root-only fields (like globalEnv) should fail
    /// because it uses the package schema which doesn't allow those fields.
    #[test]
    fn test_regular_package_uses_package_schema() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();

        let root_turbo_json = repo_root.join_component("turbo.json");
        root_turbo_json
            .create_with_contents(r#"{ "tasks": { "build": {} } }"#)
            .unwrap();

        let pkg_dir = repo_root.join_components(&["packages", "my-pkg"]);
        pkg_dir.create_dir_all().unwrap();
        let pkg_turbo_json = pkg_dir.join_component("turbo.json");
        pkg_turbo_json
            .create_with_contents(
                r#"{
                "extends": ["//"],
                "globalEnv": ["NODE_ENV"],
                "tasks": {
                    "build": { "cache": false }
                }
            }"#,
            )
            .unwrap();

        let pkg_my_pkg_dir = package_directory(repo_root, pkg_dir.as_std_path());

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace(
            reader,
            root_turbo_json,
            vec![(PackageName::from("my-pkg"), &*pkg_my_pkg_dir)].into_iter(),
        );

        let pkg_result = loader.load(&PackageName::from("my-pkg"));
        assert!(
            pkg_result.is_err(),
            "Package turbo.json with root-only fields (globalEnv) should fail parsing"
        );
    }

    /// Test that symlinks to repo root are correctly detected as root packages.
    /// This prevents symlink-based bypasses of package-level validation.
    #[cfg(unix)]
    #[test]
    fn test_symlink_to_repo_root_detected_as_root() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();

        // Create a root turbo.json with root-only fields
        let root_turbo_json = repo_root.join_component("turbo.json");
        root_turbo_json
            .create_with_contents(
                r#"{
                "globalEnv": ["NODE_ENV"],
                "tasks": {
                    "build": {}
                }
            }"#,
            )
            .unwrap();

        // Create a packages directory with a symlink to the repo root
        let packages_dir = repo_root.join_component("packages");
        packages_dir.create_dir_all().unwrap();
        let symlink_pkg = packages_dir.join_component("symlink-pkg");
        symlink_pkg.symlink_to_dir(repo_root.as_str()).unwrap();

        // Verify the symlink was created correctly
        assert!(symlink_pkg.exists(), "Symlink should exist");

        let pkg_symlink_dir = package_directory(repo_root, symlink_pkg.as_std_path());

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::workspace(
            reader,
            root_turbo_json,
            vec![(PackageName::from("symlink-pkg"), &*pkg_symlink_dir)].into_iter(),
        );

        // Loading the symlinked package should succeed because the symlink
        // points to the repo root, and we should detect this via canonicalization
        let pkg_result = loader.load(&PackageName::from("symlink-pkg"));
        assert!(
            pkg_result.is_ok(),
            "Symlink to repo root should be treated as root and allow globalEnv: {:?}",
            pkg_result.err()
        );

        // Verify globalEnv was parsed (confirming root schema was used)
        let pkg_json = pkg_result.unwrap();
        assert!(
            !pkg_json.global_env.is_empty(),
            "globalEnv should be parsed when symlink points to repo root"
        );
    }

    #[test_case(CONFIG_FILE)]
    #[test_case(CONFIG_FILE_JSONC)]
    fn test_preload_caches_missing_config_until_fresh_loader(config_file: &str) {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let pkg_dir = repo_root.join_component("pkg");
        pkg_dir.create_dir_all().unwrap();
        let directory = package_directory(repo_root, pkg_dir.as_std_path());
        let package = PackageName::from("pkg");
        let reader = TurboJsonReader::new(repo_root.to_owned());
        let make_loader = || {
            TurboJsonLoader::workspace(
                reader.clone(),
                repo_root.join_component(CONFIG_FILE),
                [(package.clone(), &*directory)].into_iter(),
            )
        };
        let loader = make_loader();
        loader.preload_all();
        assert!(matches!(loader.cache.get(&package), Ok(Some(None))));
        assert!(loader.load(&package).unwrap_err().is_no_turbo_json());
        let Strategy::Workspace {
            physical_repo_root, ..
        } = &loader.strategy
        else {
            unreachable!();
        };
        assert!(physical_repo_root.get().is_none());

        // A cached absence must not read a newly created file, while a fresh
        // loader (as constructed by watch rebuilds) must see it.
        fs::write(pkg_dir.join_component(config_file), r#"{"extends":["//"]}"#).unwrap();
        assert!(loader.load(&package).unwrap_err().is_no_turbo_json());
        assert!(
            loader
                .clone()
                .load(&package)
                .unwrap_err()
                .is_no_turbo_json()
        );
        assert!(make_loader().load(&package).is_ok());
    }

    #[test_case(false ; "parse error")]
    #[test_case(true ; "io error")]
    fn test_workspace_errors_are_retried(is_directory: bool) {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let pkg_dir = repo_root.join_component("pkg");
        pkg_dir.create_dir_all().unwrap();
        let config = pkg_dir.join_component(CONFIG_FILE);
        if is_directory {
            config.create_dir_all().unwrap();
        } else {
            fs::write(&config, "not json").unwrap();
        }
        let directory = package_directory(repo_root, pkg_dir.as_std_path());
        let package = PackageName::from("pkg");
        let loader = TurboJsonLoader::workspace(
            TurboJsonReader::new(repo_root.to_owned()),
            repo_root.join_component(CONFIG_FILE),
            [(package.clone(), &*directory)].into_iter(),
        );
        loader.preload_all();
        assert!(!loader.load(&package).unwrap_err().is_no_turbo_json());
        assert!(matches!(loader.cache.get(&package), Ok(None)));
        if is_directory {
            fs::remove_dir(&config).unwrap();
        }
        fs::write(&config, r#"{"extends":["//"]}"#).unwrap();
        assert!(loader.load(&package).is_ok());
    }

    #[test_case(false ; "missing config can be synthesized")]
    #[test_case(true ; "present config updater failure")]
    fn test_updater_errors_are_retried_after_preload(present: bool) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct Updater {
            calls: std::sync::Arc<AtomicUsize>,
            present: bool,
        }
        impl TurboJsonUpdater for Updater {
            fn update_turbo_json(
                &self,
                package: &PackageName,
                turbo_json: Result<TurboJson, LoaderError>,
            ) -> Result<TurboJson, LoaderError> {
                if matches!(package, PackageName::Root) {
                    return turbo_json;
                }
                assert_eq!(turbo_json.is_ok(), self.present);
                let turbo_json = turbo_json.or_else(|err| {
                    if err.is_no_turbo_json() {
                        Ok(TurboJson::default())
                    } else {
                        Err(err)
                    }
                })?;
                let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    Err(LoaderError::InvalidTurboJsonLoad(package.clone()))
                } else {
                    Ok(turbo_json)
                }
            }
        }

        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let pkg_dir = repo_root.join_component("pkg");
        pkg_dir.create_dir_all().unwrap();
        if present {
            fs::write(pkg_dir.join_component(CONFIG_FILE), r#"{"extends":["//"]}"#).unwrap();
        }
        let directory = package_directory(repo_root, pkg_dir.as_std_path());
        let package = PackageName::from("pkg");
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let loader = TurboJsonLoader::workspace_with_updater(
            TurboJsonReader::new(repo_root.to_owned()),
            repo_root.join_component(CONFIG_FILE),
            [(package.clone(), &*directory)].into_iter(),
            Updater {
                calls: calls.clone(),
                present,
            },
        );
        loader.preload_all();
        assert!(matches!(
            loader.load(&package),
            Err(LoaderError::InvalidTurboJsonLoad(ref rejected)) if rejected == &package
        ));
        let loaded = loader.load(&package).unwrap();
        assert!(std::ptr::eq(loaded, loader.load(&package).unwrap()));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn test_no_turbo_json_workspace_applies_updater_to_root() {
        #[derive(Debug)]
        struct Updater;

        impl TurboJsonUpdater for Updater {
            fn update_turbo_json(
                &self,
                package: &PackageName,
                turbo_json: Result<TurboJson, LoaderError>,
            ) -> Result<TurboJson, LoaderError> {
                let mut turbo_json = turbo_json?;
                if matches!(package, PackageName::Root) {
                    turbo_json
                        .global_deps
                        .push("microfrontends.json".to_owned());
                }
                Ok(turbo_json)
            }
        }

        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let pkg_dir = repo_root.join_component("pkg");
        pkg_dir.create_dir_all().unwrap();
        let directory = package_directory(repo_root, pkg_dir.as_std_path());
        let root = PackageName::Root;
        let package = PackageName::from("pkg");
        let loader = TurboJsonLoader::workspace_no_turbo_json_with_updater(
            TurboJsonReader::new(repo_root.to_owned()),
            [(package.clone(), &*directory)].into_iter(),
            HashMap::from([
                (root.clone(), vec!["build".to_owned()]),
                (package.clone(), vec!["dev".to_owned()]),
            ]),
            Updater,
        );

        let root_json = loader.load(&root).unwrap();
        assert_eq!(root_json.global_deps, ["microfrontends.json"]);
        assert!(root_json.tasks.contains_key(&TaskName::from("//#build")));

        let package_json = loader.load(&package).unwrap();
        assert!(package_json.tasks.contains_key(&TaskName::from("dev")));
    }

    #[cfg(unix)]
    #[test]
    fn test_fresh_loader_resolves_retargeted_repo_root() {
        let root_dir = tempdir().unwrap();
        let base = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let repo_root = base.join_component("repo");
        let directory = AnchoredSystemPathBuf::try_from("alias").unwrap();
        let package = PackageName::from("alias");
        let reader = TurboJsonReader::new(repo_root.clone());
        let make_loader = || {
            TurboJsonLoader::workspace(
                reader.clone(),
                repo_root.join_component(CONFIG_FILE),
                [(package.clone(), &*directory)].into_iter(),
            )
        };
        for name in ["first", "second"] {
            let physical_root = base.join_component(name);
            physical_root.create_dir_all().unwrap();
            fs::write(
                physical_root.join_component(CONFIG_FILE),
                r#"{"globalEnv":["CI"]}"#,
            )
            .unwrap();
            physical_root
                .join_component("alias")
                .symlink_to_dir(physical_root.as_str())
                .unwrap();
            if repo_root.exists() {
                fs::remove_file(&repo_root).unwrap();
            }
            repo_root.symlink_to_dir(physical_root.as_str()).unwrap();
            let loader = make_loader();
            assert_eq!(loader.load(&package).unwrap().global_env, ["CI"]);
            let Strategy::Workspace {
                physical_repo_root, ..
            } = &loader.strategy
            else {
                unreachable!();
            };
            assert_eq!(
                physical_repo_root.get(),
                Some(&Some(physical_root.to_realpath().unwrap()))
            );
        }
    }

    #[test_case(
        Some(r#"{ "tasks": {"//#build": {"env": ["SPECIAL_VAR"]}} }"#),
        Some(r#"{ "tasks": {"build": {"env": ["EXPLICIT_VAR"]}} }"#),
        Some("EXPLICIT_VAR"),
        None
    ; "both present")]
    #[test_case(
        None,
        Some(r#"{ "tasks": {"build": {"env": ["EXPLICIT_VAR"]}} }"#),
        Some("EXPLICIT_VAR"),
        None
    ; "no trace")]
    #[test_case(
        Some(r#"{ "tasks": {"//#build": {"env": ["SPECIAL_VAR"]}} }"#),
        None,
        Some("SPECIAL_VAR"),
        None
    ; "no turbo.json")]
    #[test_case(None, None, None, Some(false); "both missing")]
    fn test_task_access_loading(
        trace_contents: Option<&str>,
        turbo_json_content: Option<&str>,
        expected_env: Option<&str>,
        expected_cache: Option<bool>,
    ) {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_turbo_json = repo_root.join_component("turbo.json");

        if let Some(content) = turbo_json_content {
            root_turbo_json
                .create_with_contents(content.as_bytes())
                .unwrap();
        }
        if let Some(content) = trace_contents {
            let trace_path = repo_root.join_components(&TASK_ACCESS_CONFIG_PATH);
            trace_path.ensure_dir().unwrap();
            trace_path.create_with_contents(content.as_bytes()).unwrap();
        }

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let loader = TurboJsonLoader::task_access(reader, root_turbo_json, vec!["build".into()]);
        let turbo_json = loader.load(&PackageName::Root).unwrap();
        let root_build = turbo_json
            .tasks
            .get(&TaskName::from("//#build"))
            .expect("root build should always exist")
            .as_inner();

        let actual_env = root_build.env.as_ref().map(|env| {
            env.iter()
                .map(|value| value.as_inner().to_string())
                .collect::<Vec<_>>()
        });
        assert_eq!(actual_env, expected_env.map(|env| vec![env.to_owned()]));
        assert_eq!(
            root_build.cache.as_ref().map(|cache| *cache.as_inner()),
            expected_cache
        );
    }

    #[test]
    fn test_root_read_preserves_parsed_future_flags_without_root_config() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_path = repo_root.join_component(CONFIG_FILE);
        root_path
            .create_with_contents(
                r#"{"futureFlags":{"experimentalSetup":true,"globalConfiguration":true},"tasks":{"build":{}}}"#,
            )
            .unwrap();

        let reader = TurboJsonReader::new(repo_root.to_owned());
        let direct = reader.read(&root_path, true).unwrap().unwrap();
        assert!(direct.future_flags.experimental_setup);
        assert!(direct.future_flags.global_configuration);

        let via_dir = load_from_path(&reader, TurboJsonPath::Dir(repo_root), true).unwrap();
        assert!(via_dir.future_flags.experimental_setup);
        assert!(via_dir.future_flags.global_configuration);
    }

    #[test]
    fn test_loader_reuses_root_config_without_rereading_disk() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_path = repo_root.join_component(CONFIG_FILE);
        root_path
            .create_with_contents(
                r#"{"futureFlags":{"experimentalSetup":true},"tasks":{"build":{"cache":true}}}"#,
            )
            .unwrap();

        let loaded_root = RootConfig::read(repo_root, &root_path).unwrap().unwrap();
        // Corrupt the file on disk so any re-read fails loudly.
        root_path.create_with_contents("{ not valid json").unwrap();

        let reader = TurboJsonReader::new(repo_root.to_owned()).with_root_config(Some(loaded_root));

        let workspace_loader =
            TurboJsonLoader::workspace(reader.clone(), root_path.clone(), std::iter::empty());
        let workspace_root = workspace_loader.load(&PackageName::Root).unwrap();
        assert!(workspace_root.future_flags.experimental_setup);
        assert!(workspace_root.tasks.contains_key(&TaskName::from("build")));

        let single_loader =
            TurboJsonLoader::single_package(reader.clone(), root_path.clone(), vec!["test".into()]);
        let single_root = single_loader.load(&PackageName::Root).unwrap();
        assert!(single_root.future_flags.experimental_setup);
        assert!(single_root.tasks.contains_key(&TaskName::from("//#build")));
        assert!(single_root.tasks.contains_key(&TaskName::from("//#test")));

        let trace_path = repo_root.join_components(&TASK_ACCESS_CONFIG_PATH);
        trace_path.ensure_dir().unwrap();
        trace_path
            .create_with_contents(r#"{"tasks":{"//#build":{"env":["TRACE_ONLY"]}}}"#)
            .unwrap();
        let task_access_loader =
            TurboJsonLoader::task_access(reader, root_path, vec!["test".into()]);
        let task_access_root = task_access_loader.load(&PackageName::Root).unwrap();
        assert!(task_access_root.future_flags.experimental_setup);
        assert!(
            task_access_root
                .tasks
                .get(&TaskName::from("//#build"))
                .unwrap()
                .env
                .is_none()
        );
    }

    #[test]
    fn test_loader_preserves_diagnostics_for_invalid_root_config() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_path = repo_root.join_component(CONFIG_FILE);

        root_path
            .create_with_contents(r#"{"futureFlags":{"experimentalSetup":"yes"}}"#)
            .unwrap();
        assert!(matches!(
            RootConfig::read(repo_root, &root_path),
            Err(Error::Parse(_))
        ));

        root_path
            .create_with_contents(r#"{"globalEnv":["$SECRET"],"tasks":{"build":{}}}"#)
            .unwrap();
        let loaded_root = RootConfig::read(repo_root, &root_path).unwrap().unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned()).with_root_config(Some(loaded_root));
        let loader = TurboJsonLoader::workspace(reader, root_path.clone(), std::iter::empty());
        let err = loader.load(&PackageName::Root).unwrap_err();
        match err {
            LoaderError::TurboJson(Error::InvalidEnvPrefix(details)) => {
                assert_eq!(details.key, "globalEnv");
                assert_eq!(details.value, "$SECRET");
                assert!(details.span.is_some());
                assert_eq!(details.text.name(), "turbo.json");
            }
            other => panic!("expected InvalidEnvPrefix diagnostic, got {other:?}"),
        }

        root_path
            .create_with_contents(r#"{"tasks":{"my-app#build":{}}}"#)
            .unwrap();
        let loaded_root = RootConfig::read(repo_root, &root_path).unwrap().unwrap();
        let reader = TurboJsonReader::new(repo_root.to_owned()).with_root_config(Some(loaded_root));
        let single_loader = TurboJsonLoader::single_package(reader, root_path, Vec::new());
        let err = single_loader.load(&PackageName::Root).unwrap_err();
        assert!(
            matches!(
                &err,
                LoaderError::TurboJson(Error::PackageTaskInSinglePackageMode { task_id, span, .. })
                    if task_id == "my-app#build" && span.is_some()
            ),
            "expected PackageTaskInSinglePackageMode diagnostic, got {err:?}"
        );
    }

    #[test]
    fn test_workspace_package_inherits_future_flags_and_enforces_root_precedence() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();
        let root_path = repo_root.join_component(CONFIG_FILE);
        root_path
            .create_with_contents(r#"{"futureFlags":{"experimentalSetup":true},"tasks":{}}"#)
            .unwrap();

        let pkg_dir = repo_root.join_components(&["packages", "web"]);
        pkg_dir.create_dir_all().unwrap();
        let pkg_config = pkg_dir.join_component(CONFIG_FILE);
        pkg_config
            .create_with_contents(r#"{"extends":["//"],"tasks":{"build":{}}}"#)
            .unwrap();
        let pkg_rel = package_directory(repo_root, pkg_dir.as_std_path());

        // Without a preloaded RootConfig, loading a package before Root still
        // inherits root future flags from disk.
        let disk_loader = TurboJsonLoader::workspace(
            TurboJsonReader::new(repo_root.to_owned()),
            root_path.clone(),
            [(PackageName::from("web"), &*pkg_rel)].into_iter(),
        );
        let pkg_from_disk = disk_loader.load(&PackageName::from("web")).unwrap();
        assert!(pkg_from_disk.future_flags.experimental_setup);

        // With a preloaded RootConfig, package loading inherits future flags
        // without touching the root file on disk.
        let loaded_root = RootConfig::read(repo_root, &root_path).unwrap().unwrap();
        root_path.create_with_contents("{ not valid json").unwrap();
        let preloaded_loader = TurboJsonLoader::workspace(
            TurboJsonReader::new(repo_root.to_owned()).with_root_config(Some(loaded_root)),
            root_path.clone(),
            [(PackageName::from("web"), &*pkg_rel)].into_iter(),
        );
        let pkg_from_preloaded = preloaded_loader.load(&PackageName::from("web")).unwrap();
        assert!(pkg_from_preloaded.future_flags.experimental_setup);

        // A RootConfig loaded from a package path only satisfies PackageName::Root;
        // loading the package itself still applies package validation.
        pkg_config
            .create_with_contents(r#"{"futureFlags":{"experimentalSetup":true},"tasks":{}}"#)
            .unwrap();
        let custom_root = RootConfig::read(repo_root, &pkg_config).unwrap().unwrap();
        let custom_loader = TurboJsonLoader::workspace(
            TurboJsonReader::new(repo_root.to_owned()).with_root_config(Some(custom_root)),
            pkg_config.clone(),
            [(PackageName::from("web"), &*pkg_rel)].into_iter(),
        );
        assert!(
            custom_loader
                .load(&PackageName::Root)
                .unwrap()
                .future_flags
                .experimental_setup
        );
        assert!(matches!(
            custom_loader.load(&PackageName::from("web")),
            Err(LoaderError::TurboJson(Error::Parse(_)))
        ));
    }

    #[test]
    fn test_root_located_scope_inherits_selected_custom_root_future_flags() {
        let root_dir = tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::from_std_path(root_dir.path()).unwrap();

        let custom_root_path = repo_root.join_component("custom.json");
        custom_root_path
            .create_with_contents(r#"{"futureFlags":{"experimentalTaskCommand":true},"tasks":{}}"#)
            .unwrap();
        repo_root
            .join_component(CONFIG_FILE)
            .create_with_contents(r#"{"tasks":{"build":{"command":["echo","hi"]}}}"#)
            .unwrap();

        let custom_root = RootConfig::read(repo_root, &custom_root_path)
            .unwrap()
            .unwrap();
        let root_scope_dir = AnchoredSystemPathBuf::from_raw("").unwrap();
        let scope = PackageName::from("root-scope");
        let loader = TurboJsonLoader::workspace(
            TurboJsonReader::new(repo_root.to_owned()).with_root_config(Some(custom_root)),
            custom_root_path,
            [(scope.clone(), &*root_scope_dir)].into_iter(),
        );

        let scope_config = loader.load(&scope).unwrap();
        assert!(scope_config.future_flags.experimental_task_command);
        let task_id = turborepo_task_id::TaskId::new("root-scope", "build");
        let processed = scope_config
            .task(&task_id, &TaskName::from("build"))
            .unwrap()
            .expect("expected build task definition");
        assert!(processed.command.is_some());
    }
}
