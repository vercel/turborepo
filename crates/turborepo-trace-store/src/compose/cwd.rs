use std::collections::{HashMap, HashSet};

use turborepo_trace_core::{LangTraits, Phase, RefFlags, RefKind, UncertaintyKind};
use turborepo_trace_graph::{self as q, EdgeAttr, NodeId, NodeSet, Patch};

use super::{Graph, NONE, span_of};
use crate::{
    paths::{join_repo, join_simple},
    shard::{ArchivedBaseRec, ArchivedSpecTok, kind},
};

pub(crate) const MAX_DIR_FILES: usize = 512;

pub(super) const MODULE_EXTS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json", ".node",
];

pub(crate) const RESOLVED_NOTE: &str = "resolved per test from the test runner's working directory";

pub(crate) const RESOLVED_TASK_NOTE: &str = "resolved from the directory of the task that runs it";

pub(super) struct SiteRef {
    pub(super) kind: RefKind,
    pub(super) attr: u16,
    pub(super) specs: Option<Vec<String>>,
    pub(super) line: u32,
    pub(super) unc_span: [u32; 2],
    pub(super) js: bool,
}

pub(super) struct ExtraSite {
    pub node: u32,
    pub specs: Vec<String>,
    pub line: u32,
    pub key: [u32; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PatTok {
    Lit(String),
    Wild,
}

const MAX_PATTERN_PARTS: usize = 8;

enum Runner {
    Entry,
    Task(Vec<String>),
    Mixed(Vec<String>),
    Unknown,
}

struct Site {
    node: u32,
    pkg: String,
    refs: Vec<SiteRef>,
    patterns: Vec<Option<Vec<PatTok>>>,
    reach: NodeSet,
    runner: Runner,
}

#[derive(Default)]
pub(super) struct Resolution {
    pub(super) edges: Vec<u32>,
    pub(super) probes: Vec<String>,
    pub(super) inputs: Vec<String>,
    pub(super) members: Vec<(String, String)>,
}

fn literals(toks: &[ArchivedSpecTok]) -> Option<Vec<String>> {
    match toks {
        [ArchivedSpecTok::Literal(s)] => Some(vec![s.to_string()]),
        [ArchivedSpecTok::Alt(n), rest @ ..] if rest.len() == n.to_native() as usize => rest
            .iter()
            .map(|t| match t {
                ArchivedSpecTok::Literal(s) => Some(s.to_string()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

fn pattern(toks: &[ArchivedSpecTok]) -> Option<Vec<PatTok>> {
    let [ArchivedSpecTok::Pattern(n), parts @ ..] = toks else {
        return None;
    };
    if parts.len() != n.to_native() as usize || parts.len() > MAX_PATTERN_PARTS {
        return None;
    }
    let out: Vec<PatTok> = parts
        .iter()
        .map(|t| match t {
            ArchivedSpecTok::Lit(s) => Some(PatTok::Lit(s.to_string())),
            ArchivedSpecTok::Wild(_) => Some(PatTok::Wild),
            _ => None,
        })
        .collect::<Option<_>>()?;
    matches!(out.first(), Some(PatTok::Lit(_))).then_some(out)
}

fn wild_match(parts: &[PatTok], s: &str) -> bool {
    let n = s.len();
    let mut reached = vec![false; n + 1];
    let mut next = vec![false; n + 1];
    reached[0] = true;
    for part in parts {
        match part {
            PatTok::Lit(l) => {
                next.fill(false);
                for i in 0..=n {
                    if reached[i] && s[i..].starts_with(l.as_str()) {
                        next[i + l.len()] = true;
                    }
                }
            }
            PatTok::Wild => {
                next.fill(false);
                let mut seen = false;
                for i in 0..=n {
                    seen |= reached[i];
                    next[i] = seen && s.is_char_boundary(i);
                }
            }
        }
        std::mem::swap(&mut reached, &mut next);
        if !reached.contains(&true) {
            return false;
        }
    }
    reached[n]
}

fn show_pattern(parts: &[PatTok]) -> String {
    parts
        .iter()
        .map(|p| match p {
            PatTok::Lit(l) => l.as_str(),
            PatTok::Wild => "*",
        })
        .collect()
}

pub(super) fn is_module_kind(k: RefKind) -> bool {
    matches!(
        k,
        RefKind::Require
            | RefKind::DynamicImport
            | RefKind::Import
            | RefKind::Worker
            | RefKind::ChildProcess
    )
}

fn is_guess(detail: &str) -> bool {
    detail.contains("initial value is used") || detail.contains("assumed to be `path.")
}

fn cwd_edge_label(cwd: &str, specs: &str, site: &str, line: u32) -> String {
    format!(
        "cwd {}: {specs} ({site}:{line})",
        if cwd.is_empty() { "." } else { cwd }
    )
}

/// The site file of an edge of the working-directory layer, from its label
/// ([`cwd_edge_label`]): the edge runs from a test, or from the site itself for
/// a file a task runs, to what the site loads in that working directory, so the
/// code that holds the loaded module is the site's. `None` for any other label.
pub fn cwd_edge_site(label: &str) -> Option<&str> {
    let rest = label.strip_prefix("cwd ")?.strip_suffix(')')?;
    let (_, site) = rest.rsplit_once(" (")?;
    let (path, line) = site.rsplit_once(':')?;
    (!path.is_empty() && line.bytes().all(|b| b.is_ascii_digit())).then_some(path)
}

fn join_cwd(cwd: &str, spec: &str) -> Option<String> {
    if let Some(p) = join_repo(cwd, spec) {
        return Some(p);
    }
    if spec.starts_with('/') {
        return None;
    }
    let depth = cwd.split('/').filter(|s| !s.is_empty()).count();
    let seen = turborepo_trace_core::fs::seen_from_elsewhere(Some(depth), spec);
    match seen.readings.as_slice() {
        [reading] => Some(reading.rel.clone()),
        _ => None,
    }
}

pub(crate) const ROOT_RUNNERS: &[&str] = &["jest", "vitest", "pytest"];

fn climb(spec: &str) -> Option<(usize, Vec<&str>)> {
    if spec.starts_with('/') {
        return None;
    }
    let mut up = 0;
    let mut parts: Vec<&str> = Vec::new();
    for c in spec.split('/') {
        match c {
            "" | "." => {}
            ".." if !parts.is_empty() => {
                parts.pop();
            }
            ".." => up += 1,
            c => parts.push(c),
        }
    }
    Some((up, parts))
}

fn climbs_back(spec: &str) -> bool {
    climb(spec).is_some_and(|(up, parts)| up > 0 && parts.len() > up && !parts.contains(&".git"))
}

fn explained(cwd: &str, spec: &str, exists: impl Fn(&str) -> bool) -> Option<String> {
    let (up, parts) = climb(spec)?;
    let dirs: Vec<&str> = cwd.split('/').filter(|s| !s.is_empty()).collect();
    if dirs.is_empty() || dirs.len() < up || parts.len() <= up {
        return None;
    }
    let mut at: Vec<&str> = dirs[..dirs.len() - up].to_vec();
    at.extend(&parts[..up]);
    let at = at.join("/");
    exists(&at).then_some(at)
}

pub(super) fn root_always_by_switch() -> bool {
    turborepo_trace_core::debug::var_os("CWD_EXPLAINED").is_some_and(|v| v == "0")
}

/// A reference whose reading from the repository root was not taken because
/// another directory explains its path ([`explained`]): the checkable side of
/// the assumption ([`Graph::cwd_dropped`], the lint rule `cwd-path-explained`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CwdDropped {
    /// The file that holds the reference (repo-relative).
    pub site: String,
    /// Its line.
    pub line: u32,
    /// The path as written, relative to the working directory.
    pub spec: String,
    /// The directory the path was taken to be written for (repo-relative).
    pub dir: String,
    /// The existing directory the path goes through from there.
    pub at: String,
    /// What the path names from the repository root (repo-relative)...
    pub names: String,
    /// ...when this holds, as the end of a sentence (`the repository is checked
    /// out in a directory called ui`).
    pub when: String,
}

impl CwdDropped {
    fn new(site: &str, line: u32, spec: &str, dir: &str, at: &str) -> Self {
        let seen = turborepo_trace_core::fs::seen_from_elsewhere(Some(0), spec);
        let (names, when) = seen
            .readings
            .first()
            .map(|e| (e.rel.clone(), e.when.clone()))
            .unwrap_or_default();
        CwdDropped {
            site: site.to_owned(),
            line,
            spec: spec.to_owned(),
            dir: dir.to_owned(),
            at: at.to_owned(),
            names,
            when,
        }
    }
}

fn assumed_sentence(site: &str, line: u32, spec: &str, dir: &str, at: &str) -> String {
    let seen = turborepo_trace_core::fs::seen_from_elsewhere(Some(0), spec);
    let (rel, when) = seen
        .readings
        .first()
        .map(|e| (e.rel.as_str(), e.when.as_str()))
        .unwrap_or_default();
    format!(
        "{site}:{line} reads {spec} relative to the working directory; from {dir}/ that path goes \
         through {at}/, which exists, so it is not also read from the repository root, where it \
         would name {rel} if {when}"
    )
}

fn command_subcommand<'a>(text: &'a str, prog: &str) -> Option<&'a str> {
    let mut words = text.split_whitespace();
    for w in &mut words {
        let base = w.rsplit('/').next().unwrap_or(w);
        if base == prog {
            return words.find(|a| !a.starts_with('-'));
        }
    }
    None
}

fn task_runner_by_switch() -> bool {
    turborepo_trace_core::debug::var_os("CWD_TASK_RUNNER").is_none_or(|v| v != "0")
}

impl Graph {
    fn runner_of(
        &self,
        node: u32,
        tests: &HashMap<u32, Vec<&str>>,
        rev: &q::Adjacency,
        runs: q::EdgeFilter,
    ) -> Runner {
        let mut seen = vec![0u8; self.nodes.len()];
        seen[node as usize] = 1;
        let mut stack = vec![(node, false)];
        let mut dirs: Vec<String> = Vec::new();
        let mut entry_reached = false;
        let mut unknown = false;
        while let Some((x, via_hub)) = stack.pop() {
            if tests.contains_key(&x) {
                entry_reached = true;
                continue;
            }
            if x != node && q::GraphView::lang(self, NodeId(x)) == Some("shell") {
                unknown = true;
                continue;
            }
            if x != node && self.is_task(NodeId(x)) && !via_hub {
                let (has_executor, has_compiler) = self.task_command_kinds(NodeId(x));
                if has_executor {
                    match self.task_dirs(NodeId(x)) {
                        Some(d) => {
                            for d in d {
                                if !dirs.contains(&d) {
                                    dirs.push(d);
                                }
                            }
                        }
                        None => unknown = true,
                    }
                    if !has_compiler {
                        continue;
                    }
                }
            }
            let next_via_hub = via_hub
                || matches!(
                    q::GraphView::lang(self, NodeId(x)),
                    Some(crate::tasks::MEMBERS_LANG | crate::tasks::PART_LANG)
                );
            let bit = if next_via_hub { 2 } else { 1 };
            let (srcs, attrs) = rev.neighbors(NodeId(x));
            for (&p, &a) in srcs.iter().zip(attrs) {
                if runs.accepts(a) && (seen[p as usize] & bit) == 0 {
                    seen[p as usize] |= bit;
                    stack.push((p, next_via_hub));
                }
            }
        }
        if unknown {
            return Runner::Unknown;
        }
        if dirs.is_empty() {
            return Runner::Entry;
        }
        if entry_reached {
            return Runner::Mixed(dirs);
        }
        Runner::Task(dirs)
    }

    fn task_command_kinds(&self, n: NodeId) -> (bool, bool) {
        let Some(t) = self.task(n) else {
            return (false, false);
        };
        let mut has_executor = false;
        let mut has_compiler = false;
        for c in t.commands.iter() {
            let rec = c.recognizer.as_ref().map(|r| r.as_str());
            let prog = c.program.as_ref().map(|p| p.as_str());
            let sub = prog.and_then(|p| command_subcommand(c.text.as_str(), p));
            match rec {
                Some("deno") => {
                    if sub == Some("run") {
                        has_executor = true;
                    } else {
                        has_compiler = true;
                    }
                }
                Some("go") => {
                    if sub == Some("run") {
                        has_executor = true;
                    } else {
                        has_compiler = true;
                    }
                }
                Some("node") if prog == Some("bun") && sub == Some("build") => {
                    has_compiler = true;
                }
                Some(
                    "node" | "python" | "bin" | "go-run-generator" | "go-run-tool" | "go-tool",
                ) => {
                    has_executor = true;
                }
                Some("tsc" | "next" | "vite" | "tsup" | "esbuild" | "rollup" | "webpack") => {
                    has_compiler = true;
                }
                _ if super::starts_a_script(prog) => {
                    has_executor = true;
                }
                _ => {}
            }
        }
        (has_executor, has_compiler)
    }

    pub(super) fn walked_files(&self) -> Option<Vec<u8>> {
        let out = self.graph_dir.as_deref()?;
        crate::manifest::read_files_raw(&out.join("store"), self.manifest.files.as_deref()?)
    }

    /// The tests with known working directories, by node: the directories the
    /// test runner may run each in (repository relative, `""` for the
    /// root).
    pub fn tests_with_cwds(&self) -> HashMap<u32, Vec<&str>> {
        self.tests_with_cwds_of(&[])
    }

    /// [`Graph::tests_with_cwds`] for the runs of `frameworks` only (empty, or
    /// with `all`: every framework). A file that two frameworks take for a
    /// test (a jest project in a package, and a vitest project above it whose
    /// patterns match the file too) has one working directory per run: a
    /// runner started for one framework's project is not in the directory
    /// of the other's.
    pub fn tests_with_cwds_of(&self, frameworks: &[String]) -> HashMap<u32, Vec<&str>> {
        let asked =
            |f: &str| frameworks.is_empty() || frameworks.iter().any(|t| t == f || t == "all");
        let mut out: HashMap<u32, Vec<&str>> = HashMap::new();
        for (ni, node) in self.nodes.iter().enumerate() {
            if node.shard == NONE {
                continue;
            }
            let tests = &self.shards[node.shard as usize].get().tests;
            let lo = tests.partition_point(|t| t.file.to_native() < node.file);
            for t in tests[lo..]
                .iter()
                .take_while(|t| t.file.to_native() == node.file)
                .filter(|t| asked(t.framework.as_str()))
            {
                let v = out.entry(ni as u32).or_default();
                for c in t.cwds.iter() {
                    if !v.contains(&c.as_str()) {
                        v.push(c.as_str());
                    }
                }
            }
        }
        for (n, c) in &self.entry_cwds {
            let v = out.entry(*n).or_default();
            if !v.contains(&c.as_str()) {
                v.push(c.as_str());
            }
        }
        out.retain(|_, v| !v.is_empty());
        out
    }

    fn tests_run_from_root(&self) -> HashSet<u32> {
        let mut out = HashSet::new();
        for (ni, node) in self.nodes.iter().enumerate() {
            if node.shard == NONE {
                continue;
            }
            let tests = &self.shards[node.shard as usize].get().tests;
            let lo = tests.partition_point(|t| t.file.to_native() < node.file);
            if tests[lo..]
                .iter()
                .take_while(|t| t.file.to_native() == node.file)
                .any(|t| ROOT_RUNNERS.contains(&t.framework.as_str()))
            {
                out.insert(ni as u32);
            }
        }
        out.extend(self.entry_cwds.iter().map(|(n, _)| *n));
        out
    }

    /// Whether the reading from the repository root of a working-directory path
    /// that climbs above it is taken even where another working directory
    /// of the test explains the path (see the module documentation):
    /// `--strict`, `TURBO_TRACE_DEBUG_CWD_EXPLAINED=0`.
    pub fn set_cwd_root_always(&mut self, always: bool) {
        self.cwd_root_always = always || root_always_by_switch();
    }

    /// Whether a read whose directory cannot be bounded is left open instead of
    /// being resolved with the test that reaches it (see the module
    /// documentation): `--strict`.
    pub fn set_cwd_strict(&mut self, strict: bool) {
        self.cwd_strict = strict;
    }

    /// Where the per-test resolution did not take the reading from the
    /// repository root of a path in `entry`'s closure, because another
    /// working directory of the entry explains the path (see the module
    /// documentation): one sentence each, for `--explain`. Filled
    /// by [`Graph::cwd_patch`].
    pub fn cwd_assumed(&self, entry: NodeId) -> Vec<String> {
        let notes = self
            .cwd_notes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out: Vec<String> = notes
            .iter()
            .filter(|(n, _)| *n == entry.0)
            .map(|(_, s)| s.clone())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Every reference whose reading from the repository root the per-test
    /// resolution did not take because another directory explains the path
    /// (see the module documentation), each once and sorted. Filled by
    /// [`Graph::cwd_patch`].
    pub fn cwd_dropped(&self) -> Vec<CwdDropped> {
        self.cwd_dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Declares the working directories (repo-relative, empty for the root) of
    /// entries that are not tests of a graph framework, so that
    /// [`Graph::cwd_patch`] resolves working-directory-relative references
    /// for them as it does for jest and vitest tests. The caller vouches
    /// that the runner is started in one of them or in the repository root.
    pub fn set_entry_cwds(&mut self, entries: impl IntoIterator<Item = (NodeId, String)>) {
        self.entry_cwds = entries.into_iter().map(|(n, c)| (n.0, c)).collect();
    }

    #[allow(clippy::expect_used)]
    fn cwd_sites(&self) -> (Vec<Site>, HashSet<(u32, [u32; 2])>) {
        let cwd_kind = crate::convert::UNCERTAINTY_KINDS
            .iter()
            .position(|k| *k == UncertaintyKind::CwdDependent)
            .expect("listed kind") as u8;
        let mut sites = Vec::new();
        let mut failed = HashSet::new();
        for (ni, node) in self.nodes.iter().enumerate() {
            if node.shard == NONE {
                continue;
            }
            let a = self.shards[node.shard as usize].get();
            if a.package.kind != kind::FIRST_PARTY {
                continue;
            }
            let f = &a.files[node.file as usize];
            let Some(ex) = f.extraction.as_ref() else {
                continue;
            };
            let js = f
                .lang
                .as_deref()
                .is_some_and(|l| LangTraits::of(l).cwd_pattern_loads);
            let mut refs = Vec::new();
            let mut patterns = Vec::new();
            for r in ex.refs.iter() {
                let Some(u) = r.uncertainty.as_ref() else {
                    continue;
                };
                if !matches!(r.base, ArchivedBaseRec::Cwd) || u.kind != cwd_kind {
                    continue;
                }
                let Some(&k) = RefKind::ALL.get(r.kind as usize) else {
                    continue;
                };
                let unc_span = [u.span[0].to_native(), u.span[1].to_native()];
                let guess = is_guess(u.detail.as_str());
                let specs = literals(&r.spec).filter(|_| !guess);
                let pat = if specs.is_none() && !guess && js && is_module_kind(k) {
                    pattern(&r.spec)
                } else {
                    None
                };
                if specs.is_none() && pat.is_none() {
                    failed.insert((ni as u32, unc_span));
                }
                patterns.push(pat);
                let phase = if r.phase == 0 {
                    Phase::Runtime
                } else {
                    Phase::Build
                };
                refs.push(SiteRef {
                    kind: k,
                    attr: crate::convert::edge_attr(
                        k,
                        phase,
                        RefFlags::from_bits_truncate(r.flags.to_native()),
                    ),
                    specs,
                    line: r.line.to_native(),
                    unc_span,
                    js,
                });
            }
            if !refs.is_empty() {
                sites.push(Site {
                    node: ni as u32,
                    pkg: a.package.root.as_str().trim_matches('/').to_owned(),
                    refs,
                    patterns,
                    reach: NodeSet::new(0),
                    runner: Runner::Entry,
                });
            }
        }
        (sites, failed)
    }

    pub(super) fn resolve_in_cwd(
        &self,
        walked: &[&str],
        cwd: &str,
        r: &SiteRef,
    ) -> Option<Resolution> {
        let is_file = |p: &str| walked.binary_search(&p).is_ok();
        let below = |p: &str| -> &[&str] {
            if p.is_empty() {
                return walked;
            }
            let prefix = format!("{p}/");
            let lo = walked.partition_point(|f| *f < prefix.as_str());
            let n = walked[lo..].partition_point(|f| f.starts_with(prefix.as_str()));
            &walked[lo..lo + n]
        };
        let mut out = Resolution::default();
        let hit = |out: &mut Resolution, p: &str| match self.lookup(p) {
            Some(n) => out.edges.push(n),
            None => out.inputs.push(p.to_owned()),
        };
        for spec in r.specs.as_ref()? {
            let p = join_cwd(cwd, spec)?;
            if is_module_kind(r.kind) {
                if !r.js {
                    return None;
                }
                let mut cands: Vec<String> = vec![p.clone()];
                cands.extend(MODULE_EXTS.iter().map(|e| format!("{p}{e}")));
                let direct = cands.iter().any(|c| is_file(c));
                let manifest = join_simple(&p, "package.json");
                if !direct && is_file(&manifest) {
                    return None;
                }
                let dir = !below(&p).is_empty();
                cands.extend(MODULE_EXTS.iter().map(|e| format!("{p}/index{e}")));
                for c in &cands {
                    if is_file(c) {
                        hit(&mut out, c);
                    } else if !(dir && *c == p) {
                        out.probes.push(c.clone());
                    }
                }
                if !is_file(&manifest) {
                    out.probes.push(manifest);
                }
                continue;
            }
            match r.kind {
                RefKind::FsRead | RefKind::Asset | RefKind::Embed => {
                    if is_file(&p) {
                        hit(&mut out, &p);
                        continue;
                    }
                    let files = below(&p);
                    if files.is_empty() {
                        if p.is_empty() {
                            return None;
                        }
                        out.probes.push(p);
                    } else if files.len() > MAX_DIR_FILES {
                        return None;
                    } else {
                        for f in files {
                            hit(&mut out, f);
                        }
                        out.members.push((p, "**".to_owned()));
                    }
                }
                RefKind::FsReadDir => {
                    if is_file(&p) {
                        hit(&mut out, &p);
                        continue;
                    }
                    if below(&p).is_empty() {
                        if p.is_empty() {
                            return None;
                        }
                        out.probes.push(p.clone());
                    }
                    out.members.push((p, "*".to_owned()));
                }
                _ => return None,
            }
        }
        Some(out)
    }

    fn resolve_pattern_in_cwd(
        &self,
        walked: &[&str],
        cwd: &str,
        parts: &[PatTok],
    ) -> Option<Resolution> {
        let (PatTok::Lit(first), rest) = parts.split_first()? else {
            return None;
        };
        let cut = first.rfind('/')?;
        let dir = join_cwd(cwd, &first[..cut])?;
        if dir.is_empty() || dir == cwd.trim_matches('/') {
            return None;
        }
        let prefix = format!("{dir}/");
        let lo = walked.partition_point(|f| *f < prefix.as_str());
        let n = walked[lo..].partition_point(|f| f.starts_with(prefix.as_str()));
        let files = &walked[lo..lo + n];
        if files.len() > MAX_DIR_FILES {
            return None;
        }
        let mut toks: Vec<PatTok> = Vec::with_capacity(rest.len() + 1);
        if cut + 1 < first.len() {
            toks.push(PatTok::Lit(first[cut + 1..].to_owned()));
        }
        toks.extend(rest.iter().cloned());
        let mut forms = vec![toks.clone()];
        if !matches!(toks.last(), Some(PatTok::Wild)) {
            for tail in MODULE_EXTS
                .iter()
                .map(|e| (*e).to_owned())
                .chain(MODULE_EXTS.iter().map(|e| format!("/index{e}")))
            {
                let mut f = toks.clone();
                f.push(PatTok::Lit(tail));
                forms.push(f);
            }
        }
        let mut out = Resolution::default();
        for f in files {
            let rel = &f[prefix.len()..];
            if forms.iter().any(|form| wild_match(form, rel)) {
                match self.lookup(f) {
                    Some(n) => out.edges.push(n),
                    None => out.inputs.push((*f).to_owned()),
                }
            }
        }
        out.members.push((dir, "**".to_owned()));
        Some(out)
    }

    /// The per-test resolution of working-directory-relative references (see
    /// the module documentation): apply it with
    /// [`turborepo_trace_graph::Patched`].
    pub fn cwd_patch(&self) -> Patch {
        self.cwd_patch_with(&[]).0
    }

    pub(super) fn cwd_patch_with(&self, extra: &[ExtraSite]) -> (Patch, HashSet<(u32, [u32; 2])>) {
        let mut patch = Patch::new();
        let tests = self.tests_with_cwds();
        if tests.is_empty() {
            return (patch, HashSet::new());
        }
        turborepo_trace_core::timing::mark("derive: tests");
        let (mut sites, mut failed) = self.cwd_sites();
        turborepo_trace_core::timing::mark("derive: sites");
        for x in extra {
            let r = SiteRef {
                kind: RefKind::Require,
                attr: crate::convert::edge_attr(RefKind::Require, Phase::Runtime, RefFlags::LAZY),
                specs: Some(x.specs.clone()),
                line: x.line,
                unc_span: x.key,
                js: true,
            };
            match sites.iter_mut().find(|s| s.node == x.node) {
                Some(s) => {
                    s.refs.push(r);
                    s.patterns.push(None);
                }
                None => sites.push(Site {
                    node: x.node,
                    pkg: String::new(),
                    refs: vec![r],
                    patterns: vec![None],
                    reach: NodeSet::new(0),
                    runner: Runner::Entry,
                }),
            }
        }
        if sites.is_empty() {
            return (patch, failed);
        }
        let Some(walked_buf) = self.walked_files() else {
            failed.extend(extra.iter().map(|x| (x.node, x.key)));
            return (patch, failed);
        };
        let walked: Vec<&str> = crate::manifest::files_in(&walked_buf).collect();
        turborepo_trace_core::timing::mark("derive: walked files");
        let n = self.nodes.len() as u32;
        let rev = self.fwd.transpose();
        turborepo_trace_core::timing::mark("derive: transpose");
        let mut stack: Vec<u32> = Vec::new();
        let runs = q::EdgeFilter::ALL.for_uncertainty();
        let task_runner = task_runner_by_switch();
        for s in &mut sites {
            let mut reach = NodeSet::new(n);
            reach.insert(NodeId(s.node));
            stack.clear();
            stack.push(s.node);
            while let Some(x) = stack.pop() {
                let (srcs, attrs) = rev.neighbors(NodeId(x));
                for (&p, &a) in srcs.iter().zip(attrs) {
                    if runs.accepts(a) && reach.insert(NodeId(p)) {
                        stack.push(p);
                    }
                }
            }
            s.reach = reach;
            if task_runner {
                s.runner = self.runner_of(s.node, &tests, &rev, runs);
            }
        }
        turborepo_trace_core::timing::mark("derive: reach");
        let strict = self.cwd_strict;
        let on_site = |runner: &Runner| matches!(runner, Runner::Task(_));
        let unbounded = |runner: &Runner| strict && matches!(runner, Runner::Unknown);
        let mut test_nodes: Vec<u32> = tests.keys().copied().collect();
        test_nodes.sort_unstable();
        let rooted = self.tests_run_from_root();
        let assume = !self.cwd_root_always;
        let mut set_ids: HashMap<(&[&str], bool), u32> = HashMap::new();
        let mut sets: Vec<(&[&str], bool)> = Vec::new();
        let mut set_of: Vec<u32> = vec![u32::MAX; n as usize];
        for &t in &test_nodes {
            let dirs = tests[&t].as_slice();
            let key = (dirs, rooted.contains(&t));
            let id = *set_ids.entry(key).or_insert_with(|| {
                sets.push(key);
                sets.len() as u32 - 1
            });
            set_of[t as usize] = id;
        }
        let exists = |p: &str| {
            if walked.binary_search(&p).is_ok() {
                return true;
            }
            let prefix = format!("{p}/");
            let lo = walked.partition_point(|f| *f < prefix.as_str());
            walked
                .get(lo)
                .is_some_and(|f| f.starts_with(prefix.as_str()))
        };
        let mut notes: Vec<(u32, String)> = Vec::new();
        #[derive(Default)]
        struct Bundle {
            edges: Vec<(u32, u16, u32)>,
            probes: Vec<u32>,
            inputs: Vec<u32>,
            members: Vec<(u32, u32)>,
            through: Vec<u32>,
            assumed: Vec<String>,
            dropped: Vec<CwdDropped>,
        }
        let mut dropped: Vec<CwdDropped> = Vec::new();
        let mut bundles: rustc_hash::FxHashMap<(u32, u32), Bundle> = Default::default();
        let mut resolutions = 0usize;
        let mut work: Vec<(u32, u32)> = Vec::new();
        for (si, s) in sites.iter().enumerate() {
            if on_site(&s.runner) || unbounded(&s.runner) {
                continue;
            }
            for &t in &test_nodes {
                if s.reach.contains(NodeId(t)) {
                    work.push((t, si as u32));
                }
            }
        }
        let mut done: Vec<NodeSet> = sites.iter().map(|_| NodeSet::new(n)).collect();
        let mut entry_resolved: Vec<bool> = vec![false; sites.len()];
        let mut pairs = 0usize;
        while let Some((t, si)) = work.pop() {
            if !done[si as usize].insert(NodeId(t)) {
                continue;
            }
            entry_resolved[si as usize] = true;
            pairs += 1;
            let key = (set_of[t as usize], si);
            let b = match bundles.entry(key) {
                std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    let site = &sites[si as usize];
                    let mut b = Bundle::default();
                    let (dirs, rooted) = sets[key.0 as usize];
                    let implicit = rooted && !dirs.contains(&"");
                    for (r, pat) in site.refs.iter().zip(&site.patterns) {
                        for cwd in dirs.iter().copied().chain(implicit.then_some("")) {
                            let mut at_root: Option<SiteRef> = None;
                            if cwd.is_empty() {
                                let all: Vec<String> = match pat {
                                    Some(p) => match p.first() {
                                        Some(PatTok::Lit(first)) => first
                                            .rfind('/')
                                            .map(|cut| first[..cut].to_owned())
                                            .into_iter()
                                            .collect(),
                                        _ => Vec::new(),
                                    },
                                    None => r.specs.clone().unwrap_or_default(),
                                };
                                let mut kept: Vec<String> = Vec::new();
                                for spec in &all {
                                    let back = climbs_back(spec);
                                    if !back && implicit {
                                        continue;
                                    }
                                    let elsewhere = dirs.iter().any(|d| !d.is_empty());
                                    let by = (back && assume && elsewhere)
                                        .then(|| {
                                            dirs.iter()
                                                .copied()
                                                .chain(std::iter::once(site.pkg.as_str()))
                                                .find_map(|d| {
                                                    explained(d, spec, exists).map(|at| (d, at))
                                                })
                                        })
                                        .flatten();
                                    match by {
                                        Some((dir, at)) => {
                                            b.assumed.push(assumed_sentence(
                                                self.path_of(site.node as usize),
                                                r.line,
                                                spec,
                                                dir,
                                                &at,
                                            ));
                                            b.dropped.push(CwdDropped::new(
                                                self.path_of(site.node as usize),
                                                r.line,
                                                spec,
                                                dir,
                                                &at,
                                            ));
                                        }
                                        None => kept.push(spec.clone()),
                                    }
                                }
                                if kept.len() != all.len() || implicit {
                                    if kept.is_empty() {
                                        continue;
                                    }
                                    if pat.is_none() {
                                        at_root = Some(SiteRef {
                                            kind: r.kind,
                                            attr: r.attr,
                                            specs: Some(kept),
                                            line: r.line,
                                            unc_span: r.unc_span,
                                            js: r.js,
                                        });
                                    }
                                }
                            }
                            resolutions += 1;
                            let res = match pat {
                                Some(p) => self.resolve_pattern_in_cwd(&walked, cwd, p),
                                None => {
                                    self.resolve_in_cwd(&walked, cwd, at_root.as_ref().unwrap_or(r))
                                }
                            };
                            let Some(res) = res else {
                                failed.insert((site.node, r.unc_span));
                                continue;
                            };
                            if !res.edges.is_empty() {
                                let shown = match pat {
                                    Some(p) => show_pattern(p),
                                    None => r.specs.as_deref().unwrap_or_default().join(" | "),
                                };
                                let label = patch.intern(&cwd_edge_label(
                                    cwd,
                                    &shown,
                                    self.path_of(site.node as usize),
                                    r.line,
                                ));
                                b.edges
                                    .extend(res.edges.iter().map(|&x| (x, r.attr, label)));
                            }
                            b.probes.extend(res.probes.iter().map(|x| patch.intern(x)));
                            b.inputs.extend(res.inputs.iter().map(|x| patch.intern(x)));
                            b.members.extend(
                                res.members
                                    .iter()
                                    .map(|(d, x)| (patch.intern(d), patch.intern(x))),
                            );
                        }
                    }
                    b.edges.sort_unstable();
                    b.edges.dedup();
                    b.probes.sort_unstable();
                    b.probes.dedup();
                    b.inputs.sort_unstable();
                    b.inputs.dedup();
                    b.members.sort_unstable();
                    b.members.dedup();
                    for (sj, other) in sites.iter().enumerate() {
                        if b.edges.iter().any(|e| {
                            runs.accepts(EdgeAttr(e.1)) && other.reach.contains(NodeId(e.0))
                        }) {
                            b.through.push(sj as u32);
                        }
                    }
                    slot.insert(b)
                }
            };
            let from = NodeId(t);
            notes.extend(b.assumed.iter().map(|s| (t, s.clone())));
            dropped.extend(b.dropped.iter().cloned());
            for &(x, attr, label) in &b.edges {
                patch.edge_id(from, NodeId(x), EdgeAttr(attr), label);
            }
            for &x in &b.probes {
                patch.probe_id(from, x);
            }
            for &x in &b.inputs {
                patch.input_id(from, x);
            }
            for &(d, x) in &b.members {
                patch.membership_id(from, d, x);
            }
            for &sj in &b.through {
                if !done[sj as usize].contains(from) {
                    work.push((t, sj));
                }
            }
        }
        let mut task_work: Vec<(usize, String)> = Vec::new();
        let mut task_done: Vec<HashSet<String>> = vec![HashSet::new(); sites.len()];
        let mut task_resolved: Vec<bool> = vec![false; sites.len()];
        let mut target_sites: HashMap<u32, Vec<usize>> = HashMap::new();
        for (si, site) in sites.iter().enumerate() {
            match &site.runner {
                Runner::Task(dirs) | Runner::Mixed(dirs) => {
                    for dir in dirs {
                        task_work.push((si, dir.clone()));
                    }
                }
                runner if unbounded(runner) => {
                    failed.extend(site.refs.iter().map(|r| (site.node, r.unc_span)));
                }
                _ => {}
            }
        }
        while let Some((si, dir)) = task_work.pop() {
            if !task_done[si].insert(dir.clone()) {
                continue;
            }
            task_resolved[si] = true;
            let site = &sites[si];
            for (r, pat) in site.refs.iter().zip(&site.patterns) {
                resolutions += 1;
                let res = match pat {
                    Some(p) => self.resolve_pattern_in_cwd(&walked, &dir, p),
                    None => self.resolve_in_cwd(&walked, &dir, r),
                };
                let Some(res) = res else {
                    failed.insert((site.node, r.unc_span));
                    continue;
                };
                if !res.edges.is_empty() {
                    let shown = match pat {
                        Some(p) => show_pattern(p),
                        None => r.specs.as_deref().unwrap_or_default().join(" | "),
                    };
                    let label = patch.intern(&cwd_edge_label(
                        &dir,
                        &shown,
                        self.path_of(site.node as usize),
                        r.line,
                    ));
                    for &x in &res.edges {
                        patch.edge_id(NodeId(site.node), NodeId(x), EdgeAttr(r.attr), label);
                    }
                    if runs.accepts(EdgeAttr(r.attr)) {
                        for &x in &res.edges {
                            let reached = target_sites.entry(x).or_insert_with(|| {
                                sites
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, other)| {
                                        !unbounded(&other.runner) && other.reach.contains(NodeId(x))
                                    })
                                    .map(|(sj, _)| sj)
                                    .collect()
                            });
                            for &sj in &*reached {
                                if !task_done[sj].contains(&dir) {
                                    task_work.push((sj, dir.clone()));
                                }
                            }
                        }
                    }
                }
                for p in &res.probes {
                    let p = patch.intern(p);
                    patch.probe_id(NodeId(site.node), p);
                }
                for f in &res.inputs {
                    let f = patch.intern(f);
                    patch.input_id(NodeId(site.node), f);
                }
                for (d, x) in &res.members {
                    let (d, x) = (patch.intern(d), patch.intern(x));
                    patch.membership_id(NodeId(site.node), d, x);
                }
            }
        }
        if turborepo_trace_core::timing::enabled() {
            turborepo_trace_core::timing::mark(&format!(
                "derive: {pairs} pair(s), {} bundle(s), {resolutions} resolution(s), {} site \
                 file(s)",
                bundles.len(),
                sites.len()
            ));
        }
        let cwd_kind = q::UncertaintyKind::CwdDependent;
        for (si, site) in sites.iter().enumerate() {
            let node = self.nodes[site.node as usize];
            let a = self.shards[node.shard as usize].get();
            let f = &a.files[node.file as usize];
            for u in f.uncertainties.iter() {
                let span = [u.span[0].to_native(), u.span[1].to_native()];
                if crate::convert::query_unc_kind(u.kind) != cwd_kind
                    || u.scope.is_some()
                    || failed.contains(&(site.node, span))
                    || !site.refs.iter().any(|r| r.unc_span == span)
                {
                    continue;
                }
                let detail = a.details[u.detail.to_native() as usize].as_str();
                let note = if task_resolved[si] && !entry_resolved[si] {
                    RESOLVED_TASK_NOTE
                } else {
                    RESOLVED_NOTE
                };
                patch.resolve_for_entries(
                    NodeId(site.node),
                    cwd_kind,
                    u.line.to_native(),
                    span_of(&u.span),
                    &format!("{detail}; {note}"),
                );
            }
        }
        let mut entries = NodeSet::new(n);
        for &t in &test_nodes {
            entries.insert(NodeId(t));
        }
        patch.set_resolved_entries(entries);
        *self
            .cwd_notes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = notes;
        dropped.sort();
        dropped.dedup();
        *self
            .cwd_dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = dropped;
        (patch, failed)
    }
}

#[cfg(test)]
mod pattern_tests {
    use std::time::{Duration, Instant};

    use super::{MODULE_EXTS, PatTok, wild_match};

    fn lit(text: &str) -> PatTok {
        PatTok::Lit(text.to_owned())
    }

    #[test]
    fn a_pattern_matches_literals_and_wildcards() {
        let routes = [
            lit("routes/"),
            PatTok::Wild,
            lit("/"),
            PatTok::Wild,
            lit(".tsx"),
        ];
        let cases: &[(&[PatTok], &str, bool)] = &[
            (&[lit("a.ts")], "a.ts", true),
            (&[lit("a.ts")], "a.tsx", false),
            (&[lit("a.ts")], "", false),
            (&[lit("")], "", true),
            (&[PatTok::Wild], "anything", true),
            (&[PatTok::Wild], "", true),
            (&[lit("./src/"), PatTok::Wild], "./src/routes", true),
            (&[lit("./src/"), PatTok::Wild], "./lib/routes", false),
            (
                &[lit("src/"), PatTok::Wild, lit(".ts")],
                "src/a/b/c.ts",
                true,
            ),
            (
                &[lit("src/"), PatTok::Wild, lit(".ts")],
                "src/a/b/c.js",
                false,
            ),
            (&routes, "routes/a/b.tsx", true),
            (&routes, "routes/a/b/c.tsx", true),
            (&routes, "routes/a/b/c.ts", false),
            (&[lit("a"), PatTok::Wild, lit("a")], "a", false),
            (&[lit("a"), PatTok::Wild, lit("a")], "aa", true),
            (&[lit("a"), PatTok::Wild, lit("a")], "aba", true),
            (&[lit("a"), PatTok::Wild, lit("a")], "ab", false),
            (&[lit("é"), PatTok::Wild, lit("é")], "é-é", true),
            (&[lit("é"), PatTok::Wild, lit("é")], "é", false),
            (&[lit("é"), PatTok::Wild, lit("x")], "éx", true),
            (&[PatTok::Wild, lit("é")], "aé", true),
            (&[PatTok::Wild, lit("é")], "aè", false),
        ];
        for (parts, s, expected) in cases {
            assert_eq!(wild_match(parts, s), *expected, "{parts:?} on {s:?}");
        }
    }

    fn files(files: usize) -> Vec<String> {
        (0..files).map(|i| "a/".repeat(300 + i) + "a").collect()
    }

    #[test]
    fn a_pattern_with_wildcards_matches_a_directory_in_bounded_time() {
        let toks = vec![
            lit("a"),
            PatTok::Wild,
            lit("a"),
            PatTok::Wild,
            lit("a"),
            PatTok::Wild,
        ];
        let forms: Vec<Vec<PatTok>> = MODULE_EXTS
            .iter()
            .map(|e| (*e).to_owned())
            .chain(MODULE_EXTS.iter().map(|e| format!("/index{e}")))
            .map(|tail| {
                let mut form = toks.clone();
                form.push(lit(&tail));
                form
            })
            .collect();
        let paths = files(8);
        let start = Instant::now();
        for rel in &paths {
            for form in &forms {
                assert!(!wild_match(form, rel), "{form:?} on {rel:?}");
            }
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "matching {} path(s) took {elapsed:?}",
            paths.len()
        );
    }
}

#[cfg(test)]
mod root_tests {
    use super::{assumed_sentence, climb, climbs_back, explained};

    #[test]
    fn a_working_directory_explains_a_climb_through_an_existing_directory() {
        assert_eq!(
            climb("../../packages/ui/dist/a.svg"),
            Some((2, vec!["packages", "ui", "dist", "a.svg"]))
        );
        assert_eq!(climb("a/../../b/./c"), Some((1, vec!["b", "c"])));
        assert_eq!(climb("/abs/x"), None);
        assert!(climbs_back("../repo/data/x.json"));
        assert!(climbs_back("../../packages/ui/dist/a.svg"));
        for inside_or_above in ["data/x.json", "../repo", "../..", "../.git/x", "/abs/x"] {
            assert!(!climbs_back(inside_or_above), "{inside_or_above}");
        }
        let dirs = ["packages/ui", "apps/web", "data"];
        let exists = |p: &str| dirs.contains(&p);
        assert_eq!(
            explained("apps/web", "../../packages/ui/dist/a.svg", exists),
            Some("packages/ui".to_owned())
        );
        assert_eq!(explained("packages/a", "../w1/data/x.json", exists), None);
        assert_eq!(
            explained("apps", "../../packages/ui/dist/a.svg", exists),
            None
        );
        assert_eq!(explained("", "../data/x.json", exists), None);
        assert_eq!(
            explained("apps/web/e2e", "../../packages/ui/x", |p| p
                == "apps/packages/ui"),
            Some("apps/packages/ui".to_owned())
        );
        assert_eq!(
            assumed_sentence(
                "apps/web/src/gen.test.js",
                3,
                "../../packages/ui/dist/gen.json",
                "apps/web",
                "packages/ui"
            ),
            "apps/web/src/gen.test.js:3 reads ../../packages/ui/dist/gen.json relative to the \
             working directory; from apps/web/ that path goes through packages/ui/, which exists, \
             so it is not also read from the repository root, where it would name dist/gen.json \
             if the repository is checked out in a directory called packages/ui"
        );
    }
}

#[cfg(test)]
mod label_tests {
    use super::{cwd_edge_label, cwd_edge_site};

    #[test]
    fn the_site_of_a_working_directory_edge_is_read_back_from_its_label() {
        let l = cwd_edge_label("services/a", "./src/routes", "packages/helper/setup.ts", 89);
        assert_eq!(cwd_edge_site(&l), Some("packages/helper/setup.ts"));
        let l = cwd_edge_label("", "a | b (c)", "app/(group)/load.ts", 7);
        assert_eq!(cwd_edge_site(&l), Some("app/(group)/load.ts"));
        assert_eq!(cwd_edge_site("hint turbotrace.toml:3"), None);
        assert_eq!(cwd_edge_site("cwd services/a: ./x"), None);
    }
}
