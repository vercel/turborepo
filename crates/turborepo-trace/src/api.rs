//! The typed API of `turbo trace`: a request in, a report out.

use std::{collections::BTreeMap, io::Write, path::PathBuf, sync::Arc};

use serde::Serialize;
use turbopath::AbsoluteSystemPath;
use turborepo_scm::SCM;
use turborepo_trace_graph::{ChangeList, ChangeSource, GivenChanges};

use crate::{
    Error,
    adapter::{Packages, ScmChanges, members, package_name},
    affected::{AffectedCmd, AffectedFormat},
    graph::GraphLoc,
    selection::{Document, Mode, Run},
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
    /// Where the changes of [`Changes::Scm`] are kept once they are read,
    /// for a caller that asks for them more than once while the working
    /// tree stays as it is (`turbo run`: whether there is a change, then
    /// the selection). `None`: read for each question.
    pub changes: Option<&'a ChangesCache>,
}

/// The changes of one [`Changes::Scm`], read once ([`Repo::changes`]). It
/// holds what git said when it was first asked: make one for each run.
#[derive(Debug, Default)]
pub struct ChangesCache(std::sync::OnceLock<ReadChanges>);

/// A base and a head, and the changes between them.
type ReadChanges = (Option<String>, Option<String>, Arc<ScmChanges>);

/// The changes from `base` to `head`: read from git, or those the cache of
/// `repo` has for the same base and head.
fn scm_source(repo: &Repo<'_>, base: Option<&str>, head: Option<&str>) -> Arc<ScmChanges> {
    let read = || Arc::new(ScmChanges::new(repo.root, repo.scm, base, head));
    let Some(cache) = repo.changes else {
        return read();
    };
    let (of_base, of_head, source) = cache
        .0
        .get_or_init(|| (base.map(str::to_owned), head.map(str::to_owned), read()));
    if of_base.as_deref() == base && of_head.as_deref() == head {
        source.clone()
    } else {
        read()
    }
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
    /// `SCM::changed_files` from `base` (resolved by turbo: default the GitHub
    /// Actions base, else `main` or `master`; the merge base with HEAD, as
    /// `turbo run --affected`) to `head` (default: the working tree,
    /// uncommitted and untracked files included). A ref that starts with `-`
    /// is refused ([`Error::InvalidRequest`]); any other SCM error selects
    /// every test ([`Reason::AllTestsChanged`]).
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

/// `turbo trace affected`.
#[derive(Clone, Debug)]
pub struct AffectedRequest {
    /// The changes.
    pub changes: Changes,
    /// `--tests`: frameworks (`jest`, `vitest`, `node-test`, `gotest`,
    /// `cargo-test`, `all`).
    /// Empty: `all`.
    pub tests: Vec<String>,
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
    /// Per test runner ([`RUNNERS`], and any other runner an uncovered task
    /// names), the directories below which a run of that runner must run
    /// whole: those of the packages of the `uncovered_tasks` that may start
    /// that runner themselves, as prefixes of paths relative to the
    /// repository root (`packages/legacy/`; empty: the root package, so every
    /// path), sorted. A task that names its runner (`playwright test`) counts
    /// for that runner alone; one that does not counts for every runner. A
    /// task that is uncovered through a script of another package that it
    /// runs (`turbo run e2e`) counts for that package, not for its own.
    pub run_whole: BTreeMap<String, Vec<String>>,
    /// The test files the trace knows and did not select, sorted. Not part of
    /// `--json`; a file that is neither here nor in `items` is one the trace
    /// knows nothing about.
    pub unselected: Vec<String>,
    /// The paths of the changed files the selection was made for, as the
    /// change source lists them. Not part of `--json`; empty when every test
    /// is selected because the changes could not be read.
    #[serde(skip)]
    pub changed_paths: Vec<String>,
    /// Those of the changed files that the graph knows no reader of: no
    /// node, no probe and no membership matched them. A documentation file
    /// is one, and so is the configuration of a tool the trace does not
    /// model. Not part of `--json`.
    #[serde(skip)]
    pub unmatched_changes: Vec<String>,
    /// Those of the changed files that the graph holds as a file nothing
    /// reads: a source file without an importer that is no test (a tool's
    /// configuration in code, a script, an entry point). Not part of
    /// `--json`.
    #[serde(skip)]
    pub unread_changes: Vec<String>,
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
            version: RUNNERS_VERSION,
            run_all: self.run_all,
            run_whole: self.run_whole.clone(),
            files: self.items.iter().map(|t| t.path.clone()).collect(),
            unselected: self.unselected.clone(),
            total: self.items.len() + self.unselected.len(),
        }
    }
}

/// The version of the `--for-runners` document. Version 2: `runWhole` is
/// keyed by runner (version 1: one list for every runner).
pub const RUNNERS_VERSION: u32 = 2;

/// The runners whose test files `turbo trace` lists, so the runners a plugin
/// can filter: each has an entry in [`RunnerSelection::run_whole`].
pub const RUNNERS: &[&str] = &["jest", "vitest", "node-test", "gotest", "cargo-test"];

/// What `turbo trace affected --for-runners` prints. The plugin of a runner
/// drops a test file only when it is in `unselected` and below no prefix of
/// its runner's `run_whole` list, and nothing when `run_all` is set or the
/// list of its runner is missing: a file the trace does not know always runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerSelection {
    /// The version of this shape: a plugin runs everything on another one.
    pub version: u32,
    /// Every test must run.
    pub run_all: bool,
    /// Per runner (`jest`, `vitest`, ...), the directory prefixes (relative to
    /// the repository root, ending in `/`; empty: everything) below which a
    /// run of that runner runs every test: a task there may start that runner
    /// in a way the trace cannot map to files. A task that starts another
    /// runner (a Playwright script next to a jest script) is not in the list
    /// of this one: the plugin of a runner filters that runner's own runs.
    pub run_whole: BTreeMap<String, Vec<String>>,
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
    /// The test framework whose run takes the file as a test (`jest`,
    /// `vitest`, `node-test`, `gotest`, `cargo-test`). A file that several
    /// frameworks take (a root jest config whose patterns match the files
    /// of a `node --test` script) is one item per framework, each with the
    /// task of that framework's run: a consumer that starts one runner
    /// filters by this field. `None` for a file no framework lists
    /// ([`Reason::UnknownTest`], [`Reason::NotInGraph`]).
    pub framework: Option<String>,
    /// Why it is selected.
    pub reason: Reason,
}

/// Why a test is selected (modelled on turbo's `TaskChangeReason`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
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

/// The frameworks `--tests` takes: those whose tests `turbo trace` lists by
/// file. (End-to-end specs selected by recorded visits, `playwright`, and the
/// Python language, `pytest`, are not part of `turbo trace` yet.)
pub const FRAMEWORKS: &[&str] = &["jest", "vitest", "node-test", "gotest", "cargo-test", "all"];

fn check_tests(req: &AffectedRequest) -> Result<(), Error> {
    match req.tests.iter().find(|t| !FRAMEWORKS.contains(&t.as_str())) {
        Some(t) => Err(Error::InvalidRequest(format!(
            "unknown test framework {t:?} for --tests: use {}",
            FRAMEWORKS.join(", ")
        ))),
        None => Ok(()),
    }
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

fn command(repo: &Repo<'_>, req: &AffectedRequest) -> AffectedCmd {
    AffectedCmd {
        tests: if req.tests.is_empty() {
            vec!["all".to_owned()]
        } else {
            req.tests.clone()
        },
        strict: req.strict,
        loc: GraphLoc {
            root: Some(repo.root.as_std_path().to_path_buf()),
            graph: None,
            members: members(repo.packages),
        },
        cache_dirs: vec![repo.cache_dir.as_std_path().to_path_buf()],
        ..AffectedCmd::default()
    }
}

/// The selection document of `cmd` (`--format selection --mode enforce`).
/// The document is handed over in process, not written and parsed again.
fn selection(mut cmd: AffectedCmd) -> Result<Document, Error> {
    cmd.format = AffectedFormat::Selection;
    cmd.mode = Some(Mode::Enforce);
    let sink = crate::affected::SelectionSink::default();
    let host = crate::affected::Host {
        sink: Some(sink.clone()),
    };
    let mut out = std::io::sink();
    crate::commands::finish(crate::affected::cmd_affected_for(
        cmd,
        &mut out,
        Some(&host),
    ))?;
    let doc = sink.lock().unwrap_or_else(|e| e.into_inner()).take();
    doc.ok_or_else(|| Error::Failed("the selection produced no document".to_owned()))
}

/// Points `cmd` at the changes from `base` (resolved by turbo's SCM layer)
/// to `head`, or to the working tree: turbo's `SCM::changed_files` lists
/// them (from the merge base to `head`, and from `head` to the working tree),
/// with the status layer of [`ScmChanges`]. An error here, or later in the
/// diff, selects every test. Returns the paths of the changed files.
fn scm_changes(
    repo: &Repo<'_>,
    cmd: &mut AffectedCmd,
    base: Option<&str>,
    head: Option<&str>,
) -> Result<Vec<String>, String> {
    let source = scm_source(repo, base, head);
    let changed = source
        .changes()?
        .changes
        .iter()
        .map(|change| change.path.clone())
        .collect();
    cmd.change_source = Some(source);
    Ok(changed)
}

/// The `SCM::changed_files` queries [`affected`] and [`explain`] make for
/// `changes`, for `RunBuilder::prefetch_changed_files`: started while turbo
/// builds its package graph, the git scans overlap the build, and the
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

/// Whether [`affected_by_changes`] can make a selection of `changes`:
/// `false` only when they are read, there is none, and the base they are
/// read against is the commit they are read for ([`compares_two_commits`]).
/// Changes that cannot be read are for [`affected_by_changes`] to report.
/// The changed files are listed as it lists them, and nothing else is read:
/// a caller asks this before it prepares what only a selection needs.
pub(crate) fn has_changes(repo: &Repo<'_>, changes: &Changes) -> bool {
    match changes {
        Changes::Files(files) => !files.is_empty(),
        Changes::Scm { base, head } => {
            let source = scm_source(repo, base.as_deref(), head.as_deref());
            source.changes().map_or(true, |list| {
                !list.changes.is_empty() || compares_two_commits(repo, &source, head.as_deref())
            })
        }
    }
}

/// Whether the base of `source` is another commit than the one its changes
/// are read for (`head`, else `HEAD`).
///
/// Without a changed file there are two cases. The base is the commit that
/// is checked out (the default branch, a build of the base itself): nothing
/// was compared, and a caller that narrows what it runs has nothing to
/// narrow with. Or the base is another commit and no file differs from it
/// (a merge that brings nothing, a commit that was reverted): the
/// comparison was made and says that no test is affected. `false` when
/// either commit cannot be told.
fn compares_two_commits(repo: &Repo<'_>, source: &ScmChanges, head: Option<&str>) -> bool {
    let Some(base) = source.base() else {
        return false;
    };
    let commit = |rev: &str| {
        crate::lockdiff::git(
            repo.root.as_std_path(),
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{rev}^{{commit}}"),
            ],
        )
        .ok()
        .map(|out| out.trim().to_owned())
        .filter(|out| !out.is_empty())
    };
    matches!((commit(&base), commit(head.unwrap_or("HEAD"))), (Some(base), Some(head)) if base != head)
}

/// Selects the tests a change affects.
#[tracing::instrument(skip_all)]
pub fn affected(repo: &Repo<'_>, req: &AffectedRequest) -> Result<AffectedTests, Error> {
    match select(repo, req, false)? {
        Selection::Tests(tests) => Ok(tests),
        Selection::Unknown(why) => everything(repo, req, &why),
    }
}

/// [`affected`] for a caller that narrows what it runs to the selection, and
/// runs everything without one. `None`: there is nothing to narrow with.
/// That is without a change (a checkout of the base itself with a clean
/// working tree), and when the changes cannot be read. [`affected`] lists
/// every test then, which takes the graph; this does not build it.
#[tracing::instrument(skip_all)]
pub fn affected_by_changes(
    repo: &Repo<'_>,
    req: &AffectedRequest,
) -> Result<Option<AffectedTests>, Error> {
    match select(repo, req, true)? {
        Selection::Tests(tests) => Ok(Some(tests)),
        Selection::Unknown(why) => {
            tracing::debug!("no selection: {why}");
            Ok(None)
        }
    }
}

/// What [`select`] found.
enum Selection {
    Tests(AffectedTests),
    /// No selection could be made, for this reason.
    Unknown(String),
}

/// The selection of `req`. With `needs_change`, no change is a reason for no
/// selection; else it selects no test.
fn select(repo: &Repo<'_>, req: &AffectedRequest, needs_change: bool) -> Result<Selection, Error> {
    supported()?;
    check_tests(req)?;
    check_refs(req)?;
    host_defaults();
    if let Some(why) = unsupported_config(repo) {
        return Ok(Selection::Unknown(why));
    }
    let mut cmd = command(repo, req);
    let changed = match &req.changes {
        Changes::Files(files) => {
            cmd.changed = files
                .iter()
                .map(|f| abs(repo, f).to_string_lossy().into_owned())
                .collect();
            files.clone()
        }
        Changes::Scm { base, head } => {
            match scm_changes(repo, &mut cmd, base.as_deref(), head.as_deref()) {
                Ok(changed) => changed,
                Err(e) => {
                    return Ok(Selection::Unknown(format!(
                        "the changes cannot be read: {e}"
                    )));
                }
            }
        }
    };
    if needs_change && changed.is_empty() {
        // No changed file against another commit is a comparison that was
        // made: no test is affected, and the selection says so.
        let compared = match &req.changes {
            Changes::Files(_) => false,
            Changes::Scm { base, head } => compares_two_commits(
                repo,
                &scm_source(repo, base.as_deref(), head.as_deref()),
                head.as_deref(),
            ),
        };
        if !compared {
            return Ok(Selection::Unknown(
                "there is no change: the base is the commit that is checked out".to_owned(),
            ));
        }
    }
    let doc = selection(cmd)?;
    if doc.run == Run::All {
        if doc.packages.is_empty() {
            // The selection failed open. When it was the diff, every test is listed; any
            // other failure (a bad request, a graph that cannot be built) is an
            // error.
            if doc.reason.code == "diff-unreadable" {
                return Ok(Selection::Unknown(doc.reason.detail));
            }
            return Err(Error::Failed(doc.reason.detail));
        }
        let mut tests = report(repo, req, &doc, Some(&doc.reason.detail));
        tests.changed_paths = changed;
        return Ok(Selection::Tests(tests));
    }
    let mut tests = report(repo, req, &doc, None);
    tests.changed_paths = changed;
    Ok(Selection::Tests(tests))
}

/// Every test, each with `AllTestsChanged { description }`.
fn everything(
    repo: &Repo<'_>,
    req: &AffectedRequest,
    description: &str,
) -> Result<AffectedTests, Error> {
    let mut cmd = command(repo, req);
    cmd.change_source = Some(Arc::new(GivenChanges {
        base: None,
        list: ChangeList::default(),
    }) as Arc<dyn ChangeSource>);
    let doc = selection(cmd)?;
    if doc.run == Run::All && doc.packages.is_empty() {
        return Err(Error::Failed(format!(
            "{description}; the tests cannot be listed either: {}",
            doc.reason.detail
        )));
    }
    Ok(report(repo, req, &doc, Some(description)))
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
    let mut run_whole: BTreeMap<String, Vec<String>> = RUNNERS
        .iter()
        .map(|runner| ((*runner).to_owned(), Vec::new()))
        .collect();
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
    let asked = |framework: &str| {
        req.tests.is_empty() || req.tests.iter().any(|t| t == framework || t == "all")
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
            let task_of = |frameworks: &[String]| {
                let covers = |l: &crate::selection::Launch| {
                    (frameworks.is_empty() || frameworks.contains(&l.framework))
                        && crate::workflows::launch_matches(&l.framework, &l.dir, path)
                        && (l.framework != "gotest"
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
                // `--tests`: the items of the frameworks asked for.
                if !asked(framework) {
                    continue;
                }
                items.push(AffectedTest {
                    path: path.to_owned(),
                    package: package.clone(),
                    task: task_of(std::slice::from_ref(framework)),
                    framework: Some(framework.clone()),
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
                    push(&s.path, &s.frameworks, reason(&s.reason, s.via.as_deref()));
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
                // The launch that can't be mapped is one of the task's own package:
                // the runs below its directory are whole. A launch of a script of
                // another package that the task runs counts there, for that script.
                let Some(named) = &t.unmapped_here else {
                    continue;
                };
                let prefix = match pkg.dir.as_str() {
                    "." | "" => String::new(),
                    dir => format!("{dir}/"),
                };
                // The task names the runners it starts: their runs are whole there.
                // It names none: a run of any runner may be the task's.
                let runners: Vec<&str> = if named.is_empty() {
                    RUNNERS.to_vec()
                } else {
                    named.iter().map(String::as_str).collect()
                };
                for runner in runners {
                    run_whole
                        .entry(runner.to_owned())
                        .or_default()
                        .push(prefix.clone());
                }
            }
        }
    }
    items.sort_by(|a, b| {
        (&a.path, &a.framework, &a.package).cmp(&(&b.path, &b.framework, &b.package))
    });
    items.dedup_by(|a, b| a.path == b.path && a.framework == b.framework);
    uncovered.sort_by(|a, b| a.task.cmp(&b.task));
    uncovered.dedup();
    for prefixes in run_whole.values_mut() {
        prefixes.sort();
        prefixes.dedup();
    }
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
        changed_paths: Vec::new(),
        unmatched_changes: doc.unmatched.clone(),
        unread_changes: doc.unread.clone(),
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

/// The selection document's class of a chain as a [`Reason`].
pub(crate) fn reason(class: &str, via: Option<&str>) -> Reason {
    let via = via.unwrap_or_default().to_owned();
    match class {
        "test-changed" => Reason::TestChanged,
        "change" => Reason::FileChanged { file_path: via },
        "dependency" => Reason::PackageDependencyChanged { package_name: via },
        "name" => Reason::NameReferenced { file_path: via },
        "task" => Reason::TaskChanged { file_path: via },
        "not-in-graph" => Reason::NotInGraph,
        // `uncertain`, `unknown`, and any class added later: the conservative reading.
        _ => Reason::Uncertain { file_path: via },
    }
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
    check_tests(req)?;
    check_refs(req)?;
    host_defaults();
    if let Some(why) = unsupported_config(repo) {
        return Err(Error::Failed(format!("{why} (every test is selected)")));
    }
    let mut cmd = command(repo, req);
    cmd.explain = tests
        .iter()
        .map(|t| abs(repo, t).to_string_lossy().into_owned())
        .collect();
    explained_changes(repo, &mut cmd, &req.changes)?;
    let host = crate::affected::Host::default();
    crate::commands::finish(crate::affected::cmd_affected_for(cmd, out, Some(&host)))?;
    Ok(())
}

/// Points `cmd` at `changes`, for a command that explains a selection: when
/// they cannot be read, every test is selected and there is nothing to
/// explain.
fn explained_changes(
    repo: &Repo<'_>,
    cmd: &mut AffectedCmd,
    changes: &Changes,
) -> Result<(), Error> {
    match changes {
        Changes::Files(files) => {
            cmd.changed = files
                .iter()
                .map(|f| abs(repo, f).to_string_lossy().into_owned())
                .collect();
            Ok(())
        }
        Changes::Scm { base, head } => scm_changes(repo, cmd, base.as_deref(), head.as_deref())
            .map(|_| ())
            .map_err(|e| {
                Error::Failed(format!(
                    "the changes cannot be read: {e} (every test is selected)"
                ))
            }),
    }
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
    check_tests(&req.affected)?;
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
        let mut cmd = command(repo, &req.affected);
        cmd.why = Some(crate::witness::WhyOpts {
            test: req
                .test
                .as_ref()
                .map(|t| abs(repo, t).to_string_lossy().into_owned()),
            summary: req.summary,
            json: req.json,
            top: req.top,
        });
        explained_changes(repo, &mut cmd, changes)?;
        let host = crate::affected::Host::default();
        let code =
            crate::commands::finish(crate::affected::cmd_affected_for(cmd, out, Some(&host)))?;
        Ok(i32::from(code.0))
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
        writeln!(out, "the whole change:").map_err(Error::Io)?;
        run(given, out)?;
    }
    if req.json {
        out.write_all(&first).map_err(Error::Io)?;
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
        // Options are flags only: no baseline file is read (every finding is new).
        no_baseline: true,
        ..Default::default()
    };
    let code = crate::commands::finish(crate::lint::cmd_lint(cmd, out))?;
    Ok(i32::from(code.0))
}
