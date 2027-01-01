//! The repository model the host supplies to the trace engine: configuration
//! and the package boundaries its ecosystems declare.
//!
//! The trace crates do not depend on Turborepo's crates: `turborepo-trace`
//! implements [`RepoModel`] over Turborepo's loaders and ecosystem descriptors.
//! Everything here is a value the engine owns, so no Turborepo type crosses
//! the port.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The root configuration's global settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurboGlobals {
    /// `globalDependencies`.
    pub dependencies: Vec<String>,
    /// `globalEnv`.
    pub env: Vec<String>,
    /// `globalPassThroughEnv`.
    pub pass_through_env: Vec<String>,
}

/// Enabled native toolchain IDs from the root configuration's `futureFlags`
/// (such as `"rust"`, `"python"`, `"go"`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurboFutureFlags {
    enabled: BTreeSet<String>,
}

impl TurboFutureFlags {
    /// Build a flag set from the canonical IDs of enabled native toolchains.
    pub fn from_toolchains(toolchains: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            enabled: toolchains.into_iter().map(Into::into).collect(),
        }
    }

    /// Whether the native toolchain with canonical ID `toolchain` is enabled.
    pub fn is_enabled(&self, toolchain: &str) -> bool {
        self.enabled.contains(toolchain)
    }

    /// Whether no native toolchains are enabled.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_empty()
    }
}

/// A resolved task definition from the repository's task configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurboTask {
    /// Dependencies on tasks of the workspace dependencies (`^task`).
    pub topological_dependencies: Vec<String>,
    /// Dependencies on named tasks (`task`, `package#task`).
    pub task_dependencies: Vec<String>,
    /// Input globs resolved relative to the package directory (with `..`
    /// segments for `$TURBO_ROOT$`); a `!` marks an exclusion.
    pub inputs: Vec<String>,
    /// Whether `$TURBO_DEFAULT$` (the whole package) is an input.
    pub default_inputs: bool,
    /// JIT input globs, resolved like [`TurboTask::inputs`].
    pub jit_inputs: Vec<String>,
    /// Whether JIT inputs include `$TURBO_DEFAULT$`.
    pub default_jit_inputs: bool,
    /// Output globs resolved relative to the package directory.
    pub outputs: Vec<String>,
    /// Output exclusions resolved relative to the package directory.
    pub output_exclusions: Vec<String>,
    /// `env` names and patterns.
    pub env: Vec<String>,
    /// `passThroughEnv` names and patterns.
    pub pass_through_env: Vec<String>,
    /// `persistent`.
    pub persistent: bool,
}

/// The task definitions of one package, and the config files read to resolve
/// them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurboConfig {
    /// Resolved task definitions by task name.
    pub tasks: BTreeMap<String, TurboTask>,
    /// The root configuration's globals.
    pub globals: TurboGlobals,
    /// Config files read (absolute).
    pub files: Vec<PathBuf>,
    /// Why the configuration could not be read, if it could not.
    pub error: Option<String>,
}

/// One task entry of the root configuration, keyed as authored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurboRootEntry {
    /// The key as authored (`build`, `web#build`, `//#format`).
    pub name: String,
    /// Dependencies on tasks of the workspace dependencies.
    pub topological_dependencies: Vec<String>,
    /// Dependencies on named tasks.
    pub task_dependencies: Vec<String>,
}

/// The root task configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurboRoot {
    /// Global settings.
    pub globals: TurboGlobals,
    /// Native task future flags.
    pub future_flags: TurboFutureFlags,
    /// Authored root task entries.
    pub entries: Vec<TurboRootEntry>,
    /// Config files read (absolute).
    pub files: Vec<PathBuf>,
    /// Why the configuration could not be read, if it could not.
    pub error: Option<String>,
}

/// One routing group of a microfrontends application.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MicrofrontendsGroup {
    /// The feature flag that gates the group, if any.
    pub flag: Option<String>,
    /// The path patterns the group serves.
    pub paths: Vec<String>,
}

/// One application of a microfrontends configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MicrofrontendsApplication {
    /// The key in `applications`.
    pub name: String,
    /// The package name (`packageName`, or the key when omitted).
    pub package_name: String,
    /// The routing groups; `None` when the application declares no routing.
    pub routing: Option<Vec<MicrofrontendsGroup>>,
}

/// A microfrontends configuration as the engine reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MicrofrontendsConfig {
    /// The config file (absolute), when one was found.
    pub file: Option<PathBuf>,
    /// Applications in config order.
    pub applications: Vec<MicrofrontendsApplication>,
    /// Errors from loading or parsing the config.
    pub errors: Vec<String>,
}

/// What the host knows about the package whose task configuration is asked
/// for.
#[derive(Clone, Copy, Debug)]
pub struct PackageQuery<'a> {
    /// The package directory (absolute).
    pub dir: &'a Path,
    /// The package directory relative to the repository root (`.` for the
    /// root).
    pub rel: &'a str,
    /// The `package.json` name, if any.
    pub name: Option<&'a str>,
    /// The native package name when there is no `package.json` (a crate, a
    /// module path, a uv project).
    pub native_name: Option<&'a str>,
}

/// One package an ecosystem manifest defines for a file-oriented model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EcosystemPackage {
    /// The package identity, namespaced by ecosystem (for example
    /// `go:example.com/api` or `crates:serde`).
    pub name: String,
    /// Precedence among manifests in the same directory; lower wins.
    pub precedence: u8,
}

/// The host's repository configuration model.
pub trait RepoModel: Send + Sync + fmt::Debug {
    /// Whether `file_name` can define a package boundary in any ecosystem.
    fn is_package_manifest(&self, _file_name: &str) -> bool {
        false
    }

    /// The package `manifest` defines at repository-relative `dir`, when its
    /// ecosystem recognizes it.
    fn ecosystem_package(
        &self,
        _manifest: &str,
        _contents: &str,
        _dir: &str,
    ) -> Option<EcosystemPackage> {
        None
    }

    /// The resolved task definitions of `package` and the files read.
    fn turbo_package(&self, root: &Path, package: &PackageQuery<'_>) -> TurboConfig;

    /// The root task configuration.
    fn turbo_root(&self, root: &Path) -> TurboRoot;

    /// The microfrontends configuration next to `app_root`.
    fn microfrontends(
        &self,
        root: &Path,
        app_root: &Path,
        package_name: Option<&str>,
    ) -> MicrofrontendsConfig;
}

#[derive(Debug)]
struct Empty;

impl RepoModel for Empty {
    fn turbo_package(&self, _root: &Path, _package: &PackageQuery<'_>) -> TurboConfig {
        TurboConfig::default()
    }

    fn turbo_root(&self, _root: &Path) -> TurboRoot {
        TurboRoot::default()
    }

    fn microfrontends(
        &self,
        _root: &Path,
        _app_root: &Path,
        _package_name: Option<&str>,
    ) -> MicrofrontendsConfig {
        MicrofrontendsConfig::default()
    }
}

/// The host model a build receives. The default supplies nothing.
#[derive(Clone, Debug)]
pub struct Model(pub Arc<dyn RepoModel>);

impl Model {
    /// A model backed by `model`.
    pub fn new(model: impl RepoModel + 'static) -> Model {
        Model(Arc::new(model))
    }

    /// The model.
    pub fn get(&self) -> &dyn RepoModel {
        &*self.0
    }
}

impl Default for Model {
    fn default() -> Self {
        Model(Arc::new(Empty))
    }
}

impl PartialEq for Model {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Model {}
