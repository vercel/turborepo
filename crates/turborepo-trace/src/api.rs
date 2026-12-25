//! The typed API of `turbo trace`: a request in, a report out.

use std::{collections::BTreeMap, fmt, io::Write, path::PathBuf, str::FromStr, sync::Arc};

use serde::{Deserialize, Serialize};
use turbopath::AbsoluteSystemPath;
use turborepo_scm::SCM;
use turborepo_trace_graph::{
    Cause, ChangeList, ChangeSource, EntryResult, GivenChanges, GraphView, Verdict,
};
use turborepo_trace_store::Graph;

use crate::{
    Error,
    adapter::{Packages, ScmChanges, members, package_name},
    affected::{ProductInput, ProductMode, ProductOutput},
    graph::GraphLoc,
    selection::{Document, Run},
};

/// What turbo knows about the repository (from its `Run`, which the caller
/// may drop once these are taken).
pub struct Repo<'a> {
    /// The repository root (`run.repo_root()`).
    pub root: &'a AbsoluteSystemPath,
    /// The invocation directory: relative paths in a request are relative to
    /// it.
    pub cwd: &'a AbsoluteSystemPath,
    /// From the package graph (`Packages::new(run.pkg_dep_graph())`): the
    /// JavaScript workspace members, and the package names of the report.
    pub packages: &'a Packages,
    /// The SCM layer (`run.scm()`): the changed files.
    pub scm: &'a SCM,
    /// The root `turbo.json` turbo reads (`run.opts().repo_opts
    /// .root_turbo_json_path`, `--root-turbo-json`). The trace reads
    /// `<root>/turbo.json` (or `turbo.jsonc`) only: with another one,
    /// `affected` selects every test ([`Reason::AllTestsChanged`]), and `why`
    /// and `lint` fail.
    pub root_turbo_json: &'a AbsoluteSystemPath,
    /// turbo's local cache directory (`run.opts().cache_opts.cache_dir`,
    /// resolved against the root). The command writes there itself (the
    /// graph's transport), so when it is inside the repository, the cache
    /// entries in it are no changes of the repository, as the graph
    /// directory's files are not.
    pub cache_dir: &'a AbsoluteSystemPath,
}

/// Why the trace cannot read the repository's task configuration as turbo
/// does, if it cannot: a root `turbo.json` other than `<root>/turbo.json` or
/// `<root>/turbo.jsonc` (`--root-turbo-json`).
fn unsupported_config(repo: &Repo<'_>) -> Option<String> {
    let default = ["turbo.json", "turbo.jsonc"].iter().any(|name| {
        repo.root.join_component(name).as_std_path() == repo.root_turbo_json.as_std_path()
    });
    (!default).then(|| {
        format!(
            "the root turbo.json is {} (--root-turbo-json), and the trace reads only {}",
            repo.root_turbo_json,
            repo.root.join_component("turbo.json")
        )
    })
}

/// Where the changes come from.
#[derive(Clone, Debug)]
pub enum Changes {
    /// `SCM::changed_files_with_status` from `base` (resolved by turbo: default
    /// the GitHub Actions base, else `main` or `master`; the merge base
    /// with HEAD, as `turbo run --affected`) to `head` (default: the
    /// working tree, uncommitted and untracked files included). A ref that
    /// starts with `-` is refused ([`Error::InvalidRequest`]); any other
    /// SCM error selects every test ([`Reason::AllTestsChanged`]).
    Scm {
        /// `--base`.
        base: Option<String>,
        /// `--head`.
        head: Option<String>,
    },
    /// `--changed`: paths relative to [`Repo::cwd`], modified if the path
    /// exists and deleted otherwise. No base revision is read.
    Files(Vec<String>),
}

/// A test framework whose tests `turbo trace` lists by file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Framework {
    /// Jest.
    Jest,
    /// Vitest.
    Vitest,
    /// The Node.js test runner (`node --test`).
    NodeTest,
    /// `go test`.
    #[serde(rename = "gotest")]
    GoTest,
    /// `cargo test`.
    CargoTest,
    /// Every framework `turbo trace` supports (`--tests all`).
    All,
}

impl Framework {
    /// Every value `--tests` takes, in the order an error message lists them.
    pub const ALL: &[Framework] = &[
        Framework::Jest,
        Framework::Vitest,
        Framework::NodeTest,
        Framework::GoTest,
        Framework::CargoTest,
        Framework::All,
    ];

    /// The id `--tests` and the graph's test records use (`jest`, `gotest`,
    /// `all`, ...).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Jest => "jest",
            Self::Vitest => "vitest",
            Self::NodeTest => "node-test",
            Self::GoTest => "gotest",
            Self::CargoTest => "cargo-test",
            Self::All => "all",
        }
    }

    /// The concrete framework with this id, if `turbo trace` supports it
    /// (`None` for `all`, and for a framework it does not cover, such as
    /// `pytest`).
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        match id {
            "jest" => Some(Self::Jest),
            "vitest" => Some(Self::Vitest),
            "node-test" => Some(Self::NodeTest),
            "gotest" => Some(Self::GoTest),
            "cargo-test" => Some(Self::CargoTest),
            _ => None,
        }
    }
}

impl fmt::Display for Framework {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Framework {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "all" {
            return Ok(Self::All);
        }
        Self::from_id(value).ok_or_else(|| {
            format!(
                "unknown test framework {value:?} for --tests: use {}",
                Self::ALL
                    .iter()
                    .map(|f| f.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
    }
}

/// `turbo trace affected`.
#[derive(Clone, Debug)]
pub struct AffectedRequest {
    /// The changes.
    pub changes: Changes,
    /// `--tests`: the frameworks whose tests to select.
    /// Empty: every framework ([`Framework::All`]).
    pub tests: Vec<Framework>,
    /// `--strict`: every uncertainty selects, and no assumption is made.
    pub strict: bool,
    /// The output filter: package names (`--filter`, resolved by turbo).
    /// `None`: every package. The selection itself is never filtered.
    pub packages: Option<Vec<String>>,
}

/// The result of `turbo trace affected`.
#[derive(Clone, Debug, Serialize)]
pub struct AffectedTests {
    /// The selected tests, sorted by path and framework: one item per test
    /// file and framework that takes it ([`AffectedTest::framework`]).
    pub items: Vec<AffectedTest>,
    /// The tasks that start tests the trace cannot map to files (a runner it
    /// does not cover, a command it cannot read): each must run whole, sorted
    /// by task.
    pub uncovered_tasks: Vec<UncoveredTask>,
    /// Whether every test is selected (each item is
    /// [`Reason::AllTestsChanged`]).
    pub run_all: bool,
    /// The directories of the packages of `uncovered_tasks`, as prefixes of
    /// paths relative to the repository root (`packages/legacy/`; empty: the
    /// root package, so every path), sorted.
    pub run_whole: Vec<String>,
    /// The test files the trace knows and did not select, sorted. Not part of
    /// `--json`; a file that is neither here nor in `items` is one the trace
    /// knows nothing about.
    pub unselected: Vec<String>,
}

impl AffectedTests {
    /// turbo's `--exit-code` contract: 0 when nothing must run, 1 when a test
    /// is selected or a task must run whole (errors are 2, from the caller).
    pub fn exit_code(&self) -> i32 {
        i32::from(!self.items.is_empty() || !self.uncovered_tasks.is_empty())
    }

    /// The selection as a test runner's plugin reads it (`--for-runners`):
    /// the same answer as `items` and `uncovered_tasks`, by path only.
    pub fn for_runners(&self) -> RunnerSelection {
        RunnerSelection {
            version: 1,
            run_all: self.run_all,
            run_whole: self.run_whole.clone(),
            files: self.items.iter().map(|t| t.path.clone()).collect(),
            unselected: self.unselected.clone(),
            total: self.items.len() + self.unselected.len(),
        }
    }
}

/// What `turbo trace affected --for-runners` prints. A runner's plugin drops a
/// test file only when it is in `unselected` and below no `run_whole` prefix,
/// and nothing when `run_all` is set: a file the trace does not know always
/// runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerSelection {
    /// The version of this shape: a plugin runs everything on another one.
    pub version: u32,
    /// Every test must run.
    pub run_all: bool,
    /// Directory prefixes (relative to the repository root, ending in `/`;
    /// empty: everything) whose tests all run: a task there starts tests the
    /// trace cannot map to files.
    pub run_whole: Vec<String>,
    /// The selected test files, relative to the repository root.
    pub files: Vec<String>,
    /// The known test files that are not selected.
    pub unselected: Vec<String>,
    /// The number of test files the trace knows: `files` plus `unselected`.
    pub total: usize,
}

/// A task whose tests the trace cannot map to files: it runs whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UncoveredTask {
    /// The turbo task (`<package>#<script>`).
    pub task: String,
    /// turbo's name of its package (`//`: the root).
    pub package: String,
    /// Why its tests cannot be mapped.
    pub description: String,
}

/// One selected test.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AffectedTest {
    /// Relative to the repository root, `/`-separated.
    pub path: String,
    /// turbo's name of its package (`//`: the root).
    pub package: String,
    /// The turbo task that runs it (`<package>#<script>`), when one is known.
    pub task: Option<String>,
    /// The test framework whose run takes the file as a test. A file that
    /// several frameworks take (a root jest config whose patterns match the
    /// files of a `node --test` script) is one item per framework, each with
    /// the task of that framework's run: a consumer that starts one runner
    /// filters by this field. `None` for a file no framework lists
    /// ([`Reason::UnknownTest`], [`Reason::NotInGraph`]), and never
    /// [`Framework::All`].
    pub framework: Option<Framework>,
    /// Why it is selected.
    pub reason: Reason,
}

/// Why a test is selected (modelled on turbo's `TaskChangeReason`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "__typename")]
pub enum Reason {
    /// The test file itself changed.
    TestChanged,
    /// A changed file reaches it through what it loads.
    #[serde(rename_all = "camelCase")]
    FileChanged {
        /// The changed file the chain starts at.
        file_path: String,
    },
    /// A third-party package it uses resolves differently.
    #[serde(rename_all = "camelCase")]
    PackageDependencyChanged {
        /// The package.
        package_name: String,
    },
    /// A string in loaded code names a changed path.
    #[serde(rename_all = "camelCase")]
    NameReferenced {
        /// The changed path.
        file_path: String,
    },
    /// A CI job, a script or a service that runs it changed.
    #[serde(rename_all = "camelCase")]
    TaskChanged {
        /// The changed file.
        file_path: String,
    },
    /// It reaches code that cannot be analyzed statically: selected on every
    /// change.
    #[serde(rename_all = "camelCase")]
    Uncertain {
        /// The file with the uncertain site.
        file_path: String,
    },
    /// A test file that is not in the graph (not a traced source file).
    NotInGraph,
    /// A file that looks like a test, of a package whose list of tests the
    /// trace cannot tell (a runner's defaults it does not read, a pattern
    /// that leaves it out, a framework it does not cover): always selected.
    UnknownTest,
    /// Every test is selected: the changes could not be read, or a file that
    /// steers the selection changed.
    AllTestsChanged {
        /// Why.
        description: String,
    },
}

impl Reason {
    /// The reason `e` is selected, built from the [`Cause`] that seeded it.
    pub(crate) fn from_cause(g: &Graph, e: &EntryResult) -> Self {
        let entry = g.path(e.entry);
        let site = || {
            e.uncertain
                .as_ref()
                .map(|u| g.path(u.node).to_owned())
                .filter(|p| p != entry)
        };
        if e.verdict == Verdict::Unknown {
            return Self::Uncertain {
                file_path: site().unwrap_or_default(),
            };
        }
        let first_is_task = e
            .witness
            .first()
            .is_some_and(|&n| turborepo_trace_store::tasks::is_pseudo_lang(g.lang(n)));
        let from = |path: &str| {
            if path == entry {
                Self::TestChanged
            } else if first_is_task {
                Self::TaskChanged {
                    file_path: path.to_owned(),
                }
            } else {
                Self::FileChanged {
                    file_path: path.to_owned(),
                }
            }
        };
        match (&e.cause, &e.uncertain) {
            (Some(Cause::Package { package }), _) => {
                let info = g.package_info(*package);
                Self::PackageDependencyChanged {
                    package_name: format!("{}@{}", info.name, info.version.as_str()),
                }
            }
            (Some(Cause::Named { path, .. }), _) => Self::NameReferenced {
                file_path: path.clone(),
            },
            (Some(Cause::Modified { path } | Cause::Deleted { path }), _) => from(path),
            (Some(Cause::Probe { added, .. }), _) => from(added),
            (Some(Cause::Membership { path, .. } | Cause::Scope { path, .. }), _) => from(path),
            (None, Some(_)) => Self::Uncertain {
                file_path: site().unwrap_or_default(),
            },
            (None, None) => Self::FileChanged {
                file_path: e
                    .witness
                    .first()
                    .map(|&n| g.path(n).to_owned())
                    .filter(|p| p != entry)
                    .unwrap_or_default(),
            },
        }
    }
}

/// `Err(Error::Unsupported)` off Unix.
pub fn supported() -> Result<(), Error> {
    if cfg!(unix) {
        Ok(())
    } else {
        Err(Error::Unsupported)
    }
}

/// The per-machine directory of the graph caches ([`host_defaults`]): the
/// user's cache directory's `turbo/trace`, else the temporary directory's
/// `turbo-trace`. `TURBO_TRACE_DEBUG_MACHINE_CACHE` overrides it (tests).
pub(crate) fn machine_cache_dir() -> PathBuf {
    if let Some(dir) =
        turborepo_trace_core::debug::var_os("MACHINE_CACHE").filter(|d| !d.is_empty())
    {
        return PathBuf::from(dir);
    }
    match turborepo_dirs::cache_dir() {
        Ok(Some(dir)) => dir.as_std_path().join("turbo").join("trace"),
        _ => std::env::temp_dir().join("turbo-trace"),
    }
}

/// What every command of `turbo trace` sets first: the graph's caches in a
/// per-machine directory, not below `.turbo/trace` (some are keyed by this
/// machine's file stamps, and `.turbo` travels: CI caches it with
/// `actions/cache`).
pub(crate) fn host_defaults() {
    turborepo_trace_store::set_machine_cache(Some(machine_cache_dir()));
}

/// `--base` and `--head` as turbo takes refs: one that git would read as an
/// option (`-...`) is refused.
fn check_refs(req: &AffectedRequest) -> Result<(), Error> {
    if let Changes::Scm { base, head } = &req.changes {
        for r in base.iter().chain(head) {
            crate::adapter::validate_ref(r).map_err(Error::InvalidRequest)?;
        }
    }
    Ok(())
}

fn abs(repo: &Repo<'_>, p: &str) -> PathBuf {
    turborepo_trace_core::fs::normalize(&repo.cwd.as_std_path().join(p))
}

fn request_tests(req: &AffectedRequest) -> Vec<String> {
    if req.tests.is_empty() {
        vec![Framework::All.as_str().to_owned()]
    } else {
        req.tests.iter().map(|f| f.as_str().to_owned()).collect()
    }
}

/// The changes from `base` (resolved by turbo's SCM layer) to `head`, or to
/// the working tree: turbo's `SCM::changed_files_with_status` lists them (from
/// the merge base to `head`, and from `head` to the working tree) with their
/// status ([`ScmChanges`]). An error here, or later in the diff, selects every
/// test. Returns the number of changed files.
fn scm_source(
    repo: &Repo<'_>,
    base: Option<&str>,
    head: Option<&str>,
) -> Result<(Arc<dyn ChangeSource>, usize), String> {
    let source = ScmChanges::new(repo.root, repo.scm, base, head);
    let changed = source.changes()?.changes.len();
    Ok((Arc::new(source), changed))
}

pub(crate) enum ChangeInput {
    Files(Vec<String>),
    Source(Arc<dyn ChangeSource>),
}

fn change_input(repo: &Repo<'_>, changes: &Changes) -> Result<ChangeInput, String> {
    match changes {
        Changes::Files(files) => Ok(ChangeInput::Files(
            files
                .iter()
                .map(|f| abs(repo, f).to_string_lossy().into_owned())
                .collect(),
        )),
        Changes::Scm { base, head } => Ok(ChangeInput::Source(
            scm_source(repo, base.as_deref(), head.as_deref())?.0,
        )),
    }
}

fn product_input<'a>(
    repo: &Repo<'_>,
    changes: ChangeInput,
    tests: Vec<String>,
    strict: bool,
    mode: ProductMode,
    cargo: Option<&'a cargo::TestPlan>,
) -> ProductInput<'a> {
    let (changed, change_source) = match changes {
        ChangeInput::Files(files) => (files, None),
        ChangeInput::Source(source) => (Vec::new(), Some(source)),
    };
    ProductInput {
        loc: GraphLoc {
            root: Some(repo.root.as_std_path().to_path_buf()),
            graph: None,
            members: members(repo.packages),
        },
        cache_dirs: vec![repo.cache_dir.as_std_path().to_path_buf()],
        changed,
        change_source,
        tests,
        strict,
        mode,
        cargo,
    }
}

/// The selection document of a product run (`--format selection --mode
/// enforce`), returned by the stages, never handed over in process.
pub(crate) fn run_selection(
    repo: &Repo<'_>,
    changes: ChangeInput,
    tests: Vec<String>,
    strict: bool,
    cargo: Option<&cargo::TestPlan>,
) -> anyhow::Result<Document> {
    let input = product_input(repo, changes, tests, strict, ProductMode::Selection, cargo);
    let mut out = std::io::sink();
    match crate::affected::product(input, &mut out)? {
        ProductOutput::Selection(doc) => Ok(*doc),
        ProductOutput::ExitCode(_) => anyhow::bail!("a selection run returned no document"),
    }
}

/// The `SCM::changed_files_with_status` queries [`affected`] and [`explain`]
/// make for `changes`, for `RunBuilder::prefetch_changed_files`: started while
/// turbo builds its package graph, the git scans overlap the build, and the
/// command's own queries take their results. Empty for
/// [`Changes::Files`].
pub fn prefetch_requests(
    root: &AbsoluteSystemPath,
    changes: &Changes,
) -> Vec<turborepo_scm::git::ChangedFilesRequest> {
    match changes {
        Changes::Scm { base, head } => {
            crate::adapter::prefetch_requests(root, base.as_deref(), head.as_deref())
        }
        Changes::Files(_) => Vec::new(),
    }
}

/// Selects the tests a change affects.
#[tracing::instrument(skip_all)]
pub fn affected(repo: &Repo<'_>, req: &AffectedRequest) -> Result<AffectedTests, Error> {
    supported()?;
    check_refs(req)?;
    host_defaults();
    if let Some(why) = unsupported_config(repo) {
        return everything(repo, req, &why);
    }
    let tests = request_tests(req);
    let changes = match change_input(repo, &req.changes) {
        Ok(changes) => changes,
        Err(e) => return everything(repo, req, &format!("the changes cannot be read: {e}")),
    };
    let doc =
        match crate::commands::finish_anyhow(run_selection(repo, changes, tests, req.strict, None))
        {
            Ok(doc) => doc,
            Err(e)
                if e.downcast_ref::<crate::affected::DiffUnreadable>()
                    .is_some() =>
            {
                return everything(repo, req, &format!("{e:#}"));
            }
            Err(e) => return Err(Error::Failed(format!("{e:#}"))),
        };
    let all = (doc.run == Run::All).then_some(doc.reason.detail.as_str());
    Ok(report(repo, req, &doc, all))
}

pub(crate) mod cargo;
pub use cargo::{CargoSelection, CargoTests, affected_cargo_packages};

/// Every test, each with `AllTestsChanged { description }`.
fn everything(
    repo: &Repo<'_>,
    req: &AffectedRequest,
    description: &str,
) -> Result<AffectedTests, Error> {
    let changes = ChangeInput::Source(Arc::new(GivenChanges {
        base: None,
        list: ChangeList::default(),
    }) as Arc<dyn ChangeSource>);
    let tests = request_tests(req);
    match crate::commands::finish_anyhow(run_selection(repo, changes, tests, req.strict, None)) {
        Ok(doc) => Ok(report(repo, req, &doc, Some(description))),
        Err(e) => Err(Error::Failed(format!(
            "{description}; the tests cannot be listed either: {e:#}"
        ))),
    }
}

/// The items of a selection document; with `all`, every known test, for that
/// reason.
fn report(
    repo: &Repo<'_>,
    req: &AffectedRequest,
    doc: &Document,
    all: Option<&str>,
) -> AffectedTests {
    let mut items = Vec::new();
    let mut uncovered = Vec::new();
    let mut unselected = Vec::new();
    let mut run_whole = Vec::new();
    // The scripts that start tests, by the directory of their package.
    let mut scripts: BTreeMap<&str, Vec<&crate::selection::Task>> = BTreeMap::new();
    for t in doc.packages.iter().flat_map(|pkg| &pkg.tasks) {
        if let Some((dir, _)) =
            t.id.strip_prefix("task:")
                .and_then(|rest| rest.rsplit_once('#'))
        {
            let dir = if dir.is_empty() { "." } else { dir };
            scripts.entry(dir).or_default().push(t);
        }
    }
    for tasks in scripts.values_mut() {
        tasks.sort_by(|a, b| a.id.cmp(&b.id));
    }
    let has_go_mod = crate::workflows::go_mod_dirs(repo.root.as_std_path());
    let asked = |framework: Framework| {
        req.tests.is_empty()
            || req
                .tests
                .iter()
                .any(|t| *t == framework || *t == Framework::All)
    };
    let kept = |package: &str| {
        req.packages
            .as_ref()
            .is_none_or(|keep| keep.iter().any(|k| k == package))
    };
    for pkg in &doc.packages {
        // The scripts of the graph's package of the tests below, as the selection
        // lists them.
        let mut tasks: Vec<&crate::selection::Task> = pkg.tasks.iter().collect();
        tasks.sort_by(|a, b| a.id.cmp(&b.id));
        // turbo's package of a test: the nearest one around the file. The graph's
        // package of a file can be another (a Go module, a crate, a `package.json`
        // that is no workspace member), below or above turbo's.
        //
        // One item per framework that takes the file, each with the task of that
        // framework's run; one item without a framework for a file none lists.
        let mut push = |path: &str, frameworks: &[String], reason: Reason| {
            let (dir, package) = containing_package(repo.packages, path);
            if !kept(&package) {
                return;
            }
            let task_of = |frameworks: &[Framework]| {
                let covers = |l: &crate::selection::Launch| {
                    (frameworks.is_empty() || frameworks.iter().any(|f| f.as_str() == l.framework))
                        && crate::workflows::launch_matches(&l.framework, &l.dir, path)
                        && (l.framework != Framework::GoTest.as_str()
                            || crate::workflows::go_test_runs(&l.dir, path, &has_go_mod))
                };
                if dir == pkg.dir {
                    // The graph's package is turbo's: one of its scripts, by what the
                    // script and the scripts it runs start.
                    tasks.iter().find(|t| t.runs.iter().any(covers))
                } else {
                    // Another package of turbo's holds the file: one of that package's
                    // scripts, by what it starts itself. What the scripts of other
                    // packages start is not counted: the root's `turbo run test` runs
                    // them all, and a launch that the text of one of them names
                    // without a directory would make the root script the task of
                    // every test.
                    scripts
                        .get(dir.as_str())
                        .into_iter()
                        .flatten()
                        .find(|t| t.own_runs.iter().any(covers))
                }
                .map(|t| format!("{package}#{}", t.name))
            };
            if frameworks.is_empty() {
                items.push(AffectedTest {
                    path: path.to_owned(),
                    package: package.clone(),
                    task: task_of(&[]),
                    framework: None,
                    reason,
                });
                return;
            }
            for framework in frameworks {
                let Some(framework) = Framework::from_id(framework) else {
                    continue;
                };
                // `--tests`: the items of the frameworks asked for.
                if !asked(framework) {
                    continue;
                }
                items.push(AffectedTest {
                    path: path.to_owned(),
                    package: package.clone(),
                    task: task_of(std::slice::from_ref(&framework)),
                    framework: Some(framework),
                    reason: reason.clone(),
                });
            }
        };
        match all {
            Some(why) => {
                for s in &pkg.selected {
                    push(&s.path, &s.frameworks, everything_reason(why));
                }
                for p in &pkg.unselected {
                    let frameworks = pkg.frameworks.get(p).map_or(&[][..], Vec::as_slice);
                    push(p, frameworks, everything_reason(why));
                }
                for p in &pkg.unknown {
                    push(p, &[], everything_reason(why));
                }
            }
            None => {
                for s in &pkg.selected {
                    push(&s.path, &s.frameworks, s.reason.clone());
                }
                // Files that look like tests and that the selection does not know: they
                // always run (the selection document's `unknown`).
                for p in &pkg.unknown {
                    push(p, &[], Reason::UnknownTest);
                }
                unselected.extend(
                    pkg.unselected
                        .iter()
                        .filter(|p| kept(&containing_package(repo.packages, p).1))
                        .cloned(),
                );
            }
        }
        let package = package_name(repo.packages, &pkg.dir).unwrap_or_else(|| pkg.name.clone());
        if !kept(&package) {
            continue;
        }
        for t in &pkg.tasks {
            if let Some(why) = &t.unmapped {
                uncovered.push(UncoveredTask {
                    task: format!("{package}#{}", t.name),
                    package: package.clone(),
                    description: why.clone(),
                });
                run_whole.push(match pkg.dir.as_str() {
                    "." | "" => String::new(),
                    dir => format!("{dir}/"),
                });
            }
        }
    }
    items.sort_by(|a, b| {
        (&a.path, a.framework.map(Framework::as_str), &a.package).cmp(&(
            &b.path,
            b.framework.map(Framework::as_str),
            &b.package,
        ))
    });
    items.dedup_by(|a, b| a.path == b.path && a.framework == b.framework);
    uncovered.sort_by(|a, b| a.task.cmp(&b.task));
    uncovered.dedup();
    run_whole.sort();
    run_whole.dedup();
    // A file selected for one package and not for another is selected.
    unselected.retain(|p| items.binary_search_by(|i| i.path.as_str().cmp(p)).is_err());
    unselected.sort();
    unselected.dedup();
    AffectedTests {
        items,
        uncovered_tasks: uncovered,
        run_all: all.is_some(),
        run_whole,
        unselected,
    }
}

fn everything_reason(why: &str) -> Reason {
    Reason::AllTestsChanged {
        description: why.to_owned(),
    }
}

/// turbo's package that holds the file at `path` (root-relative): its
/// directory (`.`: the root) and its name (`//`: the root).
fn containing_package(packages: &Packages, path: &str) -> (String, String) {
    let mut dir = path;
    while let Some((parent, _)) = dir.rsplit_once('/') {
        if let Some(name) = package_name(packages, parent) {
            return (parent.to_owned(), name);
        }
        dir = parent;
    }
    (".".to_owned(), "//".to_owned())
}

/// `turbo trace affected --explain <test>...`: the readable reason for each
/// named test (paths relative to [`Repo::cwd`]), as text.
#[tracing::instrument(skip_all)]
pub fn explain(
    repo: &Repo<'_>,
    req: &AffectedRequest,
    tests: &[String],
    out: &mut dyn Write,
) -> Result<(), Error> {
    supported()?;
    check_refs(req)?;
    host_defaults();
    if let Some(why) = unsupported_config(repo) {
        return Err(Error::Failed(format!("{why} (every test is selected)")));
    }
    let changes = explained_changes(repo, &req.changes)?;
    let explain = tests
        .iter()
        .map(|t| abs(repo, t).to_string_lossy().into_owned())
        .collect();
    let input = product_input(
        repo,
        changes,
        request_tests(req),
        req.strict,
        ProductMode::Explain(explain),
        None,
    );
    crate::commands::finish_anyhow(crate::affected::product(input, out)).map_err(Error::from)?;
    Ok(())
}

/// The change input of a command that explains a selection: when it cannot be
/// read, every test is selected and there is nothing to explain.
fn explained_changes(repo: &Repo<'_>, changes: &Changes) -> Result<ChangeInput, Error> {
    change_input(repo, changes).map_err(|e| {
        Error::Failed(format!(
            "the changes cannot be read: {e} (every test is selected)"
        ))
    })
}

/// `turbo trace why`.
#[derive(Clone, Debug)]
pub struct WhyRequest {
    /// The test to explain (relative to [`Repo::cwd`]). `None` with
    /// [`summary`](WhyRequest::summary).
    pub test: Option<String>,
    /// `<file>`: the change is this file alone, whatever
    /// [`AffectedRequest::changes`] says. When it does not select the test and
    /// changes were given, the whole change is explained after it, or instead
    /// of it with `--json` (one document).
    pub file: Option<String>,
    /// The changes (without a `file`), `--tests` and `--strict`, as for
    /// [`affected`].
    pub affected: AffectedRequest,
    /// `--summary`: the constructs that select the tests of the change, ranked
    /// by the tests each selects first.
    pub summary: bool,
    /// `--top`: the summary's text lists this many constructs (0: all).
    pub top: usize,
    /// `--json`.
    pub json: bool,
}

/// `turbo trace why`: why the change selects a test, in the selection's own
/// terms: what changed, the construct that makes it matter, the kind of link
/// and each hop to the test, for every mechanism that selects it by itself; or
/// the summary of a whole selection. Returns the exit code: 1 when the change
/// does not select the test.
#[tracing::instrument(skip_all)]
pub fn why(repo: &Repo<'_>, req: &WhyRequest, out: &mut dyn Write) -> Result<i32, Error> {
    supported()?;
    check_refs(&req.affected)?;
    host_defaults();
    if let Some(why) = unsupported_config(repo) {
        return Err(Error::Failed(why));
    }
    if req.test.is_none() && !req.summary {
        return Err(Error::InvalidRequest(
            "missing <test>: `turbo trace why <test> [<file>]` or `turbo trace why --summary`"
                .to_owned(),
        ));
    }
    let run = |changes: &Changes, out: &mut dyn Write| -> Result<i32, Error> {
        let changes = explained_changes(repo, changes)?;
        let why = crate::witness::WhyOpts {
            test: req
                .test
                .as_ref()
                .map(|t| abs(repo, t).to_string_lossy().into_owned()),
            summary: req.summary,
            json: req.json,
            top: req.top,
        };
        let input = product_input(
            repo,
            changes,
            request_tests(&req.affected),
            req.affected.strict,
            ProductMode::Why(why),
            None,
        );
        match crate::commands::finish_anyhow(crate::affected::product(input, out)) {
            Ok(ProductOutput::ExitCode(code)) => Ok(i32::from(code.0)),
            Ok(ProductOutput::Selection(_)) => Err(Error::Failed(
                "why returned a selection document".to_owned(),
            )),
            Err(e) => Err(Error::from(e)),
        }
    };
    let given = &req.affected.changes;
    let Some(file) = &req.file else {
        return run(given, out);
    };
    let mut first = Vec::new();
    let first_out: &mut dyn Write = if req.json { &mut first } else { &mut *out };
    let code = run(&Changes::Files(vec![file.clone()]), first_out)?;
    // Not by this file: by what else of the change, if a change was given.
    let whole = !matches!(
        given,
        Changes::Scm {
            base: None,
            head: None
        }
    );
    if code != 0 && whole {
        if req.json {
            // One JSON document: the whole change is the explanation when the
            // file alone does not select the test.
            return run(given, out);
        }
        writeln!(out, "the whole change:").map_err(|source| Error::Io {
            operation: "why",
            source,
        })?;
        run(given, out)?;
    }
    if req.json {
        out.write_all(&first).map_err(|source| Error::Io {
            operation: "why",
            source,
        })?;
    }
    Ok(code)
}

/// `turbo trace lint`.
#[derive(Clone, Debug, Default)]
pub struct LintRequest {
    /// `--json`: the findings as JSON.
    pub json: bool,
}

/// Runs the lints and writes the findings to `out`. Returns the exit code: 0
/// without new findings, 1 with.
#[tracing::instrument(skip_all)]
pub fn lint(repo: &Repo<'_>, req: &LintRequest, out: &mut dyn Write) -> Result<i32, Error> {
    supported()?;
    host_defaults();
    if let Some(why) = unsupported_config(repo) {
        return Err(Error::Failed(why));
    }
    let cmd = crate::lint::LintCmd {
        format: if req.json {
            crate::lint::LintFormat::Json
        } else {
            crate::lint::LintFormat::Text
        },
        loc: GraphLoc {
            root: Some(repo.root.as_std_path().to_path_buf()),
            graph: None,
            members: members(repo.packages),
        },
        // Options are flags only: no baseline or configuration file is read
        // (every finding is new).
        no_baseline: true,
        no_config: true,
        ..Default::default()
    };
    let code = crate::commands::finish(crate::lint::cmd_lint(cmd, out))?;
    Ok(i32::from(code.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framework_ids_match_the_graph_and_the_flag() {
        let ids: Vec<&str> = Framework::ALL.iter().map(|f| f.as_str()).collect();
        assert_eq!(
            ids,
            ["jest", "vitest", "node-test", "gotest", "cargo-test", "all"]
        );
        for framework in Framework::ALL {
            assert_eq!(framework.to_string(), framework.as_str());
            assert_eq!(framework.as_str().parse::<Framework>().unwrap(), *framework);
            assert_eq!(serde_json::to_value(framework).unwrap(), framework.as_str());
        }
        for framework in Framework::ALL.iter().filter(|f| **f != Framework::All) {
            assert!(
                turborepo_trace_store::fw::GRAPH_FRAMEWORKS
                    .iter()
                    .any(|(id, _)| *id == framework.as_str()),
                "{framework} is not a graph framework"
            );
        }
        assert!("pytest".parse::<Framework>().is_err());
    }
}
