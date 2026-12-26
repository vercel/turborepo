//! Parallel traversal for file-following trace mode (`trace-mode` feature).
//!
//! One rayon task covers one visit: dedupe, then (for files followed as code)
//! detect the language, read the file into a per-thread reused buffer, extract,
//! resolve and spawn tasks for the successors. Rayon's scope is a work-stealing
//! pool, so idle threads steal pending visits from busy ones.
//!
//! Per-file results ([`FileNode`]) are cached in the tracer, so later `trace()`
//! calls that reach the same files do not read, extract or resolve them again.

use std::{cell::RefCell, io::Read, path::Path, sync::Arc};

use dashmap::DashMap;

use crate::{
    Edge, ExtractCx, FileId, RefSink, Uncertainty, UncertaintyKind, os::OsStrExt, trace::Shared,
};

/// Visit state bits.
pub(crate) const INCLUDED: u8 = 1;
pub(crate) const PARSED: u8 = 2;

/// Read buffers above this capacity are not kept for reuse, so one huge file
/// does not pin memory on a worker thread for the rest of the process.
const MAX_RETAINED_BUF: usize = 16 << 20;

/// Bytes passed to [`crate::Language::sniff`].
const SNIFF_LEN: usize = 512;

thread_local! {
    static READ_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Cached extraction plus resolution result for one file.
#[derive(Debug, Default)]
pub(crate) struct FileNode {
    /// Index of the detected language, if any. `None` means a leaf.
    pub lang: Option<usize>,
    /// Outgoing edges, in extraction order.
    pub edges: Vec<Edge>,
    /// Concrete files reached through each edge (parallel to `edges`): the file
    /// itself, glob matches, or files below a directory. Always real paths
    /// (symlinks resolved).
    pub succ: Vec<Vec<FileId>>,
    /// Symlinks crossed to reach `succ` (parallel to `edges`). They are
    /// included in the output as unparsed files, as nft does.
    pub links: Vec<Vec<FileId>>,
    /// File-level uncertainties (lexer recovery, read errors).
    pub diagnostics: Vec<Uncertainty>,
}

impl Shared {
    /// Returns the cached node for `file`, computing it on first use.
    pub(crate) fn node(&self, file: FileId) -> Arc<FileNode> {
        if let Some(n) = self.nodes.get(&file) {
            return Arc::clone(&n);
        }
        let node = Arc::new(self.compute_node(file));
        // Two concurrent `trace()` calls may compute the same node; keep the first.
        Arc::clone(&self.nodes.entry(file).or_insert(node))
    }

    fn compute_node(&self, file: FileId) -> FileNode {
        let path = self.interner.path(file);
        let by_ext = self.langs.by_extension(&path);
        if by_ext.is_none() && (self.langs.is_empty() || has_extension(&path)) {
            return FileNode::default();
        }

        // Take the buffer out of the thread-local instead of borrowing it, so a
        // resolver that itself uses rayon (and might run another visit on this
        // thread) cannot cause a re-entrant borrow.
        let mut buf = READ_BUF.with(|b| std::mem::take(&mut *b.borrow_mut()));
        buf.clear();
        let node = match read_into(&path, &mut buf) {
            Err(e) => FileNode {
                lang: by_ext,
                diagnostics: vec![Uncertainty::new(
                    UncertaintyKind::ParseIncomplete,
                    crate::Span::DUMMY,
                    format!("cannot read file: {e}"),
                )],
                ..Default::default()
            },
            Ok(()) => {
                let lang = self.langs.detect(&path, &buf[..buf.len().min(SNIFF_LEN)]);
                match lang {
                    Some(li) => self.extract_and_resolve(file, &path, li, &buf),
                    None => FileNode::default(),
                }
            }
        };
        if buf.capacity() <= MAX_RETAINED_BUF {
            READ_BUF.with(|b| *b.borrow_mut() = buf);
        }
        node
    }

    fn extract_and_resolve(&self, file: FileId, path: &Path, li: usize, src: &[u8]) -> FileNode {
        let Some(lang) = self.langs.get(li) else {
            return FileNode::default();
        };
        let cx = ExtractCx {
            file,
            path,
            options: &self.options,
        };
        let mut sink = RefSink::new();
        lang.extract(src, &cx, &mut sink);
        let (refs, diagnostics) = sink.into_parts();
        let resolved = self.resolve_refs(file, path, li, &refs, false);
        FileNode {
            lang: Some(li),
            edges: resolved.edges,
            succ: resolved.succ,
            links: resolved.links,
            diagnostics,
        }
    }

    /// Whether `file` matches an ignore glob.
    fn is_ignored(&self, file: FileId) -> bool {
        if self.ignore.is_empty() {
            return false;
        }
        let path = self.interner.path(file);
        let rel = path.strip_prefix(&self.options.base).unwrap_or(&path);
        let bytes = rel.as_os_str().as_bytes();
        self.ignore
            .matches(bytes.strip_prefix(b"/").unwrap_or(bytes))
    }
}

fn has_extension(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.as_bytes())
        .is_some_and(|n| n.len() > 1 && n[1..].contains(&b'.'))
}

fn read_into(path: &Path, buf: &mut Vec<u8>) -> std::io::Result<()> {
    let mut f = std::fs::File::open(path)?;
    if let Ok(meta) = f.metadata() {
        buf.reserve(usize::try_from(meta.len()).unwrap_or(0));
    }
    f.read_to_end(buf)?;
    Ok(())
}

/// One traversal over the shared tracer state.
pub(crate) struct Run<'t> {
    shared: &'t Shared,
    /// Visit state per file: [`INCLUDED`] and [`PARSED`] bits.
    pub state: DashMap<FileId, u8>,
}

impl<'t> Run<'t> {
    pub(crate) fn new(shared: &'t Shared) -> Self {
        Run {
            shared,
            state: DashMap::new(),
        }
    }

    /// Traverses from `entries` (real paths) until no new files are found.
    /// `entry_links` are symlinks crossed to reach the entries; they are
    /// included unparsed.
    pub(crate) fn run(&self, entries: &[FileId], entry_links: &[FileId]) {
        self.shared.pool.scope(|s| {
            for &e in entries {
                s.spawn(move |s| self.visit(s, e, true, true));
            }
            for &l in entry_links {
                s.spawn(move |s| self.visit(s, l, false, true));
            }
        });
    }

    /// Whether a visit with `parse` would change anything for `file`.
    fn is_new(&self, file: FileId, parse: bool) -> bool {
        let want = if parse { INCLUDED | PARSED } else { INCLUDED };
        self.state.get(&file).is_none_or(|s| *s & want != want)
    }

    fn visit<'s>(&'s self, scope: &rayon::Scope<'s>, file: FileId, parse: bool, is_entry: bool) {
        if !is_entry && self.shared.is_ignored(file) {
            return;
        }
        let need_parse = {
            let mut st = self.state.entry(file).or_insert(0);
            let old = *st;
            *st |= INCLUDED | if parse { PARSED } else { 0 };
            parse && old & PARSED == 0
        };
        if need_parse {
            let node = self.shared.node(file);
            for ((edge, succ), links) in node.edges.iter().zip(&node.succ).zip(&node.links) {
                let follow = edge.kind.follows();
                for &to in succ {
                    if self.is_new(to, follow) {
                        scope.spawn(move |s| self.visit(s, to, follow, false));
                    }
                }
                for &l in links {
                    if self.is_new(l, false) {
                        scope.spawn(move |s| self.visit(s, l, false, false));
                    }
                }
            }
        }
    }
}
