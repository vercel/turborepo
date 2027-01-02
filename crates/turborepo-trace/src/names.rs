use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use turborepo_trace_core::{
    Fact,
    names::{self as facts, Encoded, Names, TestNames},
};
use turborepo_trace_graph::{
    AffectedOptions, AffectedReport, Change, EdgeAttr, Engine, EntryResult, GraphView, NameIndex,
    NodeId, NodeSet, Policy, RefFlags, RefKind, UncertainSite, Verdict,
};
use turborepo_trace_store::Graph;

const MAX_DATA_BYTES: u64 = 256 << 10;

pub(crate) fn enabled() -> bool {
    turborepo_trace_core::debug::var_os("NAMES").is_none_or(|v| v != "0")
}

pub(crate) struct Layer {
    pub index: NameIndex,
    scoped: Vec<(String, Vec<FileNames>)>,
    source_dirs: HashSet<String>,
    test_modules: NodeSet,
    /// Source files with a names fact.
    pub files: usize,
    /// Names looked at.
    pub names: usize,
    /// Data files with names (read through an edge by a source file).
    pub data_files: usize,
    /// Data files scanned in this run (new or changed since the cache was
    /// written).
    pub data_scanned: usize,
    pub elapsed: Duration,
    /// The changed-path index was not finished. Every entry that reaches a
    /// named read must be selected: a partial index would drop names.
    pub exhausted: bool,
    open_readers: OpenReaders,
}

pub(crate) fn is_tool_manifest(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.starts_with(".github/")
        || matches!(
            name,
            "package.json"
                | "package-lock.json"
                | "pnpm-lock.yaml"
                | "pnpm-workspace.yaml"
                | "turbo.json"
                | "nx.json"
                | "project.json"
                | "lerna.json"
                | ".eslintrc.json"
                | ".prettierrc.json"
                | "Cargo.toml"
                | "rust-toolchain.toml"
        )
        || path.ends_with(".cargo/config.toml")
        || ((name.starts_with("tsconfig") || name.starts_with("jsconfig"))
            && name.ends_with(".json"))
}

fn data_kind(path: &str) -> Option<bool> {
    match path.rsplit_once('.').map(|x| x.1) {
        Some("json" | "json5" | "jsonc") => Some(true),
        Some("yaml" | "yml" | "toml") => Some(false),
        _ => None,
    }
}

const UNANALYZED: &str = "names-unanalyzed";

pub(crate) fn ancestor(dir: &str, k: u32) -> &str {
    let mut d = dir;
    for _ in 0..k {
        if d.is_empty() {
            break;
        }
        d = d.rsplit_once('/').map_or("", |x| x.0);
    }
    d
}

fn segment_starts(path: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in path.bytes().enumerate() {
        if b == b'/' {
            starts.push(i + 1);
        }
    }
    starts
}

fn insert_bounded<'a>(
    shapes: &mut HashSet<&'a str>,
    path: &'a str,
    starts: &[usize],
    end: usize,
    hashed: &mut usize,
) -> bool {
    for &s in starts {
        if s >= end {
            continue;
        }
        let len = end - s;
        if len > facts::MAX_LEN {
            continue;
        }
        *hashed += len;
        if *hashed > KEY_HASH_BUDGET {
            return false;
        }
        shapes.insert(&path[s..end]);
    }
    true
}

const KEY_HASH_BUDGET: usize = 128 << 20;

const KEY_SEGMENT_BUDGET: usize = 4_096;

pub(crate) struct Keys<'a> {
    shapes: HashSet<&'a str>,
    suffixes: Vec<&'a str>,
    pub(crate) dirs: HashSet<&'a str>,
    pub(crate) files: std::collections::HashMap<&'a str, Vec<(&'a str, &'a str)>>,
    exhausted: bool,
}

impl<'a> Keys<'a> {
    fn of(changes: &'a [Change]) -> Self {
        let mut shapes = HashSet::new();
        let mut suffixes = Vec::new();
        let mut dirs = HashSet::new();
        let mut files: std::collections::HashMap<&str, Vec<(&str, &str)>> = Default::default();
        let mut dir_paths: Vec<&str> = Vec::new();
        let mut hashed = 0usize;
        let mut exhausted = false;
        dirs.insert("");
        for c in changes {
            if exhausted {
                break;
            }
            let path = c.path.trim_matches('/');
            if path.is_empty() {
                continue;
            }
            let (dir, file_name) = path.rsplit_once('/').unwrap_or(("", path));
            files.entry(dir).or_default().push((file_name, path));
            let starts = segment_starts(path);
            if starts.len() > KEY_SEGMENT_BUDGET {
                exhausted = true;
                break;
            }
            for &s in &starts {
                let end = (s + facts::MAX_LEN).min(path.len());
                suffixes.push(&path[s..end]);
            }
            let mut d = dir;
            loop {
                if dirs.insert(d) && !d.is_empty() {
                    dir_paths.push(d);
                }
                if d.is_empty() {
                    break;
                }
                d = d.rsplit_once('/').map_or("", |x| x.0);
            }
            let n = starts.len();
            if !insert_bounded(&mut shapes, path, &starts, path.len(), &mut hashed) {
                exhausted = true;
                break;
            }
            let last = &path[starts[n - 1]..];
            for (i, b) in last.bytes().enumerate() {
                if b == b'.'
                    && i > 0
                    && !insert_bounded(
                        &mut shapes,
                        path,
                        &starts[..n - 1],
                        starts[n - 1] + i,
                        &mut hashed,
                    )
                {
                    exhausted = true;
                    break;
                }
            }
        }
        if !exhausted {
            for d in dir_paths {
                let starts = segment_starts(d);
                if starts.len() > KEY_SEGMENT_BUDGET
                    || !insert_bounded(&mut shapes, d, &starts, d.len(), &mut hashed)
                {
                    exhausted = true;
                    break;
                }
            }
        }
        if exhausted {
            shapes.clear();
            suffixes.clear();
        } else {
            suffixes.sort_unstable();
            suffixes.dedup();
        }
        Keys {
            shapes,
            suffixes,
            dirs,
            files,
            exhausted,
        }
    }

    fn continued(&self, shape: &str) -> bool {
        let i = self.suffixes.partition_point(|s| *s < shape);
        self.suffixes.get(i).is_some_and(|s| s.starts_with(shape))
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClosedSpan {
    pub node: NodeId,
    /// Byte offsets: start (inclusive) and end (exclusive).
    pub start: u32,
    pub end: u32,
}

pub(crate) struct FileNames {
    pub(crate) node: NodeId,
    seen: usize,
    shapes: Vec<(String, Option<String>, u32, bool)>,
    overflow: bool,
    pub(crate) locations: Vec<(String, u32, bool)>,
    pub(crate) paths: Vec<(String, u32, bool)>,
    cwd_dirs: Vec<(String, String, u32, bool)>,
    cwd_climbs: Vec<(String, u32)>,
    cwd_names: Vec<(String, u32, u32, Option<usize>)>,
    prefixes: Vec<(String, u32)>,
    moves_base: bool,
    chdir: bool,
    cwd: Option<u32>,
    test_path: Option<u32>,
    pub(crate) ups: u32,
}

impl Layer {
    /// Test-only names are added to a target-specific index later. Retain
    /// source edits named by such a test, including reads of directory entries.
    pub(crate) fn names_source(&self, path: &str) -> bool {
        if self.source_dirs.contains("")
            || path
                .match_indices('/')
                .any(|(i, _)| self.source_dirs.contains(&path[..i]))
        {
            return true;
        }
        self.scoped.iter().any(|(dir, files)| {
            files.iter().any(|f| {
                f.overflow
                    || f.paths.iter().any(|(p, _, _)| p == path)
                    || f.shapes
                        .iter()
                        .any(|(shape, _, _, _)| turborepo_trace_graph::join_rel(dir, shape) == path)
                    || f.cwd_dirs.iter().any(|(rel, pattern, _, _)| {
                        let base = turborepo_trace_graph::join_rel(dir, rel);
                        pattern == facts::EVERYTHING_BELOW
                            && (base.is_empty()
                                || path
                                    .strip_prefix(&base)
                                    .is_some_and(|rest| rest.starts_with('/')))
                    })
            })
        })
    }
}

impl FileNames {
    pub(crate) fn empty(node: NodeId) -> Self {
        Self {
            node,
            seen: 0,
            shapes: Vec::new(),
            overflow: false,
            locations: Vec::new(),
            paths: Vec::new(),
            cwd_dirs: Vec::new(),
            cwd_climbs: Vec::new(),
            cwd_names: Vec::new(),
            prefixes: Vec::new(),
            moves_base: false,
            chdir: false,
            cwd: None,
            test_path: None,
            ups: 0,
        }
    }

    fn names_something(&self) -> bool {
        self.overflow
            || !self.shapes.is_empty()
            || !self.locations.is_empty()
            || !self.paths.is_empty()
            || !self.cwd_dirs.is_empty()
            || !self.cwd_climbs.is_empty()
            || !self.cwd_names.is_empty()
            || !self.prefixes.is_empty()
            || self.cwd.is_some()
            || self.test_path.is_some()
    }
}

#[allow(clippy::too_many_arguments)]
fn file_names(
    keys: &Keys<'_>,
    n: NodeId,
    path: &str,
    location: &dyn Fn() -> Option<String>,
    d: &Encoded<'_>,
    data: bool,
    closed: &[ClosedSpan],
    climb_cwd: bool,
) -> FileNames {
    let mut out = FileNames {
        node: n,
        seen: 0,
        shapes: Vec::new(),
        overflow: d.overflow,
        locations: Vec::new(),
        paths: Vec::new(),
        cwd_dirs: Vec::new(),
        cwd_climbs: Vec::new(),
        cwd_names: Vec::new(),
        prefixes: Vec::new(),
        moves_base: d.moves_base,
        chdir: d.chdir,
        cwd: None,
        test_path: None,
        ups: 0,
    };
    let go = !data && path.ends_with(".go");
    for (line, shape, rest) in d.shapes() {
        out.seen += 1;
        let keyed = keys.shapes.contains(shape);
        let from_cwd = facts::climbs_from_cwd(line);
        let marked = facts::climbs(line);
        let continued = go && (marked || from_cwd > 0) && keys.continued(shape);
        if !keyed && !continued {
            continue;
        }
        let rest = rest.filter(|_| d.ups == 0 || data);
        let climbs = marked || (from_cwd > 0 && !climb_cwd);
        let (line, span) = facts::line_and_span(line);
        if let Some((first, last)) = span
            && closed.iter().any(|c| c.start <= first && last < c.end)
        {
            continue;
        }
        if go && climbs {
            out.prefixes.push((shape.to_owned(), line));
            continue;
        }
        let at = keyed.then(|| {
            out.shapes
                .push((shape.to_owned(), rest.map(str::to_owned), line, climbs));
            out.shapes.len() - 1
        });
        if go && from_cwd > 0 && climb_cwd {
            out.cwd_names.push((shape.to_owned(), line, from_cwd, at));
        }
    }
    if !data {
        out.ups = d.ups;
        out.cwd = d.cwd;
        out.test_path = d.test_path;
        let mut own = None;
        let mut located = || -> String {
            own.get_or_insert_with(|| {
                location().unwrap_or_else(|| path.rsplit_once('/').map_or("", |x| x.0).to_owned())
            })
            .clone()
        };
        if let Some(line) = d.anchor {
            let ups = if path.ends_with(".go") {
                crate::gonames::location_ups(d.ups)
            } else {
                d.ups
            };
            let base = located();
            let dir = ancestor(&base, ups);
            if keys.dirs.contains(dir) {
                out.locations.push((dir.to_owned(), line, false));
            }
        }
        for a in d.anchored() {
            if a.cwd {
                out.cwd_dirs.push((
                    a.rel.into_string(),
                    a.pattern.into_string(),
                    a.line,
                    a.conditional,
                ));
                continue;
            }
            let base = turborepo_trace_graph::join_rel(&located(), &a.rel);
            if &*a.pattern == facts::EVERYTHING_BELOW {
                let dir = ancestor(&base, if a.raised { 0 } else { d.ups });
                if keys.dirs.contains(dir) {
                    out.locations.push((dir.to_owned(), a.line, a.conditional));
                }
                let (parent, name) = dir.rsplit_once('/').unwrap_or(("", dir));
                if keys
                    .files
                    .get(parent)
                    .is_some_and(|fs| fs.iter().any(|f| f.0 == name))
                {
                    out.paths.push((dir.to_owned(), a.line, a.conditional));
                }
            } else if let Some(changed) = keys.files.get(base.as_str()) {
                for (name, p) in changed {
                    if turborepo_trace_graph::glob_name(&a.pattern, name) {
                        out.paths.push(((*p).to_owned(), a.line, a.conditional));
                    }
                }
            }
        }
    }
    out
}

fn settle(g: &Graph, root: &Path, files: &mut [FileNames]) {
    let dir = |n: NodeId| {
        let p = g.path(n);
        p.ends_with(".go")
            .then(|| p.rsplit_once('/').map_or("", |x| x.0))
    };
    let moved: HashSet<&str> = files
        .iter()
        .filter(|f| f.moves_base)
        .filter_map(|f| dir(f.node))
        .collect();
    let changed: HashSet<&str> = files
        .iter()
        .filter(|f| f.chdir)
        .filter_map(|f| dir(f.node))
        .collect();
    let mut links: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut probes: std::collections::HashMap<PathBuf, bool> = std::collections::HashMap::new();
    let mut ups: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    for f in files.iter() {
        if let Some(d) = dir(f.node) {
            let u = ups.entry(d).or_default();
            *u = u.saturating_add(f.ups);
        }
    }
    for f in files.iter_mut() {
        let Some(d) = dir(f.node) else { continue };
        if changed.contains(d) {
            for s in &mut f.shapes {
                s.3 = true;
            }
        }
        let names = std::mem::take(&mut f.cwd_names);
        let others = ups.get(d).copied().unwrap_or(0).saturating_sub(f.ups);
        let k_of = |k: u32| k.saturating_add(others).min(facts::MAX_UPS);
        let linked = !names.is_empty()
            && (*links
                .entry(d.to_owned())
                .or_insert_with(|| has_link_below(root, d))
                || names.iter().any(|(shape, _, k, _)| {
                    (1..=k_of(*k)).any(|j| has_link_on(root, ancestor(d, j), shape, &mut probes))
                }));
        if moved.contains(d) || linked {
            for (shape, line, _, at) in names {
                if let Some(i) = at {
                    f.shapes[i].3 = true;
                }
                f.prefixes.push((shape, line));
            }
            continue;
        }
        for (shape, line, k, _) in names {
            f.cwd_climbs.extend(climb_places(&shape, line, k_of(k)));
        }
    }
}

const MAX_LINK_SCAN: usize = 20_000;

const MAX_LINK_PROBES: usize = 100_000;

fn has_link_below(root: &Path, dir: &str) -> bool {
    let start = root.join(dir);
    match std::fs::symlink_metadata(&start) {
        Ok(m) if m.file_type().is_symlink() => return true,
        Ok(m) if m.is_dir() => {}
        _ => return false,
    }
    let mut stack = vec![start];
    let mut seen = 0usize;
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            return true;
        };
        for e in rd {
            let Ok(e) = e else { return true };
            seen += 1;
            if seen > MAX_LINK_SCAN {
                return true;
            }
            let Ok(t) = e.file_type() else { return true };
            if t.is_symlink() {
                return true;
            }
            if t.is_dir() && e.file_name() != ".git" {
                stack.push(e.path());
            }
        }
    }
    false
}

fn has_link_on(
    root: &Path,
    base: &str,
    shape: &str,
    probes: &mut std::collections::HashMap<PathBuf, bool>,
) -> bool {
    let mut p = root.join(base);
    shape.split('/').filter(|s| !s.is_empty()).any(|seg| {
        p.push(seg);
        if let Some(&link) = probes.get(&p) {
            return link;
        }
        if probes.len() >= MAX_LINK_PROBES {
            return true;
        }
        let link = std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink());
        probes.insert(p.clone(), link);
        link
    })
}

fn climb_places(shape: &str, line: u32, k: u32) -> Vec<(String, u32)> {
    std::iter::once((format!("**/{shape}"), line))
        .chain((1..=k).map(|j| (format!("{}{shape}", "../".repeat(j as usize)), line)))
        .collect()
}

fn env_owned(u: &turborepo_trace_graph::Uncertainty<'_>) -> bool {
    use turborepo_trace_graph::{Origin, UncertaintyKind};
    u.kind == UncertaintyKind::EnvDependent
        || (u.kind == UncertaintyKind::ComputedSpecifier
            && matches!(u.origin, Origin::Env | Origin::Argv))
}

fn add_names(index: &mut NameIndex, f: &FileNames, data: bool, live: &dyn Fn(u32) -> bool) {
    if f.overflow {
        index.add_everything(f.node);
    }
    for (shape, rest, line, climbs) in &f.shapes {
        index.add_name(f.node, shape, rest.as_deref(), *line, *climbs);
    }
    for (shape, line) in &f.prefixes {
        index.add_prefix(f.node, shape, *line, true);
    }
    if data {
        index.mark_data(f.node);
        return;
    }
    index.set_ups(f.node, f.ups);
    for (dir, line, conditional) in &f.locations {
        if !*conditional || live(*line) {
            index.add_location(f.node, dir, *line);
        }
    }
    for (path, line, conditional) in &f.paths {
        if !*conditional || live(*line) {
            index.add_path(f.node, path, *line);
        }
    }
    for (rel, pattern, line, conditional) in &f.cwd_dirs {
        if !*conditional || live(*line) {
            index.add_cwd_dir(f.node, rel, pattern, *line);
        }
    }
    for (rel, line) in &f.cwd_climbs {
        index.add_cwd_climb(f.node, rel, *line);
    }
    if let Some(line) = f.cwd {
        index.add_cwd_user(f.node, line);
    }
    if let Some(line) = f.test_path {
        index.add_test_path_user(f.node, line);
    }
}

struct DataEntry {
    node: u32,
    len: u64,
    mtime: u128,
    fact: String,
}

const DATA_MAGIC: &[u8; 8] = b"TTNAMES6";

fn graph_key(g: &Graph) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    g.node_count().hash(&mut h);
    for s in &g.manifest().shards {
        s.key.hash(&mut h);
    }
    h.finish()
}

fn read_cache(file: &Path) -> Option<(u64, Vec<(String, DataEntry)>)> {
    let bytes = std::fs::read(file).ok()?;
    let mut at = 0usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = bytes.get(at..at + n)?;
        at += n;
        Some(s)
    };
    if take(8)? != DATA_MAGIC {
        return None;
    }
    let key = u64::from_le_bytes(take(8)?.try_into().ok()?);
    let count = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let node = u32::from_le_bytes(take(4)?.try_into().ok()?);
        let len = u64::from_le_bytes(take(8)?.try_into().ok()?);
        let mtime = u128::from_le_bytes(take(16)?.try_into().ok()?);
        let n = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
        let path = std::str::from_utf8(take(n)?).ok()?.to_owned();
        let n = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
        let fact = std::str::from_utf8(take(n)?).ok()?.to_owned();
        out.push((
            path,
            DataEntry {
                node,
                len,
                mtime,
                fact,
            },
        ));
    }
    Some((key, out))
}

fn write_cache(g: &Graph, file: &Path, key: u64, entries: &[DataEntry]) {
    let mut out = Vec::new();
    out.extend_from_slice(DATA_MAGIC);
    out.extend_from_slice(&key.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in entries {
        out.extend_from_slice(&e.node.to_le_bytes());
        out.extend_from_slice(&e.len.to_le_bytes());
        out.extend_from_slice(&e.mtime.to_le_bytes());
        let path = g.path(NodeId(e.node));
        out.extend_from_slice(&(path.len() as u32).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        out.extend_from_slice(&(e.fact.len() as u32).to_le_bytes());
        out.extend_from_slice(e.fact.as_bytes());
    }
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = file.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, out).is_ok() && std::fs::rename(&tmp, file).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn stat(path: &Path) -> Option<(u64, u128)> {
    let m = std::fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((m.len(), mtime))
}

fn reads_data(a: EdgeAttr) -> bool {
    !a.flags().contains(RefFlags::TYPE_ONLY) && a.kind() != RefKind::Manifest
}

pub(crate) fn runtime_reader(g: &impl GraphView, reader: NodeId, attr: EdgeAttr) -> bool {
    turborepo_trace_graph::runtime_data_consumption(attr)
        && g.lang(reader).is_some_and(|l| !l.starts_with("task"))
}

fn data_nodes<G: GraphView, E: GraphView>(g: &G, engine: &Engine<'_, E>) -> Vec<u32> {
    let rev = engine.reverse();
    let mut out = Vec::new();
    for i in 0..g.node_count() {
        let n = NodeId(i);
        let path = g.path(n);
        if g.lang(n).is_some() || g.is_external(n) || data_kind(path).is_none() {
            continue;
        }
        let (srcs, attrs) = rev.neighbors(n);
        let source = |s: u32| g.lang(NodeId(s)).is_some_and(|l| !l.starts_with("task"));
        let keep = if is_tool_manifest(path) {
            srcs.iter()
                .zip(attrs)
                .any(|(&s, &a)| runtime_reader(g, NodeId(s), a))
        } else {
            srcs.iter()
                .zip(attrs)
                .any(|(&s, &a)| reads_data(a) && source(s))
        };
        if keep {
            out.push(i);
        }
    }
    out
}

#[derive(Default)]
struct OpenReaders {
    ordinary: Vec<NodeId>,
    test_only: Vec<NodeId>,
}

fn data_facts<V: GraphView>(
    g: &Graph,
    engine: &Engine<'_, V>,
    root: &Path,
    cache: &Path,
) -> (Vec<DataEntry>, usize, OpenReaders) {
    let key = graph_key(g);
    let cached = read_cache(cache);
    let fresh_list = cached.as_ref().is_none_or(|c| c.0 != key);
    let mut entries: Vec<DataEntry> = match cached {
        Some((k, list)) if k == key => list.into_iter().map(|(_, e)| e).collect(),
        other => {
            let mut known: std::collections::HashMap<String, DataEntry> = other
                .map(|(_, list)| list.into_iter().collect())
                .unwrap_or_default();
            data_nodes(g, engine)
                .into_iter()
                .map(|node| match known.remove(g.path(NodeId(node))) {
                    Some(e) => DataEntry { node, ..e },
                    None => DataEntry {
                        node,
                        len: u64::MAX,
                        mtime: 0,
                        fact: String::new(),
                    },
                })
                .collect()
        }
    };
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8);
    let chunk = entries.len().div_ceil(workers).max(64);
    let stats: Vec<Option<(u64, u128)>> = std::thread::scope(|s| {
        let handles: Vec<_> = entries
            .chunks(chunk)
            .map(|part| {
                s.spawn(move || {
                    part.iter()
                        .map(|e| stat(&root.join(g.path(NodeId(e.node)))))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    });
    let mut remaining = turbopath::MAX_CONFIG_FILE_BYTES;
    let mut scanned = 0;
    for (e, now) in entries.iter_mut().zip(stats) {
        let path = g.path(NodeId(e.node));
        let abs = root.join(path);
        let (len, mtime) = now.unwrap_or((u64::MAX, 1));
        let large = len > MAX_DATA_BYTES;
        if large {
            if !is_tool_manifest(path) || len > remaining {
                e.len = u64::MAX;
                e.fact = unreadable_fact(path);
                continue;
            }
            remaining -= len;
        }
        if now == Some((e.len, e.mtime)) {
            continue;
        }
        scanned += 1;
        e.len = len;
        e.mtime = mtime;
        let Ok(src) = turbopath::read_regular_file_bounded_bytes(&abs, len) else {
            e.fact = unreadable_fact(path);
            continue;
        };
        if large
            && (std::str::from_utf8(&src).is_err()
                || src
                    .split(|&b| b == b'\n')
                    .any(|line| line.len() > facts::MAX_STRING))
        {
            e.fact = UNANALYZED.to_owned();
            continue;
        }
        let names = if data_kind(path) == Some(true) {
            facts::scan_json(&src)
        } else {
            facts::scan_text(&src)
        };
        e.fact = if names.is_empty() {
            String::new()
        } else {
            names.encode()
        };
    }
    if scanned > 0 || fresh_list {
        write_cache(g, cache, key, &entries);
    }
    let mut open_readers = OpenReaders::default();
    for e in &entries {
        if e.fact == UNANALYZED {
            let (sources, attrs) = engine.reverse().neighbors(NodeId(e.node));
            for (&source, &attr) in sources.iter().zip(attrs) {
                let reader = NodeId(source);
                if runtime_reader(g, reader, attr) {
                    if attr.is_test() {
                        open_readers.test_only.push(reader);
                    } else {
                        open_readers.ordinary.push(reader);
                    }
                }
            }
        }
    }
    (entries, scanned, open_readers)
}

fn unreadable_fact(path: &str) -> String {
    if is_tool_manifest(path) {
        UNANALYZED.to_owned()
    } else {
        String::new()
    }
}

pub(crate) fn build<V: GraphView>(
    g: &Graph,
    engine: &Engine<'_, V>,
    root: &Path,
    cache_dir: &Path,
    changes: &[Change],
    closed: &[ClosedSpan],
    climb_cwd: bool,
) -> Layer {
    let t = Instant::now();
    let keys = Keys::of(changes);
    if keys.exhausted {
        return Layer {
            index: NameIndex::new(),
            scoped: Vec::new(),
            source_dirs: HashSet::new(),
            test_modules: engine.empty(),
            files: 0,
            names: 0,
            data_files: 0,
            data_scanned: 0,
            elapsed: t.elapsed(),
            exhausted: true,
            open_readers: OpenReaders::default(),
        };
    }
    let mut index = NameIndex::new();
    let mut per_file = g.map_facts(Names::TAG, &|n, fact| {
        Names::decode(fact).map(|d| {
            let mine: Vec<ClosedSpan> = closed.iter().filter(|c| c.node == n).copied().collect();
            file_names(
                &keys,
                n,
                g.path(n),
                &|| crate::rustnames::crate_dir(g, n),
                &d,
                false,
                &mine,
                climb_cwd,
            )
        })
    });
    settle(g, root, &mut per_file);
    let mut tests = g.map_facts(TestNames::TAG, &|n, fact| {
        let d = TestNames::decode(fact)?;
        let dir = crate::rustnames::crate_dir(g, n)?;
        let mut f = file_names(
            &keys,
            n,
            g.path(n),
            &|| Some(dir.clone()),
            &d,
            false,
            &[],
            climb_cwd,
        );
        if !keys.dirs.contains(dir.as_str()) {
            f.cwd = None;
        }
        Some((dir, f))
    });
    let mut source_dirs = HashSet::new();
    #[cfg(feature = "rust")]
    crate::root_reads::resolve(
        g,
        engine,
        root,
        &keys,
        &mut per_file,
        &mut tests,
        &mut source_dirs,
    );
    let files = per_file.len();
    let mut names = 0;
    let mut scoped: std::collections::BTreeMap<String, Vec<FileNames>> =
        std::collections::BTreeMap::new();
    let test_modules = crate::rustnames::test_modules(engine);
    for mut f in per_file {
        names += f.seen;
        let node = f.node;
        if !f.cwd_dirs.is_empty()
            && let Some(dir) = crate::rustnames::crate_dir(g, node)
        {
            for (rel, pattern, _, _) in &f.cwd_dirs {
                if pattern == facts::EVERYTHING_BELOW {
                    source_dirs.insert(turborepo_trace_graph::join_rel(&dir, rel));
                }
            }
        }
        if test_modules.contains(node)
            && let Some(dir) = crate::rustnames::crate_dir(g, node)
        {
            if !keys.dirs.contains(dir.as_str()) {
                f.cwd = None;
            }
            if f.names_something() {
                scoped.entry(dir).or_default().push(f);
            }
            continue;
        }
        add_names(&mut index, &f, false, &|line| {
            engine
                .graph()
                .uncertainties(node)
                .any(|u| u.line == line && !env_owned(&u))
        });
    }
    for (dir, f) in tests {
        names += f.seen;
        if f.names_something() {
            scoped.entry(dir).or_default().push(f);
        }
    }
    let t_facts = t.elapsed();
    let cache: PathBuf = cache_dir.join(turborepo_trace_store::cache_file::NAMES_DATA);
    let (data, data_scanned, open_readers) = data_facts(g, engine, root, &cache);
    let mut data_files = 0;
    for e in &data {
        if e.fact != UNANALYZED
            && let Some(d) = Names::decode(&e.fact)
        {
            data_files += 1;
            let n = NodeId(e.node);
            let f = file_names(&keys, n, g.path(n), &|| None, &d, true, &[], climb_cwd);
            names += f.seen;
            add_names(&mut index, &f, true, &|_| true);
        }
    }
    if turborepo_trace_core::debug::var_os("NAMES_TIMING").is_some() {
        turborepo_stdio::stderrln!(
            "names facts: source files {:.1} ms, data files {:.1} ms",
            t_facts.as_secs_f64() * 1e3,
            (t.elapsed() - t_facts).as_secs_f64() * 1e3
        );
    }
    Layer {
        index,
        scoped: scoped.into_iter().collect(),
        source_dirs,
        test_modules,
        files,
        names,
        data_files,
        data_scanned,
        elapsed: t.elapsed(),
        exhausted: false,
        open_readers,
    }
}

fn entry_cwds<'g>(g: &'g Graph, frameworks: &[String]) -> impl Fn(NodeId) -> Vec<String> + 'g {
    let known = g.tests_with_cwds_of(frameworks);
    move |n| match known.get(&n.0) {
        Some(dirs) => dirs.iter().map(|d| (*d).to_owned()).collect(),
        None if crate::gonames::test_cwd(g.path(n)).is_some() => {
            vec![
                crate::gonames::test_cwd(g.path(n))
                    .unwrap_or_default()
                    .to_owned(),
            ]
        }
        None if g.path(n).ends_with(".rs") => {
            crate::rustnames::crate_dir(g, n).into_iter().collect()
        }
        None => vec![
            g.package_info(g.package(n))
                .root
                .trim_matches('/')
                .to_owned(),
        ],
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply<V: GraphView + Sync>(
    g: &Graph,
    engine: &Engine<'_, V>,
    layer: &Layer,
    changes: &[Change],
    entries: &NodeSet,
    runtime_entries: &NodeSet,
    opts: &AffectedOptions,
    report: &mut AffectedReport,
    also: Option<(&NodeSet, &mut AffectedReport)>,
    frameworks: &[String],
    graph_facts: crate::barrel::GraphFacts<'_>,
    source: Option<&dyn turborepo_trace_graph::barrel::ModuleSource>,
) -> usize {
    if !opts.named {
        return 0;
    }
    if layer.exhausted {
        let sites = OpenReaders {
            ordinary: engine.named_sites(opts),
            test_only: Vec::new(),
        };
        let added = retain_uncertainty(g, engine, &sites, entries, runtime_entries, opts, report);
        if let Some((extra, into)) = also {
            retain_uncertainty(g, engine, &sites, extra, extra, opts, into);
        }
        return added;
    }
    let cwds = entry_cwds(g, frameworks);
    let tasks = |n: NodeId| g.task_dirs(n);
    let test_readers = std::cell::LazyCell::new(|| {
        crate::rustnames::test_readers(engine, opts, &layer.test_modules)
    });
    let pass_with = |index: &NameIndex, entries: &NodeSet, runtime: &NodeSet| {
        let run = |index: &NameIndex, targets: &NodeSet| {
            engine.named_affected(index, changes, targets, Some(runtime), opts, &cwds, &tasks)
        };
        let mut hits = run(index, entries);
        let mut retry = engine.empty();
        let mut compiled = engine.empty();
        hits.retain(|hit| {
            if g.path(hit.entry).ends_with(".rs")
                && let turborepo_trace_graph::Cause::Named { site, .. } = &hit.cause
                && let Some(reader) = g.node_by_path(site)
                && test_readers.contains(reader)
            {
                let modules = crate::rustnames::target_modules(engine, hit.entry);
                if !modules.contains(reader) {
                    retry.insert(hit.entry);
                    compiled.union_with(&modules);
                    return false;
                }
            }
            true
        });
        if !retry.is_empty() {
            let mut index = index.clone();
            index.exclude_sites(test_readers.iter().filter(|&n| !compiled.contains(n)));
            hits.extend(run(&index, &retry));
            hits.sort_unstable_by_key(|r| r.entry.0);
        }
        hits
    };
    let pass = |entries: &NodeSet, runtime: &NodeSet| {
        let mut hits = pass_with(&layer.index, entries, runtime);
        if let Some(source) = source
            && let Some((index, retry)) =
                layer
                    .index
                    .without_unused(engine, source, &hits, runtime_entries, changes)
        {
            hits.retain(|r| !retry.contains(r.entry));
            hits.extend(pass_with(&index, &retry, &retry));
            hits.sort_unstable_by_key(|r| r.entry.0);
        }
        hits
    };
    let mut also = also;
    if let Some((extra, into)) = &mut also {
        retain_uncertainty(g, engine, &layer.open_readers, extra, extra, opts, into);
    }
    let mut merge_tests = |mut results: Vec<turborepo_trace_graph::names::NamedResult>| {
        let isolated = NodeSet::from_iter_in(
            g.node_count(),
            results
                .iter()
                .map(|r| r.entry)
                .filter(|n| runtime_entries.contains(*n)),
        );
        let unused = crate::barrel::unused_readers(
            engine,
            Path::new(g.root()),
            changes,
            isolated,
            opts,
            graph_facts,
        );
        results.retain(|r| !unused.contains(r.entry));
        merge(g, results, report)
    };
    let added = match also {
        Some((extra, into)) if !extra.iter().any(|n| entries.contains(n)) => {
            let (mut all, mut runtime) = (entries.clone(), runtime_entries.clone());
            for n in extra.iter() {
                all.insert(n);
                runtime.insert(n);
            }
            let (theirs, ours): (Vec<_>, Vec<_>) = pass(&all, &runtime)
                .into_iter()
                .partition(|r| extra.contains(r.entry));
            merge(g, theirs, into);
            merge_tests(ours)
        }
        Some((extra, into)) => {
            merge(g, pass(extra, extra), into);
            merge_tests(pass(entries, runtime_entries))
        }
        None => merge_tests(pass(entries, runtime_entries)),
    };
    let added = added
        + retain_uncertainty(
            g,
            engine,
            &layer.open_readers,
            entries,
            runtime_entries,
            opts,
            report,
        );
    if layer.scoped.is_empty() {
        return added;
    }
    let mut scoped_added = 0;
    let files: Vec<_> = layer.scoped.iter().flat_map(|(_, files)| files).collect();
    let mut groups = std::collections::BTreeMap::<Vec<usize>, Vec<NodeId>>::new();
    for entry in entries.iter().filter(|&n| g.path(n).ends_with(".rs")) {
        let modules = crate::rustnames::target_modules(engine, entry);
        let visible: Vec<_> = files
            .iter()
            .enumerate()
            .filter_map(|(i, f)| modules.contains(f.node).then_some(i))
            .collect();
        if !visible.is_empty() {
            groups.entry(visible).or_default().push(entry);
        }
    }
    for (visible, targets) in groups {
        let targets = NodeSet::from_iter_in(g.node_count(), targets);
        let mut index = layer.index.clone();
        for i in visible {
            add_names(&mut index, files[i], false, &|_| true);
        }
        let mut runtime = targets.clone();
        runtime.intersect_with(runtime_entries);
        scoped_added += merge(g, pass_with(&index, &targets, &runtime), report);
    }
    const CARGO_TEST: &str = "cargo-test";
    let task_nodes: Vec<NodeId> = entries.iter().filter(|&n| g.task(n).is_some()).collect();
    let task_runs: Vec<(NodeId, crate::workflows::JobRuns)> = if task_nodes.is_empty() {
        Vec::new()
    } else {
        let runs = crate::workflows::Runs::new(g);
        task_nodes
            .into_iter()
            .map(|n| (n, runs.of(n)))
            .filter(|(_, r)| {
                r.every_test().is_some() || r.launches().any(|(fw, _)| fw == CARGO_TEST)
            })
            .collect()
    };
    for (dir, files) in &layer.scoped {
        let tasks_of_crate = |set: &NodeSet| {
            NodeSet::from_iter_in(
                g.node_count(),
                task_runs
                    .iter()
                    .filter(|(n, r)| {
                        set.contains(*n)
                            && (r.every_test().is_some()
                                || r.launches().any(|(fw, launch_dir)| {
                                    fw == CARGO_TEST
                                        && crate::workflows::launch_matches(fw, launch_dir, dir)
                                }))
                    })
                    .map(|(n, _)| *n),
            )
        };
        let task_mine = tasks_of_crate(entries);
        if !task_mine.is_empty() {
            let mut index = layer.index.clone();
            for f in files {
                add_names(&mut index, f, false, &|_| true);
                if let Some(line) = f.cwd {
                    index.add_location(f.node, dir, line);
                }
            }
            scoped_added += merge(
                g,
                pass_with(&index, &task_mine, &tasks_of_crate(runtime_entries)),
                report,
            );
        }
    }
    added + scoped_added
}

fn retain_uncertainty<V: GraphView>(
    g: &Graph,
    engine: &Engine<'_, V>,
    sites: &OpenReaders,
    entries: &NodeSet,
    runtime_entries: &NodeSet,
    opts: &AffectedOptions,
    report: &mut AffectedReport,
) -> usize {
    let verdict = match opts.policy {
        Policy::Ignore => return 0,
        Policy::Affected => Verdict::Affected,
        Policy::Unknown => Verdict::Unknown,
    };
    if sites.ordinary.is_empty() && sites.test_only.is_empty() {
        return 0;
    }
    let mut rest = entries.clone();
    rest.difference_with(runtime_entries);
    let paths = [(runtime_entries, true), (&rest, false)]
        .into_iter()
        .filter(|(set, _)| !set.is_empty())
        .flat_map(|(set, runtime_only)| {
            let tasks =
                NodeSet::from_iter_in(g.node_count(), set.iter().filter(|&n| g.task(n).is_some()));
            let tests =
                NodeSet::from_iter_in(g.node_count(), set.iter().filter(|&n| g.task(n).is_none()));
            let task_paths = (!tasks.is_empty()).then(|| {
                engine.uncertainty_paths(
                    &sites.ordinary,
                    &sites.test_only,
                    &tasks,
                    true,
                    runtime_only,
                )
            });
            let test_paths = (!tests.is_empty()).then(|| {
                engine.uncertainty_paths(
                    &sites.ordinary,
                    &sites.test_only,
                    &tests,
                    false,
                    runtime_only,
                )
            });
            task_paths
                .into_iter()
                .flatten()
                .chain(test_paths.into_iter().flatten())
                .collect::<Vec<_>>()
        });
    let present: HashSet<NodeId> = report.entries.iter().map(|e| e.entry).collect();
    let mut extra = Vec::new();
    for witness in paths {
        let Some(&e) = witness.last() else { continue };
        if present.contains(&e) {
            continue;
        }
        let site = witness.first().copied().unwrap_or(e);
        extra.push(EntryResult {
            entry: e,
            verdict,
            witness,
            cause: None,
            uncertain: Some(UncertainSite {
                node: site,
                reasons: Vec::new(),
                bound: None,
            }),
        });
    }
    let added = extra.len();
    report.entries.extend(extra);
    report
        .entries
        .sort_by(|a, b| g.path(a.entry).cmp(g.path(b.entry)));
    added
}

fn merge(
    g: &Graph,
    named: Vec<turborepo_trace_graph::names::NamedResult>,
    report: &mut AffectedReport,
) -> usize {
    if named.is_empty() {
        return 0;
    }
    let mut at: std::collections::HashMap<NodeId, usize> = std::collections::HashMap::new();
    for (i, e) in report.entries.iter().enumerate() {
        at.insert(e.entry, i);
    }
    let mut added = 0;
    for r in named {
        match at.get(&r.entry) {
            Some(&i) if report.entries[i].cause.is_none() => {
                report.entries[i] = r.into_entry();
            }
            Some(_) => {}
            None => {
                added += 1;
                report.entries.push(r.into_entry());
            }
        }
    }
    report
        .entries
        .sort_by(|a, b| g.path(a.entry).cmp(g.path(b.entry)));
    added
}

#[cfg(test)]
mod tests {
    use turborepo_trace_graph::ChangeKind;

    use super::*;

    #[test]
    fn tool_manifests() {
        for yes in [
            "package.json",
            "pkg/a/tsconfig.build.json",
            "turbo.json",
            ".github/workflows/ci.yml",
            "pnpm-lock.yaml",
            "crates/a/Cargo.toml",
            "rust-toolchain.toml",
            ".cargo/config.toml",
        ] {
            assert!(is_tool_manifest(yes), "{yes}");
        }
        for no in [
            "data/routes.json",
            "config/default.yaml",
            "src/package.json.ts",
            "config/settings.toml",
        ] {
            assert!(!is_tool_manifest(no), "{no}");
        }
    }

    #[test]
    fn names_inside_a_closed_region_are_left_out() {
        let changes = [Change::new(
            ChangeKind::Modified,
            "services/a/src/routes.ts",
        )];
        let keys = Keys::of(&changes);
        let fact = "names:0,0,0,0,0\n7@120\tservices/a/src/routes\n3@40-300\tsrc/routes";
        let d = Names::decode(fact).unwrap();
        let n = NodeId(4);
        let shapes = |closed: &[ClosedSpan]| -> Vec<String> {
            file_names(&keys, n, "lib/table.ts", &|| None, &d, false, closed, true)
                .shapes
                .into_iter()
                .map(|s| s.0)
                .collect()
        };
        assert_eq!(shapes(&[]), ["services/a/src/routes", "src/routes"]);
        let table = ClosedSpan {
            node: n,
            start: 100,
            end: 200,
        };
        assert_eq!(shapes(&[table]), ["src/routes"]);
        let all = ClosedSpan {
            node: n,
            start: 0,
            end: 400,
        };
        assert!(shapes(&[all]).is_empty());
    }

    #[test]
    fn a_string_that_climbs_from_the_working_directory_names_its_places() {
        let fact = [
            "names:0,1,0,5,0",
            "4>3\tpackage.json",
            "6^\tshared/a.json",
            "8>2\tother.json",
            "9>1\tshared/app.",
        ]
        .join("\n");
        let d = Names::decode(&fact).unwrap();
        let n = NodeId(4);
        let changes = [
            Change::new(ChangeKind::Modified, "web/package.json"),
            Change::new(ChangeKind::Modified, "x/shared/a.json"),
            Change::new(ChangeKind::Modified, "shared/app.staging.yaml"),
        ];
        let keys = Keys::of(&changes);
        let f = file_names(&keys, n, "svc/a/x_test.go", &|| None, &d, false, &[], true);
        assert_eq!(f.shapes, [("package.json".to_owned(), None, 4, false)]);
        assert_eq!(f.prefixes, [("shared/a.json".to_owned(), 6)]);
        assert_eq!(
            f.cwd_names,
            [
                ("package.json".to_owned(), 4, 3, Some(0)),
                ("shared/app.".to_owned(), 9, 1, None)
            ]
        );
        assert_eq!(
            climb_places("package.json", 4, 3),
            [
                ("**/package.json".to_owned(), 4),
                ("../package.json".to_owned(), 4),
                ("../../package.json".to_owned(), 4),
                ("../../../package.json".to_owned(), 4)
            ]
        );
        let f = file_names(&keys, n, "svc/a/x_test.go", &|| None, &d, false, &[], false);
        assert!(f.shapes.is_empty() && f.cwd_names.is_empty());
        assert_eq!(
            f.prefixes,
            [
                ("package.json".to_owned(), 4),
                ("shared/a.json".to_owned(), 6),
                ("shared/app.".to_owned(), 9)
            ]
        );
    }

    #[test]
    fn keys_of_a_changed_path() {
        let changes = [Change::new(
            ChangeKind::Modified,
            "pkg/src/handlers/get.test.ts",
        )];
        let k = Keys::of(&changes);
        for shape in [
            "pkg/src/handlers/get.test.ts",
            "handlers/get.test.ts",
            "get.test.ts",
            "handlers",
            "src/handlers",
            "pkg",
            "handlers/get",
            "src/handlers/get.test",
        ] {
            assert!(k.shapes.contains(shape), "{shape}");
        }
        for not in ["get", "get.test", "ts", "src/get.test.ts"] {
            assert!(!k.shapes.contains(not), "{not}");
        }
        for shape in ["handlers/ge", "get.te", "pkg/src/hand", "g"] {
            assert!(k.continued(shape), "{shape}");
        }
        for not in ["et.test.ts", "andlers", "src/get"] {
            assert!(!k.continued(not), "{not}");
        }
        let mut dirs: Vec<&str> = k.dirs.iter().copied().collect();
        dirs.sort();
        assert_eq!(dirs, ["", "pkg", "pkg/src", "pkg/src/handlers"]);
    }

    #[cfg(unix)]
    #[test]
    fn links_below_a_directory_and_on_a_place() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::create_dir_all(root.join("svc/a/testdata/deep")).unwrap();
        std::fs::create_dir_all(root.join("shared")).unwrap();
        assert!(!has_link_below(root, "svc/a"));
        assert!(!has_link_on(
            root,
            "svc",
            "shared/x.json",
            &mut Default::default()
        ));
        std::os::unix::fs::symlink("../../../../shared", root.join("svc/a/testdata/deep/data"))
            .unwrap();
        assert!(has_link_below(root, "svc/a"));
        assert!(!has_link_below(root, "shared"));
        std::os::unix::fs::symlink("../shared", root.join("svc/shared")).unwrap();
        assert!(has_link_on(
            root,
            "svc",
            "shared/x.json",
            &mut Default::default()
        ));
        assert!(!has_link_on(
            root,
            "",
            "shared/x.json",
            &mut Default::default()
        ));
    }

    #[test]
    fn ancestors() {
        assert_eq!(ancestor("a/b/c", 0), "a/b/c");
        assert_eq!(ancestor("a/b/c", 2), "a");
        assert_eq!(ancestor("a/b/c", 9), "");
    }

    #[test]
    fn a_name_longer_than_a_source_string_is_not_indexed() {
        let long = "n".repeat(facts::MAX_LEN + 8);
        let path = format!("dir/{long}");
        let changes = [Change::new(ChangeKind::Modified, path)];
        let k = Keys::of(&changes);
        assert!(!k.exhausted);
        assert!(k.shapes.contains("dir"));
        assert!(k.shapes.iter().all(|s| s.len() <= facts::MAX_LEN));
        assert!(k.continued(&"n".repeat(8)));
    }

    #[test]
    fn a_path_past_the_segment_budget_selects_conservatively() {
        let path = std::iter::repeat_n("a", KEY_SEGMENT_BUDGET + 1)
            .collect::<Vec<_>>()
            .join("/");
        let changes = [Change::new(ChangeKind::Modified, path)];
        let k = Keys::of(&changes);
        assert!(k.exhausted);
        assert!(k.shapes.is_empty());
        assert!(k.suffixes.is_empty());
    }

    #[test]
    fn shared_directories_still_name_their_files() {
        let changes = [
            Change::new(ChangeKind::Modified, "pkg/src/a.ts"),
            Change::new(ChangeKind::Added, "pkg/src/b.ts"),
        ];
        let k = Keys::of(&changes);
        assert!(!k.exhausted);
        assert!(k.shapes.contains("pkg/src"));
        assert!(k.shapes.contains("src/a.ts"));
        assert!(k.shapes.contains("src/b.ts"));
        assert_eq!(k.files.get("pkg/src").map(Vec::len), Some(2));
    }

    #[test]
    fn a_manifest_read_as_data_is_a_data_file() {
        use turborepo_trace_graph::{MemGraph, Phase};
        let mut b = MemGraph::builder();
        let pkg = b.file("pkg/package.json");
        let reader = b.file("pkg/src/load.ts");
        let only = b.file("other/package.json");
        let tool = b.file("other/src/index.ts");
        let configured = b.file("cfg/package.json");
        let runner = b.file("cfg/src/test.ts");
        let routes = b.file("pkg/data/routes.json");
        let app = b.file("pkg/src/app.ts");
        let attr = |k| EdgeAttr::new(k, Phase::Runtime, RefFlags::NONE);
        b.add_edge_raw(reader, Some(pkg), attr(RefKind::FsRead), 0, None, None);
        b.add_edge_raw(tool, Some(only), attr(RefKind::Manifest), 0, None, None);
        b.add_edge_raw(
            runner,
            Some(configured),
            attr(RefKind::FsRead).config(),
            0,
            None,
            None,
        );
        b.add_edge_raw(app, Some(routes), attr(RefKind::FsRead), 0, None, None);
        let g = b.build().unwrap();
        let engine = Engine::new(&g);
        let paths: Vec<&str> = data_nodes(&g, &engine)
            .into_iter()
            .map(|i| g.path(NodeId(i)))
            .collect();
        assert!(paths.contains(&"pkg/package.json"), "{paths:?}");
        assert!(paths.contains(&"pkg/data/routes.json"), "{paths:?}");
        assert!(!paths.contains(&"other/package.json"), "{paths:?}");
        assert!(!paths.contains(&"cfg/package.json"), "{paths:?}");
        assert_eq!(unreadable_fact("pkg/package.json"), UNANALYZED);
        assert!(unreadable_fact("pkg/data/routes.json").is_empty());
    }

    #[test]
    fn an_embedded_library_root_still_selects_the_dependent_crate() {
        use turborepo_trace_graph::{Effect, MemGraph, Origin, Phase, UncertaintyKind};
        let mut b = MemGraph::builder();
        let loader = b.package("loader", None, "loader");
        let report = b.package("report", None, "report");
        let other = b.package("other", None, "other");
        b.add_file("loader/Cargo.toml", loader, None, false);
        b.add_file("report/Cargo.toml", report, None, false);
        b.add_file("other/Cargo.toml", other, None, false);
        let lib = b.add_file("loader/src/lib.rs", loader, Some("rust"), false);
        b.uncertainty(lib, UncertaintyKind::ComputedSpecifier, 4, "path")
            .uncertainty_class(Effect::Read, Origin::Param);
        let dep = b.add_file("report/src/lib.rs", report, Some("rust"), false);
        let embed = b.add_file("other/tests/embed.rs", other, Some("rust"), false);
        let alone = b.add_file("other/src/lib.rs", other, Some("rust"), false);
        let attr = |k| EdgeAttr::new(k, Phase::Runtime, RefFlags::NONE);
        b.add_edge_raw(dep, Some(lib), attr(RefKind::Package), 0, None, None);
        b.add_edge_raw(
            embed,
            Some(lib),
            EdgeAttr::new(RefKind::Embed, Phase::Build, RefFlags::NONE),
            0,
            None,
            None,
        );
        let g = b.build().unwrap();
        let engine = Engine::new(&g);
        let only: Vec<&str> = crate::rustnames::test_modules(&engine)
            .iter()
            .map(|n| g.path(n))
            .collect();
        assert!(
            !only.contains(&"loader/src/lib.rs"),
            "library root classified as test-only: {only:?}"
        );
        let mut ix = NameIndex::new();
        ix.add_shape(lib, "schemas/job.json", 2);
        let entries = NodeSet::from_iter_in(g.node_count(), [dep, alone]);
        let opts = AffectedOptions::default()
            .named(true)
            .named_in_package(false);
        let selected: Vec<&str> = engine
            .named_affected(
                &ix,
                &[Change::new(ChangeKind::Modified, "loader/schemas/job.json")],
                &entries,
                None,
                &opts,
                &|_| Vec::new(),
                &|_| None,
            )
            .iter()
            .map(|r| g.path(r.entry))
            .collect();
        assert_eq!(selected, ["report/src/lib.rs"]);
    }
}
