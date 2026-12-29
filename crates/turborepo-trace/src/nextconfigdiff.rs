use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

use turborepo_scm::GitBase;
use turborepo_trace_graph::{
    AffectedOptions, AffectedReport, Cause, Change, ChangeKind, ChangeSet, Engine, EntryResult,
    GraphView, NodeId, NodeSet, RefFlags, RefKind, UncertainSite, UncertaintyKind, Verdict,
};
use turborepo_trace_lang_js::extract::exports::Shape;
use turborepo_trace_store::Graph;

type View<'g> = turborepo_trace_graph::Patched<'g, Graph>;

const ROUTE_FUNCTIONS: &[&str] = &["rewrites", "redirects", "headers"];

const CONFIG_NAMES: &[&str] = &[
    "next.config.js",
    "next.config.mjs",
    "next.config.cjs",
    "next.config.ts",
    "next.config.mts",
    "next.config.cts",
];

#[derive(Debug, Default)]
pub(crate) struct Effects {
    /// File changes that are applied through `seeds` instead.
    pub drop: BTreeSet<String>,
    /// The nodes to seed, each with its cause.
    pub seeds: Vec<(NodeId, Cause)>,
    /// Readable notes for `--stats`.
    pub notes: Vec<String>,
}

pub(crate) fn route_rules_only(
    path: &str,
    base: &str,
    head: &str,
) -> Result<Vec<&'static str>, String> {
    let sites = crate::jsblank::Sites {
        props: ROUTE_FUNCTIONS,
        what: crate::jsblank::What::FunctionBodies,
        wrapper: None,
    };
    let (_, h) = crate::jsblank::equal_outside(path, base, head, sites)?;
    Ok(h.names.into_iter().collect())
}

fn dir_of(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn next_jest_tests(engine: &Engine<'_, View<'_>>, path: &str) -> Vec<NodeId> {
    let view = engine.graph();
    let g = view.base();
    let dir = dir_of(path);
    let mut configs: HashMap<NodeId, bool> = HashMap::new();
    let mut out = Vec::new();
    engine.match_inputs(path, &mut |n| {
        if turborepo_trace_store::tasks::is_pseudo_lang(g.lang(n)) {
            return;
        }
        let through = view.out_edges(n).any(|e| {
            let (Some(spec), Some(to)) = (e.specifier, e.to) else {
                return false;
            };
            spec.starts_with("jest:config ")
                && *configs.entry(to).or_insert_with(|| {
                    dir_of(g.path(to)) == dir
                        && view
                            .out_edges(to)
                            .any(|e| matches!(e.specifier, Some("next/jest" | "next/jest.js")))
                })
        });
        if through {
            out.push(n);
        }
    });
    out.sort_unstable();
    out.dedup();
    out
}

pub(crate) fn effects(
    engine: &Engine<'_, View<'_>>,
    root: &Path,
    changes: &[Change],
    base: Option<&GitBase>,
    strict: bool,
    skip: &dyn Fn(&str) -> bool,
) -> Effects {
    let mut fx = Effects::default();
    let Some(base) = base.filter(|_| crate::configdiff::enabled() && !strict) else {
        return fx;
    };
    let g = engine.graph().base();
    for c in changes {
        if c.kind != ChangeKind::Modified
            || !CONFIG_NAMES.contains(&file_name(&c.path))
            || skip(&c.path)
        {
            continue;
        }
        let Some(node) = g.node_by_path(&c.path) else {
            continue;
        };
        let tests = next_jest_tests(engine, &c.path);
        if tests.is_empty() {
            continue;
        }
        let (Some(old), Ok(new)) = (
            base.show(&c.path),
            std::fs::read_to_string(root.join(&c.path)),
        ) else {
            continue;
        };
        if crate::erase::erased_equal(&c.path, &old, &new).is_ok() {
            continue;
        }
        let names = match route_rules_only(&c.path, &old, &new) {
            Ok(names) => names,
            Err(why) => {
                fx.notes.push(format!(
                    "next config {}: an input change for {} jest test(s) of its next/jest \
                     project: {why}",
                    c.path,
                    tests.len()
                ));
                continue;
            }
        };
        let modified = || Cause::Modified {
            path: c.path.clone(),
        };
        fx.seeds.push((node, modified()));
        engine.match_inputs(&c.path, &mut |n| {
            if tests.binary_search(&n).is_err() {
                fx.seeds.push((n, modified()));
            }
        });
        engine.match_scopes(&c.path, &mut |n, dir, pattern| {
            fx.seeds.push((
                n,
                Cause::Scope {
                    path: c.path.clone(),
                    kind: c.kind,
                    dir: dir.to_owned(),
                    pattern: pattern.to_owned(),
                },
            ));
        });
        fx.drop.insert(c.path.clone());
        fx.notes.push(format!(
            "next config {}: only the bodies of its route functions changed ({}): not an input \
             change for {} jest test(s) (next/jest does not run them)",
            c.path,
            names.join(", "),
            tests.len()
        ));
    }
    fx
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Loads {
    Off,
    All,
    Proven,
}

pub(crate) fn loads_mode(strict: bool) -> Loads {
    let v = turborepo_trace_core::debug::var_os("CONFIG_IMPORTS");
    match v.as_ref().and_then(|v| v.to_str()) {
        _ if strict => Loads::All,
        Some("0") => Loads::Off,
        Some("all") => Loads::All,
        _ => Loads::Proven,
    }
}

const LOAD_KINDS: &[RefKind] = &[
    RefKind::Import,
    RefKind::Require,
    RefKind::DynamicImport,
    RefKind::ReExport,
    RefKind::FsRead,
    RefKind::FsReadDir,
    RefKind::Asset,
    RefKind::Worker,
    RefKind::ChildProcess,
];

fn unused_imports(path: &str, code: &str) -> Option<BTreeSet<String>> {
    use oxc_ast::ast::{ImportDeclarationSpecifier, Statement};
    let st = oxc_span::SourceType::from_path(path).ok()?;
    let alloc = oxc_allocator::Allocator::default();
    let ret = oxc_parser::Parser::new(&alloc, code, st).parse();
    if ret.fatal_error || !ret.diagnostics.is_empty() || ret.is_flow_language {
        return None;
    }
    let sem = oxc_semantic::SemanticBuilder::new().build(&ret.program);
    let scoping = sem.semantic.scoping();
    if scoping
        .root_unresolved_references()
        .keys()
        .any(|name| name.as_str() == "eval")
    {
        return None;
    }
    let mut declared: HashMap<String, (usize, bool)> = HashMap::new();
    for s in &ret.program.body {
        let Statement::ImportDeclaration(d) = s else {
            continue;
        };
        if d.import_kind.is_type() {
            continue;
        }
        let spec = d.source.value.as_str()?;
        let unused = d.specifiers.as_ref().is_some_and(|v| {
            !v.is_empty()
                && v.iter().all(|sp| {
                    let local = match sp {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => &s.local,
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => &s.local,
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => &s.local,
                    };
                    scoping
                        .get_resolved_references(local.symbol_id())
                        .next()
                        .is_none()
                })
        });
        let slot = declared.entry(spec.to_owned()).or_insert((0, true));
        slot.0 += 1;
        slot.1 &= unused;
    }
    for s in &ret.program.body {
        let Statement::VariableDeclaration(v) = s else {
            continue;
        };
        for d in &v.declarations {
            let Some(oxc_ast::ast::Expression::CallExpression(c)) = &d.init else {
                continue;
            };
            let (
                oxc_ast::ast::Expression::Identifier(callee),
                [oxc_ast::ast::Argument::StringLiteral(arg)],
            ) = (&c.callee, c.arguments.as_slice())
            else {
                continue;
            };
            let (true, Some(spec)) = (callee.name == "require", arg.value.as_str()) else {
                continue;
            };
            let unused = pattern_independent(&d.id)
                && d.id.get_binding_identifiers().iter().all(|b| {
                    scoping
                        .get_resolved_references(b.symbol_id())
                        .next()
                        .is_none()
                });
            let slot = declared.entry(spec.to_owned()).or_insert((0, true));
            slot.0 += 1;
            slot.1 &= unused;
        }
    }
    Some(
        declared
            .into_iter()
            .filter(|(spec, (n, unused))| *unused && code.matches(spec.as_str()).count() == *n)
            .map(|(spec, _)| spec)
            .collect(),
    )
}

fn pattern_independent(p: &oxc_ast::ast::BindingPattern<'_>) -> bool {
    use oxc_ast::ast::BindingPattern;
    match p {
        BindingPattern::BindingIdentifier(_) => true,
        BindingPattern::AssignmentPattern(_) => false,
        BindingPattern::ObjectPattern(o) => {
            o.rest.is_none()
                && o.properties.iter().all(|prop| {
                    !prop.computed && matches!(prop.value, BindingPattern::BindingIdentifier(_))
                })
        }
        BindingPattern::ArrayPattern(a) => {
            a.rest.is_none()
                && a.elements.iter().all(|el| {
                    el.as_ref()
                        .is_none_or(|p| matches!(p, BindingPattern::BindingIdentifier(_)))
                })
        }
    }
}

fn is_js(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext,
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx"
        )
    })
}

fn inert_closure(
    engine: &Engine<'_, View<'_>>,
    root: &Path,
    start: NodeId,
) -> Result<Vec<NodeId>, String> {
    let view = engine.graph();
    let g = view.base();
    let mut seen = vec![start];
    let mut i = 0;
    while i < seen.len() {
        if seen.len() > 256 {
            return Err("it loads more than 256 files".to_owned());
        }
        let n = seen[i];
        i += 1;
        let path = g.path(n);
        if g.is_external(n) || turborepo_trace_store::tasks::is_pseudo_lang(g.lang(n)) {
            return Err(format!("{path} is not a file of the repository"));
        }
        if !is_js(path) {
            continue;
        }
        let head = std::fs::read_to_string(root.join(path))
            .map_err(|_| format!("{path} is not readable"))?;
        let code =
            crate::loadcode::scan(path, &head).ok_or_else(|| format!("{path} does not parse"))?;
        if let Some(why) = &code.not_inert {
            return Err(format!(
                "loading {path} may do more than define things: {why}"
            ));
        }
        for spec in &code.loads {
            let mut resolved = false;
            for e in view.out_edges(n) {
                if e.specifier != Some(spec.as_str())
                    || e.flags().contains(RefFlags::TYPE_ONLY)
                    || !matches!(
                        e.kind(),
                        RefKind::Import | RefKind::ReExport | RefKind::Require
                    )
                {
                    continue;
                }
                if let Some(to) = e.to {
                    resolved = true;
                    if !g.is_external(to) && !seen.contains(&to) {
                        seen.push(to);
                    }
                }
            }
            if !resolved && !crate::loadcode::is_builtin(spec) && spec.starts_with(['.', '/']) {
                return Err(format!("{path} loads {spec}, which is not resolved"));
            }
        }
    }
    Ok(seen)
}

struct Direct {
    nodes: BTreeSet<NodeId>,
}

impl Direct {
    fn new(engine: &Engine<'_, View<'_>>, cs: &ChangeSet, changes: &[Change]) -> Direct {
        let mut nodes = BTreeSet::new();
        for c in changes {
            engine.match_inputs(&c.path, &mut |n| {
                nodes.insert(n);
            });
            if c.kind != ChangeKind::Modified {
                engine.match_probes(&c.path, &mut |n, _| {
                    nodes.insert(n);
                });
            }
        }
        nodes.extend(cs.seeds.iter().map(|(n, _)| *n));
        Direct { nodes }
    }
}

fn link_asks(s: &Shape<'_>) -> BTreeSet<(String, String)> {
    use turborepo_trace_lang_js::extract::exports::{Names, ReExportKind};
    let mut out = BTreeSet::new();
    if !s.uses_all {
        for u in &s.uses {
            if u.type_only || u.namespace {
                continue;
            }
            if let Names::Some(names) = &u.names {
                out.extend(names.iter().map(|n| (u.spec.to_owned(), (*n).to_owned())));
            }
        }
    }
    for r in s.reexports.iter().filter(|r| !r.type_only) {
        if let ReExportKind::Named(pairs) = &r.kind {
            out.extend(
                pairs
                    .iter()
                    .map(|(from, _)| (r.spec.to_owned(), (*from).to_owned())),
            );
        }
    }
    out
}

fn shape<'s>(path: &str, src: &'s str) -> Shape<'s> {
    turborepo_trace_lang_js::extract::exports::scan_shape(path, src)
        .map(|(shape, _)| shape)
        .unwrap_or_default()
}

fn linkage_same(base: &Shape<'_>, head: &Shape<'_>) -> bool {
    if !base.understood
        || !head.understood
        || base.exports_open
        || head.exports_open
        || base.uses_all
        || head.uses_all
    {
        return false;
    }
    base.exports == head.exports && link_asks(base) == link_asks(head)
}

fn closure_links(
    engine: &Engine<'_, View<'_>>,
    root: &Path,
    files: &[NodeId],
    changes: &[Change],
    base: Option<&GitBase>,
) -> bool {
    let view = engine.graph();
    let g = view.base();
    let mut srcs = Vec::with_capacity(files.len());
    for &f in files {
        let path = g.path(f);
        if !is_js(path) {
            srcs.push(None);
            continue;
        }
        let Ok(head) = std::fs::read_to_string(root.join(path)) else {
            return false;
        };
        srcs.push(Some(head));
    }
    let shapes: Vec<_> = srcs
        .iter()
        .zip(files)
        .map(|(src, f)| {
            let path = g.path(*f);
            src.as_deref().map(|s| shape(path, s))
        })
        .collect();
    for (i, shape) in shapes.iter().enumerate() {
        let Some(shape) = shape else {
            continue;
        };
        if !shape.understood || shape.uses_all {
            return false;
        }
        let from = files[i];
        for (spec, name) in link_asks(shape) {
            let mut resolved = false;
            for e in view.out_edges(from) {
                if e.specifier != Some(spec.as_str())
                    || e.flags().contains(RefFlags::TYPE_ONLY)
                    || !matches!(
                        e.kind(),
                        RefKind::Import | RefKind::ReExport | RefKind::Require
                    )
                {
                    continue;
                }
                resolved = true;
                let Some(to) = e.to else {
                    return false;
                };
                if g.is_external(to) {
                    continue;
                }
                let Some(j) = files.iter().position(|n| *n == to) else {
                    return false;
                };
                let Some(target) = &shapes[j] else {
                    return false;
                };
                if target.exports_open
                    || !target.understood
                    || !target.exports.iter().any(|n| *n == name)
                {
                    return false;
                }
            }
            if !resolved && spec.starts_with(['.', '/']) && !crate::loadcode::is_builtin(&spec) {
                return false;
            }
        }
    }
    for (i, &f) in files.iter().enumerate() {
        let path = g.path(f);
        let Some(c) = changes.iter().find(|c| c.path == path) else {
            continue;
        };
        if c.kind != ChangeKind::Modified {
            return false;
        }
        let Some(old) = base.and_then(|b| b.show(path)) else {
            return false;
        };
        let Some(head) = &shapes[i] else {
            return false;
        };
        let old_shape = shape(path, &old);
        if !linkage_same(&old_shape, head) {
            return false;
        }
    }
    true
}

fn load_changed(
    engine: &Engine<'_, View<'_>>,
    root: &Path,
    files: &[NodeId],
    cs: &ChangeSet,
    changes: &[Change],
    direct: &Direct,
    base: Option<&GitBase>,
) -> Option<(NodeId, String)> {
    let view = engine.graph();
    let g = view.base();
    for &f in files {
        let path = g.path(f);
        if let Some(c) = changes.iter().find(|c| c.path == path) {
            if c.kind != ChangeKind::Modified {
                return Some((f, "it was added".to_owned()));
            }
            let same = is_js(path)
                && base.and_then(|b| b.show(path)).is_some_and(|old| {
                    let Ok(new) = std::fs::read_to_string(root.join(path)) else {
                        return false;
                    };
                    if crate::loadcode::same_load(path, &old, &new) {
                        return true;
                    }
                    let (b, h) = (shape(path, &old), shape(path, &new));
                    b.understood
                        && h.understood
                        && b.side_effect_free
                        && h.side_effect_free
                        && b.executes == h.executes
                        && linkage_same(&b, &h)
                        && closure_links(engine, root, files, changes, base)
                });
            if !same {
                return Some((
                    f,
                    "its code outside function bodies changed, or its base revision is not at hand"
                        .to_owned(),
                ));
            }
        }
        if direct.nodes.contains(&f) {
            return Some((
                f,
                "it resolves differently, or a field-level rule seeds it".to_owned(),
            ));
        }
        let own = g.package(f);
        for e in view.out_edges(f) {
            let Some(to) = e.to.filter(|t| g.is_external(*t)) else {
                continue;
            };
            let p = g.package(to);
            if cs.packages.contains(&p)
                || cs
                    .scoped
                    .iter()
                    .any(|s| s.package == p && s.importers.contains(&own))
            {
                return Some((
                    f,
                    format!(
                        "the package {} that it loads changed",
                        g.package_info(p).name
                    ),
                ));
            }
        }
    }
    None
}

fn cwd_reads(
    view: &View<'_>,
    c: NodeId,
    bodies: &[(u32, u32)],
    tests: &[NodeId],
    cwds: &HashMap<u32, Vec<&str>>,
) -> Option<Vec<String>> {
    let records: Vec<_> = view
        .uncertainties(c)
        .filter(|u| u.kind == UncertaintyKind::CwdDependent)
        .filter(|u| {
            !u.span
                .is_some_and(|s| bodies.iter().any(|&(a, z)| a <= s.start && s.end <= z))
        })
        .collect();
    if records.is_empty() {
        return Some(Vec::new());
    }
    let mut dirs: Vec<&str> = Vec::new();
    for t in tests {
        let own = cwds.get(&t.0).filter(|v| !v.is_empty())?;
        for d in own {
            if !dirs.contains(d) {
                dirs.push(d);
            }
        }
    }
    let mut out = Vec::new();
    for u in records {
        if u.detail.contains("initial value is used") || u.detail.contains("assumed to be `path.") {
            return None;
        }
        let mut found = false;
        for e in view.out_edges(c) {
            let same = match (u.span, e.span) {
                (Some(a), Some(b)) => a.start < b.end && b.start < a.end,
                _ => u.line != 0 && e.line == u.line,
            };
            if !same {
                continue;
            }
            if !matches!(
                e.kind(),
                RefKind::FsRead | RefKind::FsReadDir | RefKind::Asset
            ) {
                return None;
            }
            let spec = e.specifier?;
            let spec = spec
                .strip_prefix("./")
                .unwrap_or(spec)
                .trim_end_matches('/');
            let plain = !spec.is_empty()
                && !spec.starts_with('/')
                && !spec.contains(['*', '<', '|', ' ', '\\'])
                && spec
                    .split('/')
                    .all(|s| !s.is_empty() && s != "." && s != "..");
            if !plain {
                return None;
            }
            found = true;
            for d in &dirs {
                out.push(if d.is_empty() {
                    spec.to_owned()
                } else {
                    format!("{d}/{spec}")
                });
            }
        }
        if !found {
            return None;
        }
    }
    Some(out)
}

#[derive(Clone, Debug)]
pub(crate) struct Hit {
    witness: Vec<NodeId>,
    verdict: Verdict,
    cause: Option<Cause>,
    uncertain: Option<UncertainSite>,
}

#[derive(Debug, Default)]
pub(crate) struct Loaded {
    /// The tests, each with the chain that selects it.
    pub tests: BTreeMap<NodeId, Hit>,
    /// Readable notes for `--stats`, `--explain` and JSON.
    pub notes: Vec<String>,
}

pub(crate) struct Pending {
    #[allow(clippy::type_complexity)]
    configs: Vec<(NodeId, Vec<NodeId>, Vec<Load>, Vec<(u32, u32)>)>,
    /// The entries of the evaluation: the configs and the loads that count.
    /// They are evaluated without type-only edges, like the tests they
    /// stand for.
    pub set: NodeSet,
    evaluated: Vec<EntryResult>,
    /// What the layers that select entries after the engine add for them. The
    /// options of the evaluation take a read with a computed path as
    /// bounded by the names of the code loaded with it (`crate::names`) and
    /// a load with an unknown target as bounded by the declared packages
    /// (`crate::loads`), so both layers have to run for these entries
    /// too. One report each: a layer gives one result per entry and skips an
    /// entry that is in its report already.
    pub named: AffectedReport,
    /// See [`Pending::named`].
    pub bounded: AffectedReport,
    process: Option<Vec<NodeSet>>,
}

fn left_out(loads: &[Load]) -> Vec<NodeId> {
    loads
        .iter()
        .filter(|l| l.removed.is_some())
        .map(|l| l.target)
        .collect()
}

fn process_files(view: &View<'_>, c: NodeId, left_out: &[NodeId]) -> NodeSet {
    let mut seen = NodeSet::new(view.node_count());
    seen.insert(c);
    let mut stack = vec![c];
    while let Some(n) = stack.pop() {
        for e in view.out_edges(n) {
            let Some(to) = e.to else { continue };
            if n == c && left_out.contains(&to) {
                continue;
            }
            if seen.insert(to) {
                stack.push(to);
            }
        }
    }
    seen
}

struct Load {
    target: NodeId,
    removed: Option<(&'static str, Vec<NodeId>)>,
    forced: Option<(NodeId, String)>,
}

pub(crate) fn prepare(
    engine: &Engine<'_, View<'_>>,
    root: &Path,
    cs: &ChangeSet,
    opts: &AffectedOptions,
    git: Option<&GitBase>,
    entries: &NodeSet,
    strict: bool,
) -> Option<Pending> {
    let changes: &[Change] = &cs.files;
    let mode = loads_mode(strict);
    if mode == Loads::Off {
        return None;
    }
    let view = engine.graph();
    let g = view.base();
    #[allow(clippy::type_complexity)]
    let mut configs: Vec<(NodeId, Vec<NodeId>, Vec<Load>, Vec<(u32, u32)>)> = Vec::new();
    let mut set = NodeSet::new(g.node_count());
    let mut direct: Option<Direct> = None;
    for i in 0..g.node_count() {
        let c = NodeId(i);
        let path = g.path(c);
        if g.is_external(c) || !CONFIG_NAMES.contains(&file_name(path)) {
            continue;
        }
        let tests: Vec<NodeId> = next_jest_tests(engine, path)
            .into_iter()
            .filter(|t| entries.contains(*t))
            .collect();
        if tests.is_empty() {
            continue;
        }
        let blanked = (mode == Loads::Proven)
            .then(|| std::fs::read_to_string(root.join(path)).ok())
            .flatten()
            .and_then(|text| {
                let sites = crate::jsblank::Sites {
                    props: ROUTE_FUNCTIONS,
                    what: crate::jsblank::What::FunctionBodies,
                    wrapper: None,
                };
                crate::jsblank::blanked(path, &text, sites).ok()
            });
        let unused = blanked
            .as_ref()
            .and_then(|b| unused_imports(path, &b.code))
            .unwrap_or_default();
        let in_body = |span: Option<turborepo_trace_graph::Span>| {
            span.zip(blanked.as_ref())
                .is_some_and(|(s, b)| b.spans.iter().any(|&(a, z)| a <= s.start && s.end <= z))
        };
        let mut loads: Vec<Load> = Vec::new();
        let mut closures: HashMap<NodeId, Result<Vec<NodeId>, String>> = HashMap::new();
        for e in view.out_edges(c) {
            let Some(to) = e.to else { continue };
            if !LOAD_KINDS.contains(&e.kind())
                || e.flags().contains(RefFlags::TYPE_ONLY)
                || g.is_external(to)
                || to == c
            {
                continue;
            }
            let (removed, forced) = if in_body(e.span) {
                (
                    Some((
                        "it is loaded inside a route function, which next/jest never calls",
                        vec![to],
                    )),
                    None,
                )
            } else if matches!(e.kind(), RefKind::Import | RefKind::Require)
                && e.specifier.is_some_and(|s| unused.contains(s))
            {
                match closures
                    .entry(to)
                    .or_insert_with(|| inert_closure(engine, root, to))
                {
                    Ok(files) => {
                        let direct = direct.get_or_insert_with(|| Direct::new(engine, cs, changes));
                        match load_changed(engine, root, files, cs, changes, direct, git) {
                            Some(hit) => (None, Some(hit)),
                            None => (
                                Some((
                                    "only route functions use it, which next/jest never calls, \
                                     and loading it does the same as before",
                                    files.clone(),
                                )),
                                None,
                            ),
                        }
                    }
                    Err(_) => (None, None),
                }
            } else {
                (None, None)
            };
            match loads.iter_mut().find(|l| l.target == to) {
                Some(l) => {
                    if removed.is_none() {
                        l.removed = None;
                        if l.forced.is_none() {
                            l.forced = forced;
                        }
                    }
                }
                None => loads.push(Load {
                    target: to,
                    removed,
                    forced,
                }),
            }
        }
        set.insert(c);
        for l in loads.iter().filter(|l| l.removed.is_none()) {
            set.insert(l.target);
        }
        let bodies = blanked.map(|b| b.spans).unwrap_or_default();
        configs.push((c, tests, loads, bodies));
    }
    if configs.is_empty() {
        return None;
    }
    let outcome = crate::barrel::evaluate(engine, root, cs, &set, opts, git, Some(&set), None);
    let mut named = outcome.report;
    let mut evaluated: Vec<EntryResult> = std::mem::take(&mut named.entries);
    let bounded = AffectedReport {
        policy: named.policy,
        entry_count: named.entry_count,
        entries: Vec::new(),
        seed_count: 0,
        reached_count: 0,
        unmatched: Vec::new(),
    };
    for (_, _, loads, _) in &configs {
        for l in loads.iter().filter(|l| l.removed.is_none()) {
            if let Some((f, _)) = &l.forced
                && !evaluated
                    .iter()
                    .any(|e| e.entry == l.target && e.cause.is_some())
            {
                evaluated.retain(|e| e.entry != l.target);
                evaluated.push(EntryResult {
                    entry: l.target,
                    verdict: Verdict::Affected,
                    witness: if *f == l.target {
                        vec![l.target]
                    } else {
                        vec![*f, l.target]
                    },
                    cause: Some(Cause::Modified {
                        path: g.path(*f).to_owned(),
                    }),
                    uncertain: None,
                });
                continue;
            }
            let path = g.path(l.target);
            if cs.files.iter().any(|c| c.path == path)
                && !outcome.erased.iter().any(|e| e == path)
                && !evaluated
                    .iter()
                    .any(|e| e.entry == l.target && e.cause.is_some())
            {
                evaluated.retain(|e| e.entry != l.target);
                evaluated.push(EntryResult {
                    entry: l.target,
                    verdict: Verdict::Affected,
                    witness: vec![l.target],
                    cause: Some(Cause::Modified {
                        path: path.to_owned(),
                    }),
                    uncertain: None,
                });
            }
        }
    }
    Some(Pending {
        configs,
        set,
        evaluated,
        named,
        bounded,
        process: None,
    })
}

impl Pending {
    pub(crate) fn holds(&mut self, engine: &Engine<'_, View<'_>>, sites: &[NodeId]) -> bool {
        if sites.is_empty() {
            return false;
        }
        let view = engine.graph();
        let configs = &self.configs;
        let process = self.process.get_or_insert_with(|| {
            configs
                .iter()
                .map(|(c, _, loads, _)| process_files(view, *c, &left_out(loads)))
                .collect()
        });
        process.iter().any(|p| sites.iter().any(|s| p.contains(*s)))
    }

    pub(crate) fn finish(
        self,
        engine: &Engine<'_, View<'_>>,
        cs: &ChangeSet,
        names_opts: &AffectedOptions,
        loads_opts: &AffectedOptions,
    ) -> Loaded {
        let mut out = Loaded::default();
        let changes: &[Change] = &cs.files;
        let view = engine.graph();
        let g = view.base();
        let configs = &self.configs;
        let results: HashMap<NodeId, &EntryResult> = self
            .evaluated
            .iter()
            .filter(|e| e.verdict != Verdict::Unaffected)
            .map(|e| (e.entry, e))
            .collect();
        fn of(report: &AffectedReport, n: NodeId) -> Vec<&EntryResult> {
            report
                .entries
                .iter()
                .filter(|e| e.entry == n && e.verdict != Verdict::Unaffected)
                .collect()
        }
        let named_sites = if self.named.entries.is_empty() {
            Vec::new()
        } else {
            engine.named_sites(names_opts)
        };
        let declared_sites = if self.bounded.entries.is_empty() {
            Vec::new()
        } else {
            engine.declared_sites(loads_opts)
        };
        let cwds: HashMap<u32, Vec<&str>> = if configs.iter().any(|(c, _, _, _)| {
            view.uncertainties(*c)
                .any(|u| u.kind == UncertaintyKind::CwdDependent)
        }) {
            g.tests_with_cwds()
        } else {
            HashMap::new()
        };
        for (i, (c, tests, loads, bodies)) in configs.iter().enumerate() {
            let path = g.path(*c);
            let cwd_paths = cwd_reads(view, *c, bodies, tests, &cwds);
            let cwd_hit = cwd_paths.as_ref().and_then(|paths| {
                let p = paths.iter().find(|p| {
                    changes.iter().any(|c| {
                        c.path
                            .strip_prefix(p.as_str())
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                    })
                })?;
                Some(EntryResult {
                    entry: *c,
                    verdict: Verdict::Affected,
                    witness: vec![*c],
                    cause: Some(Cause::Modified { path: p.clone() }),
                    uncertain: None,
                })
            });
            let own = results.get(c).filter(|r| {
                r.witness.as_slice() == [*c]
                    && match &r.cause {
                        Some(Cause::Modified { path: p } | Cause::Deleted { path: p }) => p != path,
                        Some(_) => true,
                        None => r.uncertain.as_ref().is_some_and(|u| {
                            u.node == *c
                                && !(cwd_paths.is_some()
                                    && u.reasons
                                        .iter()
                                        .all(|(k, _, _)| *k == UncertaintyKind::CwdDependent))
                        }),
                    }
            });
            let own = own.copied().or(cwd_hit.as_ref());
            let mut found: Vec<&EntryResult> = Vec::new();
            found.extend(own);
            let (by_name, by_load) = (of(&self.named, *c), of(&self.bounded, *c));
            let runs = |sites: &[NodeId]| {
                self.process
                    .as_ref()
                    .is_some_and(|p| sites.iter().any(|s| p[i].contains(*s)))
            };
            if !by_name.is_empty() && runs(&named_sites) {
                found.extend(by_name);
            }
            if !by_load.is_empty() && runs(&declared_sites) {
                found.extend(by_load);
            }
            for l in loads.iter().filter(|l| l.removed.is_none()) {
                found.extend(results.get(&l.target).copied());
                found.extend(of(&self.named, l.target));
                found.extend(of(&self.bounded, l.target));
            }
            let hit = found
                .into_iter()
                .min_by_key(|r| (r.cause.is_none(), r.witness.len()));
            if let Some(r) = hit {
                let mut witness = r.witness.clone();
                if witness.last() != Some(c) {
                    witness.push(*c);
                }
                let through = r.witness.last().map_or(path, |n| g.path(*n));
                out.notes.push(format!(
                    "next config {path}: {} that it loads is affected: an input change for {} \
                     jest test(s) of its next/jest project",
                    if through == path { "a path" } else { through },
                    tests.len()
                ));
                for t in tests {
                    out.tests.entry(*t).or_insert_with(|| Hit {
                        witness: witness.clone(),
                        verdict: r.verdict,
                        cause: r.cause.clone(),
                        uncertain: r.uncertain.clone(),
                    });
                }
                continue;
            }
            for l in loads {
                if let Some((why, files)) = &l.removed
                    && let Some(changed) = files
                        .iter()
                        .map(|f| g.path(*f))
                        .find(|p| changes.iter().any(|c| c.path == *p))
                {
                    out.notes.push(format!(
                        "next config {path}: {changed} changed, which the config loads through \
                         {}: not an input change for {} jest test(s): {why} (assumed: no package \
                         the config is wrapped in calls a route function while it loads; --strict \
                         counts it)",
                        g.path(l.target),
                        tests.len()
                    ));
                }
            }
        }
        out
    }
}

impl Loaded {
    pub(crate) fn apply(&self, g: &Graph, entries: &NodeSet, report: &mut AffectedReport) {
        if self.tests.is_empty() {
            return;
        }
        let mut at: HashMap<NodeId, usize> = HashMap::new();
        for (i, e) in report.entries.iter().enumerate() {
            at.insert(e.entry, i);
        }
        let mut added = false;
        for (&test, hit) in &self.tests {
            if !entries.contains(test) {
                continue;
            }
            let mut witness = hit.witness.clone();
            witness.push(test);
            let result = EntryResult {
                entry: test,
                verdict: hit.verdict,
                witness,
                cause: hit.cause.clone(),
                uncertain: hit.uncertain.clone(),
            };
            match at.get(&test) {
                Some(&i) if report.entries[i].cause.is_none() && result.cause.is_some() => {
                    report.entries[i] = result;
                }
                Some(_) => {}
                None => {
                    at.insert(test, report.entries.len());
                    report.entries.push(result);
                    added = true;
                }
            }
        }
        if added {
            report
                .entries
                .sort_by(|a, b| g.path(a.entry).cmp(g.path(b.entry)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "apps/site/next.config.mjs";

    fn config(rewrites: &str, rest: &str) -> String {
        format!(
            "import {{ withPlugin }} from 'plugin';\n\nconst nextConfig = {{\n  \
             transpilePackages: ['@acme/ui'],\n  async rewrites() {{\n    return {{\n      \
             beforeFiles: [\n{rewrites}      ],\n    }};\n  }},\n{rest}}};\n\nexport default \
             withPlugin(nextConfig);\n"
        )
    }

    const ENTRY_A: &str =
        "        { source: '/a/:path*', destination: 'https://a.example/:path*' },\n";
    const ENTRY_B: &str = "        {\n          source: '/:team/:project/c/:id',\n          destination: 'https://b.example/:team/:project/:id',\n        },\n";

    #[test]
    fn an_entry_of_a_route_function_is_not_a_load_time_change() {
        let base = config(&format!("{ENTRY_A}{ENTRY_B}"), "");
        let head = config(ENTRY_A, "");
        assert_eq!(route_rules_only(P, &base, &head), Ok(vec!["rewrites"]));
        let shape = |body: &str| {
            format!(
                "module.exports = {{\n  redirects: async function () {{ return [{body}]; }},\n  \
                 headers: async () => [{body}],\n  rewrites: () => {{ return [{body}]; }},\n}};\n"
            )
        };
        assert_eq!(
            route_rules_only(
                "next.config.js",
                &shape("{ source: '/a' }"),
                &shape("{ source: '/b' }, call()")
            ),
            Ok(vec!["headers", "redirects", "rewrites"])
        );
        let head = config(ENTRY_A, "  // served by the proxy now\n");
        assert_eq!(route_rules_only(P, &base, &head), Ok(vec!["rewrites"]));
    }

    #[test]
    fn everything_else_is_a_change() {
        let base = config(ENTRY_A, "");
        let err = |head: &str| route_rules_only(P, &base, head).unwrap_err();
        let head = base.replace("['@acme/ui']", "['@acme/ui', '@acme/icons']");
        assert!(
            err(&head).contains("runtime code differs"),
            "{}",
            err(&head)
        );
        let head = config(ENTRY_A, "  basePath: '/docs',\n");
        assert!(
            err(&head).contains("runtime code differs"),
            "{}",
            err(&head)
        );
        let head = base.replace("const nextConfig", "check();\nconst nextConfig");
        assert!(
            err(&head).contains("runtime code differs"),
            "{}",
            err(&head)
        );
        let head = base.replace("async rewrites()", "async rewrites(extra = load())");
        assert!(
            err(&head).contains("runtime code differs"),
            "{}",
            err(&head)
        );
        let head = base.replace("async rewrites()", "async redirects()");
        assert!(
            err(&head).contains("runtime code differs"),
            "{}",
            err(&head)
        );
        let head = config("        { source: '/a' destination: '/b' },\n", "");
        assert!(err(&head).contains("head: parse errors"), "{}", err(&head));
        let getter =
            |v: &str| format!("module.exports = {{ get rewrites() {{ return {v}; }} }};\n");
        assert!(route_rules_only("next.config.js", &getter("[1]"), &getter("[2]")).is_err());
        let named = |v: &str| {
            format!(
                "async function rules() {{ return {v}; }}\nmodule.exports = {{ rewrites: rules \
                 }};\n"
            )
        };
        assert!(route_rules_only("next.config.js", &named("[1]"), &named("[2]")).is_err());
    }

    #[test]
    fn a_module_that_may_call_a_route_function_itself() {
        let with = |tail: &str, v: &str| {
            format!(
                "const nextConfig = {{\n  async rewrites() {{ return {v}; \
                 }},\n}};\n{tail}\nexport default nextConfig;\n"
            )
        };
        for tail in [
            "await nextConfig.rewrites();",
            "const rules = await nextConfig['rewrites']();",
            "const { rewrites } = nextConfig;\nawait rewrites();",
            "const { rewrites: r } = nextConfig;\nawait r();",
            "const key = 're' + 'writes';\nawait nextConfig[key]();",
            "await nextConfig[`rewrites`]();",
            "const invoke = (obj, name) => obj[name]();\ninvoke(nextConfig, 'x');",
            "Reflect.get(nextConfig, 'x');",
        ] {
            let e = route_rules_only(P, &with(tail, "[1]"), &with(tail, "[2]")).unwrap_err();
            assert!(
                e.contains("`rewrites` is used outside its definition"),
                "{tail}: {e}"
            );
        }
        let tail = "const redirects = [];\nconsole.log(redirects.length);";
        assert_eq!(
            route_rules_only(P, &with(tail, "[1]"), &with(tail, "[2]")),
            Ok(vec!["rewrites"])
        );
    }

    #[test]
    fn require_destructuring_defaults_stay_in_the_load() {
        let unused = |code: &str| unused_imports("next.config.js", code).unwrap();
        assert!(unused("const { a, b } = require('./cfg.js');\n").contains("./cfg.js"));
        for code in [
            "const { a = 1 } = require('./cfg.js');\n",
            "const { a: { b } } = require('./cfg.js');\n",
            "const { a: { b = fallback() } } = require('./cfg.js');\n",
            "const [{ a } = []] = require('./cfg.js');\n",
            "const { [key]: a } = require('./cfg.js');\n",
            "const { a, ...rest } = require('./cfg.js');\n",
        ] {
            let u = unused(code);
            assert!(!u.contains("./cfg.js"), "{code}: {u:?}");
        }
    }

    #[test]
    fn a_renamed_export_is_not_the_same_link() {
        let shape = |text| shape("helper.mjs", text);
        let base = shape(
            "export function routes() { return 1; }\nexport function extra() { return 2; }\n",
        );
        let head = shape(
            "export function routes() { return 1; }\nexport function other() { return 2; }\n",
        );
        assert!(!linkage_same(&base, &head));
        assert!(linkage_same(&base, &base));
        let open = shape("module.exports = { routes() { return 1; } };\n");
        assert!(!linkage_same(&open, &open));
    }
}
