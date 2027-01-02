use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use turborepo_trace_core::glob::Glob;
use turborepo_trace_graph::{
    AffectedReport, Change, GraphView, NodeId, NodeSet, PackageId, PackageVersion, Verdict,
};
use turborepo_trace_store::Graph;

pub(crate) const SCHEMA: &str = "turbotrace-selection";
pub(crate) const VERSION: u32 = 2;
pub(crate) const MODE_ENV: &str = "MODE";
/// The switch: what `run` carries.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// The full set runs; the selection is computed and recorded next to it.
    Shadow,
    /// The selection runs.
    Enforce,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ModeSource {
    Default,
    Flag,
    Env,
}

pub(crate) fn resolve_mode(flag: Option<Mode>) -> (Mode, ModeSource, Option<String>) {
    resolve_mode_from(
        flag,
        turborepo_trace_core::debug::var(MODE_ENV).ok().as_deref(),
    )
}

fn resolve_mode_from(flag: Option<Mode>, env: Option<&str>) -> (Mode, ModeSource, Option<String>) {
    if let Some(m) = flag {
        return (m, ModeSource::Flag, None);
    }
    match env.map(str::trim).filter(|v| !v.is_empty()) {
        None => (Mode::Shadow, ModeSource::Default, None),
        Some(v) if v.eq_ignore_ascii_case("enforce") => (Mode::Enforce, ModeSource::Env, None),
        Some(v) if v.eq_ignore_ascii_case("shadow") => (Mode::Shadow, ModeSource::Env, None),
        Some(v) => (
            Mode::Shadow,
            ModeSource::Env,
            Some(format!(
                "TURBO_TRACE_DEBUG_{MODE_ENV}={v:?} is neither `shadow` nor `enforce`: the full \
                 set runs"
            )),
        ),
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Run {
    All,
    Selected,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Reason {
    pub(crate) code: String,
    pub(crate) detail: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Selected {
    pub(crate) path: String,
    pub(crate) reason: crate::api::Reason,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) frameworks: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Launch {
    pub(crate) framework: String,
    pub(crate) dir: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Task {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) runs: Vec<Launch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) own_runs: Vec<Launch>,
    pub(crate) run: Run,
    pub(crate) tests: usize,
    pub(crate) selected: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unmapped: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Package {
    pub(crate) name: String,
    pub(crate) dir: String,
    pub(crate) run: Run,
    pub(crate) would_run: Run,
    pub(crate) tests: usize,
    #[serde(default)]
    pub(crate) selected: Vec<Selected>,
    #[serde(default)]
    pub(crate) unselected: Vec<String>,
    #[serde(default)]
    pub(crate) unknown: Vec<String>,
    #[serde(default)]
    pub(crate) tasks: Vec<Task>,
    #[serde(skip)]
    pub(crate) frameworks: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Counts {
    pub(crate) tests: usize,
    pub(crate) selected: usize,
    pub(crate) skipped: usize,
    pub(crate) unknown: usize,
    pub(crate) packages: usize,
    pub(crate) packages_run: usize,
    pub(crate) packages_selected: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GraphFreshness {
    pub(crate) mode: String,
    pub(crate) files: usize,
    pub(crate) first_party: usize,
    pub(crate) third_party: usize,
    pub(crate) shards_reused: usize,
    pub(crate) shards_traced: usize,
    pub(crate) shards_written: usize,
    pub(crate) analyzed_files: usize,
    pub(crate) reused_extractions: usize,
    pub(crate) kept_files: usize,
    pub(crate) walk_cached: bool,
    pub(crate) manifest_written: bool,
    pub(crate) total_ms: u64,
}

impl GraphFreshness {
    pub(crate) fn from_build_report(report: &turborepo_trace_store::BuildReport) -> Self {
        let mode = match (report.traced, report.reused) {
            (0, 0) => "empty",
            (0, _) => "reused",
            (_, 0) => "cold_build",
            (_, _) => "refreshed",
        };
        Self {
            mode: mode.to_owned(),
            files: report.files,
            first_party: report.first_party,
            third_party: report.third_party,
            shards_reused: report.reused,
            shards_traced: report.traced,
            shards_written: report.written,
            analyzed_files: report.analyzed_files,
            reused_extractions: report.reused_extractions,
            kept_files: report.kept_files,
            walk_cached: report.walk_cached,
            manifest_written: report.manifest_written,
            total_ms: report.timings_ms[5],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Document {
    #[serde(skip)]
    pub(crate) skip_exact: BTreeSet<String>,
    #[serde(skip)]
    pub(crate) harness_names: Option<BTreeSet<String>>,
    #[serde(skip)]
    pub(crate) functions: BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    pub(crate) source_only: bool,
    #[serde(skip)]
    pub(crate) graph_freshness: Option<GraphFreshness>,
    pub(crate) schema: String,
    pub(crate) version: u32,
    #[serde(default)]
    pub(crate) turbotrace: String,
    pub(crate) mode: Mode,
    pub(crate) mode_source: ModeSource,
    pub(crate) run: Run,
    pub(crate) reason: Reason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) merge_bases: Vec<String>,
    #[serde(default)]
    pub(crate) frameworks: Vec<String>,
    #[serde(default)]
    pub(crate) counts: Counts,
    #[serde(default)]
    pub(crate) packages: Vec<Package>,
}

impl Document {
    pub(crate) fn failed(
        mode: Mode,
        mode_source: ModeSource,
        code: &str,
        detail: String,
        base: Option<String>,
        frameworks: Vec<String>,
    ) -> Document {
        Document {
            skip_exact: BTreeSet::new(),
            harness_names: None,
            functions: BTreeMap::new(),
            source_only: false,
            graph_freshness: None,
            schema: SCHEMA.to_owned(),
            version: VERSION,
            turbotrace: env!("CARGO_PKG_VERSION").to_owned(),
            mode,
            mode_source,
            run: Run::All,
            reason: Reason {
                code: code.to_owned(),
                detail,
                paths: Vec::new(),
            },
            base,
            base_commit: None,
            merge_bases: Vec::new(),
            frameworks,
            counts: Counts::default(),
            packages: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn parse(text: &str) -> anyhow::Result<Document> {
        #[derive(Deserialize)]
        struct Head {
            #[serde(default)]
            schema: String,
            #[serde(default)]
            version: u32,
        }
        let head: Head = serde_json::from_str(text)
            .map_err(|e| anyhow::anyhow!("not a selection document: {e}"))?;
        if head.schema != SCHEMA {
            anyhow::bail!("schema is {:?}, not {SCHEMA:?}", head.schema);
        }
        if head.version != VERSION {
            anyhow::bail!(
                "version {} is not the version {VERSION} this build reads",
                head.version
            );
        }
        let doc: Document = serde_json::from_str(text)
            .map_err(|e| anyhow::anyhow!("not a version {VERSION} selection document: {e}"))?;
        if doc.run == Run::None {
            anyhow::bail!("the document's `run` is `none`");
        }
        Ok(doc)
    }
}

pub(crate) struct Input<'a> {
    pub(crate) known_tests_only: bool,
    pub(crate) source_only: bool,
    pub(crate) g: &'a Graph,
    pub(crate) report: &'a AffectedReport,
    pub(crate) entries: &'a NodeSet,
    pub(crate) missing: &'a [String],
    pub(crate) missing_verdict: Option<Verdict>,
    pub(crate) changes: &'a [Change],
    pub(crate) frameworks: &'a [String],
    pub(crate) base: Option<&'a str>,
    pub(crate) base_commit: Option<&'a str>,
    pub(crate) merge_bases: &'a [String],
    pub(crate) mode: Mode,
    pub(crate) mode_source: ModeSource,
    pub(crate) run_all: &'a [Glob],
    pub(crate) not_tests: &'a [Glob],
    pub(crate) full_packages: &'a [Glob],
}

pub(crate) fn unknown_tests(
    g: &Graph,
    entries: &NodeSet,
    frameworks: &[String],
    not_tests: &[Glob],
) -> Vec<NodeId> {
    let asked = |f: &str| {
        crate::api::Framework::from_id(f).is_some()
            && frameworks.iter().any(|t| t == f || t == "all")
    };
    let (js, py, go) = (
        asked("jest") || asked("vitest"),
        asked("pytest"),
        asked("gotest"),
    );
    if !(js || py || go) {
        return Vec::new();
    }
    let mut others = NodeSet::new(g.node_count());
    let mut configured = std::collections::HashSet::new();
    for (fw, _) in turborepo_trace_store::fw::GRAPH_FRAMEWORKS {
        let tests = g.tests(Some(*fw));
        if matches!(*fw, "jest" | "vitest") {
            configured.extend(tests.iter().map(|&t| g.package(t)));
        }
        if !asked(fw) {
            for t in tests {
                others.insert(t);
            }
        }
    }
    let defaults = JsDefaults::new(asked("jest"), asked("vitest"));
    (0..g.node_count())
        .map(NodeId)
        .filter(|&n| {
            !(entries.contains(n)
                || others.contains(n)
                || g.is_external(n)
                || g.lang(n).is_none()
                || turborepo_trace_store::tasks::is_pseudo_lang(g.lang(n)))
        })
        .filter(|&n| {
            let path = g.path(n);
            let by_default = || !configured.contains(&g.package(n)) && defaults.matches(path);
            (test_like(path, js, py, go) || by_default())
                && !not_tests.iter().any(|x| x.matches(path))
        })
        .collect()
}

struct JsDefaults(Vec<turborepo_trace_frameworks::pattern::CompiledPattern>);

impl JsDefaults {
    fn new(jest: bool, vitest: bool) -> Self {
        use turborepo_trace_frameworks::{
            TestPattern, jest as j, pattern::CompiledPattern, vitest as v,
        };
        let globs = jest
            .then_some(j::DEFAULT_TEST_MATCH)
            .into_iter()
            .chain(vitest.then_some(v::DEFAULT_INCLUDE))
            .flatten();
        JsDefaults(
            globs
                .map(|g| CompiledPattern::new(&TestPattern::Glob((*g).to_owned())))
                .collect(),
        )
    }

    fn matches(&self, path: &str) -> bool {
        let abs = format!("/{path}");
        self.0.iter().any(|p| p.matches(&abs))
    }
}

fn test_like(path: &str, js: bool, py: bool, go: bool) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    let Some((stem, ext)) = base.rsplit_once('.') else {
        return false;
    };
    match ext {
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" => {
            js && (stem.ends_with(".test") || stem.ends_with(".spec"))
        }
        "py" => py && (stem.starts_with("test_") || stem.ends_with("_test")),
        "go" => go && stem.ends_with("_test"),
        _ => false,
    }
}

fn below<'s, 'p>(sorted: &'s [(&'p str, NodeId)], dir: &str) -> Vec<&'s (&'p str, NodeId)> {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() || dir == "." {
        return sorted.iter().collect();
    }
    let eq = sorted.partition_point(|(p, _)| *p < dir);
    let n = sorted[eq..].partition_point(|(p, _)| *p == dir);
    let mut out: Vec<&(&str, NodeId)> = sorted[eq..eq + n].iter().collect();
    let prefix = format!("{dir}/");
    let lo = sorted.partition_point(|(p, _)| *p < prefix.as_str());
    let len = sorted[lo..].partition_point(|(p, _)| p.starts_with(prefix.as_str()));
    out.extend(&sorted[lo..lo + len]);
    out
}

#[cfg(test)]
fn under(dir: &str, path: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    dir.is_empty()
        || dir == "."
        || path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[derive(Default)]
struct Acc {
    name: String,
    selected: Vec<Selected>,
    unselected: Vec<String>,
    unknown: Vec<String>,
    tasks: Vec<Task>,
    frameworks: BTreeMap<String, Vec<String>>,
}

pub(crate) fn build(i: &Input<'_>) -> Document {
    let g = i.g;
    let mut by_dir: BTreeMap<String, String> = BTreeMap::new();
    for p in 0..g.package_count() {
        let info = g.package_info(PackageId(p));
        if matches!(info.version, PackageVersion::Workspace) {
            let dir = if info.root.is_empty() { "." } else { info.root };
            by_dir.insert(dir.to_owned(), info.name.to_owned());
        }
    }
    let dir_of_node = |n: NodeId| -> String {
        let root = g.package_info(g.package(n)).root;
        if root.is_empty() {
            ".".to_owned()
        } else {
            root.to_owned()
        }
    };
    let dir_of_path = |path: &str| -> String {
        let mut dir = path;
        while let Some((parent, _)) = dir.rsplit_once('/') {
            if by_dir.contains_key(parent) {
                return parent.to_owned();
            }
            dir = parent;
        }
        ".".to_owned()
    };
    let mut acc: BTreeMap<String, Acc> = BTreeMap::new();

    let mut hit = NodeSet::new(g.node_count());
    for e in &i.report.entries {
        if !matches!(e.verdict, Verdict::Affected | Verdict::Unknown) {
            continue;
        }
        hit.insert(e.entry);
        acc.entry(dir_of_node(e.entry))
            .or_default()
            .selected
            .push(Selected {
                path: g.path(e.entry).to_owned(),
                reason: crate::api::Reason::from_cause(g, e),
                frameworks: g
                    .test_frameworks(e.entry)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            });
    }
    for n in i.entries.iter() {
        if !hit.contains(n) {
            let a = acc.entry(dir_of_node(n)).or_default();
            a.unselected.push(g.path(n).to_owned());
            let frameworks = g.test_frameworks(n);
            if !frameworks.is_empty() {
                a.frameworks.insert(
                    g.path(n).to_owned(),
                    frameworks.into_iter().map(str::to_owned).collect(),
                );
            }
        }
    }
    for m in i.missing {
        let a = acc.entry(dir_of_path(m)).or_default();
        match i.missing_verdict {
            Some(_) => a.selected.push(Selected {
                path: m.clone(),
                reason: crate::api::Reason::NotInGraph,
                frameworks: Vec::new(),
            }),
            None => a.unselected.push(m.clone()),
        }
    }

    let asked = |f: &str| {
        crate::api::Framework::from_id(f).is_some()
            && i.frameworks.iter().any(|t| t == f || t == "all")
    };
    // An unconfigured test is a fallback for a possible executable change,
    // not an additional reader of every source file in the repository.
    if !i.source_only && !i.known_tests_only {
        for n in unknown_tests(g, i.entries, i.frameworks, i.not_tests) {
            acc.entry(dir_of_node(n))
                .or_default()
                .unknown
                .push(g.path(n).to_owned());
        }
    }

    let runs = crate::workflows::Runs::new(g);
    let selected_paths: BTreeSet<&str> = acc
        .values()
        .flat_map(|a| a.selected.iter().map(|s| s.path.as_str()))
        .collect();
    let mut tests_of: BTreeMap<&str, Vec<(&str, NodeId)>> = BTreeMap::new();
    let mut tasks: Vec<(String, Task)> = Vec::new();
    for (n, rec) in g.tasks() {
        let id = rec.id.as_str();
        let Some((dir, name)) = id.strip_prefix("task:").and_then(|r| r.rsplit_once('#')) else {
            continue;
        };
        let launched = runs.of_command(n);
        if !launched.any() {
            continue;
        }
        let (mut tests, mut selected) = (0usize, 0usize);
        let mut seen = NodeSet::new(g.node_count());
        let mut list = Vec::new();
        let mut foreign: Option<String> = None;
        let mut outputs_before: Option<Vec<(String, String)>> = None;
        for (fw, d) in launched.launches() {
            list.push(Launch {
                framework: fw.to_owned(),
                dir: d.to_owned(),
            });
            let fw_static: &str = match turborepo_trace_store::fw::GRAPH_FRAMEWORKS
                .iter()
                .find(|(id, _)| *id == fw)
            {
                Some((id, _)) if asked(id) => id,
                _ => {
                    foreign.get_or_insert_with(|| {
                        if fw == turborepo_trace_frameworks::nodetest::UNMAPPED {
                            "starts the Node.js test runner in a way the trace cannot map to test \
                             files"
                                .to_owned()
                        } else {
                            format!("starts {fw} tests, which this selection does not cover")
                        }
                    });
                    continue;
                }
            };
            let all = tests_of.entry(fw_static).or_insert_with(|| {
                let mut v: Vec<(&str, NodeId)> = g
                    .tests(Some(fw_static))
                    .into_iter()
                    .filter(|&t| i.entries.contains(t))
                    .map(|t| (g.path(t), t))
                    .collect();
                v.sort_unstable();
                v
            });
            let node_test = fw_static == turborepo_trace_frameworks::nodetest::ID;
            if node_test && launch_leaves_package(d, dir) {
                foreign.get_or_insert_with(|| {
                    format!(
                        "runs the Node.js test runner on {d}, outside the package that declares \
                         the task"
                    )
                });
                continue;
            }
            let of_launch: Vec<&(&str, NodeId)> = if node_test {
                let glob = crate::workflows::LaunchGlob::new(d);
                all.iter().filter(|(path, _)| glob.matches(path)).collect()
            } else {
                below(all, d)
            };
            if node_test {
                let (searched, _) = turborepo_trace_core::glob::split_static_prefix(d);
                let searched = searched.trim_end_matches('/');
                let within = |inner: &str, outer: &str| {
                    outer.is_empty()
                        || outer == "."
                        || inner == outer
                        || inner
                            .strip_prefix(outer)
                            .is_some_and(|rest| rest.starts_with('/'))
                };
                let built = outputs_before
                    .get_or_insert_with(|| runs.outputs_before(n))
                    .iter()
                    .find(|(_, out)| within(out, searched) || within(searched, out));
                if let Some((task, out)) = built {
                    foreign.get_or_insert_with(|| {
                        format!(
                            "runs the Node.js test runner where {task} writes its outputs \
                             ({out}): the test files built there are not source files"
                        )
                    });
                }
            }
            if node_test
                && of_launch.is_empty()
                && !turborepo_trace_frameworks::nodetest::is_default_glob(d)
            {
                foreign.get_or_insert_with(|| {
                    format!(
                        "runs the Node.js test runner on {d}, which names no source file the \
                         trace knows as a test"
                    )
                });
            }
            for &(path, t) in of_launch {
                if !seen.contains(t) {
                    seen.insert(t);
                    tests += 1;
                    if selected_paths.contains(path) {
                        selected += 1;
                    }
                }
            }
        }
        let own_runs = runs
            .of_own_command(n)
            .launches()
            .map(|(fw, d)| Launch {
                framework: fw.to_owned(),
                dir: d.to_owned(),
            })
            .collect();
        let dir = if dir.is_empty() { "." } else { dir };
        tasks.push((
            dir.to_owned(),
            Task {
                id: id.to_owned(),
                name: name.to_owned(),
                runs: list,
                own_runs,
                run: Run::All,
                tests,
                selected,
                unmapped: launched.every_test().map(str::to_owned).or(foreign),
            },
        ));
    }
    if !i.source_only && !i.known_tests_only && asked(turborepo_trace_frameworks::nodetest::ID) {
        let globs: Vec<crate::workflows::LaunchGlob> = tasks
            .iter()
            .flat_map(|(_, t)| &t.runs)
            .filter(|l| l.framework == turborepo_trace_frameworks::nodetest::ID)
            .map(|l| crate::workflows::LaunchGlob::new(&l.dir))
            .collect();
        for a in acc.values_mut() {
            let frameworks = std::mem::take(&mut a.frameworks);
            let orphan = |path: &str| {
                frameworks.get(path).is_some_and(|f| {
                    f.len() == 1 && f[0] == turborepo_trace_frameworks::nodetest::ID
                }) && !globs.iter().any(|g| g.matches(path))
            };
            let (orphans, known): (Vec<String>, Vec<String>) = std::mem::take(&mut a.unselected)
                .into_iter()
                .partition(|path| orphan(path));
            a.unselected = known;
            a.unknown.extend(orphans);
            a.frameworks = frameworks;
        }
    }
    for (dir, t) in tasks {
        let key = if by_dir.contains_key(&dir) || acc.contains_key(&dir) {
            dir
        } else {
            dir_of_path(&format!("{dir}/x"))
        };
        acc.entry(key).or_default().tasks.push(t);
    }

    let mut inputs: Vec<String> = i
        .changes
        .iter()
        .filter(|c| i.run_all.iter().any(|x| x.matches(&c.path)))
        .map(|c| c.path.clone())
        .collect();
    inputs.sort();
    inputs.dedup();
    let (run, reason) = if !inputs.is_empty() {
        (
            Run::All,
            Reason {
                code: "inputs-changed".to_owned(),
                detail: format!(
                    "{} changed path(s) steer the selection itself, so everything runs",
                    inputs.len()
                ),
                paths: inputs,
            },
        )
    } else {
        match i.mode {
            Mode::Shadow => (
                Run::All,
                Reason {
                    code: "shadow".to_owned(),
                    detail: "mode shadow: the full set runs and the selection is recorded"
                        .to_owned(),
                    paths: Vec::new(),
                },
            ),
            Mode::Enforce => (
                Run::Selected,
                Reason {
                    code: "enforce".to_owned(),
                    detail: "mode enforce: the selection runs, with every test turbo trace does \
                             not know"
                        .to_owned(),
                    paths: Vec::new(),
                },
            ),
        }
    };

    let mut counts = Counts::default();
    let mut packages = Vec::new();
    for (dir, mut a) in acc {
        a.selected.sort_by(|x, y| x.path.cmp(&y.path));
        a.selected.dedup_by(|x, y| x.path == y.path);
        a.unselected.sort();
        a.unselected.dedup();
        a.unknown.sort();
        a.unknown.dedup();
        a.tasks.sort_by(|x, y| x.id.cmp(&y.id));
        a.name = by_dir.get(&dir).cloned().unwrap_or_else(|| dir.clone());
        let unmapped = a.tasks.iter().any(|t| t.unmapped.is_some());
        let whole = i.full_packages.iter().any(|x| x.matches(&dir));
        let would_run = if a.unselected.is_empty()
            || (whole && (!a.selected.is_empty() || !a.unknown.is_empty() || unmapped))
        {
            Run::All
        } else if a.selected.is_empty() && a.unknown.is_empty() && !unmapped {
            Run::None
        } else {
            Run::Selected
        };
        let pkg_run = if run == Run::All { Run::All } else { would_run };
        for t in &mut a.tasks {
            let unknown_below = a.unknown.iter().any(|u| {
                t.runs
                    .iter()
                    .any(|l| crate::workflows::launch_matches(&l.framework, &l.dir, u))
            });
            let would = if t.unmapped.is_some() || (t.tests > 0 && t.selected == t.tests) {
                Run::All
            } else if t.selected == 0 && !unknown_below {
                Run::None
            } else {
                Run::Selected
            };
            t.run = if pkg_run == Run::All { Run::All } else { would };
        }
        let tests = a.selected.len() + a.unselected.len();
        counts.tests += tests;
        counts.selected += a.selected.len();
        counts.unknown += a.unknown.len();
        counts.packages += 1;
        if pkg_run != Run::All {
            counts.skipped += a.unselected.len();
        }
        if pkg_run != Run::None {
            counts.packages_run += 1;
        }
        if would_run != Run::None {
            counts.packages_selected += 1;
        }
        packages.push(Package {
            name: a.name,
            dir,
            run: pkg_run,
            would_run,
            tests,
            selected: a.selected,
            unselected: a.unselected,
            unknown: a.unknown,
            tasks: a.tasks,
            frameworks: a.frameworks,
        });
    }
    Document {
        skip_exact: BTreeSet::new(),
        harness_names: None,
        functions: BTreeMap::new(),
        source_only: i.source_only,
        graph_freshness: None,
        schema: SCHEMA.to_owned(),
        version: VERSION,
        turbotrace: env!("CARGO_PKG_VERSION").to_owned(),
        mode: i.mode,
        mode_source: i.mode_source,
        run,
        reason,
        base: i.base.map(str::to_owned),
        base_commit: i.base_commit.map(str::to_owned),
        merge_bases: if i.merge_bases.len() > 1 {
            i.merge_bases.to_vec()
        } else {
            Vec::new()
        },
        frameworks: i.frameworks.to_vec(),
        counts,
        packages,
    }
}

fn launch_leaves_package(glob: &str, package_dir: &str) -> bool {
    let pkg = package_dir.trim_matches('/');
    if pkg.is_empty() || pkg == "." {
        return false;
    }
    let glob = glob.strip_prefix("./").unwrap_or(glob);
    if glob.split('/').any(|seg| seg == "..") {
        return true;
    }
    let (prefix, _) = turborepo_trace_core::glob::split_static_prefix(glob);
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return true;
    }
    let inside = prefix == pkg
        || prefix
            .strip_prefix(pkg)
            .is_some_and(|rest| rest.starts_with('/'));
    !inside
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_precedence() {
        let m = |flag, env| {
            let (mode, source, note) = resolve_mode_from(flag, env);
            (mode, source, note.is_some())
        };
        assert!(!launch_leaves_package(
            "packages/app/**/{test,test/**/*,test-*,*[._-]test}.js",
            "packages/app"
        ));
        assert!(!launch_leaves_package(
            "packages/app/a.test.js",
            "packages/app"
        ));
        assert!(launch_leaves_package(
            "packages/**/{test,test/**/*,test-*,*[._-]test}.js",
            "packages/app"
        ));
        assert!(launch_leaves_package(
            "packages/app/../lib/**/*.test.js",
            "packages/app"
        ));
        assert!(!launch_leaves_package("**/*.test.js", "."));
        assert_eq!(m(None, None), (Mode::Shadow, ModeSource::Default, false));
        assert_eq!(
            m(None, Some("")),
            (Mode::Shadow, ModeSource::Default, false)
        );
        assert_eq!(
            m(None, Some("enforce")),
            (Mode::Enforce, ModeSource::Env, false)
        );
        assert_eq!(
            m(None, Some(" Enforce ")),
            (Mode::Enforce, ModeSource::Env, false)
        );
        assert_eq!(
            m(None, Some("shadow")),
            (Mode::Shadow, ModeSource::Env, false)
        );
        assert_eq!(m(None, Some("on")), (Mode::Shadow, ModeSource::Env, true));
        assert_eq!(
            m(Some(Mode::Shadow), Some("enforce")),
            (Mode::Shadow, ModeSource::Flag, false)
        );
        assert_eq!(
            m(Some(Mode::Enforce), Some("shadow")),
            (Mode::Enforce, ModeSource::Flag, false)
        );
    }

    #[test]
    fn below_is_under_over_a_sorted_list() {
        let mut v: Vec<(&str, NodeId)> = [
            "a",
            "a-b/t.test.js",
            "a.b/t.test.js",
            "a/t.test.js",
            "a/x/t.test.js",
            "ab/t.test.js",
            "b/t.test.js",
            "t.test.js",
        ]
        .iter()
        .enumerate()
        .map(|(k, p)| (*p, NodeId(k as u32)))
        .collect();
        v.sort_unstable();
        for dir in ["", ".", "a", "a/", "a/x", "a-b", "b", "c", "a/t.test.js"] {
            let fast: Vec<&str> = below(&v, dir).iter().map(|(p, _)| *p).collect();
            let slow: Vec<&str> = v
                .iter()
                .filter(|(p, _)| under(dir, p))
                .map(|(p, _)| *p)
                .collect();
            assert_eq!(fast, slow, "{dir:?}");
        }
    }

    #[test]
    fn jest_and_vitest_defaults_without_a_config() {
        let jest = JsDefaults::new(true, false);
        for p in [
            "pkg/__tests__/sum.js",
            "pkg/__tests__/deep/helper.mts",
            "pkg/test.js",
            "pkg/spec.js",
            "test.js",
            "pkg/src/a.test.tsx",
            "pkg/src/a.spec.cjs",
        ] {
            assert!(jest.matches(p), "jest: {p}");
        }
        for p in [
            "pkg/src/sum.js",
            "pkg/testing.js",
            "pkg/a.test.json",
            "pkg/latest.js",
        ] {
            assert!(!jest.matches(p), "jest: {p}");
        }
        let vitest = JsDefaults::new(false, true);
        assert!(vitest.matches("pkg/src/a.test.ts"));
        assert!(vitest.matches("pkg/a.spec.mjs"));
        for p in ["pkg/test.js", "pkg/__tests__/sum.js", "pkg/spec.js"] {
            assert!(!vitest.matches(p), "vitest: {p}");
        }
        assert!(!JsDefaults::new(false, false).matches("pkg/test.js"));
    }

    #[test]
    fn test_like_names() {
        let js = |p| test_like(p, true, false, false);
        assert!(js("a/b.test.ts"));
        assert!(js("a/b.spec.tsx"));
        assert!(js("b.test.mjs"));
        assert!(!js("a/__tests__/helper.ts"));
        assert!(!js("a/test.ts"));
        assert!(!js("a/b.test.json"));
        assert!(!js("a/b_test.go"));
        assert!(test_like("a/b_test.go", false, false, true));
        assert!(test_like("t/test_api.py", false, true, false));
        assert!(!test_like("t/test_api.py", true, false, false));
    }

    #[test]
    fn utf8_asset_outside_testdata_stays_a_change_path() {
        let asset = "pkg/assets/é.txt";
        assert!(!test_like(asset, false, false, true));
        assert!(under("pkg", asset));
        assert!(!under("pkg/testdata", asset));
        let fork = "forks/x/x.go";
        assert!(under("forks/x", fork));
        assert!(!under("other", fork));
    }

    #[test]
    fn selected_reason_round_trips_as_a_typed_reason() {
        let selected = Selected {
            path: "a.test.js".to_owned(),
            reason: crate::api::Reason::FileChanged {
                file_path: "src/a.js".to_owned(),
            },
            frameworks: vec!["jest".to_owned()],
        };
        let value = serde_json::to_value(&selected).unwrap();
        assert_eq!(
            value["reason"],
            serde_json::json!({
                "__typename": "FileChanged",
                "filePath": "src/a.js",
            })
        );
        assert!(value.get("via").is_none());
        assert_eq!(serde_json::from_value::<Selected>(value).unwrap(), selected);
    }

    #[test]
    fn reads_only_its_own_version() {
        let doc = Document::failed(
            Mode::Shadow,
            ModeSource::Default,
            "error",
            "x".to_owned(),
            None,
            vec!["jest".to_owned()],
        );
        let text = serde_json::to_string(&doc).unwrap();
        assert_eq!(Document::parse(&text).unwrap(), doc);
        let other = text.replace(
            &format!("\"version\":{VERSION}"),
            &format!("\"version\":{}", VERSION + 1),
        );
        assert!(
            Document::parse(&other)
                .unwrap_err()
                .to_string()
                .contains(&format!("version {}", VERSION + 1))
        );
        let other = text.replace(SCHEMA, "something-else");
        assert!(Document::parse(&other).is_err());
        assert!(Document::parse("[]").is_err());
        let more = text.replacen('{', "{\"later\":true,", 1);
        assert_eq!(Document::parse(&more).unwrap(), doc);
    }
}
