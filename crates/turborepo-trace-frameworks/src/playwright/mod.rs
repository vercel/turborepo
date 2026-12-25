//! The Playwright adapter.
//!
//! - Configs: `playwright.config.{ts,js,mts,mjs,cts,cjs}` in the nearest
//!   ancestor of a spec.
//! - Evaluation (lang-js config evaluator): `testDir`, `testMatch`,
//!   `testIgnore`, `use.baseURL`, `globalSetup`, `globalTeardown`, and
//!   `projects[]` with their own `name`, `testDir`, `testMatch`, `testIgnore`
//!   and `use.baseURL`. A string `testMatch` without `/` matches at any depth
//!   (Playwright prepends `**/`).
//! - Tests: the spec's screenshot directory `<spec>-snapshots/` is a
//!   membership.
//! - Visited routes: [`visits`] (static extraction from specs, helpers and page
//!   objects) is what the selection reads. [`recorded`] (what a recorder saw
//!   the spec request) and [`selection`] (which specs a rebuilt app affects)
//!   are validation tooling: the oracle that the selection from source is
//!   checked against, not a way to select.

pub mod recorded;
pub mod selection;
pub mod visits;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use turborepo_trace_core::{Fsx, UncertaintyKind, eval::Value, fsx};
use turborepo_trace_lang_js::extract::config::ConfigVal;

use crate::{
    Framework,
    common::{Item, ModuleResolver, Reader},
    inputs::{
        FrameworkInputs, FrameworkUncertainty, GlobalInputs, InputRef, InputRole, MembershipSpec,
        Project, TestDiscovery, TestInputs, TestPattern,
    },
    jsconfig::{self, LoadOptions},
    location::{DiscoverySpec, PatternSpec, Written},
    pattern::JsRegex,
};

/// Config file names.
pub const CONFIG_NAMES: &[&str] = &[
    "playwright.config.ts",
    "playwright.config.js",
    "playwright.config.mts",
    "playwright.config.mjs",
    "playwright.config.cts",
    "playwright.config.cjs",
];

/// Playwright's default `testMatch`.
pub const DEFAULT_TEST_MATCH: &str = "**/*.@(spec|test).?(c|m)[jt]s?(x)";

/// Projects materialized from one config. Past this, the rest is an
/// uncertainty.
const MAX_PROJECTS: usize = 256;
/// Pattern text copied into those projects.
const MAX_PATTERN_BYTES: usize = 2 * 1024 * 1024;

/// Bytes of pattern text. Used to stop project inheritance before it copies
/// the same patterns once per project without bound.
fn pattern_bytes_of(ps: &[TestPattern]) -> usize {
    ps.iter()
        .map(|p| match p {
            TestPattern::Glob(s) => s.len(),
            TestPattern::Regex(r) => r.source().len(),
        })
        .sum()
}

/// Whether another project fits the count and byte budgets. Sets `over` when it
/// does not, so later projects are not allocated.
fn admit_project(over: &mut bool, expanded: &mut usize, n: usize, cost: usize) -> bool {
    if *over || n >= MAX_PROJECTS || expanded.saturating_add(cost) > MAX_PATTERN_BYTES {
        *over = true;
        return false;
    }
    *expanded += cost;
    true
}

/// The Playwright adapter.
#[derive(Copy, Clone, Debug, Default)]
pub struct Playwright;

/// A project's base URL, by project name (Playwright-specific data not in
/// [`Project`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BaseUrls(pub Vec<(String, Option<String>)>);

impl Framework for Playwright {
    fn id(&self) -> &'static str {
        "playwright"
    }

    fn config_file_names(&self) -> &'static [&'static str] {
        CONFIG_NAMES
    }

    fn is_config_file(&self, path: &Path, _fs: &Fsx) -> bool {
        let n = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        CONFIG_NAMES.contains(&n)
    }

    fn discover(&self, root: &Path, fs: &Fsx) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut visit = |d: &Path| {
            if let Some(c) = fs.first_existing(d, CONFIG_NAMES) {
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
        load_config(fs, config).0
    }

    fn test_inputs(
        &self,
        _project: &Project,
        test: &Path,
        _src: &[u8],
        _resolver: &dyn ModuleResolver,
        _fs: &Fsx,
    ) -> TestInputs {
        let name = test.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let dir = test.parent().unwrap_or(Path::new("/"));
        TestInputs {
            test: test.to_path_buf(),
            memberships: vec![MembershipSpec {
                dir: dir.join(format!("{name}-snapshots")),
                pattern: "**".into(),
                reason: "screenshot snapshots".into(),
            }],
            ..TestInputs::default()
        }
    }
}

/// `v` with every string that is one of several known strings (a template with
/// a conditional: `` `*.${KIND === 'e2e' ? 'e2e' : 'spec'}.chromium.ts` ``) as
/// alternatives of those strings, so that each one is read as a pattern.
fn string_alternatives(v: &ConfigVal) -> ConfigVal {
    fn strings(v: &Value, out: &mut Vec<ConfigVal>) {
        match v {
            Value::Alternatives(vs) => vs.iter().for_each(|x| strings(x, out)),
            other => out.push(ConfigVal::Str(other.clone())),
        }
    }
    match v {
        ConfigVal::Str(s @ Value::Alternatives(_)) => {
            let mut out = Vec::new();
            strings(s, &mut out);
            ConfigVal::alts(out)
        }
        ConfigVal::Arr(xs) => ConfigVal::Arr(xs.iter().map(string_alternatives).collect()),
        ConfigVal::Alts(xs) => ConfigVal::alts(xs.iter().map(string_alternatives)),
        other => other.clone(),
    }
}

/// The patterns of `field` (`testMatch`, `testIgnore`): `None` when the config
/// does not set it. Alternatives (a value the environment decides) are united.
/// `Some(vec![])` with an uncertainty on `field` when nothing of the value
/// could be evaluated.
fn patterns(r: &mut Reader<'_>, field: &str, v: Option<ConfigVal>) -> Option<Vec<TestPattern>> {
    let v = v?;
    if v.is_null() {
        return None;
    }
    let items = r.items_of(field, &string_alternatives(&v));
    Some(
        items
            .into_iter()
            .filter_map(|i| match i {
                // Playwright matches a string pattern against the absolute path of a
                // file, with `**/` before it unless it starts with that
                // (`createFileMatcher`).
                Item::Str(s) => Some(TestPattern::Glob(if s.starts_with("**/") {
                    s
                } else {
                    format!("**/{s}")
                })),
                Item::Regex { source, flags } => {
                    Some(TestPattern::Regex(JsRegex::new(source, flags)))
                }
                Item::Resolve { .. } => None,
            })
            .collect(),
    )
}

/// `testMatch` of the reader's object: its patterns, or `default` when it is
/// not set. A `testMatch` of which nothing could be evaluated (reported on the
/// field) must not leave the project without specs: `default` again, next to
/// the report.
fn test_match(r: &mut Reader<'_>, default: &[TestPattern]) -> Vec<TestPattern> {
    let v = r.get("testMatch");
    let unknown = v.as_ref().is_some_and(ConfigVal::has_unknown);
    match patterns(r, "testMatch", v) {
        Some(ps) if !(ps.is_empty() && unknown) => ps,
        _ => default.to_vec(),
    }
}

/// How many levels of helpers a Playwright config follows: the factory of a
/// shared package and what the factory itself imports.
const HELPER_DEPTH: u32 = 2;

/// Loads a config: the inputs and each project's `use.baseURL`.
///
/// A config made by a factory of a workspace package or a local module
/// (`defineConfig(__dirname)`) is evaluated through the factory
/// ([`LoadOptions::follow_factories`]); `defineConfig` of an installed package
/// is the identity. Paths the factory builds from its own `__dirname`
/// (`globalSetup`) are the factory's; `testDir` is relative to the config
/// file's directory, as in Playwright.
pub fn load_config(fs: &Fsx, config: &Path) -> (FrameworkInputs, BaseUrls) {
    let loaded = jsconfig::load(
        fs,
        config,
        LoadOptions {
            helper_depth: HELPER_DEPTH,
            follow_factories: true,
            ..LoadOptions::default()
        },
    );
    let dir = config.parent().unwrap_or(Path::new("/")).to_path_buf();
    let mut inputs = FrameworkInputs {
        framework: "playwright",
        config_file: Some(config.to_path_buf()),
        uncertainties: loaded.uncertainties.clone(),
        ..FrameworkInputs::default()
    };
    let mut base_urls = BaseUrls::default();
    let Some(cfg) = loaded.value.clone() else {
        inputs.uncertainties.push(FrameworkUncertainty {
            kind: UncertaintyKind::UnsupportedSyntax,
            file: config.to_path_buf(),
            line: 0,
            field: None,
            detail: "config exports nothing readable".into(),
        });
        return (inputs, base_urls);
    };
    // A value without fields is not a config: a factory that was not followed
    // (`defineConfig(__dirname)` of a package that is not installed is
    // `__dirname`). Every default applies then, which must not go unsaid.
    if !matches!(
        cfg,
        ConfigVal::Obj(_)
            | ConfigVal::Alts(_)
            | ConfigVal::Unknown(_)
            | ConfigVal::External { .. }
            | ConfigVal::Function(_)
    ) {
        inputs.uncertainties.push(FrameworkUncertainty {
            kind: UncertaintyKind::UnsupportedSyntax,
            file: config.to_path_buf(),
            line: 0,
            field: None,
            detail: "config does not evaluate to an object".into(),
        });
    }
    let mut r = Reader::new(cfg.clone(), config.to_path_buf(), &loaded.src);
    let mut global = GlobalInputs {
        config_files: loaded.files.clone(),
        js_entries: loaded.code_files.clone(),
        ..GlobalInputs::default()
    };
    for (field, role) in [
        ("globalSetup", InputRole::GlobalSetup),
        ("globalTeardown", InputRole::GlobalTeardown),
    ] {
        if let Some(items) = r.items(field) {
            for i in items {
                if let Some(t) = crate::common::module_target(fs, &i, &dir, &dir) {
                    global.entries.push(InputRef { role, target: t });
                }
            }
        }
    }
    // A `testDir` written relative to the config without `..` is the same directory
    // of the tree wherever the checkout is.
    let plain = |s: &str| {
        let repo = fs.base().unwrap_or_else(|| PathBuf::from("/"));
        crate::location::stays_inside(&repo, &dir, s)
    };
    let (test_dir, test_dir_plain) = match r.string("testDir") {
        Some(s) => (fsx::join(&dir, &s), plain(&s)),
        None => (dir.clone(), true),
    };
    let base_match = test_match(&mut r, &[TestPattern::Glob(DEFAULT_TEST_MATCH.into())]);
    let base_ignore = {
        let v = r.get("testIgnore");
        patterns(&mut r, "testIgnore", v)
    }
    .unwrap_or_default();
    let base_url = r
        .get("use.baseURL")
        .and_then(|v| v.as_str().map(String::from));
    let projects = match r.get("projects") {
        Some(ConfigVal::Arr(xs)) => xs,
        Some(v) if !v.is_null() => {
            r.report_unknown("projects", &v);
            Vec::new()
        }
        _ => Vec::new(),
    };
    // Playwright matches `testMatch` and `testIgnore` against the absolute path of
    // a file (expressions and globs alike), so the discovery is kept as the
    // config writes it for whoever keeps the project to check whether the place
    // of the checkout decides something ([`crate::location`]). Directories
    // called `node_modules` are skipped below `testDir` only.
    //
    // Inherited patterns and the discovery spec are built once and shared.
    // Projects past the count or byte budget are not allocated; the uncertainty
    // is the conservative result.
    let global = Arc::new(global);
    let repo = fs.base().unwrap_or_else(|| PathBuf::from("/"));
    let repo_s = repo.to_string_lossy().into_owned();
    // Read once. Each project's patterns decide whether they name the checkout;
    // inherited projects reuse the spec built from the base patterns.
    let config_names_repo = repo_s.len() > 1
        && global.config_files.iter().any(|f| {
            fs.read_to_string(f)
                .is_ok_and(|src| src.contains(repo_s.as_str()))
        });
    let names_repo = |ps: &[TestPattern]| {
        ps.iter().any(|p| match p {
            TestPattern::Glob(s) => s.contains(repo_s.as_str()),
            TestPattern::Regex(r) => r.source().contains(repo_s.as_str()),
        })
    };
    let spec_for = |td: &Path, td_plain: bool, inc: &[TestPattern], exc: &[TestPattern]| {
        let written = |ps: &[TestPattern]| -> Vec<PatternSpec> {
            ps.iter().map(PatternSpec::plain).collect()
        };
        let spells_root = config_names_repo && (names_repo(inc) || names_repo(exc));
        crate::location::shared(DiscoverySpec::of(Written {
            repo: &repo,
            root_dir: td,
            root_dir_plain: td_plain,
            roots: vec![(td.to_path_buf(), td_plain)],
            include: written(inc),
            exclude: written(exc),
            unmapped: Vec::new(),
            extensions: Vec::new(),
            absolute: false,
            spells_root,
        }))
    };
    let base_spec = spec_for(&test_dir, test_dir_plain, &base_match, &base_ignore);
    let base_patterns = Arc::new((base_match, base_ignore));
    let mut expanded = 0usize;
    let mut over = false;
    let push_project = |inputs: &mut FrameworkInputs,
                        expanded: &mut usize,
                        over: &mut bool,
                        name: String,
                        td: (PathBuf, bool),
                        inc: &Vec<TestPattern>,
                        exc: &Vec<TestPattern>,
                        spec: Option<Arc<crate::location::DiscoverySpec>>,
                        unc: Vec<FrameworkUncertainty>|
     -> bool {
        let cost = pattern_bytes_of(inc) + pattern_bytes_of(exc);
        if !admit_project(over, expanded, inputs.projects.len(), cost) {
            return false;
        }
        let (td, _td_plain) = td;
        inputs.projects.push(Project {
            name,
            config_file: Some(config.to_path_buf()),
            root_dir: td.clone(),
            global: (*global).clone(),
            discovery: TestDiscovery {
                roots: vec![td],
                include: inc.clone(),
                exclude: exc.clone(),
                glob_base: None,
                extensions: Vec::new(),
                absolute: false,
                choice: None,
                spec,
            },
            uncertainties: unc,
            ..Project::default()
        });
        true
    };
    if projects.is_empty() {
        inputs.projects.clear();
        base_urls.0.clear();
        expanded = 0;
        push_project(
            &mut inputs,
            &mut expanded,
            &mut over,
            "default".into(),
            (test_dir.clone(), test_dir_plain),
            &base_patterns.0,
            &base_patterns.1,
            base_spec.clone(),
            Vec::new(),
        );
        base_urls.0.push(("default".into(), base_url.clone()));
    }
    for (i, p) in projects.iter().enumerate() {
        if over || inputs.projects.len() >= MAX_PROJECTS {
            over = true;
            break;
        }
        let mut pr = Reader::new(p.clone(), config.to_path_buf(), &loaded.src);
        let name = pr.string("name").unwrap_or_else(|| format!("project-{i}"));
        let test_dir_field = pr.string("testDir");
        let inherits_dir = test_dir_field.is_none();
        let td = match test_dir_field {
            Some(s) => (fsx::join(&dir, &s), plain(&s)),
            None => (test_dir.clone(), test_dir_plain),
        };
        let inherits_match = pr.get("testMatch").is_none();
        let inherits_ignore = pr.get("testIgnore").is_none();
        let (inc, exc, spec) = if inherits_dir && inherits_match && inherits_ignore {
            (
                base_patterns.0.clone(),
                base_patterns.1.clone(),
                base_spec.clone(),
            )
        } else {
            let inc = if inherits_match {
                base_patterns.0.clone()
            } else {
                test_match(&mut pr, &base_patterns.0)
            };
            let ignore = pr.get("testIgnore");
            let exc = if inherits_ignore {
                base_patterns.1.clone()
            } else {
                patterns(&mut pr, "testIgnore", ignore).unwrap_or_else(|| base_patterns.1.clone())
            };
            let spec = spec_for(&td.0, td.1, &inc, &exc);
            (inc, exc, spec)
        };
        let bu = pr
            .get("use.baseURL")
            .and_then(|v| v.as_str().map(String::from))
            .or_else(|| base_url.clone());
        let kept = push_project(
            &mut inputs,
            &mut expanded,
            &mut over,
            name.clone(),
            td,
            &inc,
            &exc,
            spec,
            pr.unc,
        );
        if kept {
            base_urls.0.push((name, bu));
        }
    }
    if over {
        inputs.uncertainties.push(FrameworkUncertainty {
            kind: UncertaintyKind::PatternTooBroad,
            file: config.to_path_buf(),
            line: 0,
            field: Some("projects".into()),
            detail: "playwright projects exceed the inheritance budget".into(),
        });
    }
    inputs.uncertainties.extend(r.unc);
    (inputs, base_urls)
}

/// [`load_config`] and [`discover_specs`] for several configs, side by side, in
/// the order of `configs`.
pub fn load_configs(
    fs: &Fsx,
    configs: &[PathBuf],
) -> Vec<(FrameworkInputs, BaseUrls, Vec<PathBuf>)> {
    use rayon::prelude::*;
    configs
        .par_iter()
        .map(|c| {
            let (inputs, base_urls) = load_config(fs, c);
            let specs = discover_specs(fs, &inputs);
            (inputs, base_urls, specs)
        })
        .collect()
}

/// Every spec of the config's projects (deduplicated, sorted).
pub fn discover_specs(fs: &Fsx, inputs: &FrameworkInputs) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = inputs
        .projects
        .iter()
        .flat_map(|p| p.discovery.enumerate(fs))
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::{MAX_PROJECTS, admit_project, load_config};

    #[test]
    fn project_cap_stops_before_the_next_project() {
        let mut over = false;
        let mut expanded = 0usize;
        for i in 0..MAX_PROJECTS {
            assert!(admit_project(&mut over, &mut expanded, i, 1));
        }
        assert!(!admit_project(&mut over, &mut expanded, MAX_PROJECTS, 1));
        assert!(over);
        assert!(!admit_project(&mut over, &mut expanded, 0, 1));
    }

    #[test]
    fn a_config_with_more_projects_than_the_cap_keeps_the_cap() {
        let dir = std::env::temp_dir().join(format!(
            "pw-cap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let mut body = String::from("module.exports = { projects: [\n");
        for i in 0..(MAX_PROJECTS + 40) {
            body.push_str(&format!("{{ name: 'p{i}' }},\n"));
        }
        body.push_str("] };\n");
        let path = dir.join("playwright.config.js");
        std::fs::write(&path, body).expect("config");
        let fs = turborepo_trace_core::Fsx::new(std::sync::Arc::new(
            turborepo_trace_core::DirCache::new(),
        ));
        let (inputs, urls) = load_config(&fs, &path);
        assert_eq!(inputs.projects.len(), MAX_PROJECTS);
        assert_eq!(urls.0.len(), MAX_PROJECTS);
        assert!(
            inputs
                .uncertainties
                .iter()
                .any(|u| u.detail.contains("inheritance budget")),
            "{:?}",
            inputs.uncertainties
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
