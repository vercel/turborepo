//! The neutral data model adapters produce ([`FrameworkInputs`],
//! [`TestInputs`]).
//!
//! Everything here is language-neutral: paths are absolute, module requests
//! carry the directory they are resolved from, and patterns say which syntax
//! they use. The graph store and `affected` turn these into nodes, edges,
//! probes and memberships.

use std::path::{Path, PathBuf};

use serde::{Serialize, Serializer};
use turborepo_trace_core::UncertaintyKind;

use crate::pattern::{CompiledPattern, JsRegex};

/// Everything one adapter contributes for one config file: one or more
/// projects.
#[derive(Clone, Debug, Default, Serialize)]
pub struct FrameworkInputs {
    /// Adapter id (`"jest"`, `"vitest"`).
    pub framework: &'static str,
    /// The config file that was loaded (the root of a multi-project setup).
    pub config_file: Option<PathBuf>,
    /// Projects (one unless the config uses `projects` / a workspace).
    pub projects: Vec<Project>,
    /// Problems that apply to every project (unreadable or unevaluable root
    /// config).
    pub uncertainties: Vec<FrameworkUncertainty>,
}

/// One test project: a config with its own root, inputs, resolution and
/// discovery.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Project {
    /// Display name (`displayName` / `test.name`), else the root directory.
    pub name: String,
    /// The config file the project's options come from (`None` for an inline
    /// project or defaults).
    pub config_file: Option<PathBuf>,
    /// `rootDir` (jest) / `root` (vitest).
    pub root_dir: PathBuf,
    /// Inputs of every test in the project.
    pub global: GlobalInputs,
    /// Resolution changes the runner applies to every module in the project.
    pub resolution: ResolutionOverrides,
    /// Which files are tests.
    pub discovery: TestDiscovery,
    /// How per-test mocks are found.
    pub mocks: MockPolicy,
    /// Where snapshots live.
    pub snapshots: SnapshotPolicy,
    /// Values the adapter could not read statically. The config file stays an
    /// input of every test either way.
    pub uncertainties: Vec<FrameworkUncertainty>,
}

impl Project {
    /// The working directories a test of this project may run in, which is what
    /// `process.cwd()` returns in test code and its helpers (P11:
    /// `require(process.cwd() + '/src/routes')`). The runner is started
    /// from the package that owns the config, so the config file's
    /// directory comes first; `rootDir` (`root`) is added when it differs
    /// (a `rootDir: 'src'` config still runs from the package directory, but
    /// resolving against both keeps the model sound). Projects without a
    /// config file run from their root. Consumers resolve a cwd-relative
    /// reference of a file in a test's closure against each of these and
    /// record the probes; outside a test context the reference
    /// stays `cwd_dependent`.
    pub fn test_cwds(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(dir) = self.config_file.as_deref().and_then(Path::parent) {
            out.push(dir.to_path_buf());
        }
        if !out.contains(&self.root_dir) {
            out.push(self.root_dir.clone());
        }
        out
    }
}

/// Inputs shared by every test of a project.
#[derive(Clone, Debug, Default, Serialize)]
pub struct GlobalInputs {
    /// The merged Jest config uses a single, isolated ts-jest transform.
    #[serde(skip)]
    pub isolated_ts_jest: bool,
    /// Config files read: the config, local helpers it loads, a `package.json`
    /// holding the config. Changing any of them affects every test.
    pub config_files: Vec<PathBuf>,
    /// The subset of [`GlobalInputs::config_files`] written in code: trace them
    /// as JS entries so that everything they import is an input too.
    pub js_entries: Vec<PathBuf>,
    /// Modules loaded for every test: setup files, global setup and teardown,
    /// the test environment, transformers, a snapshot resolver.
    pub entries: Vec<InputRef>,
    /// Files every test depends on without importing them. Currently always
    /// empty: mocks registered in setup files are found by calling
    /// [`crate::Framework::test_inputs`] on each setup-file entry and
    /// adding the result to every test of the project.
    pub edges: Vec<ImplicitEdge>,
    /// Files the runner reads for every test without loading them as part of
    /// the test's module graph: an input by content only. What such a file
    /// imports is not an input (`next/jest` reads four fields of
    /// `next.config.*`; the config's own imports reach through the
    /// application).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<PathBuf>,
    /// Missing paths whose creation changes the project (a second config file
    /// name next to the config).
    pub probes: Vec<PathBuf>,
    /// Directory listings the project depends on (`__mocks__` directories in
    /// `roots`).
    pub memberships: Vec<MembershipSpec>,
    /// The package the project's tests belong to (Go module, crate, Python
    /// project), when the adapter knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<PackageRef>,
    /// What a code config hands to the runner as plain values (bookkeeping for
    /// the graph, not part of the serialized inputs).
    #[serde(skip)]
    pub values: Option<ConfigValues>,
}

/// Parts of a code config that are values handed to the runner, not file reads
/// of the config module.
///
/// A config file is also traced as a module, and a general tracer has to guess
/// what a path expression is for: `path.resolve(__dirname, './src')` may be
/// read as a directory, so it includes every file below it. In a runner config
/// most such expressions are values of fields the adapter models: an alias
/// target, a root directory, a setup file. What tests load through those fields
/// is in the adapter's output (alias edges on the importing files, discovery,
/// setup-file edges), and the config module itself reads nothing. The graph
/// drops the tracer's guess for exactly these expressions, so that a test
/// depends on the files it loads through an alias and not on every file of the
/// aliased directory.
///
/// A path qualifies only when the evaluator saw every use of it: it is not the
/// value of a field the adapter does not model, and it did not reach code the
/// evaluator could not follow (an untracked helper call, a plugin's options, a
/// function nobody called).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigValues {
    /// The config file the byte ranges refer to.
    pub file: PathBuf,
    /// Absolute paths (normalized) that are values of modelled fields only.
    pub paths: Vec<PathBuf>,
    /// Byte ranges of function values the adapter models (a vite alias
    /// `customResolver` that is Node's `require.resolve`): references
    /// inside are the adapter's business.
    pub modelled: Vec<(u32, u32)>,
    /// Byte ranges the evaluator could not follow: references inside are kept.
    pub opaque: Vec<(u32, u32)>,
    /// Byte ranges whose references name modules the runner itself runs to
    /// report results (reporters): the values of the reporter fields, and
    /// the import declarations whose bindings are used nowhere else. A
    /// reporter observes the run. It is not part of a test's module graph,
    /// and what it loads or reads cannot change a test's outcome, so
    /// the graph marks these references as data: their targets stay inputs (an
    /// edit of the reporter still selects the project's tests), but
    /// uncertainty below them does not make the tests uncertain.
    pub runner: Vec<(u32, u32)>,
    /// Helper modules the config evaluator loaded only for such an import, with
    /// what they load in turn: not config inputs of the tests.
    pub runner_files: Vec<PathBuf>,
}

/// Per-test inputs, on top of the project's [`GlobalInputs`].
#[derive(Clone, Debug, Default, Serialize)]
pub struct TestInputs {
    /// The test file.
    pub test: PathBuf,
    /// Extra entries: per-file environments (`@jest-environment`), modules
    /// loaded through `jest.requireActual` / `vi.importActual`, modules
    /// automocked from their source.
    pub entries: Vec<InputRef>,
    /// Implicit edges: snapshot files, manual mocks.
    pub edges: Vec<ImplicitEdge>,
    /// Missing paths whose creation affects the test (manual mock candidates).
    pub probes: Vec<PathBuf>,
    /// Directory memberships (the snapshot file inside `__snapshots__`).
    pub memberships: Vec<MembershipSpec>,
    /// Mock calls found in the test, for explanations.
    pub mocks: Vec<MockSite>,
    /// Modules the file replaces with a mock that does not load them
    /// ([`crate::mocks`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub replaced: Vec<Replaced>,
    /// Modules the file loads for real whatever is mocked (`requireActual`, an
    /// automock, a factory that takes the original).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub loaded_real: Vec<PathBuf>,
    /// Why a test that loads this file may load a module it replaced.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mock_hazards: Vec<MockHazard>,
    /// Manual mocks a file that is not a test registers without a factory
    /// ([`crate::mocks`]): the runner loads one when its module is first
    /// requested.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lazy_mocks: Vec<LazyMock>,
    /// The modules of [`TestInputs::loaded_real`] that load when the file's
    /// code runs (`requireActual`, `requireMock`), not when something
    /// requests the module (the source of an automock, a factory that takes
    /// the original): a file that is not a test depends on them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub loaded_eager: Vec<PathBuf>,
    /// Problems (computed mock paths, custom snapshot resolvers).
    pub uncertainties: Vec<FrameworkUncertainty>,
    /// The package the test belongs to, when the adapter knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<PackageRef>,
    /// Directories put on the module search path for this test only (pytest's
    /// import root under `--import-mode=prepend|append`); resolve the
    /// test's imports with them.
    #[serde(skip_serializing_if = "ImportRoots::is_empty")]
    pub import_roots: ImportRoots,
}

/// Why a module is an input.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputRole {
    /// jest `setupFiles`, vitest `setupFiles`.
    SetupFile,
    /// jest `setupFilesAfterEnv`.
    SetupFileAfterEnv,
    /// `globalSetup`.
    GlobalSetup,
    /// `globalTeardown`.
    GlobalTeardown,
    /// The test environment module.
    TestEnvironment,
    /// A transformer (jest `transform`).
    Transform,
    /// jest `snapshotResolver`.
    SnapshotResolver,
    /// jest `preset` from a package.
    Preset,
    /// jest `resolver` (a custom resolver module).
    Resolver,
    /// jest `testRunner`.
    TestRunner,
    /// The runner package itself (`jest`, `vitest`), as the project resolves
    /// it: which instance of the package runs the tests decides what it
    /// loads for them. vitest imports its built-in environments (`jsdom`,
    /// `happy-dom`, `@edge-runtime/vm`) as its own peer dependencies, so a
    /// project whose runner is re-resolved to another peer variant runs its
    /// tests in another DOM implementation with no file of the project
    /// changed. The edge makes the runner's resolution an input of every test
    /// of the project, also of tests that never import the runner
    /// (globals).
    Runner,
    /// `jest.requireActual`, `vi.importActual`, `jest.createMockFromModule`.
    RequireActual,
    /// A module mocked without a factory or manual mock: the runner loads it to
    /// build the automock.
    Automocked,
    /// A config file that is also a module (traced as an entry).
    Config,
    /// pytest: a `conftest.py` between `confcutdir` and the test's directory.
    Conftest,
    /// pytest: a plugin module (`-p NAME` in `addopts`, `pytest_plugins`).
    Plugin,
    /// go test: a file compiled into the test binary with the test (the package
    /// directory's `.go`, `_test.go`, cgo and assembly files).
    CompiledWithTest,
    /// A module the test imports implicitly or through its package: go test
    /// imports of the directory's `_test.go` files, the package
    /// `__init__.py` files pytest imports with a test.
    ImportedByTest,
    /// A data file the test reads by convention (go test `testdata/**`).
    TestData,
    /// cargo test: the root of a crate linked into the test binary (the
    /// package's library for integration tests, dev-dependencies for unit
    /// tests).
    LinkedCrate,
    /// cargo test: the package's build script (traced as a Rust entry; its
    /// `rerun-if-changed` inputs are config files).
    BuildScript,
}

/// The package a project or test belongs to, in its ecosystem's terms.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct PackageRef {
    /// `npm`, `pypi`, `go` or `crates`.
    pub ecosystem: &'static str,
    /// Package name: the `package.json` name, the `pyproject.toml` project
    /// name, the Go module path, the crate name.
    pub name: String,
    /// Version, when the manifest declares one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The package root (the manifest's directory).
    pub root: PathBuf,
}

/// Directories a runner puts on the module search path for one test (pytest's
/// `--import-mode`): `front` entries go before the project's roots, `back`
/// entries after.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ImportRoots {
    /// Prepended, in order.
    pub front: Vec<PathBuf>,
    /// Appended, in order.
    pub back: Vec<PathBuf>,
}

impl ImportRoots {
    /// Whether no directory is added.
    pub fn is_empty(&self) -> bool {
        self.front.is_empty() && self.back.is_empty()
    }
}

/// What an input points at.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// A file path (absolute). It may not exist yet; then it is a probe.
    Path(PathBuf),
    /// A module request resolved from a directory with the language resolver
    /// (`jest-extended/all` from the root dir, `./setup` from the config dir).
    Module {
        /// The request.
        request: String,
        /// The directory it is resolved from.
        from_dir: PathBuf,
    },
}

/// An extra entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct InputRef {
    /// Why.
    pub role: InputRole,
    /// What.
    pub target: Target,
}

/// The kind of an [`ImplicitEdge`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// A snapshot file the test reads.
    Snapshot,
    /// A manual mock (`__mocks__/...`) that replaces a module.
    ManualMock,
}

/// A file dependency that no import expresses.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct ImplicitEdge {
    /// Kind.
    pub kind: EdgeKind,
    /// The file (exists).
    pub to: PathBuf,
    /// Explanation (`jest.mock('fs')`, `default snapshot path`).
    pub reason: String,
}

/// A directory membership: the listing of `dir` filtered by a glob.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct MembershipSpec {
    /// The directory (absolute).
    pub dir: PathBuf,
    /// Glob relative to `dir` (`**` covers subdirectories).
    pub pattern: String,
    /// Explanation.
    pub reason: String,
}

/// A module that a test or setup file replaces with a mock that does not load
/// it: a top-level `jest.mock` / `vi.mock` with an inline factory, or without
/// one when a manual mock stands next to the module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Replaced {
    /// The file the request resolves to (first-party).
    pub module: PathBuf,
    /// The call (`jest.mock`, `vi.mock`).
    pub call: String,
    /// The request as written.
    pub request: String,
    /// 1-based line of the call.
    pub line: u32,
    /// The request names the file by path: a relative or absolute path, or a
    /// request one of the project's aliases rewrites to one. The runner
    /// then replaces that very file whoever imports it. A bare request (a
    /// package name) goes through the package's manifest, where the
    /// runner's conditions may pick another file than the tracer's:
    /// only imports by a bare request are known to get the mock.
    pub by_path: bool,
    /// The manual mock that stands in; `None` for a factory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual: Option<PathBuf>,
}

/// A manual mock that a file registers with `jest.mock('<module>')` / `vi.mock`
/// without a factory. Nothing is loaded by the call: the runner loads the mock
/// when `module` is first requested afterwards, so only a test that also
/// requests `module` depends on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LazyMock {
    /// The manual mock (`<dir>/__mocks__/<file>`).
    pub mock: PathBuf,
    /// The module it stands in for (first-party).
    pub module: PathBuf,
}

/// A use of the mock APIs after which a replaced module may be loaded for real,
/// and static analysis cannot say which.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MockHazard {
    /// What (`jest.requireActual(...) of a computed module`).
    pub what: String,
    /// 1-based line.
    pub line: u32,
}

/// A mock call in a test file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MockSite {
    /// The call (`jest.mock`, `vi.importActual`, ...).
    pub call: String,
    /// The module request.
    pub request: String,
    /// A factory was passed (no manual mock is used).
    pub factory: bool,
    /// 1-based line.
    pub line: u32,
}

/// How a module request is rewritten before resolution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AliasMatcher {
    /// A JS regex whose match replaces the whole request (jest
    /// `moduleNameMapper` keys); replacements use `$1`-style group
    /// references.
    Regex(JsRegex),
    /// A JS regex applied as `request.replace(regex, replacement)` (vite `{
    /// find: /re/ }`): only the matched part is replaced, with JS
    /// replacement patterns (`$1`, `$&`, ...).
    Replace(JsRegex),
    /// Vite string alias: the request equals the key or starts with `key/`; the
    /// key prefix is replaced.
    Prefix(String),
}

/// One ordered alias. The first matching alias wins; its replacements are tried
/// in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Alias {
    /// What matches.
    pub matcher: AliasMatcher,
    /// Replacement candidates (absolute paths after `<rootDir>` substitution,
    /// or module requests).
    pub replacements: Vec<String>,
    /// Which config field it came from.
    pub source: &'static str,
}

/// Resolution changes for every module of a project.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ResolutionOverrides {
    /// Ordered aliases (jest `moduleNameMapper`, vitest `test.alias` then
    /// `resolve.alias`).
    pub aliases: Vec<Alias>,
    /// jest `roots` (also where root `__mocks__` are found).
    pub roots: Vec<PathBuf>,
    /// jest `modulePaths`: extra absolute lookup directories (like
    /// `NODE_PATH`).
    pub module_paths: Vec<PathBuf>,
    /// jest `moduleDirectories`: directory names (or absolute directories)
    /// searched upwards, `node_modules` by default.
    pub module_directories: Vec<String>,
    /// jest `modulePathIgnorePatterns` (regexes over absolute paths).
    pub module_path_ignore_patterns: Vec<JsRegex>,
    /// Extensions tried, in order (jest `moduleFileExtensions`).
    pub extensions: Vec<String>,
    /// Loader plugins of the runner (vite): modules with these suffixes are
    /// compiled by a plugin that may read files the graph does not see. A
    /// file that imports such a module is uncertain; the plugin makes
    /// nothing else uncertain.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub loaders: Vec<crate::viteplugins::Loader>,
    /// Requests for which a custom resolver (jest `resolver`) only changes the
    /// export conditions of the default resolution. Which file of an
    /// installed package that picks does not matter to the graph (a package
    /// is one unit); an importer whose request resolves into the repository
    /// is uncertain.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub condition_requests: Vec<String>,
}

/// A test file pattern.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TestPattern {
    /// A micromatch glob (braces, extglobs, `**`), see [`crate::pattern`].
    Glob(String),
    /// A JS regex over the absolute path.
    Regex(JsRegex),
}

/// Which files are tests.
#[derive(Clone, Debug, Default, Serialize)]
pub struct TestDiscovery {
    /// Directories searched.
    pub roots: Vec<PathBuf>,
    /// A file is a test if it matches any of these...
    pub include: Vec<TestPattern>,
    /// ...and none of these.
    pub exclude: Vec<TestPattern>,
    /// Globs match paths relative to this directory (vitest); `None`: absolute
    /// paths (jest, micromatch over the absolute path).
    pub glob_base: Option<PathBuf>,
    /// Allowed extensions, without dot (empty: any).
    pub extensions: Vec<String>,
    /// Whether the runner takes a file for one of an installed package by its
    /// absolute path: jest's file map leaves out every path through a
    /// `node_modules` directory, also one the checkout itself lies below.
    /// Otherwise the directories above the repository root do not count
    /// (vitest, Playwright, pytest skip `node_modules` directories below
    /// the directory they search).
    #[serde(skip)]
    pub absolute: bool,
    /// Set when this discovery was chosen among two by what the tree holds
    /// ([`DiscoveryChoice`]).
    #[serde(skip)]
    pub choice: Option<Box<DiscoveryChoice>>,
    /// The discovery as its config writes it, without the place of the checkout
    /// ([`crate::location::DiscoverySpec`]), for a runner that matches the
    /// absolute path of a file (jest, Playwright): which files are tests
    /// may then depend on where the repository is checked out, and whoever
    /// keeps the project checks it ([`crate::location::verdict`]). `None`:
    /// the runner matches from its own root.
    #[serde(skip)]
    pub spec: Option<std::sync::Arc<crate::location::DiscoverySpec>>,
}

/// A project's discovery that was chosen by the files that are there: jest's
/// default patterns stand in for a configured discovery that matches no file
/// and may not have been read exactly. Which one applies is a fact about every
/// file below the project's roots; the answer "is this file a test" depends on
/// it only for a file that the default discovery matches and the configured one
/// does not ([`DiscoveryChoice::decides`]). A file the configured discovery
/// matches is a test whatever else is there (while it is there, that discovery
/// matches a file), a file neither matches is none, and a file the
/// default patterns match is itself the file that makes them apply when the
/// configured discovery matches nothing.
#[derive(Clone, Debug)]
pub struct DiscoveryChoice {
    /// The discovery that was not chosen.
    pub other: TestDiscovery,
    /// Whether the chosen one is the default (`other` is the configured one).
    pub fell_back: bool,
    /// Whether the configured discovery can match a file at all (it has roots
    /// and patterns). One that cannot (a config whose object is not known)
    /// never applies, whatever files appear: the choice then decides for no
    /// file.
    pub configured_can_match: bool,
    /// The part of the load's access log ([`turborepo_trace_core::fsx::part`])
    /// that holds what the choice was made from.
    pub part: String,
}

impl DiscoveryChoice {
    /// Whether the choice decides if a file is a test, given what the chosen
    /// discovery and the other one say of the file.
    pub fn decides(&self, chosen: bool, other: bool) -> bool {
        let (configured, default) = if self.fell_back {
            (other, chosen)
        } else {
            (chosen, other)
        };
        self.configured_can_match && default && !configured
    }
}

/// How per-test mocks are found.
#[derive(Clone, Debug, Default, Serialize)]
pub struct MockPolicy {
    /// Directories whose `__mocks__/<request>` mock bare (package) requests.
    pub root_mock_dirs: Vec<PathBuf>,
    /// Manual mocks found under `roots`, by module name (jest's haste mock map:
    /// any `__mocks__/<name>` file in the roots mocks `require('<name>')`,
    /// even without a `jest.mock` call). Empty for vitest, which needs an
    /// explicit `vi.mock`.
    pub haste_mocks: Vec<(String, PathBuf)>,
    /// Whether package mocks apply without a mock call (jest: yes).
    pub implicit_package_mocks: bool,
    /// `automock: true`.
    pub automock: bool,
    /// Extensions tried for mock files.
    pub extensions: Vec<String>,
    /// Why a replaced module may still be loaded by the project's tests,
    /// whatever the test file says ([`crate::mocks`]): a transform that is
    /// not known to hoist mock calls, ES modules in jest, `automock`, tests
    /// that share a module registry. `None`: replacements hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreliable: Option<String>,
}

/// Where snapshots live.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotPolicy {
    /// `<test dir>/__snapshots__/<test file name>.snap`.
    #[default]
    Default,
    /// A custom resolver (jest `snapshotResolver`, vitest
    /// `resolveSnapshotPath`): paths cannot be computed statically.
    Custom {
        /// The resolver module, if it is one.
        resolver: Option<Target>,
    },
}

/// A value the adapter could not read statically, or another problem.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FrameworkUncertainty {
    /// Category (shared with the tracer).
    #[serde(serialize_with = "ser_kind")]
    pub kind: UncertaintyKind,
    /// The file (config or test).
    pub file: PathBuf,
    /// 1-based line (0 when unknown).
    pub line: u32,
    /// The config field, if any.
    pub field: Option<String>,
    /// Source text or explanation.
    pub detail: String,
}

impl FrameworkUncertainty {
    /// Whether the record says that the runner may resolve an import of the
    /// project's code to another module, or run another module in its
    /// place, than the graph has: plugins that are not modelled
    /// (`resolveId`, `load`, `transform`), a custom resolver, an alias with
    /// a custom resolver. Such a record is a *module load with an unknown
    /// target* of every test of the project, not a file read: the module
    /// that is loaded instead comes from somewhere, and the rule for such
    /// loads says from where (the test's package and the packages it
    /// declares; `turborepo_trace_graph::loads`).
    pub fn is_load(&self) -> bool {
        self.kind == UncertaintyKind::ConditionalResolution
            && matches!(
                self.field.as_deref(),
                Some("plugins" | "resolver" | "resolve.alias" | "test.alias")
            )
    }
}

fn ser_kind<S: Serializer>(k: &UncertaintyKind, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(k.as_str())
}

/// One alias application ([`ResolutionOverrides::apply`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AliasHit {
    /// Index into [`ResolutionOverrides::aliases`].
    pub alias: usize,
    /// Rewritten requests, in order.
    pub requests: Vec<String>,
}

impl ResolutionOverrides {
    /// Rewrites `request` with the first matching alias. A regex no engine can
    /// run ([`JsRegex::is_supported`]) never matches; it is reported as an
    /// uncertainty when the project is loaded.
    pub fn apply(&self, request: &str) -> Option<AliasHit> {
        for (i, a) in self.aliases.iter().enumerate() {
            match &a.matcher {
                AliasMatcher::Regex(re) => {
                    let Some(caps) = re.captures(request) else {
                        continue;
                    };
                    let requests = a
                        .replacements
                        .iter()
                        .map(|r| substitute_groups(r, &caps))
                        .collect();
                    return Some(AliasHit { alias: i, requests });
                }
                AliasMatcher::Replace(re) => {
                    if !re.is_match(request) {
                        continue;
                    }
                    let requests = a
                        .replacements
                        .iter()
                        .filter_map(|r| re.replace(request, r))
                        .collect();
                    return Some(AliasHit { alias: i, requests });
                }
                AliasMatcher::Prefix(p) => {
                    let rest = if request == p {
                        Some("")
                    } else {
                        request
                            .strip_prefix(p.as_str())
                            .filter(|r| r.starts_with('/'))
                    };
                    if let Some(rest) = rest {
                        let requests = a
                            .replacements
                            .iter()
                            .map(|r| format!("{r}{rest}"))
                            .collect();
                        return Some(AliasHit { alias: i, requests });
                    }
                }
            }
        }
        None
    }
}

/// jest's mapper substitution: `$N` becomes group N (an unmatched group becomes
/// empty).
fn substitute_groups(repl: &str, caps: &[Option<String>]) -> String {
    let b = repl.as_bytes();
    let mut out = String::with_capacity(repl.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                let n: usize = repl[i + 1..j].parse().unwrap_or(usize::MAX);
                if let Some(Some(g)) = caps.get(n) {
                    out.push_str(g);
                }
                i = j;
                continue;
            }
        }
        let ch = repl[i..].chars().next().unwrap_or('$');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// A compiled [`TestDiscovery`].
pub struct DiscoveryMatcher<'a> {
    d: &'a TestDiscovery,
    include: Vec<CompiledPattern>,
    exclude: Vec<CompiledPattern>,
    /// Representative filenames that include patterns can match, for judging
    /// whether a regex exclusion can reach files below a directory.
    probes: Vec<String>,
    /// The repository root ([`DiscoveryMatcher::rooted`]).
    repo: Option<PathBuf>,
}

impl TestDiscovery {
    /// Compiles the patterns.
    pub fn matcher(&self) -> DiscoveryMatcher<'_> {
        DiscoveryMatcher {
            d: self,
            include: self.include.iter().map(CompiledPattern::new).collect(),
            exclude: self.exclude.iter().map(CompiledPattern::new).collect(),
            probes: include_probes(self),
            repo: None,
        }
    }

    /// Lists the tests under the roots (sorted, deduplicated). Skips
    /// `node_modules` and `.git`.
    pub fn enumerate(&self) -> Vec<PathBuf> {
        let m = self.matcher();
        let mut out = Vec::new();
        for r in &self.roots {
            let mut visit = |p: &Path| {
                if m.is_test(p) {
                    out.push(p.to_path_buf());
                }
            };
            if !turborepo_trace_core::fsx::walk_files(r, &mut visit) {
                let states = FilterStates::new(&m);
                // One fallback per include alternative preserves distinct
                // include states instead of collapsing them to a max rank.
                for index in 0..self.include.len() {
                    let alternatives: Vec<Option<String>> = match &self.include[index] {
                        TestPattern::Glob(glob) => {
                            let (expanded, truncated) =
                                crate::pattern::expand_braces_capped(glob.as_str());
                            if truncated {
                                // Dropped alternatives can still match; use the raw
                                // pattern's full automaton instead of only the kept ones.
                                vec![None]
                            } else {
                                expanded.into_iter().map(Some).collect()
                            }
                        }
                        TestPattern::Regex(_) => vec![None],
                    };
                    for alt in alternatives {
                        turborepo_trace_core::fsx::walk_files_dedup(
                            r,
                            &mut |d| m.excludes_below(d),
                            &mut |d| m.include_route_filter(index, alt.as_deref(), &states, d),
                            &mut visit,
                        );
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Whether any file below the roots is a test, using the same bounded walk
    /// and include-aware recovery as [`TestDiscovery::enumerate`].
    pub(crate) fn any_test(&self) -> bool {
        let m = self.matcher();
        for r in &self.roots {
            let found = std::cell::Cell::new(false);
            let mut visit = |p: &Path| {
                if m.is_test(p) {
                    found.set(true);
                }
            };
            if !turborepo_trace_core::fsx::walk_files(r, &mut visit) {
                let states = FilterStates::new(&m);
                for index in 0..self.include.len() {
                    let alternatives: Vec<Option<String>> = match &self.include[index] {
                        TestPattern::Glob(glob) => {
                            let (expanded, truncated) =
                                crate::pattern::expand_braces_capped(glob.as_str());
                            if truncated {
                                // Dropped alternatives can still match; use the raw
                                // pattern's full automaton instead of only the kept ones.
                                vec![None]
                            } else {
                                expanded.into_iter().map(Some).collect()
                            }
                        }
                        TestPattern::Regex(_) => vec![None],
                    };
                    for alt in alternatives {
                        turborepo_trace_core::fsx::walk_files_dedup(
                            r,
                            &mut |d| m.excludes_below(d),
                            &mut |d| m.include_route_filter(index, alt.as_deref(), &states, d),
                            &mut visit,
                        );
                        if found.get() {
                            return true;
                        }
                    }
                }
            }
            if found.get() {
                return true;
            }
        }
        false
    }
}

fn include_probes(d: &TestDiscovery) -> Vec<String> {
    let mut out = Vec::new();
    for pat in &d.include {
        if let TestPattern::Glob(glob) = pat {
            for alt in crate::pattern::expand_braces(glob.as_str()) {
                let seg = alt.rsplit('/').next().unwrap_or(&alt);
                if let Some(sample) = glob_segment_sample(seg) {
                    out.push(sample);
                }
            }
        }
    }
    for ext in &d.extensions {
        out.push(format!("x.{ext}"));
    }
    out.push("x".to_string());
    out.sort();
    out.dedup();
    out
}

fn glob_segment_sample(segment: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = segment.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' | '?' => out.push('x'),
            '[' => {
                let mut class: Vec<char> = Vec::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == ']' {
                        closed = true;
                        break;
                    }
                    class.push(c);
                }
                if !closed {
                    return None;
                }
                let pick = class
                    .iter()
                    .copied()
                    .find(|c| *c != '!' && *c != '^' && *c != '-' && *c != ']')
                    .unwrap_or('x');
                out.push(pick);
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            '(' | ')' | '|' | '{' | '}' | '!' | '+' | '@' => return None,
            _ => out.push(c),
        }
    }
    (!out.is_empty()).then_some(out)
}

/// A pattern's full-matcher filter state for distinguishing and ranking
/// recovery routes.
enum FilterPattern {
    Glob(Box<GlobFilter>),
    Regex(Box<RegexFilterState>),
}

struct GlobFilter {
    raw: crate::pattern::GlobMatcher,
    alternatives: Vec<(String, crate::pattern::GlobMatcher)>,
}

struct RegexFilterState {
    dfa: Option<regex_automata::dfa::dense::DFA<Vec<u32>>>,
}

impl RegexFilterState {
    fn new(r: &JsRegex) -> Self {
        use regex_automata::dfa::{StartKind, dense};
        let text = crate::pattern::regex_automaton_text(r);
        let dfa = dense::Builder::new()
            .configure(
                dense::Config::new()
                    .start_kind(StartKind::Unanchored)
                    .dfa_size_limit(Some(1 << 20))
                    .determinize_size_limit(Some(1 << 20)),
            )
            .build(&text)
            .ok();
        Self { dfa }
    }

    /// The automaton state after reading `subject`, which determines how the
    /// regex matches every descendant path. `[1]` means the regex already
    /// matched a substring of `subject` (so every descendant matches); `[0,
    /// id]` is a DFA state; a regex no automaton can build records the
    /// subject itself so its routes are never merged.
    fn state(&self, subject: &str) -> Vec<u64> {
        use regex_automata::dfa::Automaton;
        let Some(dfa) = &self.dfa else {
            return subject_state(subject);
        };
        let input = regex_automata::Input::new(subject.as_bytes());
        let Ok(mut sid) = dfa.start_state_forward(&input) else {
            return subject_state(subject);
        };
        for &b in subject.as_bytes() {
            sid = dfa.next_state(sid, b);
            if dfa.is_quit_state(sid) {
                return subject_state(subject);
            }
            if dfa.is_match_state(sid) {
                return vec![1];
            }
        }
        vec![0, u64::from(sid.as_u32())]
    }
}

fn subject_state(subject: &str) -> Vec<u64> {
    let mut out = vec![2];
    for chunk in subject.as_bytes().chunks(8) {
        let mut word = 0u64;
        for (i, &b) in chunk.iter().enumerate() {
            word |= u64::from(b) << (8 * i);
        }
        out.push(word);
    }
    out
}

impl FilterPattern {
    fn include(p: &TestPattern) -> Self {
        match p {
            TestPattern::Glob(glob) => {
                let (expanded, truncated) = crate::pattern::expand_braces_capped(glob);
                FilterPattern::Glob(Box::new(GlobFilter {
                    raw: crate::pattern::GlobMatcher::new(glob),
                    alternatives: if truncated {
                        Vec::new()
                    } else {
                        expanded
                            .into_iter()
                            .map(|alt| {
                                let matcher = crate::pattern::GlobMatcher::new(&alt);
                                (alt, matcher)
                            })
                            .collect()
                    },
                }))
            }
            TestPattern::Regex(re) => FilterPattern::Regex(Box::new(RegexFilterState::new(re))),
        }
    }

    fn exclude(p: &TestPattern) -> Self {
        match p {
            TestPattern::Glob(glob) => FilterPattern::Glob(Box::new(GlobFilter {
                raw: crate::pattern::GlobMatcher::new(glob),
                alternatives: Vec::new(),
            })),
            TestPattern::Regex(re) => FilterPattern::Regex(Box::new(RegexFilterState::new(re))),
        }
    }

    /// Rank a glob filter with its full matcher semantics; regex filters are
    /// ranked by the caller.
    fn rank(&self, alt: Option<&str>, subject: &str) -> Option<usize> {
        match self {
            FilterPattern::Glob(glob) => match alt {
                Some(alt) => glob
                    .alternatives
                    .iter()
                    .find(|(candidate, _)| candidate == alt)
                    .map_or_else(
                        || glob.raw.rank(subject),
                        |(_, matcher)| matcher.rank(subject),
                    ),
                None => glob.raw.rank(subject),
            },
            FilterPattern::Regex(_) => None,
        }
    }

    fn state(&self, subject: &str) -> Vec<u64> {
        match self {
            FilterPattern::Glob(glob) => glob.raw.state(subject),
            FilterPattern::Regex(re) => re.state(subject),
        }
    }
}

/// The per-pattern filter states of one discovery, built only for a recovery
/// walk.
struct FilterStates {
    include: Vec<FilterPattern>,
    exclude: Vec<FilterPattern>,
}

impl FilterStates {
    fn new(m: &DiscoveryMatcher<'_>) -> Self {
        Self {
            include: m.d.include.iter().map(FilterPattern::include).collect(),
            exclude: m.d.exclude.iter().map(FilterPattern::exclude).collect(),
        }
    }
}

/// The spelling of `path` a compiled pattern matches: relative to the glob
/// base for globs with a base, absolute otherwise.
fn pattern_subject<'a>(p: &CompiledPattern, abs: &'a str, rel: &'a Option<String>) -> &'a str {
    match (p.is_glob(), rel) {
        (true, Some(r)) => r.as_str(),
        _ => abs,
    }
}

impl DiscoveryMatcher<'_> {
    /// Names the repository root (absolute, real), for a matcher that is asked
    /// outside [`turborepo_trace_core::fsx::with_fs`]: where the part of a path
    /// starts that is the repository's ([`DiscoveryMatcher::candidate`]).
    pub fn rooted(mut self, repo: &Path) -> Self {
        self.repo = Some(repo.to_path_buf());
        self
    }

    /// Where the repository's part of `path` starts.
    fn local_offset(&self, path: &Path) -> usize {
        match &self.repo {
            Some(r) => turborepo_trace_core::fs::shared_prefix(r, path),
            None => turborepo_trace_core::fsx::local_offset(path),
        }
    }

    /// `path` (absolute) as text and the path from the glob base on, when the
    /// file can be a test of this project at all: it is below a root, not
    /// in an installed package, and has one of the extensions.
    /// Whether a file below `dir` is excluded by a universal suffix pattern
    /// (`.../**`) that rejects all of its descendants, so a fallback walk can
    /// safely prune it.
    fn excludes_below(&self, dir: &Path) -> bool {
        let probe = dir.join(match self.d.extensions.first() {
            Some(ext) => format!("x.{ext}"),
            None => "x".to_string(),
        });
        let Some((abs, rel)) = self.candidate(&probe) else {
            return false;
        };
        self.d
            .exclude
            .iter()
            .zip(&self.exclude)
            .any(|(raw, p)| match raw {
                TestPattern::Glob(s) if s == "**" || s.ends_with("/**") => {
                    match (p.is_glob(), &rel) {
                        (true, Some(r)) => p.matches(r),
                        _ => p.matches(&abs),
                    }
                }
                _ => false,
            })
    }

    fn include_route_filter(
        &self,
        index: usize,
        alt: Option<&str>,
        states: &FilterStates,
        dir: &Path,
    ) -> Option<turborepo_trace_core::fsx::RouteFilter> {
        let Some((abs, rel)) = self.subject(dir) else {
            return Some(turborepo_trace_core::fsx::RouteFilter::rank_only(0));
        };
        let (raw, p) = self.d.include.get(index).zip(self.include.get(index))?;
        let include_subject = pattern_subject(p, &abs, &rel);
        let include_filter = states.include.get(index)?;
        let rank = match raw {
            TestPattern::Glob(_) => include_filter.rank(alt, include_subject)?,
            TestPattern::Regex(re) => regex_prefix_rank(re.source(), re.flags(), include_subject)?,
        };
        const RANK_SCALE: usize = 1024;
        let mut penalty = 0usize;
        for (i, (raw, p)) in self.d.exclude.iter().zip(&self.exclude).enumerate() {
            let subject = pattern_subject(p, &abs, &rel);
            match raw {
                TestPattern::Glob(_) => {
                    if let Some(progress) =
                        states.exclude.get(i).and_then(|e| e.rank(None, subject))
                    {
                        penalty = penalty.max(progress.min(RANK_SCALE - 1));
                    }
                }
                TestPattern::Regex(_) => {
                    if self
                        .probes
                        .iter()
                        .any(|probe| p.matches(&format!("{subject}/{probe}")))
                    {
                        penalty = RANK_SCALE - 1;
                    }
                }
            }
        }
        let rank = rank.saturating_mul(RANK_SCALE) + (RANK_SCALE - 1 - penalty);

        let mut state = Vec::new();
        let mut push = |part: Vec<u64>| {
            state.push(part.len() as u64);
            state.extend(part);
        };
        push(include_filter.state(include_subject));
        for (i, p) in self.exclude.iter().enumerate() {
            let subject = pattern_subject(p, &abs, &rel);
            push(states.exclude.get(i)?.state(subject));
        }
        Some(turborepo_trace_core::fsx::RouteFilter::new(rank, state))
    }

    fn subject(&self, path: &Path) -> Option<(String, Option<String>)> {
        if !self.d.roots.iter().any(|r| path.starts_with(r)) {
            return None;
        }
        // The path as text, cut where the repository's part starts. The offset is one
        // of the path's bytes: a name that is not UTF-8 is replaced on each
        // side of it.
        use turborepo_trace_core::os::OsStrExt;
        let raw = path.as_os_str().as_bytes();
        let cut = self.local_offset(path).min(raw.len());
        let above = String::from_utf8_lossy(&raw[..cut]);
        let abs = turborepo_trace_core::fs::graph_path(Path::new(&format!(
            "{above}{}",
            String::from_utf8_lossy(&raw[cut..])
        )))
        .into_owned();
        // An installed package: for jest by the whole path (its file map leaves out a
        // checkout below a `node_modules` directory), for every other runner by the
        // part of the path that is the repository's.
        let from = if self.d.absolute { 0 } else { above.len() };
        if abs[from..].contains("/node_modules/") {
            return None;
        }
        let rel = self
            .d
            .glob_base
            .as_ref()
            .and_then(|b| path.strip_prefix(b).ok())
            .map(|r| turborepo_trace_core::fs::graph_path(r).into_owned());
        Some((abs, rel))
    }

    fn candidate(&self, path: &Path) -> Option<(String, Option<String>)> {
        let (abs, rel) = self.subject(path)?;
        if !self.d.extensions.is_empty() {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !self.d.extensions.iter().any(|e| e == ext) {
                return None;
            }
        }
        Some((abs, rel))
    }

    /// Whether `path` (absolute) is a test of this project.
    ///
    /// A glob with a base is matched against the path from the base on (vitest,
    /// pytest). Every other pattern is matched against the absolute path,
    /// as jest and Playwright match it: the directories the checkout lies
    /// below are part of what a pattern sees ([`crate::location`]).
    pub fn is_test(&self, path: &Path) -> bool {
        let Some((abs, rel)) = self.candidate(path) else {
            return false;
        };
        let subject = |p: &CompiledPattern| -> &str {
            match (p.is_glob(), &rel) {
                (true, Some(r)) => r.as_str(),
                _ => abs.as_str(),
            }
        };
        self.include.iter().any(|p| p.matches(subject(p)))
            && !self.exclude.iter().any(|p| p.matches(subject(p)))
    }

    /// Whether a pattern that leaves files out matches `path` (absolute), a
    /// file below the project's roots: for jest such a file is no part of
    /// the file map (no test, no mock, no module).
    pub fn left_out(&self, path: &Path) -> bool {
        if !self.d.roots.iter().any(|r| path.starts_with(r)) {
            return false;
        }
        let abs = turborepo_trace_core::fs::graph_path(path);
        let rel = self
            .d
            .glob_base
            .as_ref()
            .and_then(|b| path.strip_prefix(b).ok())
            .map(|r| turborepo_trace_core::fs::graph_path(r).into_owned());
        self.exclude.iter().any(|p| match (p.is_glob(), &rel) {
            (true, Some(r)) => p.matches(r),
            _ => p.matches(&abs),
        })
    }
}

/// Longest literal path prefix of a regex, used to rank fallback directory
/// routes when the include is a regex rather than a glob.
/// Ranks a directory prefix using the regex's literal leading path segments;
/// case-insensitive patterns compare lowercase segments.
fn regex_prefix_rank(source: &str, flags: &str, subject: &str) -> Option<usize> {
    regex_alternatives(source)
        .into_iter()
        .filter_map(|alt| regex_alternative_rank(alt, flags, subject))
        .max()
}

fn regex_alternative_rank(source: &str, flags: &str, subject: &str) -> Option<usize> {
    let prefix = regex_literal_segments(source);
    if prefix.segments.is_empty() {
        return Some(0);
    }
    let mut literals = prefix.segments;
    if prefix.partial_tail
        && let Some(last) = literals.last_mut()
    {
        last.push('*');
    }
    let lower_subject;
    let subject = if flags.contains('i') {
        for literal in &mut literals {
            *literal = literal.to_lowercase();
        }
        lower_subject = subject.to_lowercase();
        lower_subject.as_str()
    } else {
        subject
    };
    let mut body = literals.join("/");
    if prefix.anchored && prefix.leading_separator {
        body.insert(0, '/');
    }
    let pattern = if prefix.anchored {
        format!("{body}/**")
    } else {
        format!("**/{body}/**")
    };
    crate::pattern::prefix_rank(&pattern, subject).or_else(|| (!prefix.anchored).then_some(0))
}

/// Splits `source` at top-level `|` alternatives, keeping groups, character
/// classes and escapes intact.
fn regex_alternatives(source: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut in_class = false;
    let mut escaped = false;
    for (i, c) in source.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '(' if !in_class => depth += 1,
            ')' if !in_class => depth = depth.saturating_sub(1),
            '|' if !in_class && depth == 0 => {
                out.push(&source[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&source[start..]);
    out
}

struct RegexLiteralPrefix {
    anchored: bool,
    leading_separator: bool,
    segments: Vec<String>,
    partial_tail: bool,
}

struct PrefixBuilder {
    segments: Vec<String>,
    current: String,
    leading: Option<bool>,
    ended_with_separator: bool,
}

impl PrefixBuilder {
    fn literal(&mut self, c: char) {
        if self.leading.is_none() {
            self.leading = Some(false);
        }
        push_glob_literal(&mut self.current, c);
        self.ended_with_separator = false;
    }

    fn wildcard(&mut self) {
        if self.leading.is_none() {
            self.leading = Some(false);
        }
        self.current.push('*');
        self.ended_with_separator = false;
    }

    fn separator(&mut self) {
        if self.leading.is_none() {
            self.leading = Some(true);
        }
        if !self.current.is_empty() {
            self.segments.push(std::mem::take(&mut self.current));
        }
        self.ended_with_separator = true;
    }

    fn optional_separator(&mut self) {
        if !self.current.is_empty() {
            self.segments.push(std::mem::take(&mut self.current));
        }
    }
}

fn regex_literal_segments(source: &str) -> RegexLiteralPrefix {
    let mut source = source;
    let anchored = if let Some(rest) = source.strip_prefix('^') {
        source = rest;
        true
    } else {
        false
    };
    let end_anchored = if let Some(rest) = source.strip_suffix('$') {
        source = rest;
        true
    } else {
        false
    };
    let mut builder = PrefixBuilder {
        segments: Vec::new(),
        current: String::new(),
        leading: None,
        ended_with_separator: false,
    };
    let mut stopped = false;
    let mut optional_tail = false;
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let Some(next) = chars.next() else {
                stopped = true;
                break;
            };
            match next {
                '/' => {
                    if separator_optional(&mut chars) {
                        builder.optional_separator();
                        stopped = true;
                        optional_tail = true;
                        break;
                    }
                    builder.separator();
                }
                'x' | 'u' => {
                    let digits = if next == 'x' { 2 } else { 4 };
                    if consume_regex_escape_hex(&mut chars, digits) == Some(u32::from('/')) {
                        if separator_optional(&mut chars) {
                            builder.optional_separator();
                            stopped = true;
                            optional_tail = true;
                            break;
                        }
                        builder.separator();
                    } else {
                        builder.wildcard();
                    }
                }
                'p' | 'P' => {
                    if chars.peek() == Some(&'{') {
                        consume_until(&mut chars, '}');
                    } else {
                        chars.next();
                    }
                    builder.wildcard();
                }
                'c' | 'k' => {
                    match chars.peek() {
                        Some('{') => consume_until(&mut chars, '}'),
                        Some('<') => consume_until(&mut chars, '>'),
                        _ => {
                            chars.next();
                        }
                    }
                    builder.wildcard();
                }
                _ if next.is_ascii_alphanumeric() => {
                    if next.is_ascii_digit() {
                        while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                            chars.next();
                        }
                    }
                    builder.wildcard();
                }
                _ => builder.literal(next),
            }
            continue;
        }
        if c == '/' {
            if separator_optional(&mut chars) {
                builder.optional_separator();
                stopped = true;
                optional_tail = true;
                break;
            }
            builder.separator();
            continue;
        }
        if matches!(
            c,
            '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$'
        ) {
            stopped = true;
            break;
        }
        builder.literal(c);
    }
    if !stopped && !builder.current.is_empty() {
        builder.segments.push(std::mem::take(&mut builder.current));
    }
    let partial_tail =
        optional_tail || (!stopped && !end_anchored && !builder.ended_with_separator);
    RegexLiteralPrefix {
        anchored,
        leading_separator: builder.leading.unwrap_or(false),
        segments: builder.segments,
        partial_tail,
    }
}

/// Consumes the rest of a `\x`/`\u` escape: either a `{...}` group or up to
/// `digits` hexadecimal digits, returning its code point when valid.
fn consume_regex_escape_hex(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    digits: usize,
) -> Option<u32> {
    if chars.peek() == Some(&'{') {
        chars.next();
        let mut value = 0u32;
        let mut count = 0usize;
        let mut valid = true;
        for c in chars.by_ref() {
            if c == '}' {
                return (count > 0 && valid).then_some(value);
            }
            match c.to_digit(16) {
                Some(d) if valid => match value.checked_mul(16).and_then(|v| v.checked_add(d)) {
                    Some(v) => {
                        value = v;
                        count += 1;
                    }
                    None => valid = false,
                },
                _ => valid = false,
            }
        }
        None
    } else {
        let mut value = 0u32;
        let mut count = 0usize;
        for _ in 0..digits {
            let Some(&c) = chars.peek() else {
                break;
            };
            let Some(d) = c.to_digit(16) else {
                break;
            };
            chars.next();
            value = value.checked_mul(16)?.checked_add(d)?;
            count += 1;
        }
        (count > 0).then_some(value)
    }
}

fn consume_until(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, close: char) {
    for c in chars.by_ref() {
        if c == close {
            break;
        }
    }
}

/// Whether the characters after a separator quantifier make that separator
/// optional (`?`, `*`, or `{0,...}`).
fn separator_optional(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> bool {
    match chars.peek() {
        Some('?') | Some('*') => true,
        Some('{') => {
            let mut look = chars.clone();
            look.next();
            let mut digits = String::new();
            while let Some(&c) = look.peek() {
                if c.is_ascii_digit() {
                    digits.push(c);
                    look.next();
                } else {
                    break;
                }
            }
            if digits.is_empty() {
                return false;
            }
            let zero = digits.chars().all(|c| c == '0');
            zero && matches!(look.peek(), Some('}') | Some(','))
        }
        _ => false,
    }
}

/// Appends a regex-literal character to a glob pattern with any glob syntax
/// escaped, so the recovery matcher treats it literally.
fn push_glob_literal(out: &mut String, c: char) {
    if matches!(
        c,
        '\\' | '*' | '?' | '[' | ']' | '{' | '}' | '(' | ')' | '+' | '@' | '!' | '|'
    ) {
        out.push('\\');
    }
    out.push(c);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapper_groups_and_prefix_aliases() {
        let r = ResolutionOverrides {
            aliases: vec![
                Alias {
                    matcher: AliasMatcher::Regex(JsRegex::new(r"^@app/(.*)/(.*)$", "")),
                    replacements: vec!["/r/src/$1/lib/$2".into(), "/r/fallback/$2$9".into()],
                    source: "moduleNameMapper",
                },
                Alias {
                    matcher: AliasMatcher::Prefix("@".into()),
                    replacements: vec!["/r/src".into()],
                    source: "resolve.alias",
                },
            ],
            ..ResolutionOverrides::default()
        };
        let h = r.apply("@app/ui/button").unwrap();
        assert_eq!(h.alias, 0);
        assert_eq!(h.requests, ["/r/src/ui/lib/button", "/r/fallback/button"]);
        assert_eq!(r.apply("@/x/y").unwrap().requests, ["/r/src/x/y"]);
        assert_eq!(r.apply("@").unwrap().requests, ["/r/src"]);
        assert!(r.apply("@scope/pkg").is_none());
        assert!(r.apply("lodash").is_none());
    }

    /// The offset of the repository's part is one of the path's bytes: a
    /// directory name that is not UTF-8, above the root or inside, is
    /// replaced on each side of it (the lossy text is longer than the path,
    /// and the offset fell into one of its characters).
    #[test]
    fn enumerate_keeps_the_third_filtered_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("**/*.test.ts".into())],
            exclude: vec![
                TestPattern::Glob("**/third/*".into()),
                TestPattern::Glob("**/a/**".into()),
                TestPattern::Glob("**/b/a0/**".into()),
                TestPattern::Glob("**/b/a1/**".into()),
                TestPattern::Glob("**/b/a2/**".into()),
                TestPattern::Glob("**/b/a3/**".into()),
                TestPattern::Glob("**/b/a4/**".into()),
                TestPattern::Glob("**/b/a5/**".into()),
            ],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| { p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts") }),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_keeps_an_include_only_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("**/b/third/**/*.test.ts".into())],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_keeps_third_alias_with_file_level_exclusions() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let mut exclude = vec![
            TestPattern::Glob("**/third/*".into()),
            TestPattern::Glob("**/a/**".into()),
        ];
        for i in 0..6 {
            exclude.push(TestPattern::Glob(format!("**/b/a{i}/**/*.test.ts")));
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("**/*.test.ts".into())],
            exclude,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_keeps_third_alias_with_brace_include() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob(
                "{unused,src/b/third}/**/*.test.ts".into(),
            )],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_preserves_distinct_include_states_across_aliases() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        std::fs::write(root.join("d5/bar.test.js"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into(), "js".into()],
            include: vec![
                TestPattern::Glob("**/b/third/**/*.test.ts".into()),
                TestPattern::Glob("**/a/third/**/*.test.js".into()),
            ],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/a/third/next/next/next/next/next/bar.test.js")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_keeps_regex_include_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Regex(JsRegex::new(
                r"b/third/.*\.test\.ts$",
                "",
            ))],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_keeps_third_alias_with_regex_exclusion() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let mut exclude = vec![
            TestPattern::Glob("**/third/*".into()),
            TestPattern::Regex(JsRegex::new("/a/", "")),
        ];
        for i in 0..6 {
            exclude.push(TestPattern::Glob(format!("**/b/a{i}/**")));
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("**/*.test.ts".into())],
            exclude,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_preserves_brace_alternative_states() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into(), "js".into()],
            include: vec![TestPattern::Glob(
                "**/{a/third/**/*.test.js,b/third/**/*.test.ts}".into(),
            )],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_keeps_ignore_case_regex_include_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Regex(JsRegex::new(
                r"b/THIRD/.*\.test\.ts$",
                "i",
            ))],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_keeps_third_alias_with_file_regex_exclusions() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("**/*.test.ts".into())],
            exclude: vec![
                TestPattern::Regex(JsRegex::new("/a/", "")),
                TestPattern::Regex(JsRegex::new(r"a[0-5]/.*\.test\.ts$", "")),
            ],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    /// A filename-specific regex exclusion can match one alias route's files
    /// and not another's even when the directory rank is the same. Recovery
    /// must not let the excluded route memoize the shared canonical directory
    /// for the accepted route.
    #[test]
    fn enumerate_keeps_third_alias_with_filename_regex_exclusions() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("**/*.test.ts".into())],
            exclude: vec![
                TestPattern::Regex(JsRegex::new("/a/", "")),
                TestPattern::Regex(JsRegex::new(r"a[0-5]/.*foo\.test\.ts$", "")),
            ],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    /// An extglob whose alternatives span path segments must be matched with
    /// the full glob semantics during recovery, not split at `/`.
    #[test]
    fn enumerate_keeps_extglob_include_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob(
                "src/@(a/third|b/third)/**/*.test.ts".into(),
            )],
            exclude: vec![TestPattern::Glob("**/a/**".into())],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    /// A replay route stopped at a link cycle must be reported incomplete so
    /// filter-aware recovery can walk deeper spellings through the loop.
    #[test]
    fn enumerate_and_any_test_recover_loop_spellings_after_cycle_pruned_replay() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("foo.test.ts"), "test").unwrap();
        turborepo_trace_core::os::symlink(".", src.join("loop")).unwrap();
        let d = TestDiscovery {
            roots: vec![src.clone()],
            glob_base: Some(src.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("loop/loop/loop/loop/*.test.ts".into())],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &src.join("loop/loop/loop/loop/foo.test.ts")),
            "{tests:?}"
        );
        assert!(turborepo_trace_core::fsx::with_fs(&fs, || d.any_test()));
    }

    /// Recovery deduplication must preserve remaining depth: a deeper route
    /// to the same real directory and filter state must not suppress a later
    /// shallower route that can reach descendants beyond `MAX_DEPTH`.
    #[test]
    fn enumerate_and_any_test_preserve_remaining_depth_in_recovery() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let target = root.join("target");
        let mut deep = target.clone();
        for _ in 0..10 {
            deep = deep.join("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("foo.test.ts"), "test").unwrap();
        let mut chain = src.clone();
        for _ in 0..55 {
            chain = chain.join("a");
        }
        std::fs::create_dir_all(&chain).unwrap();
        turborepo_trace_core::os::symlink(&target, chain.join("to_t")).unwrap();
        turborepo_trace_core::os::symlink(&target, src.join("z")).unwrap();
        turborepo_trace_core::os::symlink(".", src.join("loop")).unwrap();
        let d = TestDiscovery {
            roots: vec![src.clone()],
            glob_base: Some(src.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("loop/loop/loop/loop/**/*.test.ts".into())],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        let mut expected = src.join("loop/loop/loop/loop/z");
        for _ in 0..10 {
            expected = expected.join("d");
        }
        expected.push("foo.test.ts");
        assert!(tests.iter().any(|p| p == &expected), "{tests:?}");
        assert!(turborepo_trace_core::fsx::with_fs(&fs, || d.any_test()));
    }

    /// A hexadecimal regex escape must be consumed as one escape, not split
    /// into `x` plus literal digits, when deriving a recovery prefix.
    #[test]
    fn enumerate_keeps_hex_escape_regex_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let src = root.join("src");
        let third = src.join("third");
        std::fs::create_dir_all(third.join("next")).unwrap();
        std::fs::write(third.join("next/foo.test.ts"), "test").unwrap();
        turborepo_trace_core::os::symlink(".", src.join("loop")).unwrap();
        let pattern = format!(
            "^{}/src/loop/loop/loop/loop/\\x74hird/",
            regex_escape(root.to_string_lossy().as_ref())
        );
        let d = TestDiscovery {
            roots: vec![src.clone()],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Regex(JsRegex::new(&pattern, ""))],
            absolute: true,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &src.join("loop/loop/loop/loop/third/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    /// Brace alternatives dropped by the expansion cap must remain eligible
    /// during recovery by falling back to the raw pattern's full matcher.
    #[test]
    fn enumerate_and_any_test_keep_dropped_brace_alternatives_in_recovery() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("foo.test.ts"), "test").unwrap();
        turborepo_trace_core::os::symlink(".", src.join("loop")).unwrap();
        let d = TestDiscovery {
            roots: vec![src.clone()],
            glob_base: Some(src.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob(
                "{a,b,c,d,loop}/{a,b,c,d,loop}/{a,b,c,d,loop}/{a,b,c,d,loop}/*.test.ts".into(),
            )],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &src.join("loop/loop/loop/loop/foo.test.ts")),
            "{tests:?}"
        );
        assert!(turborepo_trace_core::fsx::with_fs(&fs, || d.any_test()));
    }

    /// An optional escaped separator must not become a mandatory path segment
    /// in the recovery prefix.
    #[test]
    fn enumerate_and_any_test_keep_optional_separator_in_regex_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let src = root.join("src");
        let loopthird = src.join("loopthird");
        std::fs::create_dir_all(loopthird.join("next")).unwrap();
        std::fs::write(loopthird.join("next/foo.test.ts"), "test").unwrap();
        turborepo_trace_core::os::symlink(".", src.join("loop")).unwrap();
        let pattern = format!(
            "^{}/loop/loop/loop/loop/loop\\/?third/",
            regex_escape(src.to_string_lossy().as_ref())
        );
        let d = TestDiscovery {
            roots: vec![src.clone()],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Regex(JsRegex::new(&pattern, ""))],
            absolute: true,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &src.join("loop/loop/loop/loop/loopthird/next/foo.test.ts")),
            "{tests:?}"
        );
        assert!(turborepo_trace_core::fsx::with_fs(&fs, || d.any_test()));
    }

    /// A hex escape encoding `/` must keep splitting recovery segments rather
    /// than becoming a wildcard that prunes the real directory.
    #[test]
    fn enumerate_keeps_escaped_separator_regex_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let src = root.join("src");
        let third = src.join("third");
        std::fs::create_dir_all(third.join("next")).unwrap();
        std::fs::write(third.join("next/foo.test.ts"), "test").unwrap();
        turborepo_trace_core::os::symlink(".", src.join("loop")).unwrap();
        let pattern = format!(
            "^{}/loop/loop/loop/loop\\x2fthird/",
            regex_escape(src.to_string_lossy().as_ref())
        );
        let d = TestDiscovery {
            roots: vec![src.clone()],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Regex(JsRegex::new(&pattern, ""))],
            absolute: true,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &src.join("loop/loop/loop/loop/third/next/foo.test.ts")),
            "{tests:?}"
        );
        assert!(turborepo_trace_core::fsx::with_fs(&fs, || d.any_test()));
    }

    #[test]
    fn regex_prefix_rank_preserves_escaped_separators() {
        let expected = regex_prefix_rank("^/r/src/loop/third/", "", "/r/src/loop/third");
        assert!(expected.is_some());
        for pattern in [
            r"^/r/src/loop\x2fthird/",
            r"^/r/src/loop\x2Fthird/",
            r"^/r/src/loop\u002fthird/",
            r"^/r/src/loop\u{2f}third/",
            r"^/r/src/loop\/third/",
        ] {
            assert_eq!(
                regex_prefix_rank(pattern, "", "/r/src/loop/third"),
                expected,
                "{pattern}"
            );
        }
        assert!(regex_prefix_rank(r"^/r/src/loop/\x74hird/", "", "/r/src/loop/third").is_some());
        for pattern in [
            r"^/r/src/loop\/?third/",
            r"^/r/src/loop\x2f?third/",
            r"^/r/src/loop\u002f{0,1}third/",
        ] {
            assert!(
                regex_prefix_rank(pattern, "", "/r/src/loopthird").is_some(),
                "{pattern}"
            );
            assert!(
                regex_prefix_rank(pattern, "", "/r/src/loop/third").is_some(),
                "{pattern}"
            );
        }
    }

    /// A regex literal directory containing glob metacharacters must keep
    /// being matched literally after recovery turns its literal segments into
    /// a glob.
    #[test]
    fn enumerate_keeps_literal_bracket_regex_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third[case]"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let pattern = format!(
            "^{}/src/b/third\\[case\\]/",
            regex_escape(root.to_string_lossy().as_ref())
        );
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Regex(JsRegex::new(&pattern, ""))],
            absolute: true,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third[case]/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn any_test_uses_include_aware_alias_recovery() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/custom.custom.ts"), "test").unwrap();
        std::fs::write(root.join("src/control.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("**/b/third/**/*.custom.ts".into())],
            absolute: true,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        assert!(turborepo_trace_core::fsx::with_fs(&fs, || d.any_test()));
    }

    fn regex_escape(s: &str) -> String {
        let mut out = String::new();
        for c in s.chars() {
            if c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-') {
                out.push(c);
            } else {
                out.push('\\');
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn enumerate_keeps_anchored_regex_partial_segment_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let pattern = format!(
            "^{}/src/b/thir",
            regex_escape(root.to_string_lossy().as_ref())
        );
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Regex(JsRegex::new(&pattern, ""))],
            absolute: true,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_keeps_semantic_regex_escape_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let pattern = format!(
            r"^{}/src/b/thir\w/.*\.test\.ts$",
            regex_escape(root.to_string_lossy().as_ref())
        );
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Regex(JsRegex::new(&pattern, ""))],
            absolute: true,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    /// An anchored regex include with top-level alternatives must not treat
    /// only the first alternative's literal prefix as mandatory: the second
    /// alternative can match the accepted route even when the first cannot.
    #[test]
    fn enumerate_keeps_anchored_regex_alternative_alias_route() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let escaped = regex_escape(root.to_string_lossy().as_ref());
        let pattern = format!("^{escaped}/unused/|^{escaped}/src/b/third/");
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Regex(JsRegex::new(&pattern, ""))],
            absolute: true,
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn enumerate_keeps_third_alias_with_deep_glob_file_exclusion() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["src", "shared", "d0", "d1", "d2", "d3", "d4", "d5"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("d5/foo.test.ts"), "test").unwrap();
        for alias in ["a", "b"] {
            turborepo_trace_core::os::symlink("../shared", root.join(format!("src/{alias}")))
                .unwrap();
        }
        for sibling in ["a0", "a1", "a2", "a3", "a4", "a5", "third"] {
            turborepo_trace_core::os::symlink("../d0", root.join("shared").join(sibling)).unwrap();
        }
        for i in 0..5 {
            turborepo_trace_core::os::symlink(
                format!("../d{}", i + 1),
                root.join(format!("d{i}/next")),
            )
            .unwrap();
        }
        let d = TestDiscovery {
            roots: vec![root.join("src")],
            glob_base: Some(root.clone()),
            extensions: vec!["ts".into()],
            include: vec![TestPattern::Glob("**/*.test.ts".into())],
            exclude: vec![
                TestPattern::Glob("**/a/**".into()),
                TestPattern::Glob("**/b/a[0-5]/next/next/next/next/next/*.test.ts".into()),
            ],
            ..TestDiscovery::default()
        };
        let fs = std::sync::Arc::new(turborepo_trace_core::fs::DirCache::new());
        let tests = turborepo_trace_core::fsx::with_fs(&fs, || d.enumerate());
        assert!(
            tests
                .iter()
                .any(|p| p == &root.join("src/b/third/next/next/next/next/next/foo.test.ts")),
            "{tests:?}"
        );
    }

    #[test]
    fn a_name_that_is_not_utf8_is_matched_like_any_other() {
        use std::ffi::OsStr;

        use turborepo_trace_core::os::OsStrExt;
        let repo = PathBuf::from(OsStr::from_bytes(
            b"/ci/\xff\xff\xff\xff\xff\xff\xff\xff/repo",
        ));
        let d = TestDiscovery {
            roots: vec![repo.clone()],
            include: vec![
                TestPattern::Glob("**/*.test.js".into()),
                TestPattern::Regex(JsRegex::new("/checks/.*[.]js$", "")),
            ],
            exclude: vec![TestPattern::Regex(JsRegex::new("/node_modules/", ""))],
            ..TestDiscovery::default()
        };
        let m = d.matcher().rooted(&repo);
        assert!(m.is_test(&repo.join("src/a.test.js")));
        assert!(m.is_test(&repo.join("checks/a.js")));
        assert!(!m.is_test(&repo.join("src/a.js")));
        assert!(!m.is_test(&repo.join("node_modules/x/a.test.js")));
        let inside = repo.join(OsStr::from_bytes(b"s\xffrc/a.test.js"));
        assert!(m.is_test(&inside));
    }

    /// jest matches absolute paths: a pattern sees the directories the checkout
    /// lies below, on the side that makes a file a test and on the side
    /// that leaves it out.
    #[test]
    fn patterns_are_matched_against_the_absolute_path() {
        let at = |repo: &str| {
            let repo = Path::new(repo);
            let d = TestDiscovery {
                roots: vec![repo.to_path_buf()],
                include: vec![
                    TestPattern::Glob("**/repo/a/checks/**/*.js".into()),
                    TestPattern::Regex(JsRegex::new("repo/b/checks/.*[.]js$", "")),
                ],
                exclude: vec![
                    TestPattern::Regex(JsRegex::new("/node_modules/", "")),
                    TestPattern::Regex(JsRegex::new("cmp", "")),
                ],
                absolute: true,
                ..TestDiscovery::default()
            };
            let m = d.matcher().rooted(repo);
            ["a/checks/one.js", "b/checks/one.js", "c/checks/one.js"]
                .map(|rel| m.is_test(&repo.join(rel)))
        };
        assert_eq!(at("/work/repo"), [true, true, false]);
        // Elsewhere the patterns name nothing.
        assert_eq!(at("/work/other"), [false, false, false]);
        // `cmp` above the root leaves every file out, as it does in jest.
        assert_eq!(at("/vercel/cmp/repo"), [false, false, false]);
        // So does a checkout below `node_modules`, for jest.
        assert_eq!(at("/ci/node_modules/repo"), [false, false, false]);
    }

    /// A runner that searches below its own root (vitest, Playwright) finds the
    /// tests of a checkout below a `node_modules` directory.
    #[test]
    fn a_checkout_below_node_modules_has_tests_for_a_runner_that_matches_from_its_root() {
        let repo = Path::new("/ci/node_modules/x");
        let d = TestDiscovery {
            roots: vec![repo.to_path_buf()],
            include: vec![TestPattern::Glob("**/*.test.js".into())],
            glob_base: Some(repo.to_path_buf()),
            ..TestDiscovery::default()
        };
        let m = d.matcher().rooted(repo);
        assert!(m.is_test(&repo.join("src/a.test.js")));
        assert!(!m.is_test(&repo.join("node_modules/p/a.test.js")));
    }

    /// A vite regex alias replaces the matched part of the request
    /// (`String.replace`), and a negative lookahead excludes requests
    /// exactly.
    #[test]
    fn vite_regex_aliases_replace_the_match() {
        let alias = |re: &str, to: &str| Alias {
            matcher: AliasMatcher::Replace(JsRegex::new(re, "")),
            replacements: vec![to.into()],
            source: "resolve.alias",
        };
        let r = ResolutionOverrides {
            aliases: vec![
                alias(r"^#/(?!(?:app/routes\.mjs|lib/valid\.mjs)$)(.*)$", "/r/$1"),
                alias(r"^next/font/(?:local|google)$", "/r/test/font-stub.ts"),
                alias(r"^~", "/r/src"),
            ],
            ..ResolutionOverrides::default()
        };
        assert_eq!(r.apply("#/lib/util").unwrap().requests, ["/r/lib/util"]);
        // Excluded by the lookahead: not aliased at all.
        assert!(r.apply("#/app/routes.mjs").is_none());
        assert_eq!(
            r.apply("next/font/google").unwrap().requests,
            ["/r/test/font-stub.ts"]
        );
        assert!(r.apply("next/font/other").is_none());
        // An unanchored match keeps the rest of the request.
        assert_eq!(r.apply("~/a/b").unwrap().requests, ["/r/src/a/b"]);
    }
}
