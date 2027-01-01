//! Test-framework inputs in the graph.
//!
//! During a build, every file of a dirty first-party package is offered to the
//! graph frameworks ([`GRAPH_FRAMEWORKS`]: jest, vitest, the Node.js test
//! runner, pytest, go test, cargo test). Whatever an adapter contributes is
//! stored in the file's shard like any other observation, so it is cached,
//! keyed and invalidated with the shard:
//!
//! | Contribution | Stored as |
//! |---|---|
//! | the governing config file(s) (and, through their own edges, everything a code config imports) | edges from the test to each config file, plus config inputs of the test |
//! | setup files, environments, transformers, presets, conftests, plugins, linked crates, the files compiled with a Go test | edges from the test (module requests resolved with the tracer's language resolver from the adapter's directory) |
//! | mocks registered in setup files | the setup file's own [`Framework::test_inputs`], added to every test |
//! | snapshots, manual mocks, `testdata` files | edges from the test |
//! | what a file that is not a test does with the mock APIs (a helper, a file a setup file imports) | on that file: edges to what it loads itself (`requireActual`) and `mock:` marker edges; a manual mock it registers without a factory is the marker `mock:manual <fw> <mock> for <module>`, which [`crate::compose::mocks`] turns into an edge from the module to the mock |
//! | missing config candidates (`jest.config.ts` next to and above the test), missing mock files, missing `conftest.py` | probes of the test |
//! | `__mocks__` directories, `__snapshots__`, `testdata/**`, package directories | memberships of the test |
//! | module mappers / aliases (jest `moduleNameMapper`, vite `resolve.alias`) | extra edges on every file under the project's root whose import specifier an alias rewrites (unresolved imports the alias resolves lose their uncertainty) |
//! | jest's haste mocks (`<root>/__mocks__/<pkg>`) | extra edges on every file under the project's root that imports `<pkg>` |
//! | which files are tests | [`crate::shard::TestRec`]s (`--tests <framework>`) |
//! | a test that several projects of one config match (the runner runs it once in each) | the inputs of every one of those projects; a `mock:hazard` marker when their runs replace other modules |
//! | per-test and config uncertainties (computed mock paths, unreadable config values) | uncertainties of the test |
//!
//! All of it lives in one group per file, with
//! [`crate::shard::FRAMEWORK_LEVEL`] as its reference index. Adapters read the
//! filesystem through an [`turborepo_trace_core::Fsx`] handle over the tracer's
//! recording dir cache, so config discovery probes and config reads are
//! recorded too.
//!
//! Invalidation: the test's group lists its config files as config inputs
//! (contents are part of the shard key, and `affected` treats them as inputs of
//! the test). Files under a project root and every test candidate also record
//! the governing config files as key-only inputs (in the shard's config table,
//! not referenced by any group): editing a module mapper or a test pattern
//! re-traces the package without making every file of the project depend on the
//! config in queries. Adding or removing a config file changes the first-party
//! keys of the packages it can govern: the package containing it and the
//! packages below its directory (every package below it if it can list
//! projects, [`ConfigPaths::digest_for`]).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use turborepo_trace_core::{
    AnalyzedEdge, Edge, EdgeMark, Fact, FileAnalysis, FileId, Fsx, LangTraits, Phase, RefFlags,
    RefKind, Span, Target, Tracer, Uncertainty, fsx,
    record::{self, Observations},
};
use turborepo_trace_frameworks::{
    DiscoveryMatcher, EdgeKind, Framework, FrameworkInputs, InputRole, ModuleResolver, Project,
    Target as FwTarget, TestInputs,
    common::is_path_request,
    location,
    mocks::{MockScan, mock_inputs},
};

use crate::shard::{FRAMEWORK_LEVEL, LocatedRec};

/// Adapters integrated into the graph, with the language of their test files.
/// Playwright (end-to-end tests that reach the app through URLs, not imports)
/// is selected by its own route-based adapter and is not part of the import
/// graph.
pub const GRAPH_FRAMEWORKS: &[(&str, &str)] = &[
    ("jest", "js"),
    ("vitest", "js"),
    ("node-test", "js"),
    ("pytest", "python"),
    ("gotest", "go"),
    ("cargo-test", "rust"),
];

/// Version of the framework integration, part of the options digest.
pub const INTEGRATION_VERSION: &str = "frameworks-25";

fn adapters() -> Vec<(&'static dyn Framework, &'static str)> {
    GRAPH_FRAMEWORKS
        .iter()
        .filter_map(|(id, lang)| turborepo_trace_frameworks::framework(id).map(|f| (f, *lang)))
        .collect()
}

/// The graph adapters this build compiles in, by id. Part of the graph's
/// identity ([`crate::build::build_id`]): a build without one, such as pytest
/// without the `python` feature, records fewer framework inputs in the same
/// tree, so the two builds must not reuse each other's graph.
pub fn support_key() -> String {
    let ids: Vec<&'static str> = adapters().iter().map(|(f, _)| f.id()).collect();
    ids.join(",")
}

fn config_names() -> Vec<&'static str> {
    let mut names: Vec<&str> = adapters()
        .iter()
        .flat_map(|(f, _)| f.config_file_names().iter().copied())
        .filter(|n| *n != "package.json")
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// The framework config files of the walked tree, for the per-package part of
/// first-party keys ([`ConfigPaths::digest_for`]).
pub struct ConfigPaths {
    repo: PathBuf,
    paths: Vec<String>,
    by_dir: HashMap<String, Vec<usize>>,
    multi: Vec<std::sync::OnceLock<bool>>,
    digests: Mutex<HashMap<String, u128>>,
    below_node_modules: bool,
    manifests: Vec<(String, OnceLock<String>)>,
    fs: Fsx,
}

impl ConfigPaths {
    /// The config files among `files` (repo-relative, sorted).
    pub fn new(fs: Fsx, repo: &Path, files: &[String]) -> Self {
        let names = config_names();
        let paths: Vec<String> = files
            .iter()
            .filter(|f| {
                names
                    .binary_search(&f.rsplit('/').next().unwrap_or(f))
                    .is_ok()
            })
            .cloned()
            .collect();
        let mut by_dir: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, p) in paths.iter().enumerate() {
            let dir = p.rsplit_once('/').map_or("", |(d, _)| d);
            by_dir.entry(dir.to_owned()).or_default().push(i);
        }
        let multi = (0..paths.len())
            .map(|_| std::sync::OnceLock::new())
            .collect();
        let manifests = files
            .iter()
            .filter(|f| f.rsplit('/').next().unwrap_or(f) == "package.json")
            .map(|f| (f.clone(), OnceLock::new()))
            .collect();
        ConfigPaths {
            manifests,
            repo: repo.to_path_buf(),
            paths,
            by_dir,
            multi,
            digests: Mutex::default(),
            below_node_modules: repo.components().any(|c| c.as_os_str() == "node_modules"),
            fs,
        }
    }

    /// Whether the checkout lies below a directory called `node_modules`.
    pub fn below_node_modules(&self) -> bool {
        self.below_node_modules
    }

    fn below(&self, dir: &str) -> &[String] {
        if dir.is_empty() {
            return &self.paths;
        }
        let prefix = format!("{dir}/");
        let lo = self.paths.partition_point(|p| p.as_str() < prefix.as_str());
        let n = self.paths[lo..].partition_point(|p| p.starts_with(prefix.as_str()));
        &self.paths[lo..lo + n]
    }

    fn is_multi(&self, i: usize) -> bool {
        *self.multi[i].get_or_init(|| {
            std::fs::read(self.repo.join(&self.paths[i])).map_or(true, |b| {
                let has = |w: &[u8]| b.windows(w.len()).any(|x| x == w);
                has(b"projects") || has(b"workspace")
            })
        })
    }

    /// The digest of the config paths that can decide how files of the package
    /// rooted at `root` (repo-relative, `""` for the root package) are
    /// tested: configs in its directory tree, and in the directories above
    /// it (config discovery walks up from a file's directory, so a config
    /// elsewhere cannot govern the package's files). A config above that
    /// may list projects or workspace members (`projects`, `workspace`) adds
    /// every config below its directory, since adding or removing one can
    /// change the project list. Part of the package's first-party key:
    /// adding or removing a config elsewhere leaves the key alone.
    ///
    /// Where the checkout lies is no part of it: a shard whose records depend
    /// on that says so itself ([`place_state`]).
    pub fn digest_for(&self, root: &str) -> u128 {
        let configs = self.config_digest_for(root);
        let runs = self.node_test_runs(root);
        if runs.is_empty() {
            return configs;
        }
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(&configs.to_le_bytes());
        for r in runs {
            h.update(&(r.len() as u64).to_le_bytes());
            h.update(r.as_bytes());
        }
        h.digest128()
    }

    fn node_test_runs(&self, root: &str) -> Vec<&str> {
        let prefix = if root.is_empty() {
            String::new()
        } else {
            format!("{root}/")
        };
        self.manifests
            .iter()
            .filter(|(path, _)| {
                let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
                path.starts_with(prefix.as_str())
                    || dir.is_empty()
                    || root.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
            })
            .map(|(path, runs)| {
                runs.get_or_init(|| {
                    let runs = turborepo_trace_frameworks::nodetest::manifest_runs(
                        &self.fs,
                        &self.repo.join(path),
                    );
                    if runs.is_empty() {
                        return String::new();
                    }
                    format!("{path}: {runs:?}").replace(&*self.repo.to_string_lossy(), "")
                })
                .as_str()
            })
            .filter(|r| !r.is_empty())
            .collect()
    }

    fn config_digest_for(&self, root: &str) -> u128 {
        let mut top: Option<&str> = None;
        let mut dir = root;
        loop {
            if self
                .by_dir
                .get(dir)
                .is_some_and(|ix| ix.iter().any(|&i| self.is_multi(i)))
            {
                top = Some(dir);
            }
            if dir.is_empty() {
                break;
            }
            dir = dir.rsplit_once('/').map_or("", |(d, _)| d);
        }
        if let Some(top) = top
            && let Some(&d) = self
                .digests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(top)
        {
            return d;
        }
        let start = top.unwrap_or(root);
        let mut set: Vec<&str> = self.below(start).iter().map(String::as_str).collect();
        let mut dir = start;
        loop {
            if let Some(ix) = self.by_dir.get(dir) {
                for &i in ix {
                    set.push(&self.paths[i]);
                    if self.is_multi(i) {
                        set.extend(self.below(dir).iter().map(String::as_str));
                    }
                }
            }
            if dir.is_empty() {
                break;
            }
            dir = dir.rsplit_once('/').map_or("", |(d, _)| d);
        }
        set.sort_unstable();
        set.dedup();
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(INTEGRATION_VERSION.as_bytes());
        for f in set {
            h.update(&(f.len() as u64).to_le_bytes());
            h.update(f.as_bytes());
        }
        let d = h.digest128();
        if let Some(top) = top {
            self.digests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(top.to_owned(), d);
        }
        d
    }
}

pub(crate) fn place_state(cx: &crate::build::Cx, s: &crate::shard::ArchivedShard) -> Option<bool> {
    s.files
        .iter()
        .any(|f| f.aliased)
        .then(|| cx.fw_configs.below_node_modules())
}

pub(crate) fn place_word(below: bool) -> &'static str {
    if below {
        "below node_modules"
    } else {
        "elsewhere"
    }
}

#[derive(Clone, Debug)]
struct FwEdge {
    kind: RefKind,
    phase: Phase,
    spec: String,
    request: Option<String>,
    is_alias: bool,
    succ: Vec<FileId>,
    manifests: Vec<FileId>,
    links: Vec<FileId>,
    uncertainty: Option<Uncertainty>,
}

impl FwEdge {
    fn split_manifests(mut self) -> impl Iterator<Item = Self> {
        let manifest = (!self.manifests.is_empty()).then(|| Self {
            kind: RefKind::Manifest,
            phase: self.phase,
            spec: self.spec.clone(),
            request: self.request.clone(),
            is_alias: false,
            succ: std::mem::take(&mut self.manifests),
            manifests: Vec::new(),
            links: self.links.clone(),
            uncertainty: None,
        });
        std::iter::once(self).chain(manifest)
    }
}

#[derive(Clone, Debug, Default)]
struct Resolved {
    succ: Vec<FileId>,
    manifests: Vec<FileId>,
    links: Vec<FileId>,
    obs: Observations,
}

struct Loaded {
    fw: &'static dyn Framework,
    lang: &'static str,
    inputs: &'static FrameworkInputs,
    matchers: Vec<DiscoveryMatcher<'static>>,
    obs: Observations,
    key: Arc<Observations>,
    crossed: Vec<PathBuf>,
    choices: Vec<Option<Choice>>,
    config_files: Vec<PathBuf>,
    projects: Vec<OnceLock<ProjectState>>,
    located: Vec<Arc<LocatedRec>>,
}

impl Loaded {
    fn consulted(&self, out: &mut FileFw, obs: &mut Observations) {
        let id = self as *const Loaded as usize;
        if out.consulted.contains(&id) {
            return;
        }
        out.consulted.push(id);
        out.key_reads.extend(self.config_files.iter().cloned());
        key_observation(obs, &self.key);
        if !self.crossed.is_empty() {
            out.reached.push((PathBuf::new(), self.crossed.clone()));
        }
        for l in &self.located {
            if !out.located.iter().any(|o| Arc::ptr_eq(o, l)) {
                out.located.push(Arc::clone(l));
            }
        }
    }
}

fn key_observation(obs: &mut Observations, set: &Arc<Observations>) {
    if !set.is_empty() && !obs.key.iter().any(|k| Arc::ptr_eq(k, set)) {
        obs.key.push(Arc::clone(set));
    }
}

#[derive(Default)]
struct ProjectState {
    edges: Vec<FwEdge>,
    obs: Observations,
    uncertainties: Vec<FwUnc>,
    reached: Vec<Reached>,
}

pub(crate) type Reached = (PathBuf, Vec<PathBuf>);

type Memo<K, V> = Mutex<HashMap<K, Arc<OnceLock<V>>>>;

type Walk = Arc<(Option<PathBuf>, Observations, Vec<Arc<Observations>>)>;

type WalkLevels = HashMap<(usize, PathBuf), Vec<Arc<Observations>>>;

type JsLoads = Arc<(Vec<Arc<Loaded>>, Vec<Arc<Observations>>)>;

type JsProjects = Arc<Vec<(Arc<Loaded>, usize)>>;

type AliasKey = (PathBuf, usize, String, PathBuf);

type Choice = (DiscoveryMatcher<'static>, Arc<Observations>, Vec<PathBuf>);

type FileSets = (Arc<Observations>, Vec<Arc<Observations>>);

fn memo<K: std::hash::Hash + Eq + Clone, V>(m: &Memo<K, V>, k: &K) -> Arc<OnceLock<V>> {
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(g.entry(k.clone()).or_default())
}

pub(crate) static LOADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) static SHARED_TESTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub(crate) struct Fw<'a> {
    tracer: &'a Tracer,
    repo: &'a Path,
    files: &'a [String],
    adapters: Vec<(&'static dyn Framework, &'static str)>,
    config_for: Memo<(usize, PathBuf), Walk>,
    loaded: Memo<(usize, PathBuf), Arc<Loaded>>,
    resolved: Memo<(&'static str, String, PathBuf), Resolved>,
    js_config_index: OnceLock<HashMap<PathBuf, Vec<(usize, PathBuf)>>>,
    js_loads_for: Memo<PathBuf, JsLoads>,
    walk_levels: Mutex<WalkLevels>,
    js_projects_for: Memo<PathBuf, JsProjects>,
    alias_memo: Memo<AliasKey, (Vec<FwEdge>, Observations)>,
    own_sets: dashmap::DashMap<usize, Arc<Observations>>,
    file_sets: Memo<(&'static str, PathBuf), FileSets>,
    places: &'a crate::located::Places,
}

#[derive(Debug, Default)]
pub(crate) struct FileFw {
    pub tests: Vec<(&'static str, Vec<PathBuf>)>,
    pub key_reads: Vec<PathBuf>,
    pub reached: Vec<Reached>,
    consulted: Vec<usize>,
    pub located: Vec<Arc<LocatedRec>>,
}

impl<'a> Fw<'a> {
    pub(crate) fn new(
        tracer: &'a Tracer,
        repo: &'a Path,
        files: &'a [String],
        places: &'a crate::located::Places,
    ) -> Self {
        Fw {
            tracer,
            repo,
            files,
            places,
            adapters: adapters(),
            config_for: Mutex::default(),
            loaded: Mutex::default(),
            resolved: Mutex::default(),
            js_config_index: OnceLock::new(),
            js_loads_for: Mutex::default(),
            walk_levels: Mutex::default(),
            js_projects_for: Mutex::default(),
            alias_memo: Mutex::default(),
            own_sets: dashmap::DashMap::new(),
            file_sets: Mutex::default(),
        }
    }

    fn own(&self, set: Observations) -> Arc<Observations> {
        let set = Arc::new(set);
        self.own_sets
            .insert(Arc::as_ptr(&set) as usize, Arc::clone(&set));
        set
    }

    fn carry(
        &self,
        lang: &'static str,
        from_dir: &Path,
        file: &Observations,
        obs: &mut Observations,
    ) {
        if file.is_empty() {
            return;
        }
        let cell = memo(&self.file_sets, &(lang, from_dir.to_path_buf()));
        let (own, theirs) = crate::once::init_once(&cell, || {
            let mut set = file.clone();
            let theirs = std::mem::take(&mut set.key);
            (self.own(set), theirs)
        });
        for set in std::iter::once(own).chain(theirs) {
            key_observation(obs, set);
        }
    }

    pub(crate) fn into_memos(self) -> Box<dyn Send> {
        Box::new((
            self.config_for,
            self.loaded,
            self.resolved,
            self.js_config_index,
            self.js_loads_for,
            self.walk_levels,
            self.js_projects_for,
            self.alias_memo,
            self.own_sets,
            self.file_sets,
        ))
    }

    fn recorded<R>(&self, f: impl FnOnce() -> R) -> (R, Observations) {
        let frame = record::start();
        let r = f();
        let mut obs = frame.finish();
        obs.listings.clear();
        (r, obs)
    }

    fn fsx(&self) -> Fsx {
        Fsx::new(Arc::clone(self.tracer.fs_arc()))
    }

    pub(crate) fn loaded_count(&self) -> usize {
        self.loaded.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn config_for(&self, ai: usize, dir: &Path) -> Walk {
        let cell = memo(&self.config_for, &(ai, dir.to_path_buf()));
        crate::once::init_once(&cell, || {
            let fw = self.adapters[ai].0;
            let fs = self.fsx();
            let ((config, obs), log) = fsx::with_log(|| {
                self.recorded(|| fw.config_for(&dir.join("__turbotrace_probe__"), &fs))
            });
            let levels = self.walk_levels(ai, self.key_of(&obs, &log, &[]));
            Arc::new((config, obs, levels))
        })
        .clone()
    }

    fn walk_levels(&self, ai: usize, key: Observations) -> Vec<Arc<Observations>> {
        if !key.packages.is_empty() {
            return vec![self.own(key)];
        }
        let mut by_dir: std::collections::BTreeMap<PathBuf, Observations> = Default::default();
        let dir_of = |p: &Path| p.parent().unwrap_or(p).to_path_buf();
        for p in key.missing {
            by_dir.entry(dir_of(&p)).or_default().missing.push(p);
        }
        for p in key.reads {
            by_dir.entry(dir_of(&p)).or_default().reads.push(p);
        }
        for p in key.view_reads {
            by_dir.entry(dir_of(&p)).or_default().view_reads.push(p);
        }
        for p in key.loader_reads {
            by_dir.entry(dir_of(&p)).or_default().loader_reads.push(p);
        }
        for (d, pattern) in key.listings {
            by_dir
                .entry(d.clone())
                .or_default()
                .listings
                .push((d, pattern));
        }
        let mut known = self.walk_levels.lock().unwrap_or_else(|e| e.into_inner());
        by_dir
            .into_iter()
            .map(|(dir, set)| {
                let sets = known.entry((ai, dir)).or_default();
                match sets.iter().find(|s| ***s == set) {
                    Some(s) => Arc::clone(s),
                    None => {
                        let s = self.own(set);
                        sets.push(Arc::clone(&s));
                        s
                    }
                }
            })
            .collect()
    }

    fn key_of(&self, obs: &Observations, log: &fsx::Log, config_files: &[PathBuf]) -> Observations {
        let mut key = Observations {
            missing: obs.missing.clone(),
            listings: log.listed.clone(),
            reads: obs.reads.clone(),
            path_reads: Vec::new(),
            view_reads: obs.view_reads.clone(),
            loader_reads: obs.loader_reads.clone(),
            packages: obs.packages.clone(),
            links: obs.links.clone(),
            key: Vec::new(),
            aliased: false,
        };
        key.reads.extend(log.read.iter().cloned());
        key.reads.retain(|r| config_files.binary_search(r).is_err());
        let read: std::collections::HashSet<&PathBuf> = key
            .reads
            .iter()
            .chain(&key.view_reads)
            .chain(&key.loader_reads)
            .chain(config_files)
            .collect();
        let asked: Vec<PathBuf> = log
            .asked
            .iter()
            .chain(&obs.path_reads)
            .filter(|p| !read.contains(p))
            .cloned()
            .collect();
        key.missing.extend(asked);
        key.dedup();
        key
    }

    fn load(&self, ai: usize, config: &Path) -> Arc<Loaded> {
        let cell = memo(&self.loaded, &(ai, config.to_path_buf()));
        Arc::clone(crate::once::init_once(&cell, || {
            LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (fw, lang) = self.adapters[ai];
            let fs = self.fsx();
            let ((mut inputs, obs), mut log) =
                fsx::with_log(|| self.recorded(|| fw.load(config, &fs)));
            dedupe_project_identities(&mut inputs);
            let mut config_files: Vec<PathBuf> = inputs.config_file.iter().cloned().collect();
            for p in &inputs.projects {
                config_files.extend(p.config_file.iter().cloned());
                config_files.extend(p.global.config_files.iter().cloned());
            }
            config_files.sort();
            config_files.dedup();
            let mut parts: Vec<(String, fsx::Log)> = Vec::new();
            for (name, part) in std::mem::take(&mut log.parts) {
                let named = inputs
                    .projects
                    .iter()
                    .any(|p| p.discovery.choice.as_ref().is_some_and(|c| c.part == name));
                if named {
                    parts.push((name, part));
                } else {
                    log.extend(part);
                }
            }
            let parts: Vec<(String, Arc<Observations>, Vec<PathBuf>)> = parts
                .into_iter()
                .map(|(name, part)| {
                    let set = self.key_of(&Observations::default(), &part, &config_files);
                    (name, self.own(set), self.crossed(&part))
                })
                .collect();
            let key = self.own(self.key_of(&obs, &log, &config_files));
            let crossed = self.crossed(&log);
            let projects = inputs.projects.iter().map(|_| OnceLock::new()).collect();
            let inputs: &'static FrameworkInputs = Box::leak(Box::new(inputs));
            let matchers = inputs
                .projects
                .iter()
                .map(|p| p.discovery.matcher().rooted(self.repo))
                .collect();
            let choices = inputs
                .projects
                .iter()
                .map(|p| {
                    let c = p.discovery.choice.as_deref()?;
                    let (_, set, crossed) = parts.iter().find(|(name, _, _)| *name == c.part)?;
                    Some((
                        c.other.matcher().rooted(self.repo),
                        Arc::clone(set),
                        crossed.clone(),
                    ))
                })
                .collect();
            let mut located: Vec<Arc<LocatedRec>> = Vec::new();
            for p in &inputs.projects {
                let Some((spec, _)) = location::ProjectSpec::of(&p.discovery) else {
                    continue;
                };
                let spec = spec.to_text();
                let rec = LocatedRec {
                    config: self.display(p.config_file.as_deref().unwrap_or(config)),
                    root: self.places.state(&spec).to_string(),
                    spec,
                };
                if !located.iter().any(|l| **l == rec) {
                    located.push(Arc::new(rec));
                }
            }
            Arc::new(Loaded {
                fw,
                lang,
                inputs,
                matchers,
                obs,
                key,
                crossed,
                choices,
                config_files,
                projects,
                located,
            })
        }))
    }
}

fn dedupe_project_identities(inputs: &mut turborepo_trace_frameworks::FrameworkInputs) {
    let mut seen = std::collections::HashSet::new();
    inputs.projects.retain(|p| {
        let Some(config) = p.config_file.clone() else {
            return true;
        };
        seen.insert((config, p.root_dir.clone(), p.name.clone()))
    });
}

impl<'a> Fw<'a> {
    fn crossed(&self, log: &fsx::Log) -> Vec<PathBuf> {
        let mut links: Vec<PathBuf> = log
            .links
            .iter()
            .filter(|l| l.starts_with(self.repo))
            .cloned()
            .collect();
        links.sort();
        links.dedup();
        links
    }

    fn resolve(&self, lang: &'static str, request: &str, from_dir: &Path) -> Resolved {
        self.resolved_cell(lang, request, from_dir)
            .get()
            .cloned()
            .unwrap_or_default()
    }

    fn resolved_cell(
        &self,
        lang: &'static str,
        request: &str,
        from_dir: &Path,
    ) -> Arc<OnceLock<Resolved>> {
        let cell = memo(
            &self.resolved,
            &(lang, request.to_owned(), from_dir.to_path_buf()),
        );
        crate::once::init_once(&cell, || {
            let Some(language) = self.tracer.languages().iter().find(|l| l.id().0 == lang) else {
                return Resolved::default();
            };
            let Some(module) = language.module_ref(request) else {
                return Resolved::default();
            };
            let a = self.tracer.analyze_refs(
                &from_dir.join(module.file),
                language.id(),
                vec![module.raw],
            );
            let mut out = Resolved::default();
            for g in &a.groups {
                match g.ref_index {
                    Some(0) => {
                        for e in &a.edges[g.edges.clone()] {
                            if e.edge.kind == RefKind::Manifest {
                                out.manifests.extend(e.succ.iter().copied());
                            } else {
                                out.succ.extend(e.succ.iter().copied());
                            }
                            out.links.extend(e.links.iter().copied());
                        }
                        out.obs.extend_from(&g.observations);
                    }
                    None => self.carry(lang, from_dir, &g.observations, &mut out.obs),
                    Some(_) => {}
                }
            }
            out
        });
        cell
    }

    fn target_edge(
        &self,
        lang: &'static str,
        kind: RefKind,
        phase: Phase,
        label: &str,
        target: &FwTarget,
        obs: &mut Observations,
    ) -> Option<FwEdge> {
        match target {
            FwTarget::Path(p) => {
                let p = fsx::normalize(p);
                if self.tracer.fs().is_host_path(&p) {
                    return None;
                }
                let (real, real_id, links) = self.tracer.realize(&p);
                let inside = !self.tracer.fs().is_host_path(&real);
                if self.tracer.fs().is_file(&p) {
                    let (succ, links) = if inside {
                        (real_id, links)
                    } else {
                        (self.tracer.intern(&p), Vec::new())
                    };
                    Some(FwEdge {
                        kind,
                        phase,
                        spec: format!("{label} {}", self.display(&p)),
                        request: None,
                        is_alias: false,
                        manifests: Vec::new(),
                        succ: vec![succ],
                        links,
                        uncertainty: None,
                    })
                } else {
                    if inside && *real != *p {
                        obs.missing.push(real.to_path_buf());
                    }
                    obs.missing.push(p);
                    None
                }
            }
            FwTarget::Module { request, from_dir } => {
                let r = self.resolve(lang, request, from_dir);
                obs.extend_from(&r.obs);
                let shown = self.shown_request(request);
                let orig = shown.clone().into_owned();
                let spec = if r.succ.is_empty() {
                    shown.into_owned()
                } else {
                    format!("{label} {shown}")
                };
                Some(FwEdge {
                    kind,
                    phase,
                    spec,
                    request: Some(orig),
                    is_alias: false,
                    succ: r.succ,
                    manifests: r.manifests,
                    links: r.links,
                    uncertainty: None,
                })
            }
        }
    }

    fn shown_request<'r>(&self, request: &'r str) -> std::borrow::Cow<'r, str> {
        let p = Path::new(request);
        if !p.is_absolute() || p.starts_with(self.repo) {
            return request.into();
        }
        for (up, dir) in self.repo.ancestors().enumerate().skip(1).take(2) {
            if dir.parent().is_some()
                && let Ok(rest) = p.strip_prefix(dir)
            {
                return format!("{}{}", "../".repeat(up), rest.display()).into();
            }
        }
        request.into()
    }

    fn display(&self, p: &Path) -> String {
        p.strip_prefix(self.repo)
            .map(|r| r.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string_lossy().into_owned())
    }

    fn test_input_edges(
        &self,
        lang: &'static str,
        fw_id: &str,
        ti: &TestInputs,
        edges: &mut Vec<FwEdge>,
        obs: &mut Observations,
        uncs: &mut Vec<FwUnc>,
    ) {
        for e in &ti.entries {
            let (kind, phase) = role_kind(lang, e.role);
            let label = format!("{fw_id}:{}", role_name(e.role));
            if let Some(x) = self.target_edge(lang, kind, phase, &label, &e.target, obs) {
                edges.push(x);
            }
        }
        for e in &ti.edges {
            let (kind, label) = match e.kind {
                EdgeKind::Snapshot => (RefKind::FsRead, "snapshot"),
                EdgeKind::ManualMock => (code_kind(lang), "manual_mock"),
            };
            let label = format!("{fw_id}:{label}");
            if let Some(x) = self.target_edge(
                lang,
                kind,
                Phase::Runtime,
                &label,
                &FwTarget::Path(e.to.clone()),
                obs,
            ) {
                edges.push(x);
            }
        }
        obs.missing
            .extend(ti.probes.iter().map(|p| fsx::normalize(p)));
        obs.listings.extend(
            ti.memberships
                .iter()
                .map(|m| (fsx::normalize(&m.dir), m.pattern.clone())),
        );
        uncs.extend(ti.uncertainties.iter().map(fw_unc));
        self.mock_markers(fw_id, ti, edges);
    }

    fn mock_markers(&self, fw_id: &str, ti: &TestInputs, edges: &mut Vec<FwEdge>) {
        let at = self.display(&ti.test);
        for r in &ti.replaced {
            let mut m = marker(format!(
                "mock:replaces {fw_id} {} {} @ {at}:{}",
                if r.by_path { "path" } else { "name" },
                self.display(&r.module),
                r.line
            ));
            m.request = Some(r.request.clone());
            edges.push(m);
        }
        for p in &ti.loaded_real {
            edges.push(marker(format!("mock:actual {}", self.display(p))));
        }
        for h in &ti.mock_hazards {
            edges.push(marker(format!("mock:hazard {} @ {at}:{}", h.what, h.line)));
        }
        for l in &ti.lazy_mocks {
            edges.push(marker(crate::compose::mocks::manual_marker(
                fw_id,
                &self.display(&l.mock),
                &self.display(&l.module),
            )));
        }
    }

    fn project_state<'l>(&self, l: &'l Loaded, pi: usize) -> &'l ProjectState {
        crate::once::init_once(&l.projects[pi], || {
            let p = &l.inputs.projects[pi];
            let id = l.fw.id();
            let mut st = ProjectState::default();
            let mut obs = l.obs.clone();
            for c in &l.config_files {
                obs.reads.push(c.clone());
                let code = p.global.js_entries.contains(c);
                let kind = if code {
                    RefKind::Require
                } else {
                    RefKind::FsRead
                };
                if let Some(e) = self.target_edge(
                    l.lang,
                    kind,
                    Phase::Runtime,
                    &format!("{id}:config"),
                    &FwTarget::Path(c.clone()),
                    &mut obs,
                ) {
                    st.edges.push(e);
                }
            }
            for c in &p.global.js_entries {
                if let Some(e) = self.target_edge(
                    l.lang,
                    RefKind::Require,
                    Phase::Runtime,
                    &format!("{id}:config"),
                    &FwTarget::Path(c.clone()),
                    &mut obs,
                ) {
                    st.edges.push(e);
                }
            }
            for e in &p.global.entries {
                let (kind, phase) = role_kind(l.lang, e.role);
                let label = format!("{id}:{}", role_name(e.role));
                let Some(x) = self.target_edge(l.lang, kind, phase, &label, &e.target, &mut obs)
                else {
                    continue;
                };
                if matches!(
                    e.role,
                    InputRole::SetupFile | InputRole::SetupFileAfterEnv | InputRole::Conftest
                ) {
                    for &f in &x.succ {
                        let path = self.tracer.path_of(f);
                        if path.strip_prefix(self.repo).is_ok_and(|rel| {
                            !rel.components().any(|c| c.as_os_str() == "node_modules")
                        }) {
                            let res = Resolver::new(self, l.lang);
                            let fs = self.fsx();
                            let (ti, o) = self.recorded(|| {
                                let src = fs.read(&*path).unwrap_or_default();
                                l.fw.test_inputs(p, &path, &src, &res, &fs)
                            });
                            obs.extend(o);
                            st.reached.extend(res.reached.take());
                            obs.extend(res.obs.into_inner());
                            let mut setup_edges = Vec::new();
                            self.test_input_edges(
                                l.lang,
                                id,
                                &ti,
                                &mut setup_edges,
                                &mut obs,
                                &mut st.uncertainties,
                            );
                            st.edges.extend(setup_edges);
                        }
                    }
                }
                st.edges.push(x);
            }
            for e in &p.global.edges {
                if let Some(x) = self.target_edge(
                    l.lang,
                    code_kind(l.lang),
                    Phase::Runtime,
                    &format!("{id}:implicit"),
                    &FwTarget::Path(e.to.clone()),
                    &mut obs,
                ) {
                    st.edges.push(x);
                }
            }
            if let Some(why) = &p.mocks.unreliable {
                let at = l.inputs.config_file.as_deref().map(|c| self.display(c));
                st.edges.push(marker(format!(
                    "mock:hazard {why} @ {}:0",
                    at.as_deref().unwrap_or(id)
                )));
            }
            obs.reads
                .extend(p.global.reads.iter().map(|p| fsx::normalize(p)));
            obs.missing
                .extend(p.global.probes.iter().map(|p| fsx::normalize(p)));
            obs.listings.extend(
                p.global
                    .memberships
                    .iter()
                    .map(|m| (fsx::normalize(&m.dir), m.pattern.clone())),
            );
            st.uncertainties.extend(
                l.inputs
                    .uncertainties
                    .iter()
                    .chain(&p.uncertainties)
                    .filter(|u| counts_for_tests(u))
                    .map(fw_unc),
            );
            obs.dedup();
            st.obs = obs;
            st
        })
    }

    fn js_config_index(&self) -> &HashMap<PathBuf, Vec<(usize, PathBuf)>> {
        crate::once::init_once(&self.js_config_index, || {
            let mut out: HashMap<PathBuf, Vec<(usize, PathBuf)>> = HashMap::new();
            for (ai, (fw, lang)) in self.adapters.iter().enumerate() {
                if !LangTraits::of(lang).rewrites_modules {
                    continue;
                }
                let names = fw.config_file_names();
                for f in self.files {
                    let base = f.rsplit('/').next().unwrap_or(f);
                    if names.contains(&base) {
                        let c = self.repo.join(f);
                        let dir = c.parent().unwrap_or(self.repo).to_path_buf();
                        out.entry(dir).or_default().push((ai, c));
                    }
                }
            }
            out
        })
    }

    fn js_projects_for(&self, dir: &Path) -> JsProjects {
        let cell = memo(&self.js_projects_for, &dir.to_path_buf());
        crate::once::init_once(&cell, || {
            let mut out = Vec::new();
            for l in &self.js_loads_for(dir).0 {
                for (pi, p) in l.inputs.projects.iter().enumerate() {
                    let under_root = dir.starts_with(&p.root_dir)
                        || p.resolution.roots.iter().any(|r| dir.starts_with(r))
                        || p.discovery.roots.iter().any(|r| dir.starts_with(r));
                    if under_root {
                        out.push((Arc::clone(l), pi));
                    }
                }
            }
            Arc::new(out)
        })
        .clone()
    }

    fn js_loads_for(&self, dir: &Path) -> JsLoads {
        let cell = memo(&self.js_loads_for, &dir.to_path_buf());
        crate::once::init_once(&cell, || {
            let mut out = Vec::new();
            let mut walks: Vec<Arc<Observations>> = Vec::new();
            let mut d = Some(dir);
            while let Some(cur) = d {
                for (ai, (_, lang)) in self.adapters.iter().enumerate() {
                    if !LangTraits::of(lang).rewrites_modules {
                        continue;
                    }
                    let walk = self.config_for(ai, cur);
                    let (gov, _, levels) = &*walk;
                    for level in levels {
                        if !walks.iter().any(|w| Arc::ptr_eq(w, level)) {
                            walks.push(Arc::clone(level));
                        }
                    }
                    if let Some(c) = gov.as_ref().filter(|c| c.parent() == Some(cur)) {
                        out.push(self.load(ai, c));
                    }
                }
                if cur == self.repo {
                    break;
                }
                d = cur.parent();
            }
            Arc::new((out, walks))
        })
        .clone()
    }

    fn alias_edges(
        &self,
        l: &Loaded,
        pi: usize,
        spec: &str,
        dir: &Path,
    ) -> (Vec<FwEdge>, Observations) {
        let p = &l.inputs.projects[pi];
        let hit = if p.resolution.aliases.is_empty() {
            None
        } else {
            p.resolution.apply(spec)
        };
        let mut haste: Vec<(String, PathBuf)> = Vec::new();
        if p.mocks.implicit_package_mocks
            && !p.mocks.haste_mocks.is_empty()
            && !is_path_request(spec)
        {
            let pkg = package_name(spec);
            for name in [spec, pkg] {
                let lo = p
                    .mocks
                    .haste_mocks
                    .partition_point(|(k, _)| k.as_str() < name);
                for (k, m) in &p.mocks.haste_mocks[lo..] {
                    if k != name {
                        break;
                    }
                    haste.push((k.clone(), m.clone()));
                }
                if pkg == spec {
                    break;
                }
            }
        }
        if hit.is_none() && haste.is_empty() {
            return Default::default();
        }
        let dir_key = match &hit {
            None => PathBuf::new(),
            Some(_) => dir.to_path_buf(),
        };
        let key = l.inputs.config_file.clone().unwrap_or_default();
        let cell = memo(&self.alias_memo, &(key, pi, spec.to_owned(), dir_key));
        crate::once::init_once(&cell, || {
            let id = l.fw.id();
            let mut edges = Vec::new();
            let mut obs = Observations::default();
            if let Some(hit) = &hit {
                let source = p.resolution.aliases[hit.alias].source;
                for req in &hit.requests {
                    let r = self.resolve("js", req, dir);
                    obs.extend_from(&r.obs);
                    if !r.succ.is_empty() || !r.manifests.is_empty() {
                        edges.push(FwEdge {
                            kind: RefKind::Require,
                            phase: Phase::Runtime,
                            spec: format!(
                                "{id}:{source} {spec} -> {}",
                                turborepo_trace_core::fs::from_base(self.repo, req)
                            ),
                            request: Some(spec.to_owned()),
                            is_alias: !r.succ.is_empty(),
                            succ: r.succ,
                            manifests: r.manifests,
                            links: r.links,
                            uncertainty: None,
                        });
                    }
                }
            }
            for (name, mock) in &haste {
                let mock = fsx::normalize(mock);
                if self.tracer.fs().is_file(&mock) {
                    edges.push(FwEdge {
                        kind: RefKind::Require,
                        phase: Phase::Runtime,
                        spec: format!("{id}:haste_mock {name}"),
                        request: Some(name.clone()),
                        is_alias: false,
                        manifests: Vec::new(),
                        succ: vec![self.tracer.intern(&mock)],
                        links: Vec::new(),
                        uncertainty: None,
                    });
                } else {
                    obs.missing.push(mock);
                }
            }
            (edges, obs)
        })
        .clone()
    }

    fn drop_config_values(&self, path: &Path, dir: &Path, a: &mut FileAnalysis, out: &mut FileFw) {
        let Some(cands) = self.js_config_index().get(dir) else {
            return;
        };
        let mut values: Vec<&'static turborepo_trace_frameworks::ConfigValues> = Vec::new();
        for (ai, c) in cands {
            if c != path || self.config_for(*ai, dir).0.as_deref() != Some(path) {
                continue;
            }
            let l = self.load(*ai, c);
            out.key_reads.extend(l.config_files.iter().cloned());
            values.extend(
                l.inputs
                    .projects
                    .iter()
                    .filter_map(|p| p.global.values.as_ref())
                    .filter(|v| v.file == path),
            );
        }
        if values.is_empty() {
            return;
        }
        let Some(ex) = a.extraction.as_ref() else {
            return;
        };
        let src = self.tracer.fs().read_cached(path).ok();
        let within = |ranges: &[(u32, u32)], s: Span| {
            ranges.iter().any(|&(a, b)| a <= s.start && s.end <= b)
        };
        let mut dropped: Vec<usize> = Vec::new();
        let mut data: Vec<usize> = Vec::new();
        for (gi, g) in a.groups.iter().enumerate() {
            let Some(r) = g
                .ref_index
                .filter(|&i| i != FRAMEWORK_LEVEL)
                .and_then(|i| ex.refs.get(i as usize))
            else {
                continue;
            };
            if values.iter().any(|v| {
                v.runner
                    .iter()
                    .any(|&(a, b)| a <= r.span.start && r.span.start < b)
            }) {
                data.push(gi);
                continue;
            }
            if values.iter().any(|v| within(&v.modelled, r.span)) {
                dropped.push(gi);
                continue;
            }
            let is_value = match r.kind {
                RefKind::Asset => true,
                RefKind::FsRead => src.as_deref().is_some_and(|s| {
                    let at = s.get(r.span.start as usize..).unwrap_or_default();
                    at.strip_prefix(b"new")
                        .is_some_and(|rest| rest.trim_ascii_start().starts_with(b"URL"))
                }),
                _ => false,
            };
            let turborepo_trace_core::Specifier::Literal(spec) = &r.spec else {
                continue;
            };
            if !is_value || r.base != turborepo_trace_core::Base::FileDir {
                continue;
            }
            let abs = fsx::normalize(&dir.join(spec.as_ref()));
            if values
                .iter()
                .any(|v| v.paths.contains(&abs) && !within(&v.opaque, r.span))
            {
                dropped.push(gi);
            }
        }
        for gi in dropped {
            let g = &mut a.groups[gi];
            g.edges = g.edges.start..g.edges.start;
            g.observations = Observations::default();
        }
        for gi in data {
            for e in &mut a.edges[a.groups[gi].edges.clone()] {
                e.edge.flags |= RefFlags::DATA;
            }
        }
    }

    pub(crate) fn augment(&self, path: &Path, a: &mut FileAnalysis) -> FileFw {
        let mut out = FileFw::default();
        let Some(lang) = a.extraction.as_ref().map(|e| e.lang.0) else {
            return out;
        };
        let Some(dir) = path.parent() else {
            return out;
        };
        let mut edges: Vec<FwEdge> = Vec::new();
        let mut obs = Observations::default();
        let mut uncs: Vec<FwUnc> = Vec::new();
        let mut walks: Vec<Arc<Observations>> = Vec::new();

        if LangTraits::of(lang).config_evaluated {
            self.drop_config_values(path, dir, a, &mut out);
        }

        for ai in 0..self.adapters.len() {
            let (fw, fw_lang) = self.adapters[ai];
            if fw_lang != lang || !candidate(fw.id(), path) {
                continue;
            }
            let walk = self.config_for(ai, dir);
            let (config, cobs, levels) = &*walk;
            walks.extend(levels.iter().cloned());
            let Some(config) = config else { continue };
            let l = self.load(ai, config);
            l.consulted(&mut out, &mut obs);
            for (pi, choice) in l.choices.iter().enumerate() {
                if let Some((other, set, crossed)) = choice
                    && let Some(c) = l.inputs.projects[pi].discovery.choice.as_deref()
                    && c.decides(l.matchers[pi].is_test(path), other.is_test(path))
                {
                    key_observation(&mut obs, set);
                    if !crossed.is_empty() {
                        out.reached.push((PathBuf::new(), crossed.clone()));
                    }
                }
            }
            let mut matched: Vec<usize> = (0..l.matchers.len())
                .filter(|&pi| l.matchers[pi].is_test(path))
                .collect();
            if first_project_only() {
                matched.truncate(1);
            }
            if matched.is_empty() {
                continue;
            }
            if matched.len() > 1 && turborepo_trace_core::timing::enabled() {
                SHARED_TESTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let mut cwds: Vec<PathBuf> = Vec::new();
            for &pi in &matched {
                cwds.extend(test_cwds(
                    fw,
                    fw_lang,
                    l.inputs,
                    &l.inputs.projects[pi],
                    path,
                ));
            }
            cwds.sort();
            cwds.dedup();
            out.tests.push((fw.id(), cwds));
            if fw.id() == "jest"
                && let [pi] = matched.as_slice()
                && l.inputs.projects[*pi].global.isolated_ts_jest
            {
                edges.push(marker("jest:isolated-transform".into()));
            }
            obs.extend_from(cobs);
            let mocks = a.extraction.as_ref().map(|e| {
                e.facts
                    .iter()
                    .find_map(|f| MockScan::decode(f))
                    .unwrap_or_default()
            });
            let mut replaced: Vec<std::collections::BTreeSet<String>> = Vec::new();
            for &pi in &matched {
                let st = self.project_state(&l, pi);
                let mut own: Vec<FwEdge> = st.edges.to_vec();
                obs.extend_from(&st.obs);
                uncs.extend(st.uncertainties.iter().cloned());
                out.reached.extend(st.reached.iter().cloned());
                let project: &Project = &l.inputs.projects[pi];
                let res = Resolver::new(self, fw_lang);
                let fs = self.fsx();
                let (ti, tobs) = self.recorded(|| {
                    let src = fs.read(path).unwrap_or_default();
                    fw.test_inputs_scanned(project, path, &src, &res, mocks.as_ref(), &fs)
                });
                obs.extend(tobs);
                out.reached.extend(res.reached.take());
                obs.extend(res.obs.into_inner());
                self.test_input_edges(fw_lang, fw.id(), &ti, &mut own, &mut obs, &mut uncs);
                replaced.push(
                    own.iter()
                        .filter_map(|e| e.spec.strip_prefix("mock:replaces "))
                        .map(|m| m.split(" @ ").next().unwrap_or(m).to_owned())
                        .collect(),
                );
                edges.append(&mut own);
            }
            if replaced.windows(2).any(|w| w[0] != w[1]) {
                edges.push(marker(format!(
                    "mock:hazard the projects that run the test replace other modules @ {}:0",
                    self.display(path)
                )));
            }
        }

        if LangTraits::of(lang).rewrites_modules {
            let loads = self.js_loads_for(dir);
            walks.extend(loads.1.iter().cloned());
            for l in &loads.0 {
                l.consulted(&mut out, &mut obs);
            }
            let projects = self.js_projects_for(dir);
            if !projects.is_empty() {
                let groups = edge_groups(a);
                for (i, &group) in groups.iter().enumerate() {
                    let e = &a.edges[i].edge;
                    if !matches!(
                        e.kind,
                        RefKind::Import
                            | RefKind::Require
                            | RefKind::DynamicImport
                            | RefKind::ReExport
                    ) || e.spec.is_empty()
                        || e.spec.contains('\n')
                    {
                        continue;
                    }
                    let Some((specs, complete)) = edge_specs(a, i, group) else {
                        continue;
                    };
                    let unresolved = a.edges[i].succ.is_empty();
                    let mut all_by_alias = complete && !specs.is_empty();
                    for (spec, is_pattern) in specs {
                        if spec.is_empty() || spec.contains('\n') {
                            all_by_alias = false;
                            continue;
                        }
                        if is_pattern {
                            all_by_alias = false;
                            if unresolved
                                && !spec.starts_with(['.', '/'])
                                && !spec.contains(':')
                                && let Some((l, _)) = projects.iter().find(|(l, pi)| {
                                    !l.inputs.projects[*pi].resolution.aliases.is_empty()
                                })
                            {
                                uncs.push(FwUnc::load(Uncertainty::new(
                                    turborepo_trace_core::UncertaintyKind::ConditionalResolution,
                                    Span::DUMMY,
                                    format!(
                                        "pattern '{spec}': a module mapper of the {} \
                                         configuration may apply to what it names; not expanded",
                                        l.fw.id()
                                    ),
                                )));
                            }
                            continue;
                        }
                        let mut resolved_by_alias = false;
                        for (l, pi) in projects.iter() {
                            let (es, o) = self.alias_edges(l, *pi, &spec, dir);
                            resolved_by_alias |= es.iter().any(|x| x.is_alias);
                            edges.extend(es);
                            obs.extend(o);
                            let proj = &l.inputs.projects[*pi];
                            if proj.resolution.condition_requests.contains(&spec)
                                && a.edges[i].succ.iter().any(|&f| {
                                    let p = self.tracer.path_of(f);
                                    p.strip_prefix(self.repo).is_ok_and(|rel| {
                                        !rel.components().any(|c| c.as_os_str() == "node_modules")
                                    }) && p.file_name().is_some_and(|n| n != "package.json")
                                })
                            {
                                uncs.push(FwUnc::load(Uncertainty::new(
                                    turborepo_trace_core::UncertaintyKind::ConditionalResolution,
                                    Span::DUMMY,
                                    format!(
                                        "'{spec}': the {} resolver changes its export conditions; \
                                         another file of the package may be loaded",
                                        l.fw.id()
                                    ),
                                )));
                            }
                            let id = spec.split_once('?').map_or(spec.as_str(), |(p, _)| p);
                            let traced = !a.edges[i].succ.is_empty()
                                && a.edges[i].succ.iter().all(|&f| {
                                    self.tracer
                                        .languages()
                                        .by_extension(&self.tracer.path_of(f))
                                        .is_some()
                                });
                            for ld in &l.inputs.projects[*pi].resolution.loaders {
                                if !traced && ld.suffixes.iter().any(|s| id.ends_with(s.as_str())) {
                                    uncs.push(FwUnc::read(Uncertainty::new(
                                    turborepo_trace_core::UncertaintyKind::ConditionalResolution,
                                    Span::DUMMY,
                                    format!(
                                        "'{spec}' is compiled by the {} plugin '{}'; files it reads for the module are not traced",
                                        l.fw.id(),
                                        ld.plugin
                                    ),
                                )));
                                }
                            }
                        }
                        all_by_alias &= resolved_by_alias;
                    }
                    if unresolved && all_by_alias {
                        a.edges[i].edge.uncertainty = None;
                    }
                }
            }
        }
        if LangTraits::of(lang).mock_facts
            && out.tests.is_empty()
            && let Some(scan) = a
                .extraction
                .as_ref()
                .and_then(|e| e.facts.iter().find_map(|f| MockScan::decode(f)))
        {
            let projects = self.js_projects_for(dir);
            let res = Resolver::new(self, "js");
            let fs = self.fsx();
            let (ti, tobs) = self.recorded(|| {
                let mut ti = TestInputs {
                    test: path.to_path_buf(),
                    ..TestInputs::default()
                };
                if projects.is_empty() {
                    mock_inputs(None, "", path, &scan, false, &res, &fs, &mut ti);
                }
                for (l, pi) in projects.iter() {
                    let p = &l.inputs.projects[*pi];
                    mock_inputs(Some(p), l.fw.id(), path, &scan, false, &res, &fs, &mut ti);
                }
                ti
            });
            obs.extend(tobs);
            out.reached.extend(res.reached.take());
            out.reached
                .extend(ti.lazy_mocks.iter().map(|l| (l.mock.clone(), Vec::new())));
            obs.extend(res.obs.into_inner());
            let id = projects.first().map_or("jest", |(l, _)| l.fw.id());
            self.test_input_edges("js", id, &ti, &mut edges, &mut obs, &mut uncs);
            for p in &ti.loaded_eager {
                if self.tracer.fs().is_file(p) {
                    edges.push(FwEdge {
                        kind: RefKind::Require,
                        phase: Phase::Runtime,
                        spec: format!("{id}:require_actual {}", self.display(p)),
                        request: None,
                        is_alias: false,
                        manifests: Vec::new(),
                        succ: vec![self.tracer.intern(p)],
                        links: Vec::new(),
                        uncertainty: None,
                    });
                }
            }
        }
        for walk in &walks {
            key_observation(&mut obs, walk);
        }
        let mut theirs: Vec<Arc<Observations>> = Vec::new();
        obs.key.retain(|k| {
            let own = self.own_sets.contains_key(&(Arc::as_ptr(k) as usize));
            if !own && !theirs.iter().any(|t| Arc::ptr_eq(t, k)) {
                theirs.push(Arc::clone(k));
            }
            own
        });
        if !theirs.is_empty() {
            let at = match a.groups.iter().position(|g| g.ref_index.is_none()) {
                Some(at) => at,
                None => {
                    let end = a.edges.len();
                    a.groups.push(turborepo_trace_core::RefGroup {
                        ref_index: None,
                        edges: end..end,
                        observations: Observations::default(),
                    });
                    a.groups.len() - 1
                }
            };
            let named = &mut a.groups[at].observations.key;
            for set in theirs {
                if !named.iter().any(|k| Arc::ptr_eq(k, &set)) {
                    named.push(set);
                }
            }
        }
        out.key_reads.sort();
        out.key_reads.dedup();
        out.reached.sort();
        out.reached.dedup();

        if edges.is_empty() && obs.is_empty() && uncs.is_empty() {
            return out;
        }
        let file = self.tracer.intern(path);
        let first = a.edges.len();
        let mut seen = std::collections::HashSet::new();
        for e in edges.into_iter().flat_map(FwEdge::split_manifests) {
            if !seen.insert((e.kind, e.spec.clone(), e.request.clone(), e.succ.clone())) {
                continue;
            }
            a.edges.push(AnalyzedEdge {
                edge: Edge {
                    from: file,
                    to: e
                        .succ
                        .first()
                        .map_or(Target::Unresolved, |&f| Target::File(f)),
                    kind: e.kind,
                    phase: e.phase,
                    flags: match e.spec.split_once(' ').map(|(label, _)| label) {
                        Some(label) if label.ends_with(":config") => RefFlags::CONFIG,
                        Some("cargo-test:linked_crate") => RefFlags::TEST,
                        _ => RefFlags::empty(),
                    },
                    span: Span::DUMMY,
                    spec: e.spec.into(),
                    mark: EdgeMark::None,
                    request: e.request.map(Into::into),
                    uncertainty: e.uncertainty,
                },
                succ: e.succ,
                links: e.links,
            });
        }
        let mut useen = std::collections::HashSet::new();
        for FwUnc { unc: u, load } in uncs {
            if !useen.insert((u.kind, u.detail.clone())) {
                continue;
            }
            a.edges.push(AnalyzedEdge {
                edge: Edge {
                    from: file,
                    to: Target::Unresolved,
                    kind: if load {
                        RefKind::Require
                    } else {
                        RefKind::FsRead
                    },
                    phase: Phase::Runtime,
                    flags: RefFlags::empty(),
                    span: Span::DUMMY,
                    spec: format!("framework: {}", u.detail).into(),
                    mark: EdgeMark::None,
                    request: None,
                    uncertainty: Some(u),
                },
                succ: Vec::new(),
                links: Vec::new(),
            });
        }
        obs.dedup();
        a.groups.push(turborepo_trace_core::RefGroup {
            ref_index: Some(FRAMEWORK_LEVEL),
            edges: first..a.edges.len(),
            observations: obs,
        });
        out
    }
}

struct Resolver<'f, 'a> {
    fw: &'f Fw<'a>,
    lang: &'static str,
    obs: std::cell::RefCell<Observations>,
    seen: std::cell::RefCell<Vec<(String, PathBuf)>>,
    reached: std::cell::RefCell<Vec<Reached>>,
}

impl<'f, 'a> Resolver<'f, 'a> {
    fn new(fw: &'f Fw<'a>, lang: &'static str) -> Self {
        Resolver {
            fw,
            lang,
            obs: Default::default(),
            seen: Default::default(),
            reached: Default::default(),
        }
    }

    fn with<R>(&self, request: &str, from_dir: &Path, f: impl FnOnce(&Resolved) -> R) -> R {
        let cell = self.fw.resolved_cell(self.lang, request, from_dir);
        let empty = Resolved::default();
        let r = cell.get().unwrap_or(&empty);
        let known = self
            .seen
            .borrow()
            .iter()
            .any(|(q, d)| q == request && d == from_dir);
        if !known {
            self.obs.borrow_mut().extend_from(&r.obs);
            let path = |f: &FileId| self.fw.tracer.path_of(*f).to_path_buf();
            let links: Vec<PathBuf> = r.links.iter().map(path).collect();
            self.reached.borrow_mut().extend(
                r.succ
                    .iter()
                    .chain(&r.manifests)
                    .map(|f| (path(f), links.clone())),
            );
            self.seen
                .borrow_mut()
                .push((request.to_owned(), from_dir.to_path_buf()));
        }
        f(r)
    }
}

impl ModuleResolver for Resolver<'_, '_> {
    fn resolve(&self, _fs: &Fsx, request: &str, from_dir: &Path) -> Option<PathBuf> {
        self.with(request, from_dir, |r| {
            r.succ
                .first()
                .map(|&f| self.fw.tracer.path_of(f).to_path_buf())
        })
    }

    fn resolve_all(&self, _fs: &Fsx, request: &str, from_dir: &Path) -> Vec<PathBuf> {
        self.with(request, from_dir, |r| self.all(r))
    }
}

impl Resolver<'_, '_> {
    fn all(&self, r: &Resolved) -> Vec<PathBuf> {
        r.succ
            .iter()
            .chain(&r.manifests)
            .map(|&f| self.fw.tracer.path_of(f).to_path_buf())
            .collect()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum EdgeGroup {
    Ref(u32),
    FileLevel,
    Unassigned,
}

fn edge_groups(a: &FileAnalysis) -> Vec<EdgeGroup> {
    let mut map = vec![EdgeGroup::Unassigned; a.edges.len()];
    for g in a.groups.iter().rev() {
        let kind = match g.ref_index {
            Some(ri) => EdgeGroup::Ref(ri),
            None => EdgeGroup::FileLevel,
        };
        let end = g.edges.end.min(map.len());
        let start = g.edges.start.min(end);
        map[start..end].fill(kind);
    }
    map
}

fn edge_specs(
    a: &FileAnalysis,
    edge: usize,
    group: EdgeGroup,
) -> Option<(Vec<(String, bool)>, bool)> {
    fn collect(
        spec: &turborepo_trace_core::Specifier<'_>,
        out: &mut Vec<(String, bool)>,
        complete: &mut bool,
    ) {
        match spec {
            turborepo_trace_core::Specifier::Literal(s) => out.push((s.to_string(), false)),
            turborepo_trace_core::Specifier::Pattern(_) => out.push((spec.to_string(), true)),
            turborepo_trace_core::Specifier::Alternatives(alts) => {
                for alt in alts {
                    collect(alt, out, complete);
                }
            }
            turborepo_trace_core::Specifier::Unknown => *complete = false,
        }
    }
    let text = a.edges[edge].edge.spec.as_ref();
    match group {
        EdgeGroup::FileLevel => None,
        EdgeGroup::Ref(ri) => {
            if let Some(r) = a
                .extraction
                .as_ref()
                .and_then(|ex| ex.refs.get(ri as usize))
            {
                if let turborepo_trace_core::Specifier::Literal(s) = &r.spec
                    && s.as_ref() == text
                {
                    return Some((vec![(text.to_owned(), false)], true));
                }
                if r.spec.to_string() == text {
                    let mut out = Vec::new();
                    let mut complete = true;
                    collect(&r.spec, &mut out, &mut complete);
                    return Some((out, complete));
                }
            }
            Some((vec![(text.to_owned(), false)], true))
        }
        EdgeGroup::Unassigned => {
            let specs = text
                .split(" | ")
                .map(|s| (s.to_owned(), s.contains('*')))
                .collect();
            Some((specs, true))
        }
    }
}

fn test_cwds(
    fw: &dyn Framework,
    lang: &str,
    inputs: &FrameworkInputs,
    project: &Project,
    test: &Path,
) -> Vec<PathBuf> {
    let mut out = fw.test_cwds(project, test);
    if LangTraits::of(lang).config_dir_cwd
        && let Some(dir) = inputs.config_file.as_deref().and_then(Path::parent)
    {
        out.push(dir.to_path_buf());
    }
    for d in &mut out {
        *d = fsx::normalize(d);
    }
    out.sort();
    out.dedup();
    out
}

fn first_project_only() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        turborepo_trace_core::debug::var_os("FW_PROJECTS").is_some_and(|v| v == "first")
    });
    *ON
}

fn candidate(id: &str, path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    match id {
        "gotest" => name.ends_with("_test.go"),
        _ => !name.starts_with("__turbotrace_"),
    }
}

fn package_name(spec: &str) -> &str {
    let mut it = spec.match_indices('/');
    let cut = if spec.starts_with('@') {
        it.nth(1)
    } else {
        it.next()
    };
    match cut {
        Some((i, _)) => &spec[..i],
        None => spec,
    }
}

fn marker(spec: String) -> FwEdge {
    FwEdge {
        kind: RefKind::Manifest,
        phase: Phase::Runtime,
        spec,
        request: None,
        is_alias: false,
        manifests: Vec::new(),
        succ: Vec::new(),
        links: Vec::new(),
        uncertainty: None,
    }
}

fn code_kind(lang: &str) -> RefKind {
    if LangTraits::of(lang).require_edges {
        RefKind::Require
    } else {
        RefKind::Import
    }
}

fn role_kind(lang: &str, role: InputRole) -> (RefKind, Phase) {
    match role {
        InputRole::TestData => (RefKind::FsRead, Phase::Runtime),
        InputRole::LinkedCrate => (RefKind::Package, Phase::Build),
        InputRole::CompiledWithTest | InputRole::BuildScript => (code_kind(lang), Phase::Build),
        _ => (code_kind(lang), Phase::Runtime),
    }
}

fn role_name(role: InputRole) -> String {
    serde_json::to_value(role)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{role:?}"))
}

fn counts_for_tests(u: &turborepo_trace_frameworks::FrameworkUncertainty) -> bool {
    !(u.field.is_none() && u.kind == turborepo_trace_core::UncertaintyKind::EnvDependent)
}

#[derive(Clone)]
struct FwUnc {
    unc: Uncertainty,
    load: bool,
}

impl FwUnc {
    fn load(unc: Uncertainty) -> Self {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            turborepo_trace_core::debug::var_os("FW_LOADS").is_none_or(|v| v != "0")
        });
        FwUnc { unc, load: *ON }
    }

    fn read(unc: Uncertainty) -> Self {
        FwUnc { unc, load: false }
    }
}

fn fw_unc(u: &turborepo_trace_frameworks::FrameworkUncertainty) -> FwUnc {
    let field = u
        .field
        .as_deref()
        .map(|f| format!("{f}: "))
        .unwrap_or_default();
    let unc = Uncertainty::new(
        u.kind,
        Span::DUMMY,
        format!("{}:{} {field}{}", u.file.display(), u.line, u.detail),
    );
    if u.is_load() {
        FwUnc::load(unc)
    } else {
        FwUnc::read(unc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_digest(c: &ConfigPaths, root: &str) -> u128 {
        let mut set: Vec<&str> = c.below(root).iter().map(String::as_str).collect();
        let mut dir = root;
        loop {
            if let Some(ix) = c.by_dir.get(dir) {
                for &i in ix {
                    set.push(&c.paths[i]);
                    if c.is_multi(i) {
                        set.extend(c.below(dir).iter().map(String::as_str));
                    }
                }
            }
            if dir.is_empty() {
                break;
            }
            dir = dir.rsplit_once('/').map_or("", |(d, _)| d);
        }
        set.sort_unstable();
        set.dedup();
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(INTEGRATION_VERSION.as_bytes());
        for f in set {
            h.update(&(f.len() as u64).to_le_bytes());
            h.update(f.as_bytes());
        }
        h.digest128()
    }

    #[test]
    fn memoized_config_digests_match_the_reference() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        let w = |rel: &str, body: &str| {
            let p = r.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        w(
            "jest.config.js",
            "module.exports = { projects: ['apps/*'] };",
        );
        w("apps/jest.config.js", "module.exports = {};");
        w("apps/a/jest.config.js", "module.exports = {};");
        w(
            "apps/b/vitest.config.ts",
            "export default { test: { workspace: [] } };",
        );
        w("apps/b/c/jest.config.js", "module.exports = {};");
        w("libs/x/jest.config.js", "module.exports = {};");
        let mut files: Vec<String> = [
            "jest.config.js",
            "apps/jest.config.js",
            "apps/a/jest.config.js",
            "apps/b/vitest.config.ts",
            "apps/b/c/jest.config.js",
            "libs/x/jest.config.js",
        ]
        .map(String::from)
        .to_vec();
        files.sort();
        let roots = [
            "",
            "apps",
            "apps/a",
            "apps/b",
            "apps/b/c",
            "apps/b/c/d",
            "libs/x",
            "libs",
            "other",
        ];
        for with_root_multi in [true, false] {
            if !with_root_multi {
                w("jest.config.js", "module.exports = {};");
            }
            let c = ConfigPaths::new(Fsx::default(), r, &files);
            assert_eq!(c.paths.len(), 6, "every fixture file is a config");
            for _ in 0..2 {
                for root in roots {
                    assert_eq!(
                        c.digest_for(root),
                        reference_digest(&c, root),
                        "root {root:?}, root multi {with_root_multi}"
                    );
                }
            }
        }
    }

    #[test]
    fn package_names() {
        assert_eq!(package_name("lodash/fp"), "lodash");
        assert_eq!(package_name("@a/b/c"), "@a/b");
        assert_eq!(package_name("x"), "x");
    }

    #[test]
    fn edge_specs_maps_many_groups_in_linear_time() {
        use turborepo_trace_core::{CachedExtraction, LangId, RawRef, RefGroup, Specifier, Tracer};

        let n = 20_000usize;
        let tmp = tempfile::tempdir().unwrap();
        let tracer = Tracer::builder().base(tmp.path()).build().unwrap();
        let file = tracer.intern(&tmp.path().join("a.ts"));
        let mut refs = Vec::with_capacity(n);
        let mut edges = Vec::with_capacity(n + 1);
        let mut groups = Vec::with_capacity(n + 1);
        for i in 0..n {
            let spec = if i == n - 1 { "foo -> bar" } else { "./dep" };
            refs.push(RawRef::new(
                RefKind::Import,
                Specifier::literal(spec),
                Span::new(0, 1),
            ));
            edges.push(AnalyzedEdge {
                edge: Edge {
                    from: file,
                    to: Target::Unresolved,
                    kind: RefKind::Import,
                    phase: Phase::Runtime,
                    flags: RefFlags::empty(),
                    span: Span::new(0, 1),
                    spec: spec.into(),
                    mark: EdgeMark::None,
                    request: None,
                    uncertainty: None,
                },
                succ: Vec::new(),
                links: Vec::new(),
            });
            groups.push(RefGroup {
                ref_index: Some(i as u32),
                edges: i..i + 1,
                observations: Observations::default(),
            });
        }
        edges.push(AnalyzedEdge {
            edge: Edge {
                from: file,
                to: Target::Unresolved,
                kind: RefKind::Require,
                phase: Phase::Runtime,
                flags: RefFlags::empty(),
                span: Span::DUMMY,
                spec: "prisma: schema.prisma".into(),
                mark: EdgeMark::None,
                request: None,
                uncertainty: None,
            },
            succ: Vec::new(),
            links: Vec::new(),
        });
        groups.push(RefGroup {
            ref_index: None,
            edges: n..n + 1,
            observations: Observations::default(),
        });
        let a = FileAnalysis {
            path: tmp.path().join("a.ts"),
            extraction: Some(CachedExtraction {
                lang: LangId("js"),
                refs,
                ref_lines: vec![1; n],
                diagnostics: Vec::new(),
                diagnostic_lines: Vec::new(),
                facts: Vec::new(),
            }),
            hash: None,
            edges,
            groups,
            read_error: None,
            head: None,
        };

        let map = edge_groups(&a);
        assert_eq!(map.len(), n + 1);
        for (i, &group) in map.iter().enumerate().take(n) {
            let (specs, complete) = edge_specs(&a, i, group).unwrap();
            assert!(complete);
            let expected = if i == n - 1 { "foo -> bar" } else { "./dep" };
            assert_eq!(specs, [(expected.to_owned(), false)]);
        }
        assert!(edge_specs(&a, n, map[n]).is_none());
    }
}
