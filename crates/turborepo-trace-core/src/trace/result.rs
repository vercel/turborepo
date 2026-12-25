//! File-following traversal entry point ([`Tracer::trace`]) and result
//! ([`Trace`]), behind the `trace-mode` feature.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
};

use fixedbitset::FixedBitSet;

use super::{Shared, TraceError, Tracer};
use crate::{
    Edge, FileDiagnostic, FileId, FileReason, ReasonKinds, Target, Uncertainty,
    intern::path_bytes,
    lang::{EnvRoot, LangId},
    sched::{INCLUDED, PARSED, Run},
};

impl Tracer {
    /// Traces from `entries` (relative paths are resolved against the current
    /// directory).
    ///
    /// Builds one shared graph for all entries and computes each entry's
    /// closure. Output order is deterministic and independent of the thread
    /// count.
    ///
    /// Graph nodes are real paths: symlinked components below the base are
    /// resolved, and each symlink crossed is included as a file of its own
    /// (see [`Trace::symlinks`]). An entry given through a symlink is
    /// traced at its real path.
    pub fn trace<P: AsRef<Path>>(&self, entries: &[P]) -> Result<Trace, TraceError> {
        let mut entry_ids = Vec::with_capacity(entries.len());
        let mut entry_links = Vec::with_capacity(entries.len());
        for e in entries {
            let p = self.entry_path(e.as_ref())?;
            let r = self.shared.realize(self.shared.interner.intern(&p));
            if !entry_ids.contains(&r.real) {
                entry_ids.push(r.real);
                entry_links.push(r.links.clone());
            }
        }
        let all_links: Vec<FileId> = entry_links.iter().flatten().copied().collect();
        let run = Run::new(&self.shared);
        run.run(&entry_ids, &all_links);
        Ok(Trace::build(&self.shared, &run, &entry_ids, &entry_links))
    }
}

/// Deterministic counts for one trace.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceStats {
    /// Distinct entries.
    pub entries: usize,
    /// Files in the union of all closures.
    pub files: usize,
    /// Files that were extracted by a language.
    pub parsed_files: usize,
    /// Edges.
    pub edges: usize,
    /// Distinct uncertainty records (edge and file level), as in
    /// [`Trace::uncertainties`].
    pub uncertainties: usize,
}

/// One step of a [`Trace::why`] chain.
#[derive(Copy, Clone, Debug)]
pub struct WhyStep<'t> {
    /// The including file.
    pub from: &'t Path,
    /// The included file.
    pub to: &'t Path,
    /// How.
    pub via: WhyVia<'t>,
}

/// How one file pulls in the next in a [`Trace::why`] chain.
#[derive(Copy, Clone, Debug)]
pub enum WhyVia<'t> {
    /// Through a reference.
    Edge(&'t Edge),
    /// `to` is the symlink target of `from`.
    Symlink,
}

#[derive(Clone, Debug)]
struct Node {
    id: FileId,
    path: Arc<Path>,
    parsed: bool,
    lang: Option<LangId>,
    /// Index into [`Trace::env_roots`] for a file outside the base below an
    /// environment root.
    env_root: Option<u32>,
}

/// Adjacency entry: target node and the edge index (`None` for symlink links).
type Adj = (u32, Option<u32>);

/// The result of [`Tracer::trace`]: a shared graph over all entries with
/// per-entry closures.
///
/// All iteration orders are deterministic: files sort by path bytes, edges by
/// source file path, span, kind and target.
#[derive(Debug)]
pub struct Trace {
    base: PathBuf,
    nodes: Vec<Node>,
    index: HashMap<FileId, u32>,
    /// Paths for every FileId mentioned anywhere (nodes plus ignored targets).
    paths: HashMap<FileId, Arc<Path>>,
    edges: Vec<Edge>,
    diagnostics: Vec<FileDiagnostic>,
    adj: Vec<Vec<Adj>>,
    reasons: Vec<(ReasonKinds, Vec<u32>)>,
    /// `(link node, resolved target)`, sorted by link. The target may be a
    /// directory.
    symlinks: Vec<(u32, Arc<Path>)>,
    entries: Vec<u32>,
    closures: Vec<FixedBitSet>,
    /// Environment roots with at least one file, sorted by name then path, with
    /// their file counts.
    env_roots: Vec<(EnvRoot, usize)>,
}

impl Trace {
    fn build(
        shared: &Shared,
        run: &Run<'_>,
        entry_ids: &[FileId],
        entry_links: &[Vec<FileId>],
    ) -> Trace {
        let interner = &shared.interner;
        let mut nodes: Vec<Node> = run
            .state
            .iter()
            .filter(|kv| *kv.value() & INCLUDED != 0)
            .map(|kv| Node {
                id: *kv.key(),
                path: interner.path(*kv.key()),
                parsed: *kv.value() & PARSED != 0,
                lang: None,
                env_root: None,
            })
            .collect();
        nodes.sort_unstable_by(|a, b| path_bytes(&a.path).cmp(path_bytes(&b.path)));
        let index: HashMap<FileId, u32> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id, i as u32))
            .collect();
        let mut paths: HashMap<FileId, Arc<Path>> =
            nodes.iter().map(|n| (n.id, Arc::clone(&n.path))).collect();

        // Gather edges with their successors and a deterministic sort key.
        let mut gathered: Vec<(Edge, Vec<FileId>, Vec<FileId>)> = Vec::new();
        let mut diagnostics = Vec::new();
        for n in nodes.iter_mut().filter(|n| n.parsed) {
            let Some(fnode) = shared.nodes.get(&n.id).map(|r| Arc::clone(&r)) else {
                continue;
            };
            n.lang = fnode
                .lang
                .and_then(|li| shared.langs.get(li))
                .map(|l| l.id());
            // Reached by a following kind but handled by no language (`.c`, `.s`): a leaf.
            if fnode.lang.is_none() {
                n.parsed = false;
            }
            for u in &fnode.diagnostics {
                diagnostics.push(FileDiagnostic {
                    file: n.id,
                    uncertainty: u.clone(),
                });
            }
            for ((e, succ), links) in fnode.edges.iter().zip(&fnode.succ).zip(&fnode.links) {
                let mut mention = |id: FileId| {
                    paths.entry(id).or_insert_with(|| interner.path(id));
                };
                match &e.to {
                    Target::File(id) | Target::Dir(id) => mention(*id),
                    Target::Glob { matches, .. } => matches.iter().copied().for_each(&mut mention),
                    _ => {}
                }
                succ.iter().copied().for_each(&mut mention);
                links.iter().copied().for_each(&mut mention);
                gathered.push((e.clone(), succ.clone(), links.clone()));
            }
        }
        let key_path = |id: &FileId| path_bytes(&paths[id]).to_vec();
        gathered.sort_by_cached_key(|(e, _, _)| {
            (
                index.get(&e.from).copied(),
                e.span,
                e.kind,
                target_key(&e.to, &key_path),
                e.display_spec().into_owned(),
            )
        });
        // Normalize glob match order by path as well.
        for (e, succ, _) in &mut gathered {
            if let Target::Glob { matches, .. } = &mut e.to {
                matches.sort_by_cached_key(&key_path);
            }
            succ.sort_by_cached_key(&key_path);
        }
        diagnostics.sort_by(|a, b| {
            (index.get(&a.file), a.uncertainty.span, a.uncertainty.kind).cmp(&(
                index.get(&b.file),
                b.uncertainty.span,
                b.uncertainty.kind,
            ))
        });

        // Adjacency and reasons.
        let mut adj: Vec<Vec<Adj>> = vec![Vec::new(); nodes.len()];
        let mut reasons: Vec<(ReasonKinds, Vec<u32>)> =
            vec![(ReasonKinds::empty(), Vec::new()); nodes.len()];
        let link_target = |id: &FileId| shared.symlinks.get(id).map(|t| *t);
        let mut edges = Vec::with_capacity(gathered.len());
        // First edge (in sorted order) reaching each node, for outside-base reports.
        let mut first_ref: Vec<Option<(u32, crate::Span, Box<str>)>> = vec![None; nodes.len()];
        for (ei, (e, succ, links)) in gathered.into_iter().enumerate() {
            if let Some(&from) = index.get(&e.from) {
                for to in succ.iter().chain(&links) {
                    if let Some(&ti) = index.get(to)
                        && first_ref[ti as usize].is_none()
                        && ti != from
                    {
                        first_ref[ti as usize] = Some((from, e.span, e.spec.clone()));
                    }
                }
                // Symlinks crossed: included with reason `resolve`, as nft does.
                let mut via_link = Vec::new();
                for l in &links {
                    if let Some(&li) = index.get(l) {
                        adj[from as usize].push((li, Some(ei as u32)));
                        reasons[li as usize].0 |= ReasonKinds::RESOLVE;
                        reasons[li as usize].1.push(from);
                        via_link.extend(link_target(l));
                    }
                }
                for to in succ {
                    if let Some(&ti) = index.get(&to) {
                        // A file reached through a file symlink hangs off the link, so
                        // `why` shows the link; otherwise it hangs off the referencing file.
                        if !via_link.contains(&to) {
                            adj[from as usize].push((ti, Some(ei as u32)));
                        }
                        reasons[ti as usize].0 |= e.kind.reason();
                        reasons[ti as usize].1.push(from);
                    }
                }
            }
            edges.push(e);
        }
        let mut symlinks = Vec::new();
        for (i, n) in nodes.iter().enumerate() {
            if let Some(t) = link_target(&n.id) {
                let tpath = paths.entry(t).or_insert_with(|| interner.path(t)).clone();
                symlinks.push((i as u32, tpath));
                if let Some(&ti) = index.get(&t) {
                    adj[i].push((ti, None));
                    reasons[ti as usize].0 |= ReasonKinds::RESOLVE;
                    reasons[ti as usize].1.push(i as u32);
                }
            }
        }
        // Links crossed to reach an entry.
        let entry_link_nodes: Vec<Vec<u32>> = entry_links
            .iter()
            .map(|ls| ls.iter().filter_map(|l| index.get(l).copied()).collect())
            .collect();
        for &l in entry_link_nodes.iter().flatten() {
            reasons[l as usize].0 |= ReasonKinds::RESOLVE;
        }
        for a in &mut adj {
            a.sort_unstable();
            a.dedup_by_key(|(to, _)| *to);
        }
        let entries: Vec<u32> = entry_ids
            .iter()
            .filter_map(|id| index.get(id).copied())
            .collect();
        for &e in &entries {
            reasons[e as usize].0 |= ReasonKinds::INITIAL;
        }
        for r in &mut reasons {
            r.1.sort_unstable();
            r.1.dedup();
        }

        // Files outside the base are dropped from `nft`/`list` output: report each
        // once, on the file that first references it (or on itself for entries
        // and symlink targets reached without an edge).
        let base = &shared.options.base;
        let mut outside = false;
        let mut root_hits: Vec<usize> = vec![0; shared.env_roots.len()];
        // Below a language's environment root (site-packages, module cache, cargo
        // registry): expected, reported once per root instead of per file.
        for n in nodes.iter_mut().filter(|n| !n.path.starts_with(base)) {
            if let Some(ri) = shared
                .env_roots
                .iter()
                .position(|r| n.path.starts_with(&r.path))
            {
                root_hits[ri] += 1;
                n.env_root = Some(ri as u32);
            }
        }
        for (i, n) in nodes.iter().enumerate() {
            if n.path.starts_with(base) || n.env_root.is_some() {
                continue;
            }
            outside = true;
            let (file, span, via) = match &first_ref[i] {
                Some((from, span, spec)) => (nodes[*from as usize].id, *span, Some(spec)),
                None => match reasons[i].1.first() {
                    Some(&p) => (nodes[p as usize].id, crate::Span::DUMMY, None),
                    None => (n.id, crate::Span::DUMMY, None),
                },
            };
            let via = via.map(|s| format!(" (via '{s}')")).unwrap_or_default();
            diagnostics.push(FileDiagnostic {
                file,
                uncertainty: Uncertainty::new(
                    crate::UncertaintyKind::OutsideBase,
                    span,
                    format!(
                        "{} is outside the base {}{via}",
                        n.path.display(),
                        base.display()
                    ),
                ),
            });
        }
        if outside {
            diagnostics.sort_by(|a, b| {
                (
                    index.get(&a.file),
                    a.uncertainty.span,
                    a.uncertainty.kind,
                    &a.uncertainty.detail,
                )
                    .cmp(&(
                        index.get(&b.file),
                        b.uncertainty.span,
                        b.uncertainty.kind,
                        &b.uncertainty.detail,
                    ))
            });
        }

        // Compact the roots to those with files, in a stable display order.
        let mut used: Vec<(usize, &EnvRoot)> = shared
            .env_roots
            .iter()
            .enumerate()
            .filter(|(i, _)| root_hits[*i] > 0)
            .collect();
        used.sort_by(|a, b| a.1.cmp(b.1));
        let mut remap = vec![u32::MAX; shared.env_roots.len()];
        for (new, (old, _)) in used.iter().enumerate() {
            remap[*old] = new as u32;
        }
        for n in &mut nodes {
            if let Some(r) = &mut n.env_root {
                *r = remap[*r as usize];
            }
        }
        let env_roots: Vec<(EnvRoot, usize)> = used
            .iter()
            .map(|(i, r)| ((*r).clone(), root_hits[*i]))
            .collect();

        let closures = entry_ids
            .iter()
            .zip(&entry_link_nodes)
            .filter_map(|(id, links)| Some((index.get(id).copied()?, links)))
            .map(|(e, links)| {
                let mut seen = FixedBitSet::with_capacity(nodes.len());
                let mut queue = VecDeque::from([e]);
                seen.insert(e as usize);
                for &l in links {
                    if !seen.put(l as usize) {
                        queue.push_back(l);
                    }
                }
                while let Some(n) = queue.pop_front() {
                    for &(to, _) in &adj[n as usize] {
                        if !seen.put(to as usize) {
                            queue.push_back(to);
                        }
                    }
                }
                seen
            })
            .collect();

        Trace {
            base: shared.options.base.clone(),
            nodes,
            index,
            paths,
            edges,
            diagnostics,
            adj,
            reasons,
            symlinks,
            entries,
            closures,
            env_roots,
        }
    }

    /// Environment roots ([`crate::Resolver::environment_roots`]) that files of
    /// this trace lie in, with the number of such files, sorted by name.
    /// Files outside the base below an environment root get no per-file
    /// [`crate::UncertaintyKind::OutsideBase`] record; output formats
    /// report them per root instead (see [`crate::output`]).
    pub fn environment_roots(&self) -> &[(EnvRoot, usize)] {
        &self.env_roots
    }

    /// The environment root an included file outside the base lies in, if any.
    pub fn environment_root(&self, id: FileId) -> Option<&EnvRoot> {
        let &i = self.index.get(&id)?;
        let r = self.nodes[i as usize].env_root?;
        self.env_roots.get(r as usize).map(|(r, _)| r)
    }

    /// The base directory output paths are relative to.
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// Entry paths, in the order given (duplicates removed).
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &Path> {
        self.entries.iter().map(|&i| &*self.nodes[i as usize].path)
    }

    /// All files in the union of the entry closures, sorted by path.
    pub fn files(&self) -> impl ExactSizeIterator<Item = &Path> {
        self.nodes.iter().map(|n| &*n.path)
    }

    /// The ids of all files, sorted by path.
    pub fn file_ids(&self) -> impl ExactSizeIterator<Item = FileId> + '_ {
        self.nodes.iter().map(|n| n.id)
    }

    /// Files in the closure of the entry at `entry_index`, sorted by path.
    /// Empty if the index is out of range.
    pub fn entry_files(&self, entry_index: usize) -> impl Iterator<Item = &Path> {
        self.closures
            .get(entry_index)
            .into_iter()
            .flat_map(|c| c.ones())
            .map(|i| &*self.nodes[i].path)
    }

    /// Indexes into [`Trace::files`] (file ids in output order) of the closure
    /// of the entry at `entry_index`, ascending. Empty if the index is out
    /// of range.
    pub fn entry_file_indices(&self, entry_index: usize) -> impl Iterator<Item = usize> + '_ {
        self.closures
            .get(entry_index)
            .into_iter()
            .flat_map(|c| c.ones())
    }

    /// The index of `entry` among [`Trace::entries`].
    pub fn entry_index(&self, entry: &Path) -> Option<usize> {
        self.entries
            .iter()
            .position(|&i| &*self.nodes[i as usize].path == entry)
    }

    /// The path of any file id mentioned in this trace.
    pub fn path(&self, id: FileId) -> Option<&Path> {
        self.paths.get(&id).map(|p| &**p)
    }

    /// The id of an included file, by absolute path.
    pub fn file_id(&self, path: &Path) -> Option<FileId> {
        self.node_index(path).map(|i| self.nodes[i as usize].id)
    }

    fn node_index(&self, path: &Path) -> Option<u32> {
        self.nodes
            .binary_search_by(|n| path_bytes(&n.path).cmp(path_bytes(path)))
            .ok()
            .map(|i| i as u32)
    }

    /// Whether the file was extracted by a language (as opposed to a leaf).
    pub fn is_parsed(&self, id: FileId) -> bool {
        self.index
            .get(&id)
            .is_some_and(|&i| self.nodes[i as usize].parsed)
    }

    /// The language that extracted `id`, if any.
    pub fn language(&self, id: FileId) -> Option<LangId> {
        self.index
            .get(&id)
            .and_then(|&i| self.nodes[i as usize].lang)
    }

    /// All edges, sorted.
    pub fn edges(&self) -> &[Edge] {
        &self.edges
    }

    /// File-level diagnostics, sorted.
    pub fn diagnostics(&self) -> &[FileDiagnostic] {
        &self.diagnostics
    }

    /// Every distinct uncertainty record (edges and file diagnostics) with its
    /// file, sorted by file path then span. A record shared by several
    /// edges of one reference (one per target) is listed once, with the
    /// first such edge.
    pub fn uncertainties(&self) -> Vec<(FileId, &Uncertainty, Option<&Edge>)> {
        let mut out: Vec<_> = self
            .edges
            .iter()
            .filter_map(|e| e.uncertainty.as_ref().map(|u| (e.from, u, Some(e))))
            .chain(
                self.diagnostics
                    .iter()
                    .map(|d| (d.file, &d.uncertainty, None)),
            )
            .collect();
        out.sort_by(|a, b| {
            (self.index.get(&a.0), a.1.span, a.1.kind).cmp(&(
                self.index.get(&b.0),
                b.1.span,
                b.1.kind,
            ))
        });
        // A reference with several targets (alternatives) yields one edge per target,
        // all carrying the same record: report it once.
        let mut seen = std::collections::HashSet::new();
        out.retain(|(f, u, _)| seen.insert((*f, *u)));
        out
    }

    /// Why `id` is included: reason kinds and parents (sorted by path).
    pub fn reason(&self, id: FileId) -> Option<FileReason> {
        let &i = self.index.get(&id)?;
        let (kinds, parents) = &self.reasons[i as usize];
        Some(FileReason {
            kinds: *kinds,
            parents: parents.iter().map(|&p| self.nodes[p as usize].id).collect(),
        })
    }

    /// Symlinks among the included files, as `(link, resolved target)`, sorted
    /// by link.
    ///
    /// Every symlink crossed while reaching a file is included: file links and
    /// directory links such as pnpm's `node_modules/foo ->
    /// .pnpm/foo@1.0.0/node_modules/foo`. The target is the link's real
    /// path; for directory links it is not itself a file of the trace.
    pub fn symlinks(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.symlinks
            .iter()
            .map(|(l, t)| (&*self.nodes[*l as usize].path, &**t))
    }

    /// Third-party packages that were not traversed (`--externals stop|list`),
    /// sorted and without duplicates.
    pub fn externals(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self
            .edges
            .iter()
            .filter_map(|e| match &e.to {
                Target::External(name) => Some(&**name),
                _ => None,
            })
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// A shortest chain of inclusions from `entry` to `file` (both absolute
    /// paths), or `None` if `file` is not in `entry`'s closure. An empty
    /// chain means `file == entry`.
    pub fn why(&self, entry: &Path, file: &Path) -> Option<Vec<WhyStep<'_>>> {
        let start = self.node_index(entry)?;
        if !self.entries.contains(&start) {
            return None;
        }
        let goal = self.node_index(file)?;
        let mut pred: Vec<Option<(u32, Option<u32>)>> = vec![None; self.nodes.len()];
        let mut seen = FixedBitSet::with_capacity(self.nodes.len());
        seen.insert(start as usize);
        let mut queue = VecDeque::from([start]);
        while let Some(n) = queue.pop_front() {
            if n == goal {
                break;
            }
            for &(to, via) in &self.adj[n as usize] {
                if !seen.put(to as usize) {
                    pred[to as usize] = Some((n, via));
                    queue.push_back(to);
                }
            }
        }
        if !seen.contains(goal as usize) {
            return None;
        }
        let mut steps = Vec::new();
        let mut cur = goal;
        while cur != start {
            let (from, via) = pred[cur as usize]?;
            steps.push(WhyStep {
                from: &self.nodes[from as usize].path,
                to: &self.nodes[cur as usize].path,
                via: match via {
                    Some(ei) => WhyVia::Edge(&self.edges[ei as usize]),
                    None => WhyVia::Symlink,
                },
            });
            cur = from;
        }
        steps.reverse();
        Some(steps)
    }

    /// Deterministic counts.
    pub fn stats(&self) -> TraceStats {
        TraceStats {
            entries: self.entries.len(),
            files: self.nodes.len(),
            parsed_files: self.nodes.iter().filter(|n| n.parsed).count(),
            edges: self.edges.len(),
            uncertainties: self.uncertainties().len(),
        }
    }

    /// `path` relative to the base, or `None` if it lies outside the base.
    pub fn relative<'p>(&self, path: &'p Path) -> Option<&'p Path> {
        path.strip_prefix(&self.base).ok()
    }
}

/// Sort key for a target: variant rank, then path bytes or name.
fn target_key(t: &Target, key_path: &impl Fn(&FileId) -> Vec<u8>) -> (u8, Vec<u8>) {
    match t {
        Target::File(id) => (0, key_path(id)),
        Target::Dir(id) => (1, key_path(id)),
        Target::Glob { pattern, .. } => (2, pattern.as_bytes().to_vec()),
        Target::Builtin(name) => (3, name.as_bytes().to_vec()),
        Target::External(name) => (4, name.as_bytes().to_vec()),
        Target::Unresolved => (5, Vec::new()),
    }
}
