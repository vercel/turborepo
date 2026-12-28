use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};

use turborepo_scm::GitBase;
use turborepo_trace_core::{DirCache, Fsx};
use turborepo_trace_frameworks::inputs::{Alias, FrameworkInputs, ResolutionOverrides};
use turborepo_trace_graph::{Cause, Change, ChangeKind, Engine, GraphView, NodeId, NodeSet};
use turborepo_trace_lang_js::extract::config::ConfigVal;
use turborepo_trace_store::Graph;

type View<'g> = turborepo_trace_graph::Patched<'g, Graph>;

const ALIAS_PROPERTIES: &[&str] = &["alias"];

const PURE_BUILTINS: &[&str] = &["node:url", "url", "node:path", "path"];

const INLINING_KEYS: &[&str] = &["inline", "noExternal", "optimizer"];

#[derive(Debug, Default)]
pub(crate) struct Effects {
    /// File changes that are applied through `seeds` instead.
    pub drop: BTreeSet<String>,
    /// The nodes to seed, each with its cause.
    pub seeds: Vec<(NodeId, Cause)>,
    /// Readable notes for `--stats`.
    pub notes: Vec<String>,
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn comparable(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(o) => {
            o.remove("aliases");
            o.remove("line");
            for x in o.values_mut() {
                comparable(x);
            }
        }
        serde_json::Value::Array(xs) => xs.iter_mut().for_each(comparable),
        _ => {}
    }
}

fn has_key(v: &ConfigVal, keys: &[&str], depth: u32) -> bool {
    if depth > 16 {
        return true;
    }
    match v {
        ConfigVal::Obj(o) => o
            .entries
            .iter()
            .any(|(k, x)| keys.contains(&k.as_str()) || has_key(x, keys, depth + 1)),
        ConfigVal::Arr(xs) | ConfigVal::Alts(xs) => xs.iter().any(|x| has_key(x, keys, depth + 1)),
        _ => false,
    }
}

fn alias_tables<'a>(
    old: &'a FrameworkInputs,
    new: &'a FrameworkInputs,
) -> Result<Vec<(&'a ResolutionOverrides, &'a ResolutionOverrides)>, String> {
    if old.projects.len() != new.projects.len() {
        return Err("the projects differ".to_owned());
    }
    let unread = |i: &FrameworkInputs| {
        i.uncertainties
            .iter()
            .chain(i.projects.iter().flat_map(|p| &p.uncertainties))
            .any(|u| u.field.as_deref().is_some_and(|f| f.contains("alias")))
    };
    if unread(old) || unread(new) {
        return Err("an alias the adapter could not read".to_owned());
    }
    let value = |i: &FrameworkInputs| {
        let mut v = serde_json::to_value(i).map_err(|e| e.to_string())?;
        comparable(&mut v);
        Ok::<_, String>(v)
    };
    if value(old)? != value(new)? {
        return Err("the runner's inputs differ outside the aliases".to_owned());
    }
    let pairs: Vec<_> = old
        .projects
        .iter()
        .zip(&new.projects)
        .filter(|(o, n)| o.resolution.aliases != n.resolution.aliases)
        .map(|(o, n)| (&o.resolution, &n.resolution))
        .collect();
    if pairs.is_empty() {
        return Err("the adapter reads the same aliases at both revisions".to_owned());
    }
    Ok(pairs)
}

struct Changed<'a> {
    tables: Vec<(&'a ResolutionOverrides, &'a ResolutionOverrides)>,
    entries: Vec<ResolutionOverrides>,
}

impl<'a> Changed<'a> {
    fn new(tables: Vec<(&'a ResolutionOverrides, &'a ResolutionOverrides)>) -> Self {
        let mut entries: Vec<ResolutionOverrides> = Vec::new();
        let mut one_sided = |a: &[Alias], b: &[Alias]| {
            for x in a.iter().filter(|x| !b.contains(x)) {
                entries.push(ResolutionOverrides {
                    aliases: vec![x.clone()],
                    ..ResolutionOverrides::default()
                });
            }
        };
        for (o, n) in &tables {
            one_sided(&o.aliases, &n.aliases);
            one_sided(&n.aliases, &o.aliases);
        }
        Changed { tables, entries }
    }

    fn affects(&self, request: &str) -> bool {
        self.entries.iter().any(|e| e.apply(request).is_some())
            || self.tables.iter().any(|(o, n)| {
                o.apply(request).map(|h| h.requests) != n.apply(request).map(|h| h.requests)
            })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Request<'a> {
    Exact(&'a str),
    Ambiguous,
    None,
}

fn is_alias_label(label: &str) -> bool {
    matches!(
        label,
        "jest:moduleNameMapper"
            | "vitest:resolve.alias"
            | "vitest:test.alias"
            | "jest:resolve.alias"
    )
}

fn request_of(spec: &str) -> Request<'_> {
    if spec.is_empty() {
        return Request::None;
    }
    match spec.split_once(' ') {
        Some((label, rest))
            if label.contains(':')
                && label.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.')
                }) =>
        {
            if is_alias_label(label) {
                match rest.split_once(" -> ") {
                    Some((req, rewritten)) if !rewritten.contains(" -> ") => {
                        if req.is_empty() {
                            Request::None
                        } else {
                            Request::Exact(req)
                        }
                    }
                    _ => Request::Ambiguous,
                }
            } else if rest.is_empty() {
                Request::None
            } else {
                Request::Exact(rest)
            }
        }
        _ => Request::Exact(spec),
    }
}

fn edge_request<'a>(e: &turborepo_trace_graph::Edge<'a>) -> Request<'a> {
    if let Some(req) = e.request {
        return if req.is_empty() {
            Request::None
        } else {
            Request::Exact(req)
        };
    }
    if e.span.is_some() {
        return match e.specifier {
            Some(spec) if !spec.is_empty() => Request::Exact(spec),
            _ => Request::None,
        };
    }
    e.specifier.map_or(Request::None, request_of)
}

fn reaching(
    engine: &Engine<'_, View<'_>>,
    tests: &[NodeId],
    changed: &Changed<'_>,
) -> (Vec<NodeId>, usize) {
    let view = engine.graph();
    let g = view.base();
    let n = g.node_count();
    let fwd = engine.forward();
    let mut seen = NodeSet::new(n);
    let mut todo: Vec<NodeId> = Vec::new();
    for &t in tests {
        if seen.insert(t) {
            todo.push(t);
        }
    }
    let mut memo: HashMap<&str, bool> = HashMap::new();
    let mut affected: Vec<NodeId> = Vec::new();
    while let Some(v) = todo.pop() {
        if !turborepo_trace_store::tasks::is_pseudo_lang(g.lang(v)) && !g.is_external(v) {
            let hit = view.out_edges(v).any(|e| match edge_request(&e) {
                Request::Exact(request) => *memo
                    .entry(request)
                    .or_insert_with(|| changed.affects(request)),
                Request::Ambiguous => true,
                Request::None => false,
            }) || g.extracted_requests(v).any(|request| {
                !request.is_empty()
                    && *memo
                        .entry(request)
                        .or_insert_with(|| changed.affects(request))
            });
            if hit {
                affected.push(v);
            }
        }
        for &s in fwd.neighbors(v).0 {
            let s = NodeId(s);
            if seen.insert(s) {
                todo.push(s);
            }
        }
    }
    let rev = engine.reverse();
    let mut reach = NodeSet::new(n);
    let mut todo = Vec::new();
    for &f in &affected {
        if reach.insert(f) {
            todo.push(f);
        }
    }
    while let Some(v) = todo.pop() {
        for &p in rev.neighbors(v).0 {
            let p = NodeId(p);
            if reach.insert(p) {
                todo.push(p);
            }
        }
    }
    let mut out: Vec<NodeId> = tests
        .iter()
        .copied()
        .filter(|t| reach.contains(*t))
        .collect();
    out.sort_unstable();
    (out, affected.len())
}

fn alias_edit(
    root: &Path,
    path: &str,
    old: &str,
    new: &str,
) -> Result<(FrameworkInputs, FrameworkInputs), String> {
    let Some(fw) = turborepo_trace_frameworks::framework("vitest") else {
        return Err("no vitest adapter".to_owned());
    };
    crate::erase::canonical(path, new).map_err(|e| format!("head: {e}"))?;
    let head = crate::jsblank::without_imports(path, new, &|module, text| {
        PURE_BUILTINS.contains(&module) && !old.contains(text)
    })?;
    let sites = crate::jsblank::Sites {
        props: ALIAS_PROPERTIES,
        what: crate::jsblank::What::Values,
        wrapper: Some("resolve"),
    };
    let (b, h) = crate::jsblank::equal_outside(path, old, &head, sites)?;
    let only = |x: &[String], y: &[String]| {
        let mut y: Vec<&String> = y.iter().collect();
        x.iter()
            .filter(|s| match y.iter().position(|t| t == s) {
                Some(i) => {
                    y.swap_remove(i);
                    false
                }
                None => true,
            })
            .count()
    };
    let (gone, come) = (only(&b.sites, &h.sites), only(&h.sites, &b.sites));
    if gone > 1 || come > 1 || gone + come == 0 {
        return Err("not exactly one alias value differs".to_owned());
    }
    let abs = root.join(path);
    let fs = Fsx::new(std::sync::Arc::new(DirCache::new()));
    let loaded = turborepo_trace_frameworks::jsconfig::load(&fs, &abs, Default::default());
    let inlines = INLINING_KEYS.iter().any(|k| new.contains(k))
        || loaded
            .value
            .as_ref()
            .is_none_or(|v| has_key(v, INLINING_KEYS, 0));
    if inlines {
        return Err("the config may run dependencies through vite".to_owned());
    }
    let head = fw.load(&abs, &fs);
    let others = head
        .config_file
        .iter()
        .chain(
            head.projects
                .iter()
                .flat_map(|p| p.config_file.iter().chain(p.global.config_files.iter())),
        )
        .filter(|f| **f != abs);
    for f in others {
        let inlines = std::fs::read_to_string(f)
            .is_ok_and(|text| INLINING_KEYS.iter().any(|k| text.contains(k)));
        if inlines {
            return Err("a config it loads may run dependencies through vite".to_owned());
        }
    }
    let base = turborepo_trace_core::fsx::with_contents(
        vec![(abs.clone(), old.as_bytes().to_vec())],
        || fw.load(&abs, &fs),
    );
    Ok((base, head))
}

pub(crate) fn effects(
    engine: &Engine<'_, View<'_>>,
    root: &Path,
    changes: &[Change],
    base: Option<&GitBase>,
    skip: &dyn Fn(&str) -> bool,
) -> Effects {
    let mut fx = Effects::default();
    let Some(base) = base.filter(|_| crate::configdiff::enabled()) else {
        return fx;
    };
    let Some(fw) = turborepo_trace_frameworks::framework("vitest") else {
        return fx;
    };
    let view = engine.graph();
    let g = view.base();
    let fs = Fsx::new(std::sync::Arc::new(DirCache::new()));
    for c in changes {
        let name = file_name(&c.path);
        if c.kind != ChangeKind::Modified
            || !fw.config_file_names().contains(&name)
            || name.ends_with(".json")
            || skip(&c.path)
        {
            continue;
        }
        let Some(node) = g.node_by_path(&c.path) else {
            continue;
        };
        let mut tests: Vec<NodeId> = Vec::new();
        let mut others: Vec<NodeId> = Vec::new();
        let mut prev = None;
        for &s in engine.reverse().neighbors(node).0 {
            if prev == Some(s) {
                continue;
            }
            prev = Some(s);
            let src = NodeId(s);
            let (mut config, mut other) = (false, false);
            for e in view.out_edges(src).filter(|e| e.to == Some(node)) {
                if e.specifier.is_some_and(|s| s.starts_with("vitest:config ")) {
                    config = true;
                } else {
                    other = true;
                }
            }
            if config && !other {
                tests.push(src);
            } else {
                others.push(src);
            }
        }
        if tests.is_empty() {
            continue;
        }
        tests.sort_unstable();
        let (Some(old), Ok(new)) = (
            base.show(&c.path),
            std::fs::read_to_string(root.join(&c.path)),
        ) else {
            continue;
        };
        if crate::erase::erased_equal(&c.path, &old, &new).is_ok() {
            continue;
        }
        let whole = |fx: &mut Effects, why: String| {
            fx.notes.push(format!(
                "runner config {}: a change for each of its {} test(s): {why}",
                c.path,
                tests.len()
            ));
        };
        let (old_inputs, new_inputs) = match alias_edit(root, &c.path, &old, &new) {
            Ok(x) => x,
            Err(why) => {
                whole(&mut fx, why);
                continue;
            }
        };
        let tables = match alias_tables(&old_inputs, &new_inputs) {
            Ok(t) => t,
            Err(why) => {
                whole(&mut fx, why);
                continue;
            }
        };
        let changed = Changed::new(tables);
        let abs = root.join(&c.path);
        let (governed, merged): (Vec<NodeId>, Vec<NodeId>) = tests.iter().partition(|t| {
            fw.config_for(&root.join(g.path(**t)), &fs)
                .is_some_and(|cf| cf == abs)
        });
        let (selected, files) = reaching(engine, &governed, &changed);
        let modified = || Cause::Modified {
            path: c.path.clone(),
        };
        for &n in others.iter().chain(&merged).chain(&selected) {
            fx.seeds.push((n, modified()));
        }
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
            "runner config {}: only alias entries changed ({} alias(es) of one revision only): {} \
             of its {} test(s) can load one of the {} file(s) with an affected request{}",
            c.path,
            changed.entries.len(),
            selected.len(),
            governed.len(),
            files,
            if merged.is_empty() {
                String::new()
            } else {
                format!(
                    "; {} test(s) of configs that merge it stay selected",
                    merged.len()
                )
            }
        ));
    }
    fx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests() {
        assert_eq!(request_of("server-only"), Request::Exact("server-only"));
        assert_eq!(request_of("./a b"), Request::Exact("./a b"));
        assert_eq!(request_of("foo -> bar"), Request::Exact("foo -> bar"));
        assert_eq!(
            request_of(" padded -> spec "),
            Request::Exact(" padded -> spec ")
        );
        assert_eq!(
            request_of("vitest:resolve.alias server-only -> packages/x/stub.ts"),
            Request::Exact("server-only")
        );
        assert_eq!(
            request_of("vitest:resolve.alias foo -> bar -> packages/x/stub.ts"),
            Request::Ambiguous
        );
        assert_eq!(
            request_of("vitest:mock @/lib/db"),
            Request::Exact("@/lib/db")
        );
        assert_eq!(
            request_of("vitest:mock foo -> bar"),
            Request::Exact("foo -> bar")
        );
        assert_eq!(
            request_of("vitest:config packages/x/vitest.config.ts"),
            Request::Exact("packages/x/vitest.config.ts")
        );

        let attr = turborepo_trace_graph::EdgeAttr::new(
            turborepo_trace_graph::RefKind::Require,
            turborepo_trace_graph::Phase::Runtime,
            turborepo_trace_graph::RefFlags::NONE,
        );
        let aliased = turborepo_trace_graph::Edge {
            to: None,
            attr,
            line: 0,
            span: None,
            specifier: Some("vitest:resolve.alias foo -> bar -> packages/x/stub.ts"),
            mark: turborepo_trace_graph::EdgeMark::None,
            request: Some("foo -> bar"),
        };
        assert_eq!(edge_request(&aliased), Request::Exact("foo -> bar"));
        let extracted = turborepo_trace_graph::Edge {
            to: None,
            attr,
            line: 1,
            span: Some(turborepo_trace_graph::Span { start: 0, end: 20 }),
            specifier: Some("virtual:ns -> target"),
            mark: turborepo_trace_graph::EdgeMark::None,
            request: None,
        };
        assert_eq!(
            edge_request(&extracted),
            Request::Exact("virtual:ns -> target")
        );
    }

    #[test]
    fn inlining_keys() {
        use turborepo_trace_lang_js::extract::config::ConfigObj;
        let obj = |entries: Vec<(&str, ConfigVal)>| {
            ConfigVal::Obj(ConfigObj {
                entries: entries
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect(),
                open: None,
            })
        };
        let plain = obj(vec![(
            "test",
            obj(vec![("globals", ConfigVal::Bool(true))]),
        )]);
        assert!(!has_key(&plain, INLINING_KEYS, 0));
        let inlined = obj(vec![(
            "test",
            obj(vec![(
                "server",
                obj(vec![(
                    "deps",
                    obj(vec![("inline", ConfigVal::Arr(vec![]))]),
                )]),
            )]),
        )]);
        assert!(has_key(&inlined, INLINING_KEYS, 0));
    }
}
