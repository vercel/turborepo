//! The library entry point: [`Tracer`], built with [`TracerBuilder`].
//!
//! Graph mode runs through [`Tracer::analyze`]. The file-following traversal
//! (`Tracer::trace` and `Trace`) lives in `result`, behind the `trace-mode`
//! feature.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use dashmap::DashMap;

use crate::{
    Externals, FileId, PhaseFilter, RawRef, TraceOptions, Uncertainty,
    fs::{DirCache, DirCacheStats, LinkResolver, normalize},
    intern::PathInterner,
    lang::{
        EnvRoot, ExtractCx, LangId, Language, LanguageSet, PackageIdentity, ProjectCx, RefSink,
        Resolver,
    },
    sched::Realized,
};
#[cfg(feature = "trace-mode")]
use crate::{glob::GlobSet, sched::FileNode};

#[cfg(feature = "trace-mode")]
mod result;

#[cfg(feature = "trace-mode")]
pub use result::{Trace, TraceStats, WhyStep, WhyVia};

/// Errors from building a tracer or running a trace.
#[derive(Debug, thiserror::Error)]
pub enum TraceError {
    /// An entry does not exist.
    #[error("entry not found: {0}")]
    EntryNotFound(PathBuf),
    /// An entry exists but is not a regular file.
    #[error("entry is not a file: {0}")]
    EntryNotFile(PathBuf),
    /// A requested option is not implemented yet.
    #[error("not yet implemented: {0}")]
    NotImplemented(&'static str),
    /// The thread pool could not be created.
    #[error("cannot create thread pool: {0}")]
    ThreadPool(String),
    /// An I/O error, such as failing to read the current directory.
    #[error("{context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// The underlying error.
        source: std::io::Error,
    },
}

/// Configures a [`Tracer`]. Obtain one with [`Tracer::builder`].
#[derive(Default)]
pub struct TracerBuilder {
    options: TraceOptions,
    langs: Vec<Arc<dyn Language>>,
    record: bool,
    hidden: Option<PathBuf>,
    hidden_name: Option<String>,
}

impl std::fmt::Debug for TracerBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TracerBuilder")
            .field("options", &self.options)
            .field(
                "langs",
                &self.langs.iter().map(|l| l.id()).collect::<Vec<_>>(),
            )
            .field("record", &self.record)
            .finish()
    }
}

impl TracerBuilder {
    /// Replaces all options.
    pub fn options(mut self, options: TraceOptions) -> Self {
        self.options = options;
        self
    }

    /// Output base directory (default: the runtime working directory).
    pub fn base(mut self, base: impl Into<PathBuf>) -> Self {
        self.options.base = base.into();
        self
    }

    /// Runtime working directory for cwd-relative reads (default: the base
    /// directory).
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.options.cwd = cwd.into();
        self
    }

    /// Which phases to include (default: all).
    pub fn phase(mut self, phase: PhaseFilter) -> Self {
        self.options.phase = phase;
        self
    }

    /// Include type-only references (default: false).
    pub fn include_types(mut self, yes: bool) -> Self {
        self.options.include_types = yes;
        self
    }

    /// Cap on glob and directory expansion (default: 1000).
    pub fn max_glob(mut self, n: usize) -> Self {
        self.options.max_glob = n;
        self
    }

    /// Adds an ignore glob.
    pub fn ignore(mut self, glob: impl Into<String>) -> Self {
        self.options.ignore.push(glob.into());
        self
    }

    /// Sets resolution conditions.
    pub fn conditions<S: Into<String>>(mut self, c: impl IntoIterator<Item = S>) -> Self {
        self.options.conditions = c.into_iter().map(Into::into).collect();
        self
    }

    /// Resolve every condition a package defines, in addition to the configured
    /// ones (default: false).
    pub fn all_conditions(mut self, yes: bool) -> Self {
        self.options.all_conditions = yes;
        self
    }

    /// Sets the build target (see [`crate::Platform::parse`] for accepted
    /// forms).
    pub fn target(mut self, t: impl Into<String>) -> Self {
        self.options.target = Some(t.into());
        self
    }

    /// Sets the target platform explicitly, overriding
    /// [`TracerBuilder::target`].
    pub fn platform(mut self, p: crate::Platform) -> Self {
        self.options.platform = Some(p);
        self
    }

    /// Include files for every target as conditional edges (default: false).
    /// See [`TraceOptions::all_targets`].
    pub fn all_targets(mut self, yes: bool) -> Self {
        self.options.all_targets = yes;
        self
    }

    /// Sets the dependency policy. [`Externals::Stop`] and [`Externals::List`]
    /// are honored by languages whose resolvers classify third-party
    /// packages (JS); others follow.
    pub fn externals(mut self, e: Externals) -> Self {
        self.options.externals = e;
        self
    }

    /// Worker threads; 0 means one per core (default).
    pub fn threads(mut self, n: usize) -> Self {
        self.options.threads = n;
        self
    }

    /// Emit file hashes. Not yet implemented; `build` fails when enabled.
    pub fn hashes(mut self, yes: bool) -> Self {
        self.options.hashes = yes;
        self
    }

    /// Paths outside the base are host paths and are never looked up (default:
    /// false). See [`TraceOptions::confined`].
    pub fn confined(mut self, yes: bool) -> Self {
        self.options.confined = yes;
        self
    }

    /// A directory that is not part of the traced tree: the shared fs cache
    /// hides it ([`DirCache::hide`]). Graph mode passes the graph directory
    /// when it is inside the repository.
    pub fn hide(mut self, dir: Option<&Path>) -> Self {
        self.hidden = dir.map(normalize);
        self
    }

    /// Directories of this name, in the base and below it, are not part of the
    /// traced tree either ([`DirCache::hide_named`]). Graph mode passes
    /// `.turbotrace`, the default name of a graph directory.
    pub fn hide_named(mut self, name: &str) -> Self {
        self.hidden_name = Some(name.to_owned());
        self
    }

    /// Graph mode: the shared fs cache reports observations to
    /// [`crate::record`], so [`Tracer::analyze`] can return probes,
    /// memberships and config reads per reference (default: false). Costs a
    /// little on every fs query; leave it off for `trace`.
    pub fn record(mut self, yes: bool) -> Self {
        self.record = yes;
        self
    }

    /// Registers a language. Earlier languages win extension conflicts.
    pub fn language(self, lang: impl Language) -> Self {
        self.language_arc(Arc::new(lang))
    }

    /// Registers a shared language.
    pub fn language_arc(mut self, lang: Arc<dyn Language>) -> Self {
        self.langs.push(lang);
        self
    }

    /// Validates options, creates resolvers and the thread pool.
    pub fn build(self) -> Result<Tracer, TraceError> {
        let mut options = self.options;
        if options.hashes {
            // TODO: fileHashes. Hash parsed files inline, leaves on a
            // low-priority pool, cache by (dev, inode, size, mtime_ns).
            return Err(TraceError::NotImplemented("file hashes (--hashes)"));
        }
        if options.base.as_os_str().is_empty() {
            options.base = if options.cwd.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                options.cwd.clone()
            };
        }
        if options.cwd.as_os_str().is_empty() {
            options.cwd = options.base.clone();
        }
        // Relative paths in the request are resolved against the other request
        // value when it is absolute.
        if !options.base.is_absolute() && options.cwd.is_absolute() {
            options.base = normalize(&options.cwd.join(&options.base));
        } else {
            options.base = normalize(&options.base);
        }
        if !options.cwd.is_absolute() && options.base.is_absolute() {
            options.cwd = normalize(&options.base.join(&options.cwd));
        } else {
            options.cwd = normalize(&options.cwd);
        }

        let fs = Arc::new(if self.record {
            DirCache::with_recording()
        } else {
            DirCache::new()
        });
        if let Some(h) = &self.hidden {
            fs.hide(h);
        }
        if let Some(n) = &self.hidden_name {
            fs.hide_named(&options.base, n);
        }
        let langs = LanguageSet::new(self.langs);
        let project = ProjectCx {
            options: &options,
            fs: &fs,
        };
        let resolvers: Vec<Box<dyn Resolver>> =
            langs.iter().map(|l| l.resolver(&project)).collect();
        let mut env_roots: Vec<EnvRoot> = resolvers
            .iter()
            .flat_map(|r| r.environment_roots())
            .map(|mut r| {
                r.path = normalize(&r.path);
                r
            })
            .filter(|r| !r.path.as_os_str().is_empty() && r.path != Path::new("/"))
            .collect();
        // Deepest first, so the most specific root names a file.
        env_roots.sort_by(|a, b| {
            b.path
                .as_os_str()
                .len()
                .cmp(&a.path.as_os_str().len())
                .then_with(|| a.cmp(b))
        });
        env_roots.dedup_by(|a, b| a.path == b.path);
        if options.confined {
            fs.confine(&options.base, env_roots.iter().map(|r| r.path.clone()));
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(options.threads)
            .thread_name(|i| format!("turbo-trace-{i}"))
            .build()
            .map_err(|e| TraceError::ThreadPool(e.to_string()))?;
        #[cfg(feature = "trace-mode")]
        let ignore = GlobSet::new(&options.ignore);
        let link_resolver = LinkResolver::new(&options.base);
        Ok(Tracer {
            shared: Shared {
                options,
                langs,
                resolvers,
                env_roots,
                link_resolver,
                fs,
                interner: PathInterner::new(),
                #[cfg(feature = "trace-mode")]
                nodes: DashMap::new(),
                real: DashMap::new(),
                #[cfg(feature = "trace-mode")]
                symlinks: DashMap::new(),
                #[cfg(feature = "trace-mode")]
                ignore,
                pool,
            },
        })
    }
}

/// State shared by all traversals of one tracer.
pub(crate) struct Shared {
    pub options: TraceOptions,
    pub langs: LanguageSet,
    pub resolvers: Vec<Box<dyn Resolver>>,
    /// Environment roots of all resolvers, deepest first.
    pub env_roots: Vec<EnvRoot>,
    pub fs: Arc<DirCache>,
    /// Resolves symlinked path components below the base.
    pub link_resolver: LinkResolver,
    pub interner: PathInterner,
    #[cfg(feature = "trace-mode")]
    pub nodes: DashMap<FileId, Arc<FileNode>>,
    /// Memo for [`Shared::realize`].
    pub real: DashMap<FileId, Arc<Realized>>,
    /// Every symlink encountered: link path to its resolved target (a file or
    /// directory).
    #[cfg(feature = "trace-mode")]
    pub symlinks: DashMap<FileId, FileId>,
    #[cfg(feature = "trace-mode")]
    pub ignore: GlobSet,
    pub pool: rayon::ThreadPool,
}

/// A reusable tracer. Caches (directory listings, interned paths, per-file
/// extraction and resolution results) persist across calls, like nft's
/// reusable `cache`.
///
/// The caches assume the filesystem does not change while the tracer is in use;
/// call [`Tracer::clear_cache`] after changes.
pub struct Tracer {
    pub(crate) shared: Shared,
}

impl std::fmt::Debug for Tracer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tracer")
            .field("options", &self.shared.options)
            .field("langs", &self.shared.langs)
            .finish_non_exhaustive()
    }
}

/// Raw references and diagnostics for one file, from [`Tracer::extract`].
#[derive(Debug)]
pub struct Extraction {
    /// The file's absolute path.
    pub path: PathBuf,
    /// The detected language, or `None` if no language handles the file.
    pub lang: Option<LangId>,
    /// References, in source order as reported by the language.
    pub refs: Vec<RawRef<'static>>,
    /// File-level diagnostics.
    pub diagnostics: Vec<Uncertainty>,
    /// Facts for other files' analyses ([`crate::RefSink::fact`]).
    pub facts: Vec<String>,
}

impl Tracer {
    /// Starts configuring a tracer.
    pub fn builder() -> TracerBuilder {
        TracerBuilder::default()
    }

    /// The effective options (with absolute `base` and `cwd`).
    pub fn options(&self) -> &TraceOptions {
        &self.shared.options
    }

    /// The registered languages.
    pub fn languages(&self) -> &LanguageSet {
        &self.shared.langs
    }

    /// The shared directory cache.
    pub fn fs(&self) -> &DirCache {
        &self.shared.fs
    }

    /// The shared directory cache as a shared handle, for components that route
    /// their own file access through it (test-framework adapters in graph
    /// builds).
    pub fn fs_arc(&self) -> &Arc<DirCache> {
        &self.shared.fs
    }

    /// Interns an absolute, normalized path (for example a [`crate::Base::Dir`]
    /// anchor of a cached extraction).
    pub fn intern(&self, path: &Path) -> FileId {
        self.shared.interner.intern(path)
    }

    /// Resolves the symbolic links of `path`: the real path, its id, and the
    /// links crossed.
    pub fn realize(&self, path: &Path) -> (Arc<Path>, FileId, Vec<FileId>) {
        let r = self.shared.realize(self.shared.interner.intern(path));
        (self.shared.interner.path(r.real), r.real, r.links.clone())
    }

    /// Drops all caches.
    pub fn clear_cache(&self) {
        self.shared.fs.clear();
        self.shared.link_resolver.clear();
        #[cfg(feature = "trace-mode")]
        self.shared.nodes.clear();
        self.shared.real.clear();
        #[cfg(feature = "trace-mode")]
        self.shared.symlinks.clear();
        for r in &self.shared.resolvers {
            r.clear_cache();
        }
    }

    /// Resolves an entry argument to an absolute, normalized path relative to
    /// the tracer's runtime working directory and checks that it is a file.
    fn entry_path(&self, entry: &Path) -> Result<PathBuf, TraceError> {
        let path = normalize(&self.shared.options.cwd.join(entry));
        match self.shared.fs.stat(&path) {
            None => Err(TraceError::EntryNotFound(path)),
            Some(s) if s.kind != crate::fs::FileKind::File => Err(TraceError::EntryNotFile(path)),
            Some(_) => Ok(path),
        }
    }

    /// Extracts raw references from one file without resolving them.
    pub fn extract(&self, file: &Path) -> Result<Extraction, TraceError> {
        let path = self.entry_path(file)?;
        let src = std::fs::read(&path).map_err(|source| TraceError::Io {
            context: format!("cannot read {}", path.display()),
            source,
        })?;
        let langs = &self.shared.langs;
        let lang = langs
            .detect(&path, &src[..src.len().min(512)])
            .and_then(|i| langs.get(i));
        let Some(lang) = lang else {
            return Ok(Extraction {
                path,
                lang: None,
                refs: Vec::new(),
                diagnostics: Vec::new(),
                facts: Vec::new(),
            });
        };
        let id = self.shared.interner.intern(&path);
        let cx = ExtractCx {
            file: id,
            path: &path,
            options: &self.shared.options,
        };
        let mut sink = RefSink::new();
        lang.extract(&src, &cx, &mut sink);
        let facts = sink.take_facts();
        let (refs, diagnostics) = sink.into_parts();
        let refs = refs
            .into_iter()
            .map(|r| RawRef {
                spec: r.spec.into_owned(),
                kind: r.kind,
                base: r.base,
                span: r.span,
                flags: r.flags,
                phase: r.phase,
                uncertainty: r.uncertainty,
            })
            .collect();
        Ok(Extraction {
            path,
            lang: Some(lang.id()),
            refs,
            diagnostics,
            facts,
        })
    }
}

impl Tracer {
    /// The third-party package `path` belongs to according to the registered
    /// languages ([`crate::Resolver::package_identity`]), first match in
    /// registration order.
    pub fn package_identity(&self, path: &Path) -> Option<PackageIdentity> {
        self.shared
            .resolvers
            .iter()
            .find_map(|r| r.package_identity(path, &self.shared.fs))
    }

    /// The third-party package an external target `name` stands for
    /// ([`crate::Resolver::external_identity`]), first match in registration
    /// order.
    pub fn external_identity(&self, name: &str) -> Option<PackageIdentity> {
        self.shared
            .resolvers
            .iter()
            .find_map(|r| r.external_identity(name, &self.shared.fs))
    }

    /// Every language's environment roots, deepest first.
    pub fn environment_roots(&self) -> &[EnvRoot] {
        &self.shared.env_roots
    }

    /// Directory cache counters (not deterministic across warm and cold runs).
    pub fn fs_stats(&self) -> DirCacheStats {
        self.shared.fs.stats()
    }
}
