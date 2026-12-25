//! Per-file reference resolution and successor expansion, plus the parallel
//! traversal scheduler (`traversal`, behind the `trace-mode` feature).

use std::{collections::HashSet, path::Path, sync::Arc};

use crate::{
    Edge, EdgeMark, FileId, RawRef, RefFlags, RefKind, ResolveCx, Target, Uncertainty,
    UncertaintyKind, trace::Shared,
};

#[cfg(feature = "trace-mode")]
mod traversal;

#[cfg(feature = "trace-mode")]
pub(crate) use traversal::{FileNode, INCLUDED, PARSED, Run};

/// The real path of a file plus the symlinks crossed to reach it, from
/// [`Shared::realize`].
#[derive(Debug)]
pub(crate) struct Realized {
    pub real: FileId,
    pub links: Vec<FileId>,
}

/// The result of [`Shared::resolve_refs`]: edges with their successors
/// (parallel vectors) and, when recording, the edge range and observations of
/// each reference.
#[derive(Debug, Default)]
pub(crate) struct Resolved {
    pub edges: Vec<Edge>,
    pub succ: Vec<Vec<FileId>>,
    pub links: Vec<Vec<FileId>>,
    pub groups: Vec<RefGroup>,
}

/// The edges one reference produced and what its resolution observed (graph
/// mode).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefGroup {
    /// Index of the reference in the file's extraction order, or `None` for the
    /// file-level edges ([`crate::Resolver::file_edges`]).
    pub ref_index: Option<u32>,
    /// The reference's edges: a range into [`crate::FileAnalysis::edges`].
    pub edges: std::ops::Range<usize>,
    /// Filesystem observations of the resolution.
    pub observations: crate::record::Observations,
}

impl Shared {
    /// Resolves the references of one file (in extraction order) and computes
    /// the successors of every edge. With `record`, each reference, and the
    /// file-level edges, is resolved inside its own [`crate::record`] frame
    /// and reported as a [`RefGroup`].
    pub(crate) fn resolve_refs(
        &self,
        file: FileId,
        path: &Path,
        li: usize,
        refs: &[RawRef<'_>],
        record: bool,
    ) -> Resolved {
        let mut out = Resolved::default();
        let Some(resolver) = self.resolvers.get(li) else {
            return out;
        };
        let opts = &self.options;
        let from_dir = path.parent().unwrap_or(Path::new("/"));
        let rcx = ResolveCx {
            from_path: path,
            from_dir,
            options: opts,
            fs: &self.fs,
            interner: &self.interner,
        };

        let edges = &mut out.edges;
        edges.reserve(refs.len());
        let mut seen_manifests = HashSet::new();
        for (index, r) in refs.iter().enumerate() {
            if !opts.phase.allows(r.phase)
                || (r.flags.contains(RefFlags::TYPE_ONLY) && !opts.include_types)
            {
                continue;
            }
            let frame = record.then(crate::record::start);
            let first = edges.len();
            let res = resolver.resolve(r, file, &rcx);
            let uncertainty = res.uncertainty.or_else(|| r.uncertainty.clone());
            let spec: Box<str> = r.spec.to_string().into();
            let mut targets = res.targets.into_iter().peekable();
            if targets.peek().is_none() && !res.none {
                let u = uncertainty.clone().unwrap_or_else(|| {
                    Uncertainty::new(
                        UncertaintyKind::UnresolvedSpecifier,
                        r.span,
                        format!("cannot resolve {spec}"),
                    )
                });
                edges.push(Edge {
                    from: file,
                    to: Target::Unresolved,
                    kind: r.kind,
                    phase: r.phase,
                    flags: r.flags,
                    span: r.span,
                    spec: spec.clone(),
                    mark: EdgeMark::None,
                    request: None,
                    uncertainty: Some(u),
                });
            }
            for to in targets.filter(|_| !res.none) {
                edges.push(Edge {
                    from: file,
                    to,
                    kind: r.kind,
                    phase: r.phase,
                    flags: r.flags,
                    span: r.span,
                    spec: spec.clone(),
                    mark: EdgeMark::None,
                    request: None,
                    uncertainty: uncertainty.clone(),
                });
            }
            for m in res.manifests {
                if seen_manifests.insert(m) {
                    edges.push(Edge {
                        from: file,
                        to: Target::File(m),
                        kind: RefKind::Manifest,
                        phase: r.phase,
                        flags: RefFlags::empty(),
                        span: r.span,
                        spec: spec.clone(),
                        mark: EdgeMark::None,
                        request: None,
                        uncertainty: None,
                    });
                }
            }
            for mut x in res.extra {
                if let Some(u) = &mut x.uncertainty
                    && u.span == crate::Span::DUMMY
                {
                    u.span = r.span;
                }
                let phase = x.phase.unwrap_or(r.phase);
                if !opts.phase.allows(phase) {
                    continue;
                }
                if x.kind == RefKind::Manifest
                    && let Target::File(m) = x.target
                    && !seen_manifests.insert(m)
                {
                    continue;
                }
                edges.push(Edge {
                    from: file,
                    to: x.target,
                    kind: x.kind,
                    phase,
                    flags: r.flags | x.flags,
                    span: r.span,
                    spec: x.spec,
                    mark: x.mark,
                    request: None,
                    uncertainty: x.uncertainty,
                });
            }
            for e in &mut edges[first..] {
                let (succ, links) = self.successors(e);
                out.succ.push(succ);
                out.links.push(links);
            }
            if let Some(frame) = frame {
                let mut observations = frame.finish();
                observations.dedup();
                out.groups.push(RefGroup {
                    ref_index: Some(index as u32),
                    edges: first..edges.len(),
                    observations,
                });
            }
        }

        // Edges of the file as a whole (its own package scope, special cases).
        let frame = record.then(crate::record::start);
        let first = edges.len();
        for x in resolver.file_edges(file, &rcx) {
            let phase = x.phase.unwrap_or_else(|| x.kind.default_phase());
            if !opts.phase.allows(phase) {
                continue;
            }
            if x.kind == RefKind::Manifest
                && let Target::File(m) = x.target
                && !seen_manifests.insert(m)
            {
                continue;
            }
            edges.push(Edge {
                from: file,
                to: x.target,
                kind: x.kind,
                phase,
                flags: x.flags,
                span: crate::Span::DUMMY,
                spec: x.spec,
                mark: x.mark,
                request: None,
                uncertainty: x.uncertainty,
            });
        }
        for e in &mut edges[first..] {
            let (succ, links) = self.successors(e);
            out.succ.push(succ);
            out.links.push(links);
        }
        if let Some(frame) = frame {
            let mut observations = frame.finish();
            observations.dedup();
            out.groups.push(RefGroup {
                ref_index: None,
                edges: first..edges.len(),
                observations,
            });
        }
        out
    }

    /// Concrete files reached through `edge`, plus the symlinks crossed to
    /// reach them.
    ///
    /// Rewrites the edge target to real paths, so graph nodes are real files
    /// (pnpm layouts resolve to `node_modules/.pnpm/...`). Expands
    /// directory targets, marking the edge
    /// [`UncertaintyKind::PatternTooBroad`] if the expansion hits the glob
    /// limit. [`crate::fs::is_pseudo_fs`] for a path outside the base. The
    /// files of the tree are files wherever the tree is: a checkout on a
    /// RAM disk (`/dev/shm/ci/repo`) is below `/dev`, and every edge into
    /// it would have no successor.
    fn pseudo_fs(&self, path: &Path) -> bool {
        !path.starts_with(&self.options.base) && crate::fs::is_pseudo_fs(path)
    }

    fn successors(&self, edge: &mut Edge) -> (Vec<FileId>, Vec<FileId>) {
        // Kernel pseudo-filesystems are never part of a deployment or a build input; do
        // not even resolve their links (`/proc/self`).
        if let Target::File(id) | Target::Dir(id) = &edge.to
            && self.pseudo_fs(&self.interner.path(*id))
        {
            return (Vec::new(), Vec::new());
        }
        let mut links = Vec::new();
        let succ = match &mut edge.to {
            Target::File(id) => {
                *id = self.realize_into(*id, &mut links);
                vec![*id]
            }
            Target::Glob { matches, .. } => {
                matches.retain(|m| !self.pseudo_fs(&self.interner.path(*m)));
                for m in matches.iter_mut() {
                    *m = self.realize_into(*m, &mut links);
                }
                // A link and its target may both match.
                let mut seen = HashSet::new();
                matches.retain(|m| seen.insert(*m));
                matches.clone()
            }
            Target::Dir(id) => {
                *id = self.realize_into(*id, &mut links);
                let dir = self.interner.path(*id);
                // `.git` is not part of the tree: nothing below it is a dependency, and
                // how many files it holds says nothing about the repository.
                let (files, truncated) = if self.fs.is_repository_metadata(&dir) {
                    (Vec::new(), false)
                } else {
                    self.fs.walk_files(&dir, self.options.max_glob)
                };
                if truncated && edge.uncertainty.is_none() {
                    let u = Uncertainty::new(
                        UncertaintyKind::PatternTooBroad,
                        edge.span,
                        format!(
                            "directory {} has more than {} files; truncated",
                            dir.display(),
                            self.options.max_glob
                        ),
                    );
                    // A data read (not a module load) of the directory reads contents below
                    // it only: covered (see `Uncertainty::scope`).
                    let data = matches!(
                        edge.kind,
                        crate::RefKind::Asset | crate::RefKind::FsRead | crate::RefKind::FsReadDir
                    );
                    edge.uncertainty = Some(if data && edge.flags.contains(RefFlags::NAMES) {
                        // Names only: the `**` membership the walk recorded covers every
                        // path that can appear or disappear, and contents are not observed.
                        Uncertainty::new(
                            UncertaintyKind::PartialSpecifier,
                            edge.span,
                            format!(
                                "{}; names only, covered by the directory membership",
                                u.detail
                            ),
                        )
                    } else if data {
                        u.with_scope(crate::UncertaintyScope::below(dir.to_path_buf()))
                    } else {
                        u
                    });
                }
                let mut seen = HashSet::new();
                files
                    .iter()
                    .map(|p| self.realize_into(self.interner.intern(p), &mut links))
                    .filter(|id| seen.insert(*id))
                    .collect()
            }
            Target::Builtin(_) | Target::External(_) | Target::Unresolved => Vec::new(),
        };
        links.sort_unstable();
        links.dedup();
        (succ, links)
    }

    /// [`Shared::realize`], appending the links crossed to `links`.
    fn realize_into(&self, file: FileId, links: &mut Vec<FileId>) -> FileId {
        let r = self.realize(file);
        links.extend_from_slice(&r.links);
        r.real
    }

    /// The real path of `file` and the symlinks crossed to get there
    /// (`readlink` only for entries `d_type` reports as links). Records
    /// each link's target in [`Shared::symlinks`]. Cached per file.
    pub(crate) fn realize(&self, file: FileId) -> Arc<Realized> {
        if let Some(r) = self.real.get(&file) {
            return Arc::clone(&r);
        }
        let path = self.interner.path(file);
        // Memoized per file, so recording here would depend on which file got here
        // first.
        let rp = if self.fs.records() {
            crate::record::pause(|| self.link_resolver.resolve(&self.fs, &path))
        } else {
            self.link_resolver.resolve(&self.fs, &path)
        };
        let real = if *rp.path == *path {
            file
        } else {
            self.interner.intern(&rp.path)
        };
        let mut links = Vec::with_capacity(rp.links.len());
        for (link, target) in &rp.links {
            let l = self.interner.intern(link);
            #[cfg(feature = "trace-mode")]
            {
                let t = self.interner.intern(target);
                self.symlinks.insert(l, t);
            }
            #[cfg(not(feature = "trace-mode"))]
            let _ = target;
            if !links.contains(&l) {
                links.push(l);
            }
        }
        let r = Arc::new(Realized { real, links });
        Arc::clone(&self.real.entry(file).or_insert(r))
    }
}
