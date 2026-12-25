//! The vitest adapter.
//!
//! - Configs: `vitest.config.*` (preferred) or `vite.config.*` in the nearest
//!   ancestor of the test; workspaces: `vitest.workspace.*` files and
//!   `test.projects` / `test.workspace` arrays (strings are globs of
//!   directories or config files, objects are inline projects, `extends` merges
//!   a config file or, with `true`, the root config).
//! - Evaluation: `defineConfig`, `defineProject`, `defineWorkspace`,
//!   `mergeConfig` of local configs, function configs (called with an unknown
//!   `{ mode, command }`), and `configDefaults` from `vitest/config` (known
//!   defaults).
//! - Fields: `root`, `test.root`, `test.dir`, `test.include`, `test.exclude`,
//!   `test.setupFiles`, `test.globalSetup`, `test.environment`, `test.alias`,
//!   `resolve.alias` (object and array forms, string and regex `find`),
//!   `test.name`, `test.resolveSnapshotPath`, `plugins` (known plugins that
//!   cannot redirect imports are accepted, loader plugins are scoped to the
//!   modules they compile, anything else is reported as not modelled:
//!   [`crate::viteplugins`]), `test.reporters` (data). A regex `find` is
//!   applied as `request.replace(find, replacement)`; an alias `customResolver`
//!   is modelled when it is `require.resolve` of its argument and reported
//!   otherwise. Path values of these fields are reported as
//!   [`crate::inputs::ConfigValues`].
//! - Env files: `.env`, `.env.local`, `.env.test`, `.env.test.local` in
//!   `envDir` (the root by default) are read for every test of the project
//!   ([`GlobalInputs::reads`]).
//! - Tests: `toMatchFileSnapshot(path)` (the file, relative to the test),
//!   `vi.mock` / `vi.doMock` (with `__mocks__` lookup when no factory),
//!   `vi.importActual`, `vi.importMock`, `@vitest-environment`, default
//!   snapshot paths.

use std::{
    cell::RefCell,
    collections::HashSet,
    path::{Path, PathBuf},
};

use turborepo_trace_core::{Fsx, UncertaintyKind, fsx};
use turborepo_trace_lang_js::{
    Dialect,
    extract::config::{ConfigObj, ConfigVal, FunctionShape, merge_deep},
};

use crate::{
    Framework,
    common::{
        Item, ModuleResolver, Reader, common_test_inputs, config_values, drop_runner_files,
        is_path_request, module_target,
    },
    inputs::{
        Alias, AliasMatcher, EdgeKind, FrameworkInputs, FrameworkUncertainty, GlobalInputs,
        InputRef, InputRole, MockPolicy, Project, ResolutionOverrides, SnapshotPolicy,
        TestDiscovery, TestInputs, TestPattern,
    },
    jsconfig::{self, LoadOptions, Loaded},
    pattern::{JsRegex, is_glob},
    scan,
};

/// Config file names, in lookup order (vitest configs before vite configs).
pub const CONFIG_NAMES: &[&str] = &[
    "vitest.config.ts",
    "vitest.config.mts",
    "vitest.config.cts",
    "vitest.config.js",
    "vitest.config.mjs",
    "vitest.config.cjs",
    "vite.config.ts",
    "vite.config.mts",
    "vite.config.cts",
    "vite.config.js",
    "vite.config.mjs",
    "vite.config.cjs",
];

/// Workspace file names.
pub const WORKSPACE_NAMES: &[&str] = &[
    "vitest.workspace.ts",
    "vitest.workspace.mts",
    "vitest.workspace.cts",
    "vitest.workspace.js",
    "vitest.workspace.mjs",
    "vitest.workspace.cjs",
    "vitest.workspace.json",
];

/// The package a project runs its tests with ([`InputRole::Runner`]).
pub const RUNNER_PACKAGE: &str = "vitest";

/// vitest default `include`.
pub const DEFAULT_INCLUDE: &[&str] = &["**/*.{test,spec}.?(c|m)[jt]s?(x)"];

/// vitest 3 default `exclude` (`configDefaults.exclude`).
pub const DEFAULT_EXCLUDE: &[&str] = &[
    "**/node_modules/**",
    "**/dist/**",
    "**/cypress/**",
    "**/.{idea,git,cache,output,temp}/**",
    "**/{karma,rollup,webpack,vite,vitest,jest,ava,babel,nyc,cypress,tsup,build,eslint,prettier}.\
     config.*",
];

/// The fields whose path values this adapter turns into inputs itself
/// ([`crate::inputs::ConfigValues`]).
const MODELLED_FIELDS: &[&str] = &[
    "root",
    "test.root",
    "test.dir",
    "test.alias",
    "resolve.alias",
    "test.setupFiles",
    "test.globalSetup",
    "test.include",
    "test.exclude",
];

/// Properties whose values name modules that only report results
/// ([`crate::inputs::ConfigValues::runner`]): `test.reporters`.
const REPORTER_FIELDS: &[&str] = &["reporters"];

/// Vite's default `resolve.extensions`.
pub const DEFAULT_EXTENSIONS: &[&str] = &["mjs", "js", "mts", "ts", "jsx", "tsx", "json"];

/// The vitest adapter.
#[derive(Copy, Clone, Debug, Default)]
pub struct Vitest;

/// Known values from `vitest/config` / `vitest/node`.
fn externals(module: &str, path: &[String]) -> Option<ConfigVal> {
    if !matches!(module, "vitest/config" | "vitest/node" | "vitest") {
        return None;
    }
    let strs = |xs: &[&str]| ConfigVal::Arr(xs.iter().map(|s| ConfigVal::str(*s)).collect());
    match path
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["configDefaults", "exclude"] | ["defaultExclude"] => Some(strs(DEFAULT_EXCLUDE)),
        ["configDefaults", "include"] | ["defaultInclude"] => Some(strs(DEFAULT_INCLUDE)),
        _ => None,
    }
}

fn opts() -> LoadOptions<'static> {
    LoadOptions {
        externals: &externals,
        ..LoadOptions::default()
    }
}

impl Framework for Vitest {
    fn id(&self) -> &'static str {
        "vitest"
    }

    fn config_file_names(&self) -> &'static [&'static str] {
        CONFIG_NAMES
    }

    fn is_config_file(&self, path: &Path, _fs: &Fsx) -> bool {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        CONFIG_NAMES.contains(&name) || WORKSPACE_NAMES.contains(&name)
    }

    fn discover(&self, root: &Path, fs: &Fsx) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut visit = |d: &Path| {
            if let Some(w) = fs.first_existing(d, WORKSPACE_NAMES) {
                out.push(w);
            } else if let Some(c) = fs.first_existing(d, CONFIG_NAMES) {
                out.push(c);
            }
        };
        if !fs.walk_dirs(root, &mut visit) {
            fs.walk_real_dirs(root, &mut visit);
            out.sort();
            out.dedup();
        }
        out
    }

    fn config_for(&self, test: &Path, fs: &Fsx) -> Option<PathBuf> {
        let mut d = test.parent();
        while let Some(dir) = d {
            if let Some(c) = fs.first_existing(dir, CONFIG_NAMES) {
                return Some(c);
            }
            d = dir.parent();
        }
        None
    }

    fn load(&self, config: &Path, fs: &Fsx) -> FrameworkInputs {
        load_config(fs, config)
    }

    fn test_inputs(
        &self,
        project: &Project,
        test: &Path,
        src: &[u8],
        resolver: &dyn ModuleResolver,
        fs: &Fsx,
    ) -> TestInputs {
        self.test_inputs_scanned(project, test, src, resolver, None, fs)
    }

    fn test_inputs_scanned(
        &self,
        project: &Project,
        test: &Path,
        src: &[u8],
        resolver: &dyn ModuleResolver,
        mocks: Option<&crate::mocks::MockScan>,
        fs: &Fsx,
    ) -> TestInputs {
        let dialect = Dialect::from_path(test);
        let scanned = scan::scan(src, dialect, &["vi"], "vitest-environment");
        let mut out = common_test_inputs(project, test, &scanned, resolver, &env_request, fs);
        let own;
        let mocks = match mocks {
            Some(m) => m,
            None => {
                own = turborepo_trace_lang_js::mocks::scan(src, dialect);
                &own
            }
        };
        crate::mocks::mock_inputs(
            Some(project),
            self.id(),
            test,
            mocks,
            true,
            resolver,
            fs,
            &mut out,
        );
        file_snapshot_inputs(fs, test, src, dialect, &mut out);
        out
    }
}

/// `expect(x).toMatchFileSnapshot(path)`: the file at `path`, relative to the
/// test file, is compared with the value (and written when it is missing). A
/// path that is not a literal names any file.
fn file_snapshot_inputs(fs: &Fsx, test: &Path, src: &[u8], dialect: Dialect, out: &mut TestInputs) {
    let dir = test.parent().unwrap_or(Path::new("/"));
    for (path, line) in scan::file_snapshots(src, dialect) {
        match path {
            Some(p) => {
                let file = fsx::join(dir, &p);
                if fs.is_file(&file) {
                    crate::common::push_edge(out, EdgeKind::Snapshot, file, "file snapshot");
                } else {
                    crate::common::push_probe(out, file);
                }
            }
            None => out.uncertainties.push(FrameworkUncertainty {
                kind: UncertaintyKind::ComputedSpecifier,
                file: test.to_path_buf(),
                line,
                field: None,
                detail: "toMatchFileSnapshot with a path that is not a literal: any file may be \
                         the snapshot"
                    .into(),
            }),
        }
    }
}

/// `test.environment` → module request (`None` for the built-in `node`).
pub fn env_request(e: &str) -> Option<String> {
    Some(match e {
        "node" => return None,
        "jsdom" => "jsdom".into(),
        "happy-dom" => "happy-dom".into(),
        "edge-runtime" => "@edge-runtime/vm".into(),
        e if is_path_request(e) || e.starts_with("vitest-environment-") || e.contains('/') => {
            e.into()
        }
        e => format!("vitest-environment-{e}"),
    })
}

/// Loads of one top-level [`load_config`], shared by the recursive project
/// walk.
struct LoadSession {
    /// Configs whose expansion finished, including a cycle or a budget stop.
    done: std::collections::HashMap<PathBuf, FrameworkInputs>,
    loads: usize,
    projects: usize,
    exceeded: bool,
}

const MAX_VITEST_LOADS: usize = 8_192;
const MAX_VITEST_PROJECTS: usize = 32_768;

thread_local! {
    static VITEST_LOAD: RefCell<Option<LoadSession>> = const { RefCell::new(None) };
}

fn budget_stop(path: &Path) -> FrameworkInputs {
    FrameworkInputs {
        framework: "vitest",
        config_file: Some(path.to_path_buf()),
        uncertainties: vec![FrameworkUncertainty {
            kind: UncertaintyKind::PatternTooBroad,
            file: path.to_path_buf(),
            line: 0,
            field: Some("projects".into()),
            detail: "vitest project list exceeded the expansion budget".into(),
        }],
        ..FrameworkInputs::default()
    }
}

/// Loads a vitest/vite config or workspace file.
pub fn load_config(fs: &Fsx, path: &Path) -> FrameworkInputs {
    let top = VITEST_LOAD.with(|s| s.borrow().is_none());
    if top {
        VITEST_LOAD.with(|s| {
            *s.borrow_mut() = Some(LoadSession {
                done: std::collections::HashMap::new(),
                loads: 0,
                projects: 0,
                exceeded: false,
            });
        });
    }
    let out = load_config_memo(fs, path);
    if top {
        VITEST_LOAD.with(|s| *s.borrow_mut() = None);
    }
    out
}

fn load_config_memo(fs: &Fsx, path: &Path) -> FrameworkInputs {
    let key = fs.realpath(path).unwrap_or_else(|| path.to_path_buf());
    if let Some(hit) = VITEST_LOAD.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|session| session.done.get(&key).cloned())
    }) {
        return hit;
    }
    let exceeded = VITEST_LOAD.with(|s| {
        s.borrow_mut().as_mut().is_some_and(|session| {
            session.loads = session.loads.saturating_add(1);
            session.exceeded || session.loads > MAX_VITEST_LOADS
        })
    });
    if exceeded {
        VITEST_LOAD.with(|s| {
            if let Some(session) = s.borrow_mut().as_mut() {
                session.exceeded = true;
            }
        });
        let stop = budget_stop(&key);
        VITEST_LOAD.with(|s| {
            if let Some(session) = s.borrow_mut().as_mut() {
                session.done.insert(key, stop.clone());
            }
        });
        return stop;
    }
    let inputs = match jsconfig::listing_projects(path, || load_with(fs, path, true)) {
        Some(inputs) => inputs,
        None => load_with(fs, path, false),
    };
    let over = VITEST_LOAD.with(|s| {
        s.borrow_mut().as_mut().is_some_and(|session| {
            session.projects = session.projects.saturating_add(inputs.projects.len());
            session.exceeded || session.projects > MAX_VITEST_PROJECTS
        })
    });
    if over {
        VITEST_LOAD.with(|s| {
            if let Some(session) = s.borrow_mut().as_mut() {
                session.exceeded = true;
            }
        });
        let mut stop = budget_stop(&key);
        stop.uncertainties.extend(inputs.uncertainties);
        VITEST_LOAD.with(|s| {
            if let Some(session) = s.borrow_mut().as_mut() {
                session.done.insert(key, stop.clone());
            }
        });
        return stop;
    }
    VITEST_LOAD.with(|s| {
        if let Some(session) = s.borrow_mut().as_mut() {
            session.done.insert(key, inputs.clone());
        }
    });
    inputs
}

/// [`load_config`]; `lists`: whether the config's list of projects is followed.
fn load_with(fs: &Fsx, path: &Path, lists: bool) -> FrameworkInputs {
    let loaded = jsconfig::load(fs, path, opts());
    let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let mut out = FrameworkInputs {
        framework: "vitest",
        config_file: Some(path.to_path_buf()),
        ..FrameworkInputs::default()
    };
    let cfg = loaded
        .value
        .clone()
        .unwrap_or(ConfigVal::Obj(ConfigObj::default()));
    if lists && WORKSPACE_NAMES.contains(&name) {
        let mut r = Reader::new(cfg.clone(), path.to_path_buf(), &loaded.src);
        out.projects = workspace_projects(fs, &mut r, &cfg, &dir, &loaded, None);
        out.uncertainties.extend(r.unc);
        out.uncertainties
            .extend(loaded.uncertainties.iter().cloned());
        return out;
    }
    let mut r = Reader::new(cfg.clone(), path.to_path_buf(), &loaded.src);
    for field in ["test.projects", "test.workspace"] {
        if lists
            && let Some(list) = r.get(field)
            && !list.is_null()
        {
            let list = match list {
                // `test.workspace: './vitest.workspace.ts'`.
                ConfigVal::Str(v) if v.is_known() => {
                    let wp = fsx::join(&dir, v.as_str().unwrap_or(""));
                    let mut fi = load_config(fs, &wp);
                    for p in &mut fi.projects {
                        add_parent_files(p, &loaded);
                    }
                    out.projects = fi.projects;
                    out.uncertainties.extend(fi.uncertainties);
                    return out;
                }
                l => l,
            };
            out.projects = workspace_projects(fs, &mut r, &list, &dir, &loaded, Some(&cfg));
            out.uncertainties.extend(r.unc);
            out.uncertainties
                .extend(loaded.uncertainties.iter().cloned());
            return out;
        }
    }
    out.projects
        .push(build_project(fs, &mut r, Some(path), &dir, &loaded));
    out
}

fn add_parent_files(p: &mut Project, parent: &Loaded) {
    for f in parent.files.iter().rev() {
        if !p.global.config_files.contains(f) {
            p.global.config_files.insert(0, f.clone());
        }
    }
    for f in parent.code_files.iter().rev() {
        if !p.global.js_entries.contains(f) {
            p.global.js_entries.insert(0, f.clone());
        }
    }
}

/// Projects of a workspace list (`defineWorkspace([...])`, `test.projects`).
fn workspace_projects(
    fs: &Fsx,
    r: &mut Reader<'_>,
    list: &ConfigVal,
    dir: &Path,
    loaded: &Loaded,
    root_cfg: Option<&ConfigVal>,
) -> Vec<Project> {
    let mut out = Vec::new();
    let field = "projects";
    let items: Vec<ConfigVal> = match list {
        ConfigVal::Arr(xs) => xs.clone(),
        ConfigVal::Alts(_) => list
            .alternatives()
            .into_iter()
            .flat_map(|a| match a {
                ConfigVal::Arr(xs) => xs.clone(),
                other => vec![other.clone()],
            })
            .collect(),
        other => {
            r.report_unknown(field, other);
            return out;
        }
    };
    let mut negated: Vec<String> = Vec::new();
    let mut seen_refs: HashSet<PathBuf> = HashSet::new();
    let mut seen_ids: HashSet<(Option<PathBuf>, PathBuf)> = HashSet::new();
    for it in &items {
        if let Some(s) = it.as_str()
            && let Some(neg) = s.strip_prefix('!')
        {
            negated.push(fsx::join(dir, neg).to_string_lossy().into_owned());
        }
    }
    for it in items {
        match &it {
            ConfigVal::Str(v) if v.is_known() => {
                let s = v.as_str().unwrap_or("");
                if s.starts_with('!') {
                    continue;
                }
                let abs = fsx::join(dir, s);
                if !seen_refs.insert(abs.clone()) {
                    continue;
                }
                let mut paths = if is_glob(s) {
                    // tinyglobby (fast-glob before it) follows links. (A link to a
                    // directory that the pattern itself names is a project for vitest 2
                    // and none for 3.2: taken as one.)
                    let links = fsx::Links::Follow;
                    let mut ps = fs.expand_glob(&abs.to_string_lossy(), true, links);
                    ps.extend(fs.expand_glob(&abs.to_string_lossy(), false, links));
                    ps.sort();
                    ps
                } else {
                    vec![abs]
                };
                paths.retain(|p| {
                    !negated
                        .iter()
                        .any(|n| crate::pattern::glob_matches(n, &p.to_string_lossy()))
                });
                for p in paths {
                    if VITEST_LOAD
                        .with(|s| s.borrow().as_ref().is_some_and(|session| session.exceeded))
                    {
                        r.report(
                            field,
                            UncertaintyKind::PatternTooBroad,
                            "vitest project list exceeded the expansion budget".into(),
                        );
                        return out;
                    }
                    let cfg_path = if fs.is_dir(&p) {
                        fs.first_existing(&p, CONFIG_NAMES)
                    } else if fs.is_file(&p) && is_config_like(&p) {
                        Some(p.clone())
                    } else {
                        None
                    };
                    let mut projects = match cfg_path {
                        Some(c) => load_config(fs, &c).projects,
                        None if fs.is_dir(&p) => {
                            let empty = Loaded::default();
                            let mut pr =
                                Reader::new(ConfigVal::Obj(ConfigObj::default()), p.clone(), &[]);
                            vec![build_project(fs, &mut pr, None, &p, &empty)]
                        }
                        None => Vec::new(),
                    };
                    for pr in &mut projects {
                        add_parent_files(pr, loaded);
                    }
                    push_projects(&mut out, projects, r.file.as_path(), &mut seen_ids);
                }
            }
            ConfigVal::Obj(_) => {
                // Inline project, possibly extending a config.
                let mut cfg = it.clone();
                let mut extra = Loaded::default();
                match it.field("extends") {
                    Some(ConfigVal::Str(v)) if v.is_known() => {
                        let base = fsx::join(dir, v.as_str().unwrap_or(""));
                        let bl = jsconfig::load(fs, &base, opts());
                        if let Some(bv) = &bl.value {
                            cfg = merge_deep(bv.clone(), cfg);
                        }
                        extra = bl;
                    }
                    Some(ConfigVal::Bool(true)) => {
                        if let Some(rc) = root_cfg {
                            let mut base = rc.clone();
                            if let ConfigVal::Obj(o) = &mut base
                                && let Some(ConfigVal::Obj(t)) = o
                                    .entries
                                    .iter_mut()
                                    .find(|(k, _)| k == "test")
                                    .map(|(_, v)| v)
                            {
                                t.remove("projects");
                                t.remove("workspace");
                            }
                            cfg = merge_deep(base, cfg);
                        }
                    }
                    Some(other) if !other.is_null() => r.report_unknown("extends", &other),
                    _ => {}
                }
                let mut combined = loaded.clone();
                for f in extra.files {
                    if !combined.files.contains(&f) {
                        combined.files.push(f);
                    }
                }
                for f in extra.code_files {
                    if !combined.code_files.contains(&f) {
                        combined.code_files.push(f);
                    }
                }
                combined.uncertainties.extend(extra.uncertainties);
                let mut pr = Reader::new(cfg, r.file.clone(), r.src);
                push_projects(
                    &mut out,
                    vec![build_project(
                        fs,
                        &mut pr,
                        Some(r.file.as_path()),
                        dir,
                        &combined,
                    )],
                    r.file.as_path(),
                    &mut seen_ids,
                );
            }
            other => r.report_unknown(field, other),
        }
        if VITEST_LOAD.with(|s| {
            s.borrow_mut().as_mut().is_some_and(|session| {
                session.projects = session.projects.max(out.len());
                session.projects > MAX_VITEST_PROJECTS
            })
        }) {
            r.report(
                field,
                UncertaintyKind::PatternTooBroad,
                "vitest project list exceeded the expansion budget".into(),
            );
            VITEST_LOAD.with(|s| {
                if let Some(session) = s.borrow_mut().as_mut() {
                    session.exceeded = true;
                }
            });
            break;
        }
    }
    out
}

/// Drops a later project with the same config file and root. An inline project
/// keeps the listing file as its config, so two inline projects in one file
/// stay.
fn push_projects(
    out: &mut Vec<Project>,
    projects: Vec<Project>,
    listing: &Path,
    seen: &mut HashSet<(Option<PathBuf>, PathBuf)>,
) {
    for pr in projects {
        let inline = pr.config_file.as_deref() == Some(listing);
        if !inline {
            let id = (pr.config_file.clone(), pr.root_dir.clone());
            if !seen.insert(id) {
                continue;
            }
        }
        out.push(pr);
    }
}

fn is_config_like(p: &Path) -> bool {
    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    CONFIG_NAMES.contains(&n) || n.contains(".config.") || n.contains("vitest.")
}

/// Reads an alias value (object or array form) into `out`. `modelled` receives
/// the byte ranges of the `customResolver` functions that are modelled.
fn read_aliases(
    r: &mut Reader<'_>,
    field: &str,
    out: &mut Vec<Alias>,
    source: &'static str,
    loaded: &Loaded,
    modelled: &mut Vec<(u32, u32)>,
) {
    let Some(v) = r.get(field) else {
        return;
    };
    for alt in v.alternatives() {
        match alt {
            ConfigVal::Obj(o) => {
                if let Some(why) = &o.open {
                    r.report(field, UncertaintyKind::ComputedSpecifier, why.to_string());
                }
                for (k, rep) in &o.entries {
                    let reps = strings(r, field, rep);
                    out.push(Alias {
                        matcher: AliasMatcher::Prefix(k.clone()),
                        replacements: reps,
                        source,
                    });
                }
            }
            ConfigVal::Arr(xs) => {
                for x in xs {
                    let find = x.field("find");
                    let rep = x.field("replacement").unwrap_or(ConfigVal::Null);
                    let matcher = match find {
                        Some(ConfigVal::Str(v)) if v.is_known() => {
                            AliasMatcher::Prefix(v.as_str().unwrap_or("").to_string())
                        }
                        Some(ConfigVal::Regex { source, flags }) => {
                            let re = JsRegex::new(source.clone(), flags.clone());
                            if !re.is_supported() {
                                r.report(
                                    field,
                                    UncertaintyKind::UnsupportedSyntax,
                                    format!("regex not supported by the matcher: {source}"),
                                );
                            }
                            // Vite applies `importee.replace(find, replacement)`.
                            AliasMatcher::Replace(re)
                        }
                        other => {
                            r.report_unknown(
                                field,
                                &other.unwrap_or(ConfigVal::Unknown("missing find".into())),
                            );
                            continue;
                        }
                    };
                    // `customResolver`: the function vite calls with the rewritten request
                    // instead of resolving it itself. `(id) => require.resolve(id)` is Node's
                    // resolution of that request, which is what the alias edge does; any
                    // other resolver may send the request anywhere.
                    match x.field("customResolver") {
                        None | Some(ConfigVal::Null) => {}
                        Some(ConfigVal::Function(f))
                            if loaded.function(&f).is_some_and(|i| {
                                i.shape == Some(FunctionShape::RequireResolve)
                            }) =>
                        {
                            modelled.extend(loaded.function(&f).map(|i| i.span));
                        }
                        Some(_) => r.report(
                            field,
                            UncertaintyKind::ConditionalResolution,
                            "alias with a customResolver: resolution may differ from the tracer's"
                                .into(),
                        ),
                    }
                    let reps = strings(r, field, &rep);
                    out.push(Alias {
                        matcher,
                        replacements: reps,
                        source,
                    });
                }
            }
            ConfigVal::Null => {}
            other => r.report_unknown(field, other),
        }
    }
}

fn strings(r: &mut Reader<'_>, field: &str, v: &ConfigVal) -> Vec<String> {
    r.items_of(field, v)
        .into_iter()
        .filter_map(|i| match i {
            Item::Str(s) => Some(s),
            Item::Resolve { spec, from_dir } => Some(if is_path_request(&spec) {
                fsx::join(Path::new(&from_dir), &spec)
                    .to_string_lossy()
                    .into_owned()
            } else {
                spec
            }),
            Item::Regex { .. } => None,
        })
        .collect()
}

/// vitest `resolvePath(file, root)`: module resolution from the root, falling
/// back to a path relative to the root (`setupFiles: 'src/setup.ts'`).
fn vitest_target(fs: &Fsx, it: &Item, root: &Path) -> Option<crate::inputs::Target> {
    if let Item::Str(s) = it
        && !is_path_request(s)
        && let Some(p) = jsconfig::resolve_local(fs, &fsx::join(root, s))
    {
        return Some(crate::inputs::Target::Path(p));
    }
    module_target(fs, it, root, root)
}

/// The env files vite loads when the config is resolved, for `import.meta.env`
/// (and, with the prefix, `process.env`) of every test: `.env`, `.env.local`,
/// `.env.test` and `.env.test.local` in `envDir` (the root by default;
/// `false`: none). The mode of a test run is `test` whatever `mode` the config
/// sets (vitest 3, 4 and 5); a `--mode` on the command line, which loads the
/// files of that mode instead, is not seen here.
fn env_file_inputs(fs: &Fsx, r: &mut Reader<'_>, root: &Path, global: &mut GlobalInputs) {
    let dir = match r.get("envDir") {
        Some(ConfigVal::Bool(false)) => return,
        Some(ConfigVal::Str(v)) if v.is_known() => fsx::join(root, v.as_str().unwrap_or("")),
        Some(other) if !other.is_null() => {
            r.report_unknown("envDir", &other);
            root.to_path_buf()
        }
        _ => root.to_path_buf(),
    };
    // (A `mode` in the config does not change which files a test run loads.)
    let names = [".env", ".env.local", ".env.test", ".env.test.local"];
    for n in names {
        let p = dir.join(n);
        if fs.is_file(&p) {
            if !global.reads.contains(&p) {
                global.reads.push(p);
            }
        } else {
            global.probes.push(p);
        }
    }
}

fn build_project(
    fs: &Fsx,
    r: &mut Reader<'_>,
    config_file: Option<&Path>,
    config_dir: &Path,
    loaded: &Loaded,
) -> Project {
    let root = match r.string("test.root").or_else(|| r.string("root")) {
        Some(s) => fsx::join(config_dir, &s.replace("<cwd>/", "")),
        None => config_dir.to_path_buf(),
    };
    let test_dir = match r.string("test.dir") {
        Some(s) => fsx::join(&root, &s),
        None => root.clone(),
    };
    let mut global = GlobalInputs {
        config_files: loaded.files.clone(),
        js_entries: loaded.code_files.clone(),
        ..GlobalInputs::default()
    };
    env_file_inputs(fs, r, &root, &mut global);
    for (field, role) in [
        ("test.setupFiles", InputRole::SetupFile),
        ("test.globalSetup", InputRole::GlobalSetup),
    ] {
        if let Some(items) = r.items(field) {
            for it in items {
                if let Some(t) = vitest_target(fs, &it, &root) {
                    let e = InputRef { role, target: t };
                    if !global.entries.contains(&e) {
                        global.entries.push(e);
                    }
                }
            }
        }
    }
    if let Some(env) = r.string("test.environment")
        && let Some(req) = env_request(&env)
        && let Some(t) = module_target(fs, &Item::Str(req), &root, &root)
    {
        global.entries.push(InputRef {
            role: InputRole::TestEnvironment,
            target: t,
        });
    }
    // The runner itself. vitest loads a built-in environment (the request above,
    // when the project also installs it) as its own dependency: the instance
    // the project's `vitest` resolves to decides which `jsdom` the tests get.
    global.entries.push(InputRef {
        role: InputRole::Runner,
        target: crate::inputs::Target::Module {
            request: RUNNER_PACKAGE.into(),
            from_dir: root.clone(),
        },
    });
    // Resolution.
    let mut resolution = ResolutionOverrides {
        roots: vec![test_dir.clone()],
        module_directories: vec!["node_modules".into()],
        extensions: DEFAULT_EXTENSIONS.iter().map(|s| s.to_string()).collect(),
        ..ResolutionOverrides::default()
    };
    let mut modelled_spans = Vec::new();
    for field in ["test.alias", "resolve.alias"] {
        read_aliases(
            r,
            field,
            &mut resolution.aliases,
            field,
            loaded,
            &mut modelled_spans,
        );
    }
    // Paths the config only hands to the fields read here ([`ConfigValues`]).
    if let Some(cf) = config_file {
        global.values = config_values(
            &r.cfg,
            MODELLED_FIELDS,
            loaded,
            cf,
            modelled_spans,
            REPORTER_FIELDS,
        );
    }
    if let Some(items) = r.items("resolve.extensions") {
        resolution.extensions = items
            .into_iter()
            .filter_map(|i| match i {
                Item::Str(s) => Some(s.trim_start_matches('.').to_string()),
                _ => None,
            })
            .collect();
    }
    // Plugins that may redirect imports or serve modules ([`crate::viteplugins`]).
    if let Some(p) = r.get("plugins") {
        let unmodelled = crate::viteplugins::unmodelled(&p);
        if !unmodelled.is_empty() {
            r.report(
                "plugins",
                UncertaintyKind::ConditionalResolution,
                format!(
                    "vite plugins are not modelled; they may change resolution or transforms: {}",
                    unmodelled.join("; ")
                ),
            );
        }
        // Loader plugins make only the importers of the modules they compile uncertain.
        resolution.loaders = crate::viteplugins::loaders(&p);
    }
    // Discovery.
    let globs = |r: &mut Reader<'_>, field: &str, default: &[&str]| -> Vec<TestPattern> {
        let gs: Vec<String> = match r.items(field) {
            Some(items) => items
                .into_iter()
                .filter_map(|i| match i {
                    Item::Str(s) => Some(s),
                    _ => None,
                })
                .collect(),
            None => default.iter().map(|s| s.to_string()).collect(),
        };
        gs.into_iter()
            .map(|g| {
                if crate::pattern::glob_to_regex(&g).1 {
                    r.report(
                        field,
                        UncertaintyKind::PatternTooBroad,
                        format!("negated extglob approximated by '*': {g}"),
                    );
                }
                TestPattern::Glob(g)
            })
            .collect()
    };
    let discovery = TestDiscovery {
        roots: vec![test_dir.clone()],
        include: globs(r, "test.include", DEFAULT_INCLUDE),
        exclude: globs(r, "test.exclude", DEFAULT_EXCLUDE),
        glob_base: Some(test_dir.clone()),
        extensions: Vec::new(),
        absolute: false,
        choice: None,
        spec: None,
    };
    // Whether a module a test replaces with a mock stays unloaded
    // ([`crate::mocks`]): not when test files share a module registry, when the
    // tests run in a browser, or when first-party code may be loaded by Node
    // itself instead of vitest's module runner (externalized dependencies,
    // preserved symlinks).
    let set = |r: &Reader, field: &str, safe: bool| {
        r.get(field)
            .is_some_and(|v| !matches!(&v, ConfigVal::Null) && v != ConfigVal::Bool(safe))
    };
    let unreliable = [
        ("test.isolate", true),
        ("test.poolOptions.threads.isolate", true),
        ("test.poolOptions.forks.isolate", true),
        ("test.poolOptions.vmThreads.isolate", true),
        ("test.poolOptions.vmForks.isolate", true),
        ("test.browser.enabled", false),
        ("resolve.preserveSymlinks", false),
    ]
    .iter()
    .find(|(field, safe)| set(r, field, *safe))
    .map(|(field, safe)| format!("{field} is not {safe}"))
    .or_else(|| {
        [
            "test.server.deps.external",
            "test.deps.external",
            "ssr.external",
        ]
        .iter()
        .find(|f| {
            r.get(f).is_some_and(|v| {
                !matches!(&v, ConfigVal::Null) && !matches!(&v, ConfigVal::Arr(xs) if xs.is_empty())
            })
        })
        .map(|f| format!("{f}: externalized modules are loaded by Node, which no mock replaces"))
    });
    let mocks = MockPolicy {
        root_mock_dirs: vec![root.clone()],
        haste_mocks: Vec::new(),
        implicit_package_mocks: false,
        automock: false,
        extensions: resolution.extensions.clone(),
        unreliable,
    };
    let snapshots = match r.get("test.resolveSnapshotPath") {
        Some(v) if !v.is_null() => SnapshotPolicy::Custom { resolver: None },
        _ => SnapshotPolicy::Default,
    };
    if let Some(cf) = config_file
        && let Some(dir) = cf.parent()
        && CONFIG_NAMES.iter().any(|n| cf.ends_with(n))
    {
        for n in CONFIG_NAMES {
            let p = dir.join(n);
            if !fs.exists(&p) {
                global.probes.push(p);
            }
        }
    }
    let name = match r.get("test.name") {
        Some(ConfigVal::Str(v)) if v.is_known() => v.as_str().unwrap_or("").to_string(),
        Some(o @ ConfigVal::Obj(_)) => o
            .field("label")
            .and_then(|n| n.as_str().map(str::to_string))
            .unwrap_or_else(|| root.to_string_lossy().into_owned()),
        _ => root.to_string_lossy().into_owned(),
    };
    let mut unc: Vec<FrameworkUncertainty> = loaded.uncertainties.clone();
    unc.append(&mut r.unc);
    drop_runner_files(&mut global, &mut unc);
    Project {
        name,
        config_file: config_file.map(Path::to_path_buf),
        root_dir: root,
        global,
        resolution,
        discovery,
        mocks,
        snapshots,
        uncertainties: unc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_project_references_are_one_project() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let pkg = root.join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        std::fs::write(
            pkg.join("vitest.config.ts"),
            "export default { test: { name: 'child' } };\n",
        )
        .unwrap();
        std::fs::write(
            root.join("vitest.config.ts"),
            "export default { test: { projects: ['./pkg', './pkg', './pkg/vitest.config.ts'] } \
             };\n",
        )
        .unwrap();
        let inputs = load_config(
            &Fsx::new(std::sync::Arc::new(turborepo_trace_core::DirCache::new())),
            &root.join("vitest.config.ts"),
        );
        let names: Vec<_> = inputs.projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["child"]);
        assert_eq!(
            inputs
                .projects
                .iter()
                .filter(|p| p.config_file.as_deref() == Some(pkg.join("vitest.config.ts").as_path()))
                .count(),
            1
        );
        assert!(
            inputs
                .uncertainties
                .iter()
                .all(|u| !u.detail.contains("budget")),
            "{:?}",
            inputs.uncertainties
        );
    }
}
