use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    time::Instant,
};

use turborepo_trace_graph::{
    AffectedOptions, AffectedReport, Change, ChangeSet, Engine, GraphView, LoadReach, LoadStats,
    NodeSet, PackageId, PackageVersion,
};

pub(crate) fn step() -> bool {
    turborepo_trace_core::debug::var_os("LOADS_STEP").is_none_or(|v| v != "0")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Strict { public: Vec<String> },
    Hoisted(&'static str),
}

fn npmrc_values(text: &str, key: &str) -> Vec<String> {
    let list = format!("{key}[]");
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#') && !l.starts_with(';'))
        .filter_map(|l| l.split_once('='))
        .filter(|(k, _)| k.trim() == key || k.trim() == list)
        .map(|(_, v)| v.trim().trim_matches(['"', '\'']).to_owned())
        .collect()
}

fn yaml_scalar(v: &serde_yaml_ng::Value) -> Result<String, ()> {
    match v {
        serde_yaml_ng::Value::String(s) => Ok(s.clone()),
        serde_yaml_ng::Value::Bool(b) => Ok(b.to_string()),
        serde_yaml_ng::Value::Number(n) => Ok(n.to_string()),
        serde_yaml_ng::Value::Null => Ok(String::new()),
        _ => Err(()),
    }
}

fn yaml_values(text: &str, key: &str) -> Result<Vec<String>, ()> {
    let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).map_err(|_| ())?;
    let Some(v) = doc.get(key) else {
        return Ok(Vec::new());
    };
    match v {
        serde_yaml_ng::Value::Sequence(xs) => xs.iter().map(yaml_scalar).collect(),
        serde_yaml_ng::Value::Null => Ok(Vec::new()),
        other => {
            let s = yaml_scalar(other)?;
            Ok(if s.is_empty() { Vec::new() } else { vec![s] })
        }
    }
}

pub(crate) const LAYOUT_FILES: [&str; 3] = [".npmrc", "pnpm-workspace.yaml", ".yarnrc.yml"];

pub(crate) fn layout(root: &Path) -> Layout {
    let read = |name: &str| std::fs::read_to_string(root.join(name)).ok();
    let [npmrc, pnpm, yarnrc] = LAYOUT_FILES.map(read);
    layout_of(npmrc.as_deref(), pnpm.as_deref(), yarnrc.as_deref())
}

pub(crate) fn layout_of(npmrc: Option<&str>, pnpm: Option<&str>, yarnrc: Option<&str>) -> Layout {
    let npmrc = npmrc.unwrap_or_default();
    if let Some(pnpm) = pnpm {
        let setting = |npm: &str, yaml: &str| -> Result<Vec<String>, ()> {
            let mut v = npmrc_values(npmrc, npm);
            v.extend(yaml_values(pnpm, yaml)?);
            Ok(v)
        };
        let Ok(node_linker) = setting("node-linker", "nodeLinker") else {
            return Layout::Hoisted("pnpm workspace configuration is unreadable");
        };
        if node_linker.iter().any(|v| v == "hoisted") {
            return Layout::Hoisted("node-linker is hoisted");
        }
        let Ok(shamefully) = setting("shamefully-hoist", "shamefullyHoist") else {
            return Layout::Hoisted("pnpm workspace configuration is unreadable");
        };
        if shamefully.iter().any(|v| v == "true") {
            return Layout::Hoisted("shamefully-hoist is on");
        }
        // The patterns pnpm hoisted publicly by default before version 10 stay in: a
        // workspace package with such a name was linked into the root.
        let mut public = vec!["*eslint*".to_owned(), "*prettier*".to_owned()];
        let Ok(patterns) = setting("public-hoist-pattern", "publicHoistPattern") else {
            return Layout::Hoisted("pnpm workspace configuration is unreadable");
        };
        public.extend(patterns.into_iter().filter(|p| !p.starts_with('!')));
        if public.iter().any(|p| p == "*") {
            return Layout::Hoisted("public-hoist-pattern is *");
        }
        return Layout::Strict { public };
    }
    if let Some(yarnrc) = yarnrc {
        let Ok(linker) = yaml_values(yarnrc, "nodeLinker") else {
            return Layout::Hoisted("Yarn configuration is unreadable");
        };
        return match linker.first().map(String::as_str) {
            None | Some("pnp" | "pnpm") => Layout::Strict { public: Vec::new() },
            Some(_) => Layout::Hoisted("Yarn's nodeLinker is node-modules"),
        };
    }
    Layout::Hoisted("no pnpm workspace and no Yarn Plug'n'Play: workspace packages are hoisted")
}

fn name_matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<&str> = parts.collect();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for p in parts {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

pub(crate) fn enabled(root: &Path) -> bool {
    turborepo_trace_core::debug::var_os("LOADS_PACKAGE").is_none_or(|v| v != "0")
        && matches!(layout(root), Layout::Strict { .. })
}

const KINDS: [&str; 4] = [
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
];

fn declared_names(manifest: &Path) -> Vec<String> {
    match std::fs::read(manifest) {
        Ok(bytes) => declared_in(&bytes),
        Err(_) => Vec::new(),
    }
}

fn declared_in(bytes: &[u8]) -> Vec<String> {
    let Ok(serde_json::Value::Object(m)) = serde_json::from_slice::<serde_json::Value>(bytes)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for k in KINDS {
        let Some(serde_json::Value::Object(deps)) = m.get(k) else {
            continue;
        };
        for (name, range) in deps {
            out.push(name.clone());
            if let Some(alias) = range.as_str().and_then(|r| r.strip_prefix("workspace:"))
                && let Some(at) = alias.rfind('@').filter(|&i| i > 0)
            {
                out.push(alias[..at].to_owned());
            }
        }
    }
    out
}

pub(crate) fn reach<G: GraphView>(g: &G, root: &Path) -> (LoadReach, usize) {
    let np = g.package_count();
    let mut first: Vec<(u32, String)> = Vec::new();
    let mut by_name: HashMap<&str, u32> = HashMap::new();
    let mut by_root: HashMap<String, u32> = HashMap::new();
    for p in 0..np {
        let info = g.package_info(PackageId(p));
        if !matches!(info.version, PackageVersion::Workspace) {
            continue;
        }
        let r = info.root.trim_matches('/');
        let r = if r == "." { "" } else { r };
        first.push((p, r.to_owned()));
        by_name.entry(info.name).or_insert(p);
        by_root.entry(r.to_owned()).or_insert(p);
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let chunk = first.len().div_ceil(threads).max(1);
    let declared: Vec<Vec<String>> = std::thread::scope(|s| {
        let handles: Vec<_> = first
            .chunks(chunk)
            .map(|part| {
                s.spawn(move || {
                    part.iter()
                        .map(|(_, r)| declared_names(&root.join(r).join("package.json")))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    });
    let manifests = declared.iter().filter(|d| !d.is_empty()).count();
    let mut decl: HashMap<u32, Vec<u32>> = HashMap::new();
    for ((p, _), names) in first.iter().zip(&declared) {
        let ids: Vec<u32> = names
            .iter()
            .filter_map(|n| by_name.get(n.as_str()).copied())
            .filter(|q| q != p)
            .collect();
        if !ids.is_empty() {
            decl.insert(*p, ids);
        }
    }
    let around = |r: &str| -> Vec<u32> {
        let mut out = Vec::new();
        let mut d = r;
        while !d.is_empty() {
            d = d.rsplit_once('/').map_or("", |x| x.0);
            if let Some(&q) = by_root.get(d) {
                out.push(q);
            }
        }
        out
    };
    let root_id = by_root.get("").copied();
    let public = match layout(root) {
        Layout::Strict { public } => public,
        Layout::Hoisted(_) => vec!["*".to_owned()],
    };
    let everywhere: Vec<u32> = first
        .iter()
        .map(|(p, _)| *p)
        .filter(|&p| {
            let name = g.package_info(PackageId(p)).name;
            Some(p) != root_id && public.iter().any(|pat| name_matches(pat, name))
        })
        .collect();
    let mut below: HashMap<u32, Vec<u32>> = HashMap::new();
    for (p, r) in &first {
        below.entry(*p).or_default().push(*p);
        for q in around(r) {
            if Some(q) != root_id {
                below.entry(q).or_default().push(*p);
            }
        }
    }
    let mut out = LoadReach::new(np);
    for (p, r) in &first {
        if Some(*p) == root_id {
            for (q, _) in &first {
                out.add(PackageId(*p), PackageId(*q));
            }
            continue;
        }
        let mut set: BTreeSet<u32> = BTreeSet::new();
        set.extend(below.get(p).into_iter().flatten().copied());
        let up = around(r);
        for q in std::iter::once(*p).chain(up.iter().copied()) {
            for d in decl.get(&q).into_iter().flatten() {
                set.extend(below.get(d).into_iter().flatten().copied());
            }
        }
        for d in &everywhere {
            set.extend(below.get(d).into_iter().flatten().copied());
        }
        for q in set {
            out.add(PackageId(*p), PackageId(q));
        }
    }
    out.finish();
    (out, manifests)
}

pub(crate) fn lent<G: GraphView>(
    g: &G,
    root: &Path,
    paths: &[Change],
    base: &dyn Fn(&str) -> Option<String>,
) -> Vec<(u32, PackageId)> {
    use turborepo_trace_graph::ChangeKind;
    let mut out = Vec::new();
    let manifest = |c: &Change| c.path == "package.json" || c.path.ends_with("/package.json");
    let layout_file = |c: &Change| LAYOUT_FILES.contains(&c.path.as_str());
    if !paths.iter().any(|c| manifest(c) || layout_file(c)) {
        return out;
    }
    let mut first: Vec<(u32, String)> = Vec::new();
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for p in 0..g.package_count() {
        let info = g.package_info(PackageId(p));
        if !matches!(info.version, PackageVersion::Workspace) {
            continue;
        }
        let r = info.root.trim_matches('/');
        first.push((p, if r == "." { "" } else { r }.to_owned()));
        names.insert(info.name);
    }
    let before = |c: &Change| -> Result<Option<String>, ()> {
        match (c.kind, base(&c.path)) {
            (ChangeKind::Added, _) => Ok(None),
            (_, Some(text)) => Ok(Some(text)),
            (_, None) => Err(()),
        }
    };
    let mut everything: Option<u32> = None;
    let mut removed: Vec<(u32, String)> = Vec::new();
    for (i, c) in paths.iter().enumerate() {
        if !manifest(c)
            || c.path == "package.json"
            || c.kind == ChangeKind::Added
            || root.join(&c.path).exists()
        {
            continue;
        }
        let name = base(&c.path)
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("name")?.as_str().map(str::to_owned));
        match name {
            Some(n) => removed.push((i as u32, n)),
            None => everything = everything.or(Some(i as u32)),
        }
    }
    if let Some(i) = paths.iter().position(layout_file) {
        let head = layout(root);
        let texts: Vec<Result<Option<String>, ()>> = LAYOUT_FILES
            .iter()
            .map(|name| match paths.iter().find(|c| c.path == *name) {
                Some(c) => before(c),
                None => Ok(std::fs::read_to_string(root.join(name)).ok()),
            })
            .collect();
        let same = match &texts[..] {
            [Ok(npmrc), Ok(pnpm), Ok(yarnrc)] => {
                layout_of(npmrc.as_deref(), pnpm.as_deref(), yarnrc.as_deref()) == head
            }
            _ => false,
        };
        if !same {
            everything = Some(i as u32);
        }
    }
    for (i, c) in paths.iter().enumerate() {
        if everything.is_some() {
            break;
        }
        if !manifest(c) {
            continue;
        }
        let dir = c.path.strip_suffix("package.json").unwrap_or("");
        let dir = dir.trim_end_matches('/');
        let below: Vec<u32> = first
            .iter()
            .filter(|(_, r)| {
                r != dir
                    && (dir.is_empty()
                        || r.strip_prefix(dir)
                            .is_some_and(|rest| rest.starts_with('/')))
            })
            .map(|(p, _)| *p)
            .collect();
        if below.is_empty() {
            continue;
        }
        let declared = |bytes: &[u8]| -> BTreeSet<String> {
            declared_in(bytes)
                .into_iter()
                .filter(|n| names.contains(n.as_str()) || removed.iter().any(|r| r.1 == *n))
                .collect()
        };
        let head = std::fs::read(root.join(&c.path))
            .map(|b| declared(&b))
            .unwrap_or_default();
        let same = match before(c) {
            Ok(Some(text)) => declared(text.as_bytes()) == head,
            Ok(None) => head.is_empty(),
            Err(()) => false,
        };
        if same {
            continue;
        }
        if dir.is_empty() {
            everything = Some(i as u32);
        } else {
            out.extend(below.into_iter().map(|p| (i as u32, PackageId(p))));
        }
    }
    if everything.is_none()
        && !removed.is_empty()
        && let Layout::Strict { public } = layout(root)
    {
        everything = removed
            .iter()
            .find(|r| public.iter().any(|pat| name_matches(pat, &r.1)))
            .map(|r| r.0);
        for (p, r) in &first {
            if everything.is_some() {
                break;
            }
            let declares = declared_names(&root.join(r).join("package.json"));
            let Some(i) = removed
                .iter()
                .find(|x| declares.contains(&x.1))
                .map(|x| x.0)
            else {
                continue;
            };
            if r.is_empty() {
                everything = Some(i);
                break;
            }
            out.push((i, PackageId(*p)));
            out.extend(
                first
                    .iter()
                    .filter(|(_, below)| {
                        below
                            .strip_prefix(r.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                    })
                    .map(|(q, _)| (i, PackageId(*q))),
            );
        }
    }
    if let Some(i) = everything {
        out = first.iter().map(|(p, _)| (i, PackageId(*p))).collect();
    }
    out
}

pub(crate) struct Applied {
    pub stats: LoadStats,
    pub manifests: usize,
    pub elapsed: std::time::Duration,
    /// [`step`] was on.
    pub step: bool,
}

impl Applied {
    pub(crate) fn stats_line(&self) -> String {
        let held = if self.step {
            "held to the package of its file and of each entry and what they declare"
        } else {
            "held to what each entry's package depends on"
        };
        format!(
            "loads: {} file(s) with a load of unknown target, {held} ({} manifest(s) read); the \
             change affects {} package(s), {} load(s) can reach one; of {} entr(ies) that only \
             such loads could select, {} selected ({} through a load, {} through their own \
             package), {:.1} ms (--strict opens them)",
            self.stats.sites,
            self.manifests,
            self.stats.affected_units,
            self.stats.fired,
            self.stats.candidates,
            self.stats.by_site + self.stats.by_entry,
            self.stats.by_site,
            self.stats.by_entry,
            self.elapsed.as_secs_f64() * 1e3
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply<V: GraphView>(
    engine: &Engine<'_, V>,
    root: &Path,
    changes: &ChangeSet,
    paths: &[Change],
    base: &dyn Fn(&str) -> Option<String>,
    entries: &NodeSet,
    runtime_entries: &NodeSet,
    opts: &AffectedOptions,
    report: &mut AffectedReport,
) -> Option<Applied> {
    if !opts.loads_declared || engine.declared_sites(opts).is_empty() {
        return None;
    }
    let t = Instant::now();
    let g = engine.graph();
    let (reach, manifests) = reach(g, root);
    let lent = lent(g, root, paths, base);
    let mut selected = NodeSet::new(g.node_count());
    for e in &report.entries {
        selected.insert(e.entry);
    }
    let (found, stats) = engine.bounded_loads(
        &reach,
        changes,
        paths,
        &lent,
        entries,
        Some(runtime_entries),
        &selected,
        opts,
    );
    let added = !found.is_empty();
    if added {
        report.entries.extend(found);
        report
            .entries
            .sort_by(|a, b| g.path(a.entry).cmp(g.path(b.entry)));
    }
    Some(Applied {
        stats,
        manifests,
        elapsed: t.elapsed(),
        step: opts.loads_step,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_hoist_patterns() {
        assert!(name_matches("*eslint*", "@acme/eslint-config"));
        assert!(name_matches("prettier-plugin-*", "prettier-plugin-x"));
        assert!(name_matches("@types/react", "@types/react"));
        assert!(name_matches("*", "anything"));
        assert!(!name_matches("@types/react", "@types/react-dom"));
        assert!(!name_matches("prettier-plugin-*", "x-prettier-plugin-y"));
        assert!(!name_matches("*eslint*", "@acme/lint"));
    }

    #[test]
    fn settings_are_read_from_npmrc_and_yaml() {
        let npmrc = "# c\nnode-linker = \
                     hoisted\npublic-hoist-pattern[]=*types*\npublic-hoist-pattern[]=\"a\"\n;x=1\n";
        assert_eq!(npmrc_values(npmrc, "node-linker"), ["hoisted"]);
        assert_eq!(
            npmrc_values(npmrc, "public-hoist-pattern"),
            ["*types*", "a"]
        );
        assert!(npmrc_values(npmrc, "x").is_empty());
        let yaml = "packages:\n  - 'a/*'\nnodeLinker: isolated # default\npublicHoistPattern:\n  \
                    - pretty-bytes\n  # a comment\n  - '@types/react'\nsavePrefix: ''\n";
        assert_eq!(yaml_values(yaml, "nodeLinker").unwrap(), ["isolated"]);
        assert_eq!(
            yaml_values(yaml, "publicHoistPattern").unwrap(),
            ["pretty-bytes", "@types/react"]
        );
        assert_eq!(yaml_values(yaml, "packages").unwrap(), ["a/*"]);
        assert!(yaml_values(yaml, "shamefullyHoist").unwrap().is_empty());
        let inline = "packages: ['a/*']\npublicHoistPattern: ['pretty-bytes', \"@types/react\"]\n";
        assert_eq!(
            yaml_values(inline, "publicHoistPattern").unwrap(),
            ["pretty-bytes", "@types/react"]
        );
        assert!(yaml_values("publicHoistPattern: [", "publicHoistPattern").is_err());
        assert!(yaml_values("publicHoistPattern: { a: 1 }\n", "publicHoistPattern").is_err());
    }

    #[test]
    fn the_layout_follows_the_package_manager() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let hoisted = |r: &Path| matches!(layout(r), Layout::Hoisted(_));
        assert!(hoisted(r));
        std::fs::write(r.join("pnpm-workspace.yaml"), "packages:\n  - 'p/*'\n").unwrap();
        let Layout::Strict { public } = layout(r) else {
            panic!("a pnpm workspace is strict by default");
        };
        assert_eq!(public, ["*eslint*", "*prettier*"]);
        std::fs::write(r.join(".npmrc"), "shamefully-hoist=true\n").unwrap();
        assert!(hoisted(r));
        std::fs::write(r.join(".npmrc"), "public-hoist-pattern[]=@x/*\n").unwrap();
        let Layout::Strict { public } = layout(r) else {
            panic!("a public hoist pattern keeps the layout strict");
        };
        assert_eq!(public, ["*eslint*", "*prettier*", "@x/*"]);
        std::fs::write(
            r.join("pnpm-workspace.yaml"),
            "packages:\n  - 'p/*'\nnodeLinker: hoisted\n",
        )
        .unwrap();
        assert!(hoisted(r));
        std::fs::remove_file(r.join("pnpm-workspace.yaml")).unwrap();
        std::fs::write(r.join(".yarnrc.yml"), "yarnPath: .yarn/releases/yarn.cjs\n").unwrap();
        assert!(!hoisted(r));
        std::fs::write(r.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
        assert!(hoisted(r));
        std::fs::write(r.join(".yarnrc.yml"), "").unwrap();
        std::fs::write(
            r.join("pnpm-workspace.yaml"),
            "packages: ['p/*']\npublicHoistPattern: ['@x/*']\n",
        )
        .unwrap();
        std::fs::write(r.join(".npmrc"), "").unwrap();
        let Layout::Strict { public } = layout(r) else {
            panic!("an inline public hoist pattern keeps the layout strict");
        };
        assert!(public.iter().any(|p| p == "@x/*"), "{public:?}");
        std::fs::write(r.join("pnpm-workspace.yaml"), "publicHoistPattern: [\n").unwrap();
        assert!(hoisted(r));
    }
}
