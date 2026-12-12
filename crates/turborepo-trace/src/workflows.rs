//! CI workflow changes in `affected`: which jobs changed, and which tests they
//! run.
//!
//! A workflow file can't change what the application does, but it can change
//! how CI runs the tests: the runner image, tool versions, environment,
//! services, the test command. Treating the file as an input of everything
//! selects every test for every deploy-job edit; ignoring it skips tests whose
//! job changed. The model here:
//!
//! 1. **Changed jobs.** A job (`gha:<workflow>#<job>`) changes when
//!    - its *effective definition* differs between the base revision and the
//!      working tree ([`turborepo_trace_tasks::sources::gha::def`]: the job's
//!      keys, the workflow-level keys that affect execution, and the local
//!      actions its steps use; triggers, path filters, names, concurrency, a
//!      job-level `if`, comments and formatting are not part of it). Without a
//!      base revision, every job whose definition is read from a changed file;
//!    - one of its *definition files* changed (`TaskRec::runs`, `def:`
//!      entries): the script a step runs with an interpreter, a shell script
//!      and the files it sources, a file a step names (`node-version-file:
//!      .nvmrc`), a local action's code, a test runner's config; or a file such
//!      a script imports *inside the CI tooling area*: below `.github/` or
//!      below the script's own directory;
//!    - a job it needs, or a job of a reusable workflow it calls, changed (the
//!      job consumes their outputs, artifacts and results).
//!
//!    Application code is not part of a job's definition. A source file that a
//!    job's script imports from a package, or that a job's build or test
//!    command reads, is an *input* of the job: the job is an affected task (the
//!    graph says so), but how it runs its tests did not change, so it selects
//!    none here. Directory listings, `paths:` filters, `hashFiles` and
//!    whole-package fallbacks are never followed.
//! 2. **What a changed job selects.** The tests it runs (`TaskRec::runs`,
//!    [`turborepo_trace_tasks::runs`]): test-runner invocations of its steps,
//!    the package scripts and turbo tasks they start (transitively), and the
//!    jobs of reusable workflows it calls. Not the jobs it needs. A job that
//!    starts no tests selects none. Every test is selected only on evidence of
//!    a test launch that can't be mapped (a task runner named with a test task
//!    in text the recognizers can't see through), or for a computed task name
//!    in a job that is otherwise known to run tests. Nothing else flows out of
//!    a job.
//!
//!    The same holds for a package script: when a definition file of a script
//!    that itself launches tests changes (`"test": "jest -c
//!    jest.ci.config.js"`, a wrapper script that starts the runner), the tests
//!    that script's command runs are selected: its own test runs and the tasks
//!    the command starts. The tasks the script merely depends on (a `dependsOn`
//!    entry that provisions a database) are not: they run before it, as
//!    processes of their own, and their definition did not change.
//!
//!    The script's own text is its definition as well ([`script_effects`]):
//!    `"test": "go test ./..."` that becomes `"test": "go test -race ./..."`
//!    selects the tests the command runs.
//! 3. **The files themselves.** A modified workflow or action file is not a
//!    file change for the graph (it would reach every task of the root package
//!    and every whole-directory listing). Code that reads it through an
//!    explicit reference still counts: entries that reach the file through
//!    file-to-file edges are affected.
//!
//! [`effects`] computes this for a change set; [`Effects::apply`] adds the
//! verdicts to the engine's report.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
use turborepo_trace_graph::{
    AffectedReport, Cause, Change, ChangeKind, Engine, EntryResult, GraphView, NodeId, NodeSet,
    PackageId, PackageVersion, RefKind, Verdict,
};
use turborepo_trace_store::Graph;
use turborepo_trace_tasks::sources::gha::def::{self, Defs, JobDef};

use crate::lockdiff::Git;

/// The graph the engine runs on: the store's graph with its derived layer. Node
/// ids are those of the base graph.
type View<'g> = turborepo_trace_graph::Patched<'g, Graph>;

/// What workflow changes add to an `affected` query.
#[derive(Debug, Default)]
pub struct Effects {
    /// Modified workflow and action files handled here: not file changes for
    /// the engine.
    pub drop: BTreeSet<String>,
    /// Changed jobs: the task node and the changed file that caused it.
    pub jobs: BTreeMap<NodeId, String>,
    /// Tests the changed jobs (and changed test-launching scripts) run: the
    /// test, the job or script task that runs it, and the changed file.
    pub tests: BTreeMap<NodeId, (NodeId, String)>,
    /// Files that reach a dropped file through file-to-file edges, each mapped
    /// to its predecessor on the way back from the file (a dropped file
    /// maps to itself). A witness is walked from this map only for an entry
    /// that is asked for ([`Effects::apply`]), so a linear import chain
    /// costs one entry per file rather than a whole path per file.
    pub readers: BTreeMap<NodeId, NodeId>,
    /// Readable notes for `--format json` and `--stats`.
    pub notes: Vec<String>,
}

/// `gha:<workflow>#<job>` → (workflow path, job id).
fn job_of(id: &str) -> Option<(&str, &str)> {
    id.strip_prefix("gha:")?.rsplit_once('#')
}

fn is_pseudo(g: &Graph, n: NodeId) -> bool {
    turborepo_trace_store::tasks::is_pseudo_lang(g.lang(n))
}

/// Whether `path` is `dir` or below it (`.`: everything).
fn under(dir: &str, path: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    dir.is_empty()
        || dir == "."
        || path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether the test at `path` is one the launch `(framework, dir)` of a run
/// record starts: a test at or below the directory. For the Node.js test
/// runner the record holds the glob of the files the run names
/// (`turborepo_trace_tasks::recognizers::nodetest`), from the repository root
/// on, and the test is one the glob matches.
pub(crate) fn launch_matches(framework: &str, dir: &str, path: &str) -> bool {
    if framework == turborepo_trace_frameworks::nodetest::ID {
        return LaunchGlob::new(dir).matches(path);
    }
    under(dir, path)
}

/// The compiled glob of a Node.js test runner launch ([`launch_matches`]).
pub(crate) struct LaunchGlob(turborepo_trace_frameworks::pattern::CompiledPattern);

impl LaunchGlob {
    pub(crate) fn new(glob: &str) -> Self {
        let glob = glob.strip_prefix("./").unwrap_or(glob);
        LaunchGlob(turborepo_trace_frameworks::pattern::CompiledPattern::new(
            &turborepo_trace_frameworks::TestPattern::Glob(glob.to_owned()),
        ))
    }

    pub(crate) fn matches(&self, path: &str) -> bool {
        self.0.matches(path)
    }
}

/// Resolves the `runs` records of task nodes to tests.
pub(crate) struct Runs<'g> {
    g: &'g Graph,
    /// Task records by node.
    recs: HashMap<NodeId, &'g turborepo_trace_store::shard::ArchivedTaskRec>,
    /// Package scripts by name: (package root, `.` for the repository root;
    /// node).
    scripts: HashMap<String, Vec<(String, NodeId)>>,
    /// First-party package names by root.
    names: HashMap<String, String>,
    /// Test nodes per framework.
    tests: HashMap<String, Vec<NodeId>>,
}

/// Which tasks name a task ([`Runs::parent_index`]).
#[derive(Default)]
pub(crate) struct ParentIndex<'g> {
    /// Script name → (referencing task, its package selector).
    by_script: HashMap<&'g str, Vec<(NodeId, &'g str)>>,
    /// Task id → referencing tasks.
    by_id: HashMap<&'g str, Vec<NodeId>>,
}

/// What one job runs.
#[derive(Default)]
pub(crate) struct JobRuns {
    /// Test runs: (framework, directory).
    tests: BTreeSet<(String, String)>,
    /// The first test launch that can't be mapped.
    unknown: Option<String>,
    /// The first task runner with a computed task name.
    computed: Option<String>,
}

impl JobRuns {
    /// Why every test counts, if it does: a launch that can't be mapped, or a
    /// computed task name in a task that is known to run tests.
    pub(crate) fn every_test(&self) -> Option<&str> {
        self.unknown
            .as_deref()
            .or_else(|| self.computed.as_deref().filter(|_| !self.tests.is_empty()))
    }

    /// Whether the task runs any test.
    pub(crate) fn any(&self) -> bool {
        !self.tests.is_empty() || self.unknown.is_some()
    }

    /// The test launches that are mapped: (framework, directory).
    pub(crate) fn launches(&self) -> impl Iterator<Item = (&str, &str)> {
        self.tests
            .iter()
            .map(|(fw, dir)| (fw.as_str(), dir.as_str()))
    }
}

impl<'g> Runs<'g> {
    pub(crate) fn new(g: &'g Graph) -> Self {
        let mut recs = HashMap::new();
        let mut scripts: HashMap<String, Vec<(String, NodeId)>> = HashMap::new();
        for (n, t) in g.tasks() {
            recs.insert(n, t);
            if let Some((root, name)) =
                t.id.as_str()
                    .strip_prefix("task:")
                    .and_then(|r| r.rsplit_once('#'))
            {
                scripts
                    .entry(name.to_owned())
                    .or_default()
                    .push((root.to_owned(), n));
            }
        }
        let mut names = HashMap::new();
        for i in 0..g.package_count() {
            let info = g.package_info(PackageId(i));
            if matches!(info.version, PackageVersion::Workspace) {
                let root = if info.root.is_empty() { "." } else { info.root };
                names.insert(root.to_owned(), info.name.to_owned());
            }
        }
        Runs {
            g,
            recs,
            scripts,
            names,
            tests: HashMap::new(),
        }
    }

    /// The script tasks `script:<sel>#<name>` names.
    fn scripts_of(&self, sel: &str, name: &str) -> Vec<NodeId> {
        let Some(list) = self.scripts.get(name) else {
            return Vec::new();
        };
        if sel == "*" {
            return list.iter().map(|(_, n)| *n).collect();
        }
        list.iter()
            .filter(|(root, _)| self.selects(sel, root))
            .map(|(_, n)| *n)
            .collect()
    }

    /// Whether the selector of a `script:<sel>#<name>` record names the package
    /// at `root`.
    fn selects(&self, sel: &str, root: &str) -> bool {
        if sel == "*" {
            return true;
        }
        let dir = turborepo_trace_tasks::sources::norm_rel(sel);
        let pkg = self.names.get(root).map(String::as_str);
        root == dir
            || pkg == Some(sel)
            || (turborepo_trace_tasks::glob::is_glob(sel)
                && (turborepo_trace_tasks::glob::matches(sel, root)
                    || turborepo_trace_tasks::glob::matches(&dir, root)
                    || pkg.is_some_and(|p| turborepo_trace_tasks::glob::matches(sel, p))))
    }

    /// The references of every task, by what they name: which tasks run a
    /// script of a given name (with their selector), and which name a task
    /// by id. The inverse of what [`Runs::of`] follows: run records, and
    /// for tasks other than workflow jobs their task dependencies.
    pub(crate) fn parent_index(&self) -> ParentIndex<'g> {
        let mut ix = ParentIndex::default();
        for (&n, &rec) in &self.recs {
            for r in rec.runs.iter() {
                let r = r.as_str();
                if let Some(rest) = r.strip_prefix("script:") {
                    if let Some((sel, name)) = rest.rsplit_once('#') {
                        ix.by_script.entry(name).or_default().push((n, sel));
                    }
                } else if let Some(id) = r.strip_prefix("id:") {
                    ix.by_id.entry(id).or_default().push(n);
                }
            }
            if !rec.id.as_str().starts_with("gha:") {
                for d in rec.deps.iter() {
                    ix.by_id.entry(d.as_str()).or_default().push(n);
                }
            }
        }
        ix
    }

    /// The tasks that run or depend on the task at `n` directly.
    pub(crate) fn parents(&self, n: NodeId, ix: &ParentIndex<'g>) -> Vec<NodeId> {
        let Some(rec) = self.recs.get(&n) else {
            return Vec::new();
        };
        let id = rec.id.as_str();
        let mut out: Vec<NodeId> = ix.by_id.get(id).cloned().unwrap_or_default();
        if let Some((root, name)) = id.strip_prefix("task:").and_then(|r| r.rsplit_once('#')) {
            for &(p, sel) in ix.by_script.get(name).into_iter().flatten() {
                if self.selects(sel, root) {
                    out.push(p);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The services the task at `n` starts itself (`service:<task id>`
    /// records): the nodes of the tasks that define them.
    pub(crate) fn own_services(&self, n: NodeId) -> Vec<NodeId> {
        let Some(rec) = self.recs.get(&n) else {
            return Vec::new();
        };
        rec.runs
            .iter()
            .filter_map(|r| r.as_str().strip_prefix("service:"))
            .filter_map(|id| self.g.node_by_path(id))
            .collect()
    }

    /// Every task node with a record.
    pub(crate) fn tasks(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.recs.keys().copied()
    }

    /// Everything the task at `start` runs: its own records, the tasks they
    /// name, and for tasks other than workflow jobs their task dependencies
    /// (a job's dependencies include the jobs it needs, which it does not
    /// run).
    pub(crate) fn of(&self, start: NodeId) -> JobRuns {
        self.walk(start, true)
    }

    /// What the command of the package script at `start` runs: its own records
    /// and the tasks they name, with everything those run ([`Runs::of`]).
    /// Not the script's own task dependencies: a task runner starts them
    /// before the script, as processes of their own, and nothing the
    /// script's command is made of reaches them.
    pub(crate) fn of_command(&self, start: NodeId) -> JobRuns {
        self.walk(start, false)
    }

    /// What the command of the package script at `start` starts in its own
    /// package: its own records, and those of the scripts of the same package
    /// that it runs (`pnpm run test:unit`). Not what the scripts of other
    /// packages start (`turbo run test` in the root package).
    pub(crate) fn of_own_command(&self, start: NodeId) -> JobRuns {
        let package = |n: NodeId| {
            let id = self.recs.get(&n)?.id.as_str();
            id.strip_prefix("task:")?
                .rsplit_once('#')
                .map(|(dir, _)| dir)
        };
        let own = package(start);
        self.walk_where(start, false, &|n| own.is_some() && package(n) == own)
    }

    /// [`Runs::of`]; with `own_deps` off, without the task dependencies of
    /// `start` itself.
    fn walk(&self, start: NodeId, own_deps: bool) -> JobRuns {
        self.walk_where(start, own_deps, &|_| true)
    }

    /// [`Runs::walk`] over the tasks that `follow` admits (`start` is always
    /// read).
    fn walk_where(
        &self,
        start: NodeId,
        own_deps: bool,
        follow: &dyn Fn(NodeId) -> bool,
    ) -> JobRuns {
        let mut out = JobRuns::default();
        let mut seen: BTreeSet<NodeId> = BTreeSet::new();
        let mut todo = vec![start];
        while let Some(n) = todo.pop() {
            if !seen.insert(n) || (n != start && !follow(n)) {
                continue;
            }
            let Some(rec) = self.recs.get(&n) else {
                continue;
            };
            for r in rec.runs.iter() {
                let r = r.as_str();
                if let Some(rest) = r.strip_prefix("tests:") {
                    if let Some((fw, dir)) = rest.split_once(':') {
                        out.tests.insert((fw.to_owned(), dir.to_owned()));
                    }
                } else if let Some(rest) = r.strip_prefix("script:") {
                    if let Some((sel, name)) = rest.rsplit_once('#') {
                        todo.extend(self.scripts_of(sel, name));
                    }
                } else if let Some(id) = r.strip_prefix("id:") {
                    todo.extend(self.g.node_by_path(id));
                } else if let Some(reason) = r.strip_prefix("unknown:") {
                    out.unknown.get_or_insert_with(|| reason.to_owned());
                } else if let Some(reason) = r.strip_prefix("computed:") {
                    out.computed.get_or_insert_with(|| reason.to_owned());
                }
            }
            if !rec.id.as_str().starts_with("gha:") && (own_deps || n != start) {
                for d in rec.deps.iter() {
                    todo.extend(self.g.node_by_path(d.as_str()));
                }
            }
        }
        out
    }

    /// The directories (from the repository root) that the tasks before the
    /// package script at `n` write their outputs to, each with its task: the
    /// tasks it depends on (turbo's `dependsOn`, transitively) and its `pre`
    /// script. A runner that searches a directory for test files after them
    /// finds what they built there. Directories that the Node.js test runner
    /// never enters (a name that starts with a dot, `node_modules`) are left
    /// out.
    pub(crate) fn outputs_before(&self, n: NodeId) -> Vec<(String, String)> {
        let Some(rec) = self.recs.get(&n) else {
            return Vec::new();
        };
        let mut todo: Vec<NodeId> = rec
            .deps
            .iter()
            .filter_map(|d| self.g.node_by_path(d.as_str()))
            .collect();
        if let Some((dir, name)) = rec
            .id
            .as_str()
            .strip_prefix("task:")
            .and_then(|r| r.rsplit_once('#'))
        {
            todo.extend(self.g.node_by_path(&format!("task:{dir}#pre{name}")));
        }
        let mut seen: BTreeSet<NodeId> = BTreeSet::from([n]);
        let mut out = Vec::new();
        while let Some(t) = todo.pop() {
            if !seen.insert(t) || seen.len() > 512 {
                continue;
            }
            let Some(rec) = self.recs.get(&t) else {
                continue;
            };
            todo.extend(
                rec.deps
                    .iter()
                    .filter_map(|d| self.g.node_by_path(d.as_str())),
            );
            let Some((dir, _)) = rec
                .id
                .as_str()
                .strip_prefix("task:")
                .and_then(|r| r.rsplit_once('#'))
            else {
                continue;
            };
            for o in rec.outputs.iter() {
                let path = o.path.as_str();
                if o.package.is_some() || path.starts_with('/') {
                    continue;
                }
                let (prefix, _) = turborepo_trace_tasks::glob::split_static_prefix(
                    o.pattern.as_ref().map_or("", |p| p.as_str()),
                );
                let mut parts: Vec<&str> = Vec::new();
                for part in dir
                    .split('/')
                    .chain(path.split('/'))
                    .chain(prefix.split('/'))
                {
                    match part {
                        "" | "." => {}
                        ".." => {
                            parts.pop();
                        }
                        part => parts.push(part),
                    }
                }
                if parts
                    .iter()
                    .any(|part| part.starts_with('.') || *part == "node_modules")
                {
                    continue;
                }
                out.push((rec.id.as_str().to_owned(), parts.join("/")));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Whether the task at `n` launches tests itself: one of its own commands
    /// is a test runner or a test launch that can't be mapped.
    fn launches(&self, n: NodeId) -> bool {
        self.recs.get(&n).is_some_and(|rec| {
            rec.runs.iter().any(|r| {
                let r = r.as_str();
                r.starts_with("tests:") || r.starts_with("unknown:")
            })
        })
    }

    /// The test nodes of `runs`.
    pub(crate) fn tests_of(&mut self, runs: &JobRuns) -> Vec<NodeId> {
        if runs.every_test().is_some() {
            return self.g.tests(None);
        }
        self.mapped_tests_of(runs)
    }

    /// The test nodes of the launches of `runs` that are mapped to a framework
    /// and a directory.
    pub(crate) fn mapped_tests_of(&mut self, runs: &JobRuns) -> Vec<NodeId> {
        let mut out = Vec::new();
        for (fw, dir) in &runs.tests {
            let g = self.g;
            let all = self
                .tests
                .entry(fw.clone())
                .or_insert_with(|| g.tests(Some(fw)));
            if fw == turborepo_trace_frameworks::nodetest::ID {
                let glob = LaunchGlob::new(dir);
                out.extend(all.iter().copied().filter(|&n| glob.matches(g.path(n))));
            } else {
                out.extend(all.iter().copied().filter(|&n| under(dir, g.path(n))));
            }
        }
        out
    }
}

/// Computes the workflow effects of `changes` (see the module docs). `git`
/// supplies the base revision's files.
pub fn effects(
    g: &Graph,
    engine: &Engine<'_, View<'_>>,
    root: &Path,
    changes: &[Change],
    git: Option<&Git>,
) -> Effects {
    let mut fx = Effects::default();
    // Workflow jobs in the graph.
    let jobs: Vec<(NodeId, &str, &str)> = g
        .tasks()
        .into_iter()
        .filter_map(|(n, t)| job_of(t.id.as_str()).map(|(wf, job)| (n, wf, job)))
        .collect();
    // Without workflow jobs there are still the package scripts whose definition
    // files changed (step 2).
    if changes.is_empty() {
        return fx;
    }
    let changed: BTreeMap<&str, ChangeKind> =
        changes.iter().map(|c| (c.path.as_str(), c.kind)).collect();
    // Seed jobs: (node, the changed file).
    let mut seeds: BTreeMap<NodeId, String> = BTreeMap::new();

    // 1. Definitions.
    if !jobs.is_empty()
        && changes
            .iter()
            .any(|c| def::is_workflow_file(&c.path) || def::is_action_file(&c.path))
    {
        // A workflow or a local action is small configuration; a committed link
        // to a host stream is refused rather than read to the end.
        let read_new =
            |p: &str| read_regular_file_bounded(root.join(p), MAX_CONFIG_FILE_BYTES).ok();
        let read_old = |p: &str| match changed.get(p) {
            Some(ChangeKind::Added) => None,
            Some(_) => git.and_then(|g| g.show(p)),
            None => read_new(p),
        };
        let mut new_defs = Defs::new(&read_new);
        let mut old_defs = Defs::new(&read_old);
        let workflows: BTreeSet<&str> = jobs.iter().map(|(_, wf, _)| *wf).collect();
        let mut definition_files: BTreeSet<String> = BTreeSet::new();
        let (mut compared, mut differing) = (0usize, 0usize);
        for wf in workflows {
            let nodes = |job: Option<&str>| -> Vec<NodeId> {
                jobs.iter()
                    .filter(|(_, w, j)| *w == wf && job.is_none_or(|x| x == *j))
                    .map(|(n, _, _)| *n)
                    .collect()
            };
            let Some(new) = new_defs.workflow(wf) else {
                // Unreadable now: whatever it defined is unknown.
                if changed.contains_key(wf) {
                    definition_files.insert(wf.to_owned());
                    for n in nodes(None) {
                        seeds.entry(n).or_insert_with(|| wf.to_owned());
                    }
                }
                continue;
            };
            // The changed files this workflow's jobs are defined by.
            let touched = |d: &JobDef| -> Option<String> {
                d.files
                    .iter()
                    .find(|f| changed.contains_key(f.as_str()))
                    .cloned()
            };
            if !new.values().any(|d| touched(d).is_some()) {
                continue;
            }
            for d in new.values() {
                definition_files.extend(d.files.iter().cloned());
            }
            let old = git.and_then(|_| old_defs.workflow(wf));
            if let Some(o) = &old {
                for d in o.values() {
                    definition_files.extend(d.files.iter().cloned());
                }
            }
            for (job, d) in &new {
                compared += 1;
                let differs = match (&old, git) {
                    // No base revision: every job defined by a changed file.
                    (_, None) => touched(d).is_some(),
                    (Some(o), Some(_)) => o.get(job).map(|x| &x.value) != Some(&d.value),
                    (None, Some(_)) => true,
                };
                if differs {
                    differing += 1;
                    let why = touched(d).unwrap_or_else(|| wf.to_owned());
                    for n in nodes(Some(job)) {
                        seeds.entry(n).or_insert_with(|| why.clone());
                    }
                }
            }
        }
        for c in changes {
            if c.kind == ChangeKind::Modified
                && (def::is_workflow_file(&c.path) || definition_files.contains(&c.path))
            {
                fx.drop.insert(c.path.clone());
            }
        }
        fx.notes.push(format!(
            "workflows: {} changed definition file(s); {differing} of {compared} job \
             definition(s) in the affected workflows differ{}",
            fx.drop.len(),
            if git.is_some() {
                ""
            } else {
                " (no base revision: every job defined by a changed file)"
            }
        ));
    }

    // 2. Definition files: what a task's commands *are* (the script a step runs, a
    //    file a
    // step names, a test runner's config), recorded as `def:` entries. For a job,
    // also what such a script imports inside the CI tooling area. Application
    // code that a job script imports, or that a build or test command reads, is
    // an input of the job, not a change of how it runs its tests: it is not
    // followed here.
    let rev = engine.reverse();
    let fwd = engine.forward();
    let mut runs = Runs::new(g);
    let job_set: BTreeSet<NodeId> = jobs.iter().map(|(n, _, _)| *n).collect();
    let changed_ix: HashMap<&str, usize> = changes
        .iter()
        .enumerate()
        .map(|(i, c)| (c.path.as_str(), i))
        .collect();
    // A changed file that the definition file `def` imports inside the tooling
    // area.
    let mut memo: HashMap<String, Option<usize>> = HashMap::new();
    let mut tooling_hit = |def: &str| -> Option<usize> {
        if let Some(h) = memo.get(def) {
            return *h;
        }
        let dir = def.rsplit_once('/').map(|(d, _)| format!("{d}/"));
        let inside =
            |p: &str| p.starts_with(".github/") || dir.as_deref().is_some_and(|d| p.starts_with(d));
        let mut hit = None;
        let mut seen: BTreeSet<u32> = BTreeSet::new();
        let mut todo: Vec<u32> = g.node_by_path(def).map(|n| n.0).into_iter().collect();
        while let Some(n) = todo.pop() {
            if !seen.insert(n) || seen.len() > 4096 {
                continue;
            }
            let (succs, attrs) = fwd.neighbors(NodeId(n));
            for (&s, attr) in succs.iter().zip(attrs) {
                // A directory listing or a manifest consulted during resolution is not a
                // reference to the file's contents.
                if matches!(attr.kind(), RefKind::FsReadDir | RefKind::Manifest) {
                    continue;
                }
                let sn = NodeId(s);
                if is_pseudo(g, sn) || g.is_external(sn) || !inside(g.path(sn)) {
                    continue;
                }
                if let Some(&i) = changed_ix.get(g.path(sn)) {
                    hit = Some(i);
                    todo.clear();
                    break;
                }
                todo.push(s);
            }
        }
        memo.insert(def.to_owned(), hit);
        hit
    };
    // Package scripts (and other tasks) whose own definition file changed and that
    // launch tests themselves: the task and the changed file.
    let mut launchers: BTreeMap<NodeId, String> = BTreeMap::new();
    let mut nodes: Vec<NodeId> = runs.recs.keys().copied().collect();
    nodes.sort_unstable();
    for n in nodes {
        let is_job = job_set.contains(&n);
        if is_job && seeds.contains_key(&n) {
            continue;
        }
        let rec = runs.recs[&n];
        let defs = rec
            .runs
            .iter()
            .filter_map(|r| r.as_str().strip_prefix("def:"));
        let mut hit = None;
        for d in defs {
            hit = match changed_ix.get(d) {
                Some(&i) => Some(i),
                None if is_job => tooling_hit(d),
                None => None,
            };
            if hit.is_some() {
                break;
            }
        }
        let Some(i) = hit else { continue };
        if is_job {
            seeds.insert(n, changes[i].path.clone());
        } else if runs.launches(n) {
            launchers.insert(n, changes[i].path.clone());
        }
    }
    // Entries that read a dropped file through explicit references (file-to-file
    // edges).
    if !fx.drop.is_empty() {
        let reach = &mut fx.readers;
        let mut queue: std::collections::VecDeque<NodeId> = Default::default();
        for c in changes.iter().filter(|c| fx.drop.contains(&c.path)) {
            if let Some(n) = g.node_by_path(&c.path)
                && !is_pseudo(g, n)
                && !reach.contains_key(&n)
            {
                reach.insert(n, n);
                queue.push_back(n);
            }
        }
        while let Some(n) = queue.pop_front() {
            let (preds, attrs) = rev.neighbors(n);
            for (&p, attr) in preds.iter().zip(attrs) {
                let pn = NodeId(p);
                if matches!(attr.kind(), RefKind::FsReadDir | RefKind::Manifest) {
                    continue;
                }
                if is_pseudo(g, pn) || g.is_external(pn) || reach.contains_key(&pn) {
                    continue;
                }
                reach.insert(pn, n);
                queue.push_back(pn);
            }
        }
    }

    // 3. Jobs that need or call a changed job.
    let mut todo: Vec<NodeId> = seeds.keys().copied().collect();
    fx.jobs = seeds;
    while let Some(k) = todo.pop() {
        let why = fx.jobs[&k].clone();
        for &p in rev.neighbors(k).0 {
            let pn = NodeId(p);
            if job_set.contains(&pn) && !fx.jobs.contains_key(&pn) {
                fx.jobs.insert(pn, why.clone());
                todo.push(pn);
            }
        }
    }
    if fx.jobs.is_empty() && launchers.is_empty() {
        return fx;
    }

    // 4. The tests the changed jobs (and changed test-launching scripts) run.
    let mut unmapped: Vec<String> = Vec::new();
    let changed_tasks: Vec<(NodeId, String)> = fx
        .jobs
        .iter()
        .chain(launchers.iter())
        .map(|(n, p)| (*n, p.clone()))
        .collect();
    for (j, path) in changed_tasks {
        // A job runs its steps and everything they start in the environment it defines.
        // A package script's definition files are those of its own command.
        let r = if job_set.contains(&j) {
            runs.of(j)
        } else {
            runs.of_command(j)
        };
        if let Some(reason) = r.every_test()
            && unmapped.len() < 3
        {
            unmapped.push(format!("{} ({reason})", g.path(j)));
        }
        for t in runs.tests_of(&r) {
            fx.tests.entry(t).or_insert_with(|| (j, path.clone()));
        }
    }
    fx.notes.push(format!(
        "workflows: {} changed job(s){} run {} test(s){}",
        fx.jobs.len(),
        if launchers.is_empty() {
            String::new()
        } else {
            format!(" and {} changed test-launching script(s)", launchers.len())
        },
        fx.tests.len(),
        if unmapped.is_empty() {
            String::new()
        } else {
            format!(
                "; every test, because of launches that can't be mapped: {}",
                unmapped.join("; ")
            )
        }
    ));
    fx
}

/// Whether `go test` started in `launch` (for the packages below it) runs the
/// test file at `path`: a `./...` pattern stays in its module (it does not
/// enter a directory below `launch` that has a `go.mod`, which `has_go_mod`
/// tells), and it leaves out `vendor`, `testdata` and the directories whose
/// name starts with `.` or `_`.
///
/// A launch at the repository root runs every test below it: the root also
/// stands for a launch that the text of a script names without saying where
/// ([`turborepo_trace_tasks::runs`]).
pub(crate) fn go_test_runs(launch: &str, path: &str, has_go_mod: &dyn Fn(&str) -> bool) -> bool {
    let launch = launch.trim_end_matches('/');
    if launch.is_empty() || launch == "." {
        return true;
    }
    let Some(rest) = path
        .strip_prefix(launch)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return false;
    };
    // The directories from the launch's down to the file's.
    let dirs = rest.rsplit_once('/').map_or("", |(dirs, _)| dirs);
    let mut dir = launch.to_owned();
    for d in dirs.split('/').filter(|d| !d.is_empty()) {
        if d == "vendor" || d == "testdata" || d.starts_with('.') || d.starts_with('_') {
            return false;
        }
        dir.push('/');
        dir.push_str(d);
        if has_go_mod(&dir) {
            return false;
        }
    }
    true
}

/// Tells whether a directory (relative to `root`) has a `go.mod`, for
/// [`go_test_runs`]: asked once per directory.
pub(crate) fn go_mod_dirs(root: &Path) -> impl Fn(&str) -> bool + '_ {
    let known: std::cell::RefCell<HashMap<String, bool>> = Default::default();
    move |dir: &str| {
        if let Some(&has) = known.borrow().get(dir) {
            return has;
        }
        let has = root.join(dir).join("go.mod").is_file();
        known.borrow_mut().insert(dir.to_owned(), has);
        has
    }
}

/// The package scripts whose command changed, added to `fx`: each selects the
/// tests its command runs ([`Runs::of_command`]), as a changed definition
/// file of the script does.
///
/// A script is changed when its text in the `scripts` of a changed
/// `package.json` differs from the base revision's (a new script too). Without
/// a base revision to read, and for a manifest that is new or that does not
/// parse on one side, every script of the manifest counts. A command with
/// other flags, another working directory or another runner can change the
/// outcome of every test it starts, whether or not a file the tests load
/// changed. A launch that can't be mapped to files adds nothing here: its task
/// runs whole on every change (`uncoveredTasks`). `skip` names the changes
/// that are handled elsewhere.
pub fn script_effects(
    g: &Graph,
    root: &Path,
    changes: &[Change],
    git: Option<&Git>,
    skip: &dyn Fn(&str) -> bool,
    fx: &mut Effects,
) {
    let scripts_of = |text: &str| -> Option<serde_json::Map<String, serde_json::Value>> {
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        let obj = v.as_object()?;
        Some(match obj.get("scripts") {
            Some(s) => s.as_object()?.clone(),
            None => serde_json::Map::new(),
        })
    };
    let mut runs: Option<Runs<'_>> = None;
    let has_go_mod = go_mod_dirs(root);
    let (mut scripts, mut tests) = (0usize, 0usize);
    for c in changes {
        let (dir, name) = c.path.rsplit_once('/').unwrap_or(("", c.path.as_str()));
        if name != "package.json" || c.kind == ChangeKind::Deleted || skip(&c.path) {
            continue;
        }
        let Some(new) = std::fs::read_to_string(root.join(&c.path))
            .ok()
            .and_then(|t| scripts_of(&t))
        else {
            continue;
        };
        let old = match (c.kind, git) {
            (ChangeKind::Modified, Some(git)) => git.show(&c.path).and_then(|t| scripts_of(&t)),
            _ => None,
        };
        let dir = if dir.is_empty() { "." } else { dir };
        for (script, text) in &new {
            if old.as_ref().is_some_and(|o| o.get(script) == Some(text)) {
                continue;
            }
            let Some(task) = g.node_by_path(&format!("task:{dir}#{script}")) else {
                continue;
            };
            let runs = runs.get_or_insert_with(|| Runs::new(g));
            let started = runs.of_command(task);
            if !started.any() {
                continue;
            }
            scripts += 1;
            // `go test` stays in the module of the directory it starts in.
            let launches: Vec<(String, String)> = started
                .launches()
                .map(|(fw, d)| (fw.to_owned(), d.to_owned()))
                .collect();
            let started_here = |t: NodeId| {
                let path = g.path(t);
                let frameworks = g.test_frameworks(t);
                launches.iter().any(|(fw, d)| {
                    frameworks.contains(&fw.as_str())
                        && launch_matches(fw, d, path)
                        && (fw != "gotest" || go_test_runs(d, path, &has_go_mod))
                })
            };
            for t in runs.mapped_tests_of(&started) {
                if !started_here(t) {
                    continue;
                }
                if let std::collections::btree_map::Entry::Vacant(e) = fx.tests.entry(t) {
                    e.insert((task, c.path.clone()));
                    tests += 1;
                }
            }
        }
    }
    if scripts > 0 {
        fx.notes.push(format!(
            "scripts: {scripts} changed package script(s) that start tests run {tests} test(s) \
             more"
        ));
    }
}

/// The directories of the packages whose turbo config the config of the
/// package at `dir` extends, directly or through another package's config
/// (`"extends": ["//", "shared-config"]`): the package inherits their task
/// definitions. `package_roots` holds the workspace packages' directories by
/// name; a name it does not hold is tried as a directory.
fn extended_config_dirs(
    root: &Path,
    dir: &str,
    package_roots: &HashMap<String, String>,
) -> Vec<String> {
    use turborepo_trace_tasks::sources::turbo;
    let mut found: Vec<String> = Vec::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(d) = todo.pop() {
        for name in turbo::extended_packages(&root.join(&d)) {
            let other = package_roots.get(&name).cloned().unwrap_or_else(|| {
                name.trim_start_matches("./")
                    .trim_end_matches('/')
                    .to_owned()
            });
            if other != dir && !found.contains(&other) {
                found.push(other.clone());
                todo.push(other);
            }
        }
    }
    found
}

/// selects the tests its command starts ([`Runs::of_command`]), as a changed
/// script does ([`script_effects`]).
///
/// `changes` holds the sections of each changed config that differ
/// (`turbo.json#tasks/test`, `turbo.json#global`), as
/// `turborepo_trace_tasks::sources::turbo::changed_sections` tells them. A
/// task's entry (`dependsOn`, `env`, `inputs`, `outputs`, `command`, any
/// other key) is the definition of the tasks of that name in the packages
/// the config governs: the root config every package, a package's config
/// that package and the packages whose config extends it. What a task depends
/// on, which variables it gets and what it reads can change the outcome of
/// every test it starts, whether or not a file the tests load changed, and
/// turbo runs the task again. The global section is the definition of every
/// task the config governs, unless it differs only in keys that change no task
/// (`turbo::global_changes_tasks`).
///
/// A task that another changed task depends on is not followed: what it
/// writes reaches the tests that read it through the graph. `skip` names the
/// changes that are handled elsewhere.
pub fn turbo_effects(
    g: &Graph,
    root: &Path,
    changes: &[Change],
    git: Option<&Git>,
    skip: &dyn Fn(&str) -> bool,
    fx: &mut Effects,
) {
    use turborepo_trace_tasks::sources::turbo;
    // (config directory, section, config path) of each section that changes tasks.
    let mut sections: Vec<(&str, &str, &str)> = Vec::new();
    for c in changes {
        let Some((config, section)) = turbo::split_section(&c.path) else {
            continue;
        };
        if skip(config) {
            continue;
        }
        if section == turbo::GLOBAL_SECTION {
            let old = git.and_then(|g| g.show(config));
            let new = std::fs::read_to_string(root.join(config)).ok();
            if !turbo::global_changes_tasks(old.as_deref(), new.as_deref()) {
                continue;
            }
        }
        let dir = config.rsplit_once('/').map_or("", |(dir, _)| dir);
        sections.push((dir, section, config));
    }
    if sections.is_empty() {
        return;
    }
    let mut runs = Runs::new(g);
    let has_go_mod = go_mod_dirs(root);
    let mut nodes: Vec<NodeId> = runs.tasks().collect();
    nodes.sort_unstable();
    // A package's config governs the packages whose config extends it too.
    let package_roots: HashMap<String, String> = runs
        .names
        .iter()
        .map(|(root, name)| (name.clone(), root.clone()))
        .collect();
    let mut extended: HashMap<&str, Vec<String>> = HashMap::new();
    let (mut tasks, mut tests) = (0usize, 0usize);
    for task in nodes {
        let Some((dir, name)) = g
            .path(task)
            .strip_prefix("task:")
            .and_then(|rest| rest.rsplit_once('#'))
        else {
            continue;
        };
        let own = turbo::task_section(name);
        let Some((_, _, config)) = sections.iter().find(|(config_dir, section, _)| {
            (*section == turbo::GLOBAL_SECTION || *section == own)
                && (under(config_dir, dir)
                    || extended
                        .entry(dir)
                        .or_insert_with(|| extended_config_dirs(root, dir, &package_roots))
                        .iter()
                        .any(|d| d == config_dir))
        }) else {
            continue;
        };
        let started = runs.of_command(task);
        if !started.any() {
            continue;
        }
        tasks += 1;
        for t in started_tests(g, &mut runs, &started, &has_go_mod) {
            if let std::collections::btree_map::Entry::Vacant(e) = fx.tests.entry(t) {
                e.insert((task, (*config).to_owned()));
                tests += 1;
            }
        }
    }
    if tasks > 0 {
        fx.notes.push(format!(
            "turbo config: {tasks} task(s) with a changed definition that start tests run {tests} \
             test(s) more"
        ));
    }
}

/// The tests that the mapped launches of `started` run: those of each launch's
/// framework where the launch starts them (`go test` stays in the module of
/// the directory it starts in).
fn started_tests(
    g: &Graph,
    runs: &mut Runs<'_>,
    started: &JobRuns,
    has_go_mod: &dyn Fn(&str) -> bool,
) -> Vec<NodeId> {
    let launches: Vec<(String, String)> = started
        .launches()
        .map(|(fw, d)| (fw.to_owned(), d.to_owned()))
        .collect();
    runs.mapped_tests_of(started)
        .into_iter()
        .filter(|&t| {
            let path = g.path(t);
            let frameworks = g.test_frameworks(t);
            launches.iter().any(|(fw, d)| {
                frameworks.contains(&fw.as_str())
                    && launch_matches(fw, d, path)
                    && (fw != "gotest" || go_test_runs(d, path, has_go_mod))
            })
        })
        .collect()
}

impl Effects {
    /// Adds the verdicts to `report`: among `entries`, the changed jobs, the
    /// tests they run and the readers of dropped files are affected.
    pub fn apply(&self, g: &Graph, entries: &NodeSet, report: &mut AffectedReport) {
        if self.jobs.is_empty() && self.tests.is_empty() && self.readers.is_empty() {
            return;
        }
        let mut at: HashMap<NodeId, usize> = HashMap::new();
        for (i, e) in report.entries.iter().enumerate() {
            at.insert(e.entry, i);
        }
        let mut add = |entry: NodeId, witness: Vec<NodeId>, path: &str| {
            if !entries.contains(entry) {
                return;
            }
            let result = EntryResult {
                entry,
                verdict: Verdict::Affected,
                witness,
                cause: Some(Cause::Modified {
                    path: path.to_owned(),
                }),
                uncertain: None,
            };
            match at.get(&entry) {
                // A change is a stronger reason than uncertainty.
                Some(&i) if report.entries[i].cause.is_none() => report.entries[i] = result,
                Some(_) => {}
                None => {
                    at.insert(entry, report.entries.len());
                    report.entries.push(result);
                }
            }
        };
        for (&j, path) in &self.jobs {
            add(j, vec![j], path);
        }
        for (&t, (j, path)) in &self.tests {
            add(t, vec![*j, t], path);
        }
        for &n in self.readers.keys() {
            if !entries.contains(n) {
                continue;
            }
            // The path back from the dropped file, then the other way round.
            let mut chain = vec![n];
            let mut at = n;
            while let Some(&prev) = self.readers.get(&at) {
                if prev == at {
                    break;
                }
                chain.push(prev);
                at = prev;
            }
            chain.reverse();
            let path = g.path(chain[0]).to_owned();
            add(n, chain, &path);
        }
        report
            .entries
            .sort_by(|a, b| g.path(a.entry).cmp(g.path(b.entry)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(
            job_of("gha:.github/workflows/ci.yml#test"),
            Some((".github/workflows/ci.yml", "test"))
        );
        assert_eq!(job_of("task:apps/web#build"), None);
        assert!(under(".", "a/b.test.ts"));
        assert!(under("apps/web", "apps/web/x.test.ts"));
        assert!(under("apps/web/x.test.ts", "apps/web/x.test.ts"));
        assert!(!under("apps/we", "apps/web/x.test.ts"));
    }

    #[test]
    fn go_test_stays_in_its_module_and_skips_what_the_pattern_skips() {
        // Modules: the package's, and one of its own below it.
        let has_go_mod = |dir: &str| matches!(dir, "services/queue" | "services/queue/tools");
        for (launch, path, runs) in [
            ("services/queue", "services/queue/q_test.go", true),
            ("services/queue", "services/queue/worker/w_test.go", true),
            // A launch below the module's directory.
            (
                "services/queue/worker",
                "services/queue/worker/w_test.go",
                true,
            ),
            // The repository root: everything.
            (".", "pkg/p_test.go", true),
            (".", "services/queue/tools/t_test.go", true),
            (".", "services/queue/vendor/dep/d_test.go", true),
            // A module of its own below the launch directory.
            ("services/queue", "services/queue/tools/t_test.go", false),
            (
                "services/queue",
                "services/queue/tools/deep/t_test.go",
                false,
            ),
            ("services", "services/queue/q_test.go", false),
            // Directories a `./...` pattern leaves out.
            (
                "services/queue",
                "services/queue/vendor/dep/d_test.go",
                false,
            ),
            (
                "services/queue",
                "services/queue/a/testdata/x/d_test.go",
                false,
            ),
            ("services/queue", "services/queue/_old/d_test.go", false),
            ("services/queue", "services/queue/.cache/d_test.go", false),
            // Not below the launch directory.
            ("services/queue", "services/mail/m_test.go", false),
            ("services/que", "services/queue/q_test.go", false),
        ] {
            assert_eq!(
                go_test_runs(launch, path, &has_go_mod),
                runs,
                "{launch} {path}"
            );
        }
    }
}
