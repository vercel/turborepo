use std::{
    collections::{BTreeSet, HashMap},
    path::{Component, Path, PathBuf},
};

use serde_json::Value;
use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
use turborepo_scm::GitBase;
use turborepo_trace_graph::{
    Cause, Change, ChangeKind, Engine, GraphView, NodeId, NodeSet, RefKind,
};
use turborepo_trace_store::Graph;

type View<'g> = turborepo_trace_graph::Patched<'g, Graph>;

#[derive(Debug, Default)]
pub(crate) struct Effects {
    /// File changes that are applied through the seeds instead.
    pub drop: BTreeSet<String>,
    /// The nodes to seed, each with its cause.
    pub seeds: Vec<(NodeId, Cause)>,
    /// The nodes to seed for entries that are not transpile-only.
    pub type_seeds: Vec<(NodeId, Cause)>,
    /// Readable notes for `--stats` and `--explain`.
    pub notes: Vec<String>,
}

pub(crate) fn enabled() -> bool {
    crate::configdiff::enabled()
        && turborepo_trace_core::debug::var_os("TSCONFIG_FIELDS").is_none_or(|v| v != "0")
}

fn is_tsconfig(file: &str) -> bool {
    (file.starts_with("tsconfig.") || file.starts_with("jsconfig.")) && file.ends_with(".json")
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn dir_of(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

fn join(dir: &str, rel: &str) -> Option<String> {
    if rel.starts_with('/') || rel.contains('\\') || rel.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

fn nested(a: &str, b: &str) -> bool {
    let within = |x: &str, y: &str| {
        y.is_empty() || x == y || x.strip_prefix(y).is_some_and(|rest| rest.starts_with('/'))
    };
    within(a, b) || within(b, a)
}

fn reference_paths(doc: &Value) -> Option<Vec<String>> {
    let Some(v) = doc.get("references") else {
        return Some(Vec::new());
    };
    let mut out = Vec::new();
    for r in v.as_array()? {
        let o = r.as_object()?;
        out.push(o.get("path")?.as_str()?.to_owned());
        if o.iter().any(|(k, v)| {
            k != "path" && !(matches!(k.as_str(), "prepend" | "circular") && v.is_boolean())
        }) {
            return None;
        }
    }
    Some(out)
}

type Projects = turborepo_trace_lang_js::resolve::governance::Projects;

fn projects(root: &Path, changes: &[Change], base: &GitBase) -> Projects {
    use turborepo_trace_lang_js::resolve::governance::Overlay;
    let overlay = base.reader().map(|read| {
        let root_buf = root.to_path_buf();
        Overlay::new(
            changes
                .iter()
                .map(|c| (root.join(&c.path), c.kind != ChangeKind::Added)),
            Box::new(move |p: &Path| read(&p.strip_prefix(&root_buf).ok()?.to_string_lossy())),
        )
        .with_links(base.links_at_base().iter().map(|l| root.join(l)))
    });
    Projects::new(overlay)
}

fn reference_is_inert(
    root: &Path,
    base: &GitBase,
    projects: &Projects,
    at_base: bool,
    target: &str,
    owner: &str,
    changed: &dyn Fn(&str) -> bool,
) -> Result<(), String> {
    let name = if target.is_empty() { "." } else { target };
    let Some(p) = projects.load(at_base, &root.join(target)) else {
        return Err("there is no single base revision to load the project at".to_owned());
    };
    if let Some(e) = &p.error {
        let e = e.replace(&format!("{}/", root.display()), "");
        return Err(format!("the referenced project {name} does not load: {e}"));
    }
    let rel = |abs: &Path| -> Option<String> {
        let mut out = Vec::new();
        for c in abs.strip_prefix(root).ok()?.components() {
            match c {
                Component::Normal(s) => out.push(s.to_str()?.to_owned()),
                _ => return None,
            }
        }
        Some(out.join("/"))
    };
    let Some(dir) = rel(&p.dir) else {
        return Err(format!(
            "the referenced project {name} is outside the repository"
        ));
    };
    if nested(&dir, owner) {
        return Err(format!(
            "the referenced project {name} is in, above or below the config's directory"
        ));
    }
    let read: Vec<String> = p.read.iter().filter_map(|f| rel(f)).collect();
    if let Some(r) = read.iter().find(|r| changed(r)) {
        return Err(format!("{r} changes in the same diff"));
    }
    let apart = |at: &str| -> Result<(), String> {
        if nested(at, owner) {
            return Err(format!(
                "{name} includes files from {}, which holds or is held by the directory of the \
                 config",
                if at.is_empty() {
                    "the repository root"
                } else {
                    at
                }
            ));
        }
        Ok(())
    };
    let own = [p.dir.clone()];
    let patterns: Vec<&PathBuf> = match (&p.files, &p.include) {
        (None, None) => own.iter().collect(),
        (files, include) => files.iter().chain(include.iter()).flatten().collect(),
    };
    for pattern in patterns {
        let mut prefix = PathBuf::new();
        for c in pattern.components() {
            match c {
                Component::Normal(s) if s.to_string_lossy().contains(['*', '?', '{', '[', '$']) => {
                    break;
                }
                Component::ParentDir | Component::CurDir => {
                    return Err(format!(
                        "{name} includes {}, which may leave its directory",
                        rel(pattern).unwrap_or_else(|| pattern.display().to_string())
                    ));
                }
                c => prefix.push(c),
            }
        }
        let Some(at) = rel(&prefix) else {
            return Err(format!(
                "{name} includes files outside the repository ({})",
                pattern.display()
            ));
        };
        apart(&at)?;
    }
    let config = rel(&p.config);
    let mut definers: Vec<(String, Vec<String>)> = Vec::new();
    let mut own_defines = false;
    for at in &read {
        if file_name(at) == "package.json" {
            continue;
        }
        let text = at_base
            .then(|| base.show_config(at))
            .flatten()
            .or_else(|| std::fs::read_to_string(root.join(at)).ok())
            .ok_or_else(|| format!("{at} cannot be read"))?;
        if turborepo_trace_lang_js::resolve::governance::extends_uninstalled(&root.join(at), &text)
        {
            return Err(format!(
                "{at}: `extends` names a package that is not installed here"
            ));
        }
        let doc = turborepo_trace_core::jsonc::parse(&text)
            .filter(Value::is_object)
            .ok_or_else(|| format!("{at} does not parse"))?;
        let mut written: Vec<String> = Vec::new();
        let mut defined = false;
        for key in ["files", "include"] {
            match doc.get(key) {
                None => {}
                Some(Value::Array(xs)) => {
                    defined = true;
                    for x in xs {
                        written.push(
                            x.as_str()
                                .ok_or_else(|| format!("{at}: `{key}` is not a list of strings"))?
                                .to_owned(),
                        );
                    }
                }
                Some(_) => return Err(format!("{at}: `{key}` is not a list")),
            }
        }
        if defined {
            let own = config.as_deref() == Some(at.as_str());
            if own {
                definers.clear();
            }
            if own || !own_defines {
                definers.push((at.clone(), written));
            }
            own_defines |= own;
        }
    }
    for (at, patterns) in &definers {
        for pattern in patterns {
            let (from, pattern) = match pattern.strip_prefix("${configDir}") {
                Some(rest) => (dir.as_str(), rest.trim_start_matches('/')),
                None => (dir_of(at), pattern.as_str()),
            };
            apart(from)?;
            if pattern.starts_with('/')
                || pattern.contains("${")
                || pattern.contains('\\')
                || pattern.split('/').any(|s| s == "..")
            {
                return Err(format!(
                    "{name} includes {pattern:?}, which may leave its directory"
                ));
            }
        }
    }
    Ok(())
}

const REFERENCE_READERS: &[&str] = &["vite-tsconfig-paths"];

fn reads_references(view: &View<'_>, config: NodeId) -> Option<String> {
    let g = view.base();
    let mut seen = vec![config];
    let mut i = 0;
    while i < seen.len() {
        if seen.len() > 512 {
            return Some("more than 512 files".to_owned());
        }
        let n = seen[i];
        i += 1;
        for e in view.out_edges(n) {
            if !matches!(
                e.kind(),
                RefKind::Import | RefKind::Require | RefKind::DynamicImport | RefKind::ReExport
            ) {
                continue;
            }
            let Some(spec) = e.specifier.filter(|s| !s.contains(' ')) else {
                continue;
            };
            if let Some(p) = crate::configdiff::package_of_spec(spec)
                && REFERENCE_READERS.contains(&p)
            {
                return Some(p.to_owned());
            }
            if let Some(to) = e.to
                && !g.is_external(to)
                && g.lang(to).is_some()
                && !seen.contains(&to)
            {
                seen.push(to);
            }
        }
    }
    None
}

fn reference_reader(engine: &Engine<'_, View<'_>>, readers: &[NodeId]) -> Option<String> {
    let view = engine.graph();
    let g = view.base();
    let rev = engine.reverse();
    let mut seen = NodeSet::new(g.node_count());
    let mut queue: Vec<NodeId> = Vec::new();
    for &n in readers {
        if seen.insert(n) {
            queue.push(n);
        }
    }
    let mut checked: HashMap<NodeId, Option<String>> = HashMap::new();
    let mut i = 0;
    while i < queue.len() {
        let n = queue[i];
        i += 1;
        for e in view.out_edges(n) {
            if let (Some(spec), Some(to)) = (e.specifier, e.to)
                && spec.starts_with("vitest:config ")
                && let Some(what) = checked
                    .entry(to)
                    .or_insert_with(|| reads_references(view, to))
            {
                return Some(format!("{} loads {what}", g.path(to)));
            }
        }
        for &s in rev.neighbors(n).0 {
            let s = NodeId(s);
            if seen.insert(s) {
                queue.push(s);
            }
        }
    }
    None
}

#[allow(clippy::expect_used)]
pub(crate) fn effects(
    engine: &Engine<'_, View<'_>>,
    root: &Path,
    changes: &[Change],
    base: Option<&GitBase>,
    skip: &dyn Fn(&str) -> bool,
) -> Effects {
    let mut fx = Effects::default();
    let Some(base) = base.filter(|_| enabled()) else {
        return fx;
    };
    let g = engine.graph().base();
    let modified: Vec<&str> = changes
        .iter()
        .filter(|c| {
            c.kind == ChangeKind::Modified && is_tsconfig(file_name(&c.path)) && !skip(&c.path)
        })
        .map(|c| c.path.as_str())
        .collect();
    base.preload(&modified);
    let changed = |p: &str| changes.iter().any(|c| c.path == p);
    let loader: std::cell::OnceCell<Projects> = std::cell::OnceCell::new();
    for c in changes {
        if c.kind != ChangeKind::Modified || !is_tsconfig(file_name(&c.path)) || skip(&c.path) {
            continue;
        }
        let whole = |fx: &mut Effects, why: String| {
            fx.notes
                .push(format!("tsconfig {}: a whole-file change: {why}", c.path));
        };
        let parse = |text: Option<String>| {
            text.and_then(|t| turborepo_trace_core::jsonc::parse(&t))
                .filter(Value::is_object)
        };
        let (Some(old), Some(new)) = (
            parse(base.show_config(&c.path)),
            parse(read_regular_file_bounded(root.join(&c.path), MAX_CONFIG_FILE_BYTES).ok()),
        ) else {
            whole(&mut fx, "one side does not parse".to_owned());
            continue;
        };
        let (o, n) = (
            old.as_object().expect("object"),
            new.as_object().expect("object"),
        );
        let fields: Vec<&str> = o
            .keys()
            .chain(n.keys())
            .map(String::as_str)
            .filter(|k| o.get(*k) != n.get(*k))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if let Some(other) = fields.iter().find(|f| **f != "references") {
            whole(
                &mut fx,
                format!("`{other}` changed, which a transpile-only run may read"),
            );
            continue;
        }
        let dir = dir_of(&c.path);
        let verdict = (|| -> Result<Vec<String>, String> {
            let (Some(before), Some(after)) = (reference_paths(&old), reference_paths(&new)) else {
                return Err("`references` is not a list of projects at one revision".to_owned());
            };
            let common = |a: &[String], b: &[String]| -> Vec<String> {
                a.iter().filter(|r| b.contains(r)).cloned().collect()
            };
            if common(&before, &after) != common(&after, &before) {
                return Err("the order of the referenced projects changed".to_owned());
            }
            let mut touched = Vec::new();
            for (list, other, at_base) in [(&after, &before, false), (&before, &after, true)] {
                for r in list.iter().filter(|r| !other.contains(r)) {
                    let target = join(dir, r)
                        .ok_or_else(|| format!("the reference {r:?} leaves the repository"))?;
                    let projects = loader.get_or_init(|| projects(root, changes, base));
                    reference_is_inert(root, base, projects, at_base, &target, dir, &changed)?;
                    if !touched.contains(r) {
                        touched.push(r.clone());
                    }
                }
            }
            Ok(touched)
        })();
        let touched = match verdict {
            Ok(t) => t,
            Err(why) => {
                whole(&mut fx, why);
                continue;
            }
        };
        let cause = || Cause::Modified {
            path: c.path.clone(),
        };
        let mut readers = Vec::new();
        engine.match_inputs(&c.path, &mut |n| readers.push(n));
        readers.sort_unstable();
        readers.dedup();
        if let Some(reader) = reference_reader(engine, &readers) {
            whole(
                &mut fx,
                format!(
                    "{reader}, a Vite plugin that reads project references, and its tests can \
                     load a file that resolves through the config"
                ),
            );
            continue;
        }
        if let Some(node) = g.node_by_path(&c.path) {
            fx.seeds.push((node, cause()));
        }
        fx.type_seeds.extend(readers.iter().map(|&n| (n, cause())));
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
            "tsconfig {}: {}: not an input change for tests that only transpile; the {} node(s) \
             that resolve through it are seeded for type-checking and build entries only",
            c.path,
            if touched.is_empty() {
                "only comments or formatting changed".to_owned()
            } else {
                format!(
                    "only `references` changed ({}), and no referenced project that came or went \
                     can include a file of {}",
                    touched.join(", "),
                    if dir.is_empty() {
                        "the repository root"
                    } else {
                        dir
                    }
                )
            },
            readers.len()
        ));
    }
    fx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_paths() {
        for f in ["tsconfig.json", "tsconfig.build.json", "jsconfig.json"] {
            assert!(is_tsconfig(f), "{f}");
        }
        for f in ["tsconfig.ts", "package.json", "my-tsconfig.json"] {
            assert!(!is_tsconfig(f), "{f}");
        }
        assert_eq!(
            join("packages/ledger", "../metrics").as_deref(),
            Some("packages/metrics")
        );
        assert_eq!(
            join("packages/ledger", "./sub/x.json").as_deref(),
            Some("packages/ledger/sub/x.json")
        );
        assert_eq!(join("", "a").as_deref(), Some("a"));
        assert_eq!(join("a", "../.."), None);
        assert_eq!(join("a", "/abs"), None);
        assert!(nested("packages/ledger", "packages/ledger"));
        assert!(nested("packages/ledger/sub", "packages/ledger"));
        assert!(nested("packages", "packages/ledger"));
        assert!(nested("", "packages/ledger"));
        assert!(!nested("packages/ledger", "packages/metrics"));
        assert!(!nested("packages/ledger", "packages/ledger-2"));
    }

    #[test]
    fn well_formed_references() {
        let paths = |json: &str| reference_paths(&serde_json::from_str(json).unwrap());
        assert_eq!(paths("{}"), Some(Vec::new()));
        assert_eq!(paths(r#"{"references":[]}"#), Some(Vec::new()));
        assert_eq!(
            paths(r#"{"references":[{"path":"../b"},{"path":"../a","prepend":false}]}"#),
            Some(vec!["../b".to_owned(), "../a".to_owned()])
        );
        for bad in [
            r#"{"references":{}}"#,
            r#"{"references":["../a"]}"#,
            r#"{"references":[{}]}"#,
            r#"{"references":[{"path":1}]}"#,
            r#"{"references":[{"path":"../a","extra":1}]}"#,
            r#"{"references":[{"path":"../a","prepend":"yes"}]}"#,
        ] {
            assert_eq!(paths(bad), None, "{bad}");
        }
    }
}
