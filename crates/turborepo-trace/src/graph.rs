//! The whole-repo graph: `graph build`, and opening it refreshed
//! for the commands.

use std::{
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result};
use turborepo_trace_graph::GraphView;
use turborepo_trace_store::{ClosedTable, Externals, Graph, GraphOptions, Manifest};

use crate::{ExitCode, langs};

/// Where the graph lives.
#[derive(Debug, Clone, Default)]
pub struct GraphLoc {
    /// Repository root [default: the root recorded in the graph, else the
    /// current directory].
    pub root: Option<PathBuf>,
    /// Graph directory [default: <root>/.turbo/trace].
    pub graph: Option<PathBuf>,
    /// Which directories are the JavaScript workspace members (default: none;
    /// `turbo trace`: Turborepo's package graph).
    pub members: turborepo_trace_store::workspace::Members,
    /// Working directory of the request: relative `root` and `graph` paths are
    /// relative to it. `None`: relative paths need a root or a manifest.
    pub cwd: Option<PathBuf>,
    /// Per-machine cache base, if the host keeps graph caches outside the graph
    /// directory (see [`turborepo_trace_store::cache_dir`]).
    pub cache_base: Option<PathBuf>,
}

/// Build options.
#[derive(Debug, Clone)]
pub struct BuildOpts {
    /// Third-party packages: `stop` keeps one opaque node per name@version
    /// (default); `follow` traces into them.
    pub externals: GraphExternals,
    /// Resolution conditions, comma separated (JS `exports`).
    pub conditions: Vec<String>,
    /// Also resolve every other `exports` condition.
    pub all_conditions: bool,
    /// Build target (linux/x64, darwin/arm64, ...) [default: host].
    pub target: Option<String>,
    /// Maximum files a glob or directory expands to.
    pub max_glob: usize,
    /// Leave out type-only references (included by default: typecheck reads
    /// them).
    pub no_types: bool,
    /// Worker threads (0 = one per core).
    pub threads: usize,
    /// Include files for every target as conditional edges (Go, Rust).
    pub all_targets: bool,
    /// Language-specific options.
    pub lang: langs::LangArgs,
}

impl Default for BuildOpts {
    fn default() -> Self {
        BuildOpts {
            externals: GraphExternals::Stop,
            conditions: Default::default(),
            all_conditions: Default::default(),
            target: Default::default(),
            max_glob: turborepo_trace_core::DEFAULT_MAX_GLOB,
            no_types: Default::default(),
            threads: 0,
            all_targets: Default::default(),
            lang: Default::default(),
        }
    }
}

/// What the graph does with third-party packages.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GraphExternals {
    /// One opaque node per name@version.
    Stop,
    /// Traced into.
    Follow,
}

/// `graph build`.
#[derive(Debug, Default)]
pub struct BuildCmd {
    /// Where the graph lives.
    pub loc: GraphLoc,
    /// Build options.
    pub opts: BuildOpts,
    /// Print the report as JSON.
    pub json: bool,
}

impl GraphLoc {
    /// `(root, graph dir)`, both absolute.
    pub(crate) fn resolve(&self) -> Result<(PathBuf, PathBuf)> {
        let abs = |p: &Path| -> Result<PathBuf> {
            if p.is_absolute() {
                Ok(turborepo_trace_core::fs::normalize(p))
            } else {
                let cwd = self
                    .cwd
                    .as_deref()
                    .context("relative path without a working directory")?;
                Ok(turborepo_trace_core::fs::normalize(&cwd.join(p)))
            }
        };
        match (&self.root, &self.graph) {
            (Some(r), Some(g)) => Ok((abs(r)?, abs(g)?)),
            (Some(r), None) => {
                let r = abs(r)?;
                Ok((r.clone(), r.join(turborepo_trace_store::DEFAULT_GRAPH_PATH)))
            }
            (None, Some(g)) => {
                let g = abs(g)?;
                let root = match Manifest::read(&g).map(|m| PathBuf::from(m.root)) {
                    Some(root) => root,
                    None => self
                        .cwd
                        .as_deref()
                        .map(turborepo_trace_core::fs::normalize)
                        .context("no graph root and no working directory in the request")?,
                };
                Ok((root, g))
            }
            (None, None) => {
                let cwd = self
                    .cwd
                    .as_deref()
                    .map(turborepo_trace_core::fs::normalize)
                    .context("no working directory in the request")?;
                Ok((
                    cwd.clone(),
                    cwd.join(turborepo_trace_store::DEFAULT_GRAPH_PATH),
                ))
            }
        }
    }

    /// The request's working directory, canonicalized when it exists; the
    /// repository root when the request names none.
    pub(crate) fn working_dir(&self, root: &Path) -> PathBuf {
        let cwd = match &self.cwd {
            Some(c) if c.is_absolute() => c.clone(),
            Some(c) => turborepo_trace_core::fs::normalize(&root.join(c)),
            None => return root.to_path_buf(),
        };
        std::fs::canonicalize(&cwd)
            .map(|c| turborepo_trace_core::fs::normalize(&c))
            .unwrap_or_else(|_| turborepo_trace_core::fs::normalize(&cwd))
    }
}

impl BuildOpts {
    fn graph_options(&self, root: &Path, out: &Path, cache_dir: Option<&Path>) -> GraphOptions {
        GraphOptions {
            root: root.to_path_buf(),
            out: Some(out.to_path_buf()),
            cache_dir: cache_dir.map(Path::to_path_buf),
            externals: match self.externals {
                GraphExternals::Stop => Externals::Opaque,
                GraphExternals::Follow => Externals::Follow,
            },
            conditions: self.conditions.clone(),
            all_conditions: self.all_conditions,
            target: self.target.clone(),
            max_glob: self.max_glob,
            threads: self.threads,
            include_types: !self.no_types,
            all_targets: self.all_targets,
            members: Default::default(),
        }
    }
}

/// The options a stored graph was built with, for refreshes.
pub(crate) fn stored_options(root: &Path, out: &Path, cache_dir: Option<&Path>) -> GraphOptions {
    match Manifest::read(out) {
        Some(m) => graph_options(root, out, &m.options, cache_dir),
        None => GraphOptions {
            root: root.to_path_buf(),
            out: Some(out.to_path_buf()),
            cache_dir: cache_dir.map(Path::to_path_buf),
            ..Default::default()
        },
    }
}

/// The build options recorded in a manifest.
pub(crate) fn graph_options(
    root: &Path,
    out: &Path,
    m: &turborepo_trace_store::manifest::ManifestOptions,
    cache_dir: Option<&Path>,
) -> GraphOptions {
    GraphOptions {
        root: root.to_path_buf(),
        out: Some(out.to_path_buf()),
        cache_dir: cache_dir.map(Path::to_path_buf),
        externals: if m.externals == "follow" {
            Externals::Follow
        } else {
            Externals::Opaque
        },
        conditions: m.conditions.clone(),
        all_conditions: m.all_conditions,
        target: m.target.clone(),
        all_targets: m.all_targets,
        max_glob: m.max_glob,
        threads: 0,
        include_types: m.include_types,
        members: Default::default(),
    }
}

/// Cleans the graph directory of the repository at `root`
/// (`<root>/.turbo/trace`) after a command, following turbo's `cacheMaxAge` and
/// `cacheMaxSize` ([`turborepo_trace_store::evict`]). Nothing here can fail the
/// command, and a store that already holds exactly the snapshot is not
/// rewritten ([`turborepo_trace_store::evict`] skips it), so the cost is paid
/// only when there is something to reclaim.
pub fn evict_graph(root: &Path, max_age: Option<std::time::Duration>, max_size: Option<u64>) {
    let out = root.join(turborepo_trace_store::DEFAULT_GRAPH_PATH);
    let cache = turborepo_trace_store::cache_dir(&out, Some(&crate::api::machine_cache_dir()));
    let _ = turborepo_trace_store::evict_in(&out, &cache, max_age, max_size);
}

fn print_report(r: &turborepo_trace_store::BuildReport, out: &Path) {
    let t = r.timings_ms;
    turborepo_stdio::stderrln!(
        "graph: {} files, {} first-party + {} third-party packages; {} shard(s) traced, {} \
         reused, {} written; {} file(s) analyzed ({} extraction(s) reused), {} kept from the \
         previous shards; store {} KiB",
        r.files,
        r.first_party,
        r.third_party,
        r.traced,
        r.reused,
        r.written,
        r.analyzed_files,
        r.reused_extractions,
        r.kept_files,
        turborepo_trace_store::store_size(out) / 1024
    );
    turborepo_stdio::stderrln!(
        "graph: walk {} ms{}, validate {} ms ({} reused, {} checked), trace {} ms, assemble {} \
         ms, third-party {} ms, total {} ms",
        t[0],
        if r.walk_cached { " (cached)" } else { "" },
        t[1],
        r.tree_reused[0],
        r.tree_reused[1],
        t[2],
        t[3],
        t[4],
        t[5]
    );
}

/// What the open-graph stage reads: where the graph lives, whether to refresh
/// it, and whether to print timings.
pub(crate) struct OpenGraph<'a> {
    /// Where the graph lives.
    pub(crate) loc: &'a GraphLoc,
    /// Use the stored graph as is, without refreshing it.
    pub(crate) no_refresh: bool,
    /// Print timings to stderr.
    pub(crate) stats: bool,
}

/// What the open-graph stage produces: the composed graph and the refresh
/// report (`None` with `no_refresh`).
pub(crate) struct OpenedGraph {
    /// The composed graph.
    pub(crate) graph: Graph,
    /// What refreshing the graph reported (`None` with `no_refresh`).
    pub(crate) report: Option<turborepo_trace_store::BuildReport>,
}

/// The graph alone ([`open_graph`] without the refresh report).
pub(crate) fn open(loc: &GraphLoc, no_refresh: bool, stats: bool) -> Result<Graph> {
    let opened = open_graph(OpenGraph {
        loc,
        no_refresh,
        stats,
    })?;
    Ok(opened.graph)
}

/// `g` with the facts derived from the composed graph applied:
/// working-directory-relative references resolved per test, or from the
/// directory of the task that runs a build script
/// (`turborepo_trace_store::Graph::cwd_patch`), and the repository's
/// hints (`turborepo_trace_store::Hints`, from the file named by
/// `TURBO_TRACE_DEBUG_HINTS`: the tests' configuration; `turbo trace` reads
/// none). `TURBO_TRACE_DEBUG_CWD=0` turns the whole derived layer off, hints
/// included (A/B measurements). Values that other files supply are bound
/// to their suppliers (`crate::xfile`; `TURBO_TRACE_DEBUG_BIND=0` turns that
/// off).
pub(crate) fn derived(g: &Graph, stats: bool) -> Result<turborepo_trace_graph::Patched<'_, Graph>> {
    let (patch, _) = derived_patch(g, stats)?;
    Ok(turborepo_trace_graph::Patched::new(g, patch))
}

/// The derived patch and the closed tables binding returned for the string
/// scan ([`crate::names::ClosedSpan`]).
pub(crate) fn derived_patch(
    g: &Graph,
    stats: bool,
) -> Result<(turborepo_trace_graph::Patch, Vec<ClosedTable>)> {
    let t = Instant::now();
    let hints_path = turborepo_trace_core::debug::var_os("HINTS")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    let hints = match &hints_path {
        Some(p) => turborepo_trace_store::Hints::load(p).map_err(|e| anyhow::anyhow!("{e}"))?,
        None => None,
    };
    let cwd = turborepo_trace_core::debug::var_os("CWD").is_none_or(|v| v != "0");
    let (patch, warnings) = match (&hints, cwd) {
        (Some(h), true) if !h.is_empty() => g.hints_patch(h),
        (_, true) => (g.cwd_patch(), Vec::new()),
        (_, false) => (turborepo_trace_graph::Patch::new(), Vec::new()),
    };
    let (mut patch, warnings) = (patch, warnings);
    // Paths that travel through environment variables
    // (`turborepo_trace_store::compose::env`).
    let env = turborepo_trace_core::debug::var_os("ENV").is_none_or(|v| v != "0");
    let env_stats = env.then(|| {
        let decls = hints.as_ref().map_or(&[][..], |h| h.env.as_slice());
        // A cross-file evaluator for assignments a file cannot evaluate alone plugs in
        // here (`Graph::env_patch_with`); without one those assignments stay unknown.
        let (p, s, cached) = g.env_patch_cached(decls, &|_, _| None);
        patch.merge(p);
        (s, cached)
    });
    // Manual mocks that files other than tests register: an edge from the module to
    // the mock (`turborepo_trace_store::compose::mocks`). Not a switch: without
    // it nothing depends on those mocks.
    let (p, mock_edges, mock_cached) = g.mock_patch_cached();
    patch.merge(p);
    if stats && mock_edges > 0 {
        turborepo_stdio::stderrln!(
            "mocks: {mock_edges} edge(s) from modules to the manual mocks that files other than \
             tests register{}",
            if mock_cached { " (cached)" } else { "" }
        );
    }
    for w in &warnings {
        turborepo_stdio::stderrln!("warning: {w}");
    }
    if let (true, Some((s, cached))) = (stats, &env_stats) {
        turborepo_stdio::stderrln!(
            "env: {} use(s) of {} variable(s) with {} assignment(s), {} helper(s); {} resolved, \
             {} kept as environment reads, {} edge(s) added{}",
            s.uses,
            s.variables,
            s.assignments,
            s.helpers,
            s.resolved,
            s.kept,
            s.edges,
            if *cached { " (cached)" } else { "" }
        );
    }
    // Values that other files supply (cross-file binding): dependencies of the
    // suppliers, and the tables binding closed.
    let mut tables = Vec::new();
    let patch = {
        let mut patch = patch;
        if cwd && let Some(bound) = crate::xfile::patch(g, &patch, stats) {
            patch.merge(bound.patch);
            tables = bound.tables;
        }
        patch
    };
    if stats {
        turborepo_stdio::stderrln!(
            "derived: {} hint(s); {} edge(s) added, {} uncertainty record(s) resolved per test, \
             {} dropped by hints, {:.1} ms",
            hints.as_ref().map_or(0, |h| h.hints.len()),
            patch.edge_count(),
            patch.resolved_count(),
            patch.dropped_count(),
            t.elapsed().as_secs_f64() * 1e3
        );
    }
    Ok((patch, tables))
}

/// The open-graph stage: builds or refreshes the stored graph, unless
/// `no_refresh` (then it must exist), and composes it.
pub(crate) fn open_graph(input: OpenGraph<'_>) -> Result<OpenedGraph> {
    let OpenGraph {
        loc,
        no_refresh,
        stats,
    } = input;
    let (root, out) = loc.resolve()?;
    let cache = turborepo_trace_store::cache_dir(&out, loc.cache_base.as_deref());
    let mut report = None;
    if !no_refresh {
        let t = Instant::now();
        let opts = GraphOptions {
            members: loc.members.clone(),
            ..stored_options(&root, &out, Some(&cache))
        };
        // The language flags of the last `graph build` (their digest is part of the
        // options digest: different flags would rebuild every shard).
        let r = turborepo_trace_store::build(&opts, &langs::all(&langs::LangArgs::load(&out)))?;
        turborepo_trace_core::timing::mark("graph: build returned (its locals dropped)");
        if stats {
            print_report(&r, &out);
            turborepo_stdio::stderrln!("refresh: {} ms", t.elapsed().as_millis());
        }
        report = Some(r);
    }
    let t = Instant::now();
    let g = Graph::open_with_cache(&out, &cache)?;
    if stats {
        let s = g.load_stats();
        turborepo_stdio::stderrln!(
            "load: {} ms ({} shards, {} KiB; read {} ms, nodes {} ms, link {} ms (tasks {} ms, \
             tables {} ms)); {} nodes, {} edges{}",
            t.elapsed().as_millis(),
            s.shards,
            s.bytes / 1024,
            s.read_us / 1000,
            s.nodes_us / 1000,
            s.link_us / 1000,
            s.tasks_us / 1000,
            s.tables_us / 1000,
            g.node_count(),
            g.edge_count(),
            if s.reused {
                "; composed parts reused (the change kept every reference)"
            } else {
                ""
            }
        );
    }
    Ok(OpenedGraph { graph: g, report })
}

/// `graph build`.
pub(crate) fn cmd_build(b: BuildCmd, out: &mut dyn Write) -> Result<ExitCode> {
    let (root, dir) = b.loc.resolve()?;
    let cache = turborepo_trace_store::cache_dir(&dir, b.loc.cache_base.as_deref());
    let r = turborepo_trace_store::build(
        &GraphOptions {
            members: b.loc.members.clone(),
            ..b.opts.graph_options(&root, &dir, Some(&cache))
        },
        &langs::all(&b.opts.lang),
    )?;
    turborepo_trace_core::timing::mark("graph: build returned (its locals dropped)");
    b.opts
        .lang
        .save(&dir, &b.loc.working_dir(&root))
        .with_context(|| format!("writing {}", dir.join(langs::LangArgs::FILE).display()))?;
    if b.json {
        let v = serde_json::json!({
            "files": r.files,
            "first_party": r.first_party,
            "third_party": r.third_party,
            "traced": r.traced,
            "reused": r.reused,
            "written": r.written,
            // Tree parts (a shard's observed tree state) reused and re-checked, and
            // what a refresh wrote besides shards: all zero and false when nothing
            // changed.
            "tree_reused": r.tree_reused[0],
            "tree_checked": r.tree_reused[1],
            "walk_cached": r.walk_cached,
            "manifest_written": r.manifest_written,
            "obs_cache_written": r.obs_written,
            "analyzed_files": r.analyzed_files,
            "reused_extractions": r.reused_extractions,
            // Files of the traced shards that were not analyzed: their records
            // came from the previous shard (nothing they observed changed).
            "kept_files": r.kept_files,
            "timings_ms": {
                "walk": r.timings_ms[0], "validate": r.timings_ms[1],
                "trace": r.timings_ms[2], "assemble": r.timings_ms[3],
                "third_party": r.timings_ms[4], "total": r.timings_ms[5],
            },
            "store_bytes": turborepo_trace_store::store_size(&dir),
        });
        serde_json::to_writer_pretty(&mut *out, &v)?;
        writeln!(out)?;
    } else {
        print_report(&r, &dir);
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use turborepo_trace_graph::{GraphView, NodeId};

    use super::*;

    fn write(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn paths(g: &Graph) -> Vec<&str> {
        let mut paths: Vec<&str> = (0..g.node_count())
            .map(NodeId)
            .filter(|&n| !g.is_external(n))
            .map(|n| g.path(n))
            .collect();
        paths.sort_unstable();
        paths
    }

    /// The open-graph stage's policy: a refresh and a read of the stored graph
    /// compose the same graph, and only the refresh reports what it built.
    #[test]
    fn open_graph_refresh_and_stored_read_agree() {
        let d = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(d.path()).unwrap();
        write(&root, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
        write(&root, "jest.config.js", "module.exports = {};\n");
        write(&root, "src/lib.js", "module.exports = 1;\n");
        write(
            &root,
            "src/a.test.js",
            "require('./lib');\ntest('a', () => {});\n",
        );
        let loc = GraphLoc {
            root: Some(root),
            graph: None,
            members: Default::default(),
            cwd: None,
            cache_base: None,
        };

        let refreshed = open_graph(OpenGraph {
            loc: &loc,
            no_refresh: false,
            stats: false,
        })
        .unwrap();
        assert!(
            refreshed.report.is_some(),
            "a refresh reports what it built"
        );
        let stored = open_graph(OpenGraph {
            loc: &loc,
            no_refresh: true,
            stats: false,
        })
        .unwrap();
        assert!(
            stored.report.is_none(),
            "the stored graph is read without a refresh report"
        );
        assert_eq!(paths(&refreshed.graph), paths(&stored.graph));
        assert!(paths(&stored.graph).contains(&"src/a.test.js"));
        assert_eq!(
            paths(&open(&loc, true, false).unwrap()),
            paths(&stored.graph)
        );
    }
}
