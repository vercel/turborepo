//! File system access for adapters, task sources and recognizers: lexical path
//! normalization, bounded walks, and every existence check, listing and read.
//!
//! All adapter and task file access goes through [`Fsx`], a handle that owns
//! the shared [`DirCache`] (the tracer's), so directories are listed once,
//! reads are cached, and with a recording cache the probes of config discovery
//! (`jest.config.*` next to and above a test, `conftest.py` candidates, a
//! missing `go.work`) and config reads are recorded into the caller's
//! [`crate::record`] frame like resolver probes. A default [`Fsx`] reads
//! through a fresh cache; adapters must not call `std::fs` themselves.
//!
//! With a confined cache ([`DirCache::confine`]: graph mode) a *host path*, one
//! outside the repository such as `/usr/bin/env`, `/tmp/out` or
//! `~/.kube/config` ([`HOME`]), is never looked up: it does not exist for an
//! adapter, and nothing is recorded for it. What a command or a config names
//! there depends on the machine, not on a file of the repository.
//!
//! # The access log
//!
//! A caller that keeps what a computation returned for others (the load of a
//! config, for every file the config is consulted for; the walk that finds a
//! file's config) needs to know everything the result is a function of.
//! [`with_log`] gives it: the [`Log`] of every access through this module while
//! the computation ran, by construction, since there is no other way to the
//! file system from an adapter.
//!
//! - every path that was asked about ([`is_file`], [`is_dir`], [`exists`],
//!   [`read`], [`realpath`]), **whatever the answer**: a path that is there
//!   leaves no record in the cache, and it may go, or come to be of another
//!   kind;
//! - every enumeration, as the directory and a pattern over what is below it:
//!   the entries of one directory ([`read_dir`]: `*`), everything below one
//!   ([`walk_files`], [`walk_dirs`]: `**`), or, for a walk that says which
//!   paths it wants ([`walk_files_matching`], [`expand_glob`]), exactly those.
//!   The record is the listing a graph store keeps for the pair (a path glob,
//!   [`crate::glob::Glob`], over the paths relative to the directory, real
//!   directories only), and the narrowed walks compute their result from the
//!   entries that pattern matches and from nothing else, so the result cannot
//!   change while the listing stays the same;
//! - every symbolic link an entry is or a [`realpath`] crossed: where it leads
//!   is asked about ([`Log::asked`]) or recorded ([`Log::links`]); a narrowed
//!   walk enters a link to a directory where the runner's own glob library does
//!   ([`Links`]);
//! - what a component that an adapter hands the cache to asks of it
//!   ([`direct`]).
//!
//! What a file read contains is recorded by the cache
//! ([`crate::record`]), as before. A computation whose result
//! depends on a part of what it accessed only for some of its consumers says so
//! ([`part`]): the part's accesses are kept apart, under a name, for the caller
//! to hand to those consumers alone.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use crate::{DirCache, fs::EntryKind, glob::Glob};

/// The file-access handle an adapter, task source or recognizer receives in
/// its context.
///
/// It carries the shared [`DirCache`] it reads through. Cloning a handle keeps
/// the same cache.
#[derive(Clone, Debug)]
pub struct Fsx {
    fs: Arc<DirCache>,
}

impl Default for Fsx {
    fn default() -> Self {
        Fsx::new(Arc::new(DirCache::new()))
    }
}

impl Fsx {
    /// A handle that reads through `fs`.
    pub fn new(fs: Arc<DirCache>) -> Self {
        Fsx { fs }
    }

    /// The shared cache this handle reads through.
    pub fn cache(&self) -> Arc<DirCache> {
        Arc::clone(&self.fs)
    }

    /// The cache by reference, for components that ask it themselves.
    pub fn dir_cache(&self) -> &Arc<DirCache> {
        &self.fs
    }

    /// [`local_offset`].
    pub fn local_offset(&self, p: &Path) -> usize {
        self.fs.local_offset(p)
    }

    /// [`base`].
    pub fn base(&self) -> Option<PathBuf> {
        self.fs.base().map(Path::to_path_buf)
    }

    /// [`local`].
    pub fn local<'a>(&self, p: &'a Path) -> &'a Path {
        self.fs.local(p)
    }

    /// [`is_checkout_dir`].
    pub fn is_checkout_dir(&self, p: &Path) -> bool {
        self.fs.confined() && self.fs.local_offset(p) == p.as_os_str().len()
    }

    /// [`in_node_modules`].
    pub fn in_node_modules(&self, p: &Path) -> bool {
        has_marker(self.fs.local(p))
    }

    /// [`direct`].
    pub fn direct<R>(&self, f: impl FnOnce(&Arc<DirCache>) -> R) -> R {
        direct(self, f)
    }

    /// [`read`].
    pub fn read(&self, p: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        read(self, p)
    }

    /// [`read_manifest`].
    pub fn read_manifest(&self, p: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        read_manifest(self, p)
    }

    /// [`read_to_string`].
    pub fn read_to_string(&self, p: impl AsRef<Path>) -> io::Result<String> {
        read_to_string(self, p)
    }

    /// [`is_file`].
    pub fn is_file(&self, p: &Path) -> bool {
        is_file(self, p)
    }

    /// [`is_dir`].
    pub fn is_dir(&self, p: &Path) -> bool {
        is_dir(self, p)
    }

    /// [`exists`].
    pub fn exists(&self, p: &Path) -> bool {
        exists(self, p)
    }

    /// [`dir_identity`].
    pub fn dir_identity(&self, p: &Path) -> PathBuf {
        dir_identity(self, p)
    }

    /// [`realpath`].
    pub fn realpath(&self, p: &Path) -> Option<PathBuf> {
        realpath(self, p)
    }

    /// [`is_link_to_nothing`].
    pub fn is_link_to_nothing(&self, p: &Path) -> bool {
        is_link_to_nothing(self, p)
    }

    /// [`read_dir`].
    pub fn read_dir(&self, dir: &Path) -> Option<Vec<(PathBuf, bool)>> {
        read_dir(self, dir)
    }

    /// [`read_dir_links`].
    pub fn read_dir_links(&self, dir: &Path) -> Option<Vec<(PathBuf, bool, bool)>> {
        read_dir_links(self, dir)
    }

    /// [`canonical_dir`].
    pub fn canonical_dir(&self, p: &Path) -> PathBuf {
        canonical_dir(self, p)
    }

    /// [`walk_files`].
    pub fn walk_files(&self, root: &Path, f: &mut dyn FnMut(&Path)) -> bool {
        walk_files(self, root, f)
    }

    /// [`walk_dirs`].
    pub fn walk_dirs(&self, root: &Path, f: &mut dyn FnMut(&Path)) -> bool {
        walk_dirs(self, root, f)
    }

    /// [`walk_real_dirs`].
    pub fn walk_real_dirs(&self, root: &Path, f: &mut dyn FnMut(&Path)) {
        walk_real_dirs(self, root, f)
    }

    /// [`walk_files_dedup`].
    pub fn walk_files_dedup(
        &self,
        root: &Path,
        prune: &mut dyn FnMut(&Path) -> bool,
        filter: &mut dyn FnMut(&Path) -> Option<RouteFilter>,
        f: &mut dyn FnMut(&Path),
    ) {
        walk_files_dedup(self, root, prune, filter, f)
    }

    /// [`walk_dirs_dedup`].
    pub fn walk_dirs_dedup(
        &self,
        root: &Path,
        prune: &mut dyn FnMut(&Path) -> bool,
        filter: &mut dyn FnMut(&Path) -> Option<RouteFilter>,
        f: &mut dyn FnMut(&Path),
    ) {
        walk_dirs_dedup(self, root, prune, filter, f)
    }

    /// [`walk_real_files`].
    pub fn walk_real_files(&self, root: &Path, f: &mut dyn FnMut(&Path)) {
        walk_real_files(self, root, f)
    }

    /// [`walk_files_matching`].
    pub fn walk_files_matching(&self, root: &Path, pattern: &str, f: &mut dyn FnMut(&Path)) {
        walk_files_matching(self, root, pattern, f)
    }

    /// [`expand_glob`].
    pub fn expand_glob(&self, pattern: &str, dirs: bool, links: Links) -> Vec<PathBuf> {
        expand_glob(self, pattern, dirs, links)
    }

    /// [`is_link`].
    pub fn is_link(&self, p: &Path) -> bool {
        is_link(self, p)
    }

    /// [`first_existing`].
    pub fn first_existing(&self, dir: &Path, names: &[&str]) -> Option<PathBuf> {
        first_existing(self, dir, names)
    }

    /// [`readings`].
    pub fn readings(&self, spelled: &Path) -> Vec<(PathBuf, String)> {
        readings(self, spelled)
    }

    /// [`join_written`].
    pub fn join_written(&self, base: &Path, rel: &str) -> PathBuf {
        join_written(self, base, rel)
    }
}

impl Fsx {
    fn cache_for(&self, p: &Path) -> Result<&Arc<DirCache>, HostPath> {
        if self.fs.is_host_path(p) && !has_marker(self.fs.local(p)) {
            Err(HostPath)
        } else {
            Ok(&self.fs)
        }
    }
}

const MARKER: &str = "node_modules";

fn has_marker(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str() == MARKER)
}

struct HostPath;

fn direct<R>(fsx: &Fsx, f: impl FnOnce(&Arc<DirCache>) -> R) -> R {
    if LOGS.with(|l| l.borrow().is_empty()) {
        return f(&fsx.fs);
    }
    let (r, answers) = crate::fs::answers(|| f(&fsx.fs));
    answered(fsx, &answers);
    r
}

fn answered(fsx: &Fsx, answers: &crate::fs::Answers) {
    let inside = |p: &Path| fsx.cache_for(p).is_ok();
    for p in answers.asked.iter().filter(|p| inside(p)) {
        asked(p);
    }
    for p in answers.read.iter().filter(|p| inside(p)) {
        note(|l| l.read.push(p.clone()));
    }
    for (dir, deep) in answers.listed.iter().filter(|(dir, _)| inside(dir)) {
        listed(dir, if *deep { "**" } else { "*" });
    }
}

thread_local! {
    static CONTENTS: RefCell<Vec<(PathBuf, Vec<u8>)>> = const { RefCell::new(Vec::new()) };
}

/// Runs `f` with `contents` standing for what the files they name contain, on
/// this thread: another revision of a config file, read where the file is
/// (`affected --since` loads the base revision of a changed config this way).
/// Only [`read`] and [`read_to_string`] see them; the files must exist, and
/// listings and existence checks are those of the disk. Nested calls restore
/// the previous contents.
pub fn with_contents<R>(contents: Vec<(PathBuf, Vec<u8>)>, f: impl FnOnce() -> R) -> R {
    struct Restore(Vec<(PathBuf, Vec<u8>)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = std::mem::take(&mut self.0);
            CONTENTS.with(|c| *c.borrow_mut() = prev);
        }
    }
    let contents = contents
        .into_iter()
        .map(|(p, b)| (normalize(&p), b))
        .collect();
    let prev = CONTENTS.with(|c| std::mem::replace(&mut *c.borrow_mut(), contents));
    let _restore = Restore(prev);
    f()
}

fn stand_in(p: &Path) -> Option<Vec<u8>> {
    CONTENTS.with(|c| {
        let c = c.borrow();
        if c.is_empty() {
            return None;
        }
        let p = normalize(p);
        c.iter().find(|(q, _)| *q == p).map(|(_, b)| b.clone())
    })
}

fn read(fsx: &Fsx, p: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let p = p.as_ref();
    if let Some(b) = stand_in(p) {
        return Ok(b);
    }
    match fsx.cache_for(p) {
        Ok(cache) => {
            asked(p);
            cache.read_cached(p).map(|b| b.to_vec())
        }
        Err(HostPath) => Err(io::ErrorKind::NotFound.into()),
    }
}

fn read_manifest(fsx: &Fsx, p: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let p = p.as_ref();
    let view = |b: Vec<u8>| crate::manifest::view(&b).unwrap_or(b);
    if let Some(b) = stand_in(p) {
        return Ok(view(b));
    }
    match fsx.cache_for(p) {
        Ok(cache) => {
            asked(p);
            cache.read_manifest(p).map(|b| b.to_vec())
        }
        Err(HostPath) => Err(io::ErrorKind::NotFound.into()),
    }
}

fn read_to_string(fsx: &Fsx, p: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read(fsx, p)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// What was accessed through this module while a log was open ([`with_log`];
/// see the module docs). Paths are absolute and normalized, in the order of the
/// accesses, possibly repeated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Log {
    /// The paths that were asked about (is it a file, a directory, there at
    /// all; a read), whatever the answer was. The answer is a function of
    /// what is at the path: nothing, a file, a directory.
    pub asked: Vec<PathBuf>,
    /// `(directory, pattern)`: the paths below the directory that match the
    /// pattern were enumerated. The pattern is stored as a string in the
    /// syntax of [`crate::glob::Glob`], over paths relative to the
    /// directory: `*` its own entries, `**` everything below it).
    pub listed: Vec<(PathBuf, String)>,
    /// The symbolic links that a [`realpath`] crossed: where each one leads
    /// decided what was accessed after it.
    pub links: Vec<PathBuf>,
    /// The files that a component which asks the cache itself read
    /// ([`direct`]). (A read through this module is recorded by the cache.)
    pub read: Vec<PathBuf>,
    /// The accesses of the parts of the computation ([`part`]), by name.
    pub parts: Vec<(String, Log)>,
}

impl Log {
    /// Whether nothing was accessed.
    pub fn is_empty(&self) -> bool {
        self.asked.is_empty()
            && self.listed.is_empty()
            && self.links.is_empty()
            && self.read.is_empty()
            && self.parts.iter().all(|(_, p)| p.is_empty())
    }

    /// Appends the accesses of `other` (its parts to the parts of the same
    /// names).
    pub fn extend(&mut self, other: Log) {
        self.asked.extend(other.asked);
        self.listed.extend(other.listed);
        self.links.extend(other.links);
        self.read.extend(other.read);
        for (name, p) in other.parts {
            self.part_mut(&name).extend(p);
        }
    }

    fn part_mut(&mut self, name: &str) -> &mut Log {
        let i = match self.parts.iter().position(|(n, _)| n == name) {
            Some(i) => i,
            None => {
                self.parts.push((name.to_owned(), Log::default()));
                self.parts.len() - 1
            }
        };
        &mut self.parts[i].1
    }
}

thread_local! {
    static LOGS: RefCell<Vec<Log>> = const { RefCell::new(Vec::new()) };
}

fn logged<R>(f: impl FnOnce() -> R) -> (R, Log) {
    struct Close(usize);
    impl Drop for Close {
        fn drop(&mut self) {
            LOGS.with(|l| l.borrow_mut().truncate(self.0));
        }
    }
    let depth = LOGS.with(|l| {
        let mut l = l.borrow_mut();
        l.push(Log::default());
        l.len()
    });
    let close = Close(depth - 1);
    let r = f();
    let log = LOGS.with(|l| {
        let mut l = l.borrow_mut();
        l.truncate(depth);
        l.pop().unwrap_or_default()
    });
    std::mem::forget(close);
    (r, log)
}

/// Runs `f` and returns, with its result, the [`Log`] of every access it made
/// through this module (on this thread). An enclosing log gets the same
/// accesses: what `f` computed is a part of what its caller computes.
pub fn with_log<R>(f: impl FnOnce() -> R) -> (R, Log) {
    let (r, log) = logged(f);
    note(|outer| outer.extend(log.clone()));
    (r, log)
}

/// Runs `f` as the part `name` of the computation that is being logged: its
/// accesses go to [`Log::parts`] under that name instead of the log itself. For
/// accesses that decide the result only for some of its consumers, which the
/// caller of [`with_log`] knows by the name. Two parts of one name are one
/// part. Without an open log, `f` just runs.
pub fn part<R>(name: &str, f: impl FnOnce() -> R) -> R {
    if LOGS.with(|l| l.borrow().is_empty()) {
        return f();
    }
    let (r, log) = logged(f);
    note(|outer| outer.part_mut(name).extend(log));
    r
}

fn note(f: impl FnOnce(&mut Log)) {
    LOGS.with(|l| {
        if let Some(top) = l.borrow_mut().last_mut() {
            f(top);
        }
    });
}

fn asked(p: &Path) {
    note(|l| l.asked.push(normalize(p)));
}

fn listed(dir: &Path, pattern: &str) {
    note(|l| l.listed.push((normalize(dir), pattern.to_owned())));
}

fn crossed(links: &[(PathBuf, PathBuf)]) {
    note(|l| l.links.extend(links.iter().map(|(link, _)| link.clone())));
}

fn listed_behind(fsx: &Fsx, dir: &Path) {
    if let Ok(cache) = fsx.cache_for(dir) {
        let real = cache.canonicalize(dir);
        crossed(&real.links);
        listed(&real.path, "*");
    }
}

fn is_file(fsx: &Fsx, p: &Path) -> bool {
    match fsx.cache_for(p) {
        Ok(cache) => {
            asked(p);
            cache.is_file(p)
        }
        Err(HostPath) => false,
    }
}

fn is_dir(fsx: &Fsx, p: &Path) -> bool {
    match fsx.cache_for(p) {
        Ok(cache) => {
            asked(p);
            cache.is_dir(p)
        }
        Err(HostPath) => false,
    }
}

fn exists(fsx: &Fsx, p: &Path) -> bool {
    match fsx.cache_for(p) {
        Ok(cache) => {
            asked(p);
            cache.exists(p)
        }
        Err(HostPath) => false,
    }
}

fn dir_identity(fsx: &Fsx, p: &Path) -> PathBuf {
    realpath(fsx, p).unwrap_or_else(|| normalize(p))
}

fn realpath(fsx: &Fsx, p: &Path) -> Option<PathBuf> {
    if !exists(fsx, p) {
        return None;
    }
    let cache = fsx.cache_for(p).ok()?;
    let real = cache.canonicalize(p);
    crossed(&real.links);
    on_the_way(fsx, p);
    Some(real.path)
}

fn is_link_to_nothing(fsx: &Fsx, p: &Path) -> bool {
    match fsx.cache_for(p) {
        Ok(cache) => {
            asked(p);
            matches!(cache.stat_or_dangling(p), Err(true))
        }
        Err(HostPath) => false,
    }
}

fn on_the_way(fsx: &Fsx, p: &Path) {
    let p = normalize(p);
    for dir in p.ancestors().skip(1) {
        let inside = |d: &Path| fsx.cache_for(d).is_ok();
        let Some(above) = dir.parent() else { break };
        if !inside(above) || !inside(dir) {
            break;
        }
        asked(dir);
    }
}

struct Entry {
    path: PathBuf,
    dir: bool,
    link: bool,
}

fn entries(fsx: &Fsx, dir: &Path) -> Option<Vec<Entry>> {
    let cache = fsx.cache_for(dir).ok()?;
    let listing = cache.list(dir)?;
    let mut out: Vec<Entry> = listing
        .iter()
        .map(|e| {
            let path = dir.join(e.name());
            let link = matches!(e.kind(), EntryKind::Symlink);
            let dir = match e.kind() {
                EntryKind::Dir => true,
                EntryKind::Symlink => crate::record::pause(|| cache.is_dir(&path)),
                _ => false,
            };
            Entry { path, dir, link }
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Some(out)
}

fn read_dir(fsx: &Fsx, dir: &Path) -> Option<Vec<(PathBuf, bool)>> {
    read_dir_links(fsx, dir).map(|es| es.into_iter().map(|(p, d, _)| (p, d)).collect())
}

fn read_dir_links(fsx: &Fsx, dir: &Path) -> Option<Vec<(PathBuf, bool, bool)>> {
    if fsx.cache_for(dir).is_err() {
        return None;
    }
    listed(dir, "*");
    let es = entries(fsx, dir)?;
    for e in es.iter().filter(|e| e.link) {
        asked(&e.path);
    }
    Some(es.into_iter().map(|e| (e.path, e.dir, e.link)).collect())
}

const MAX_DEPTH: usize = 64;

const MAX_WALK_DIRS: usize = 100_000;

thread_local! {
    static WALK_TRUNC: Cell<bool> = const { Cell::new(false) };
}

/// Whether a walk on this thread stopped because [`MAX_WALK_DIRS`] was spent.
/// Clears the flag.
pub fn walk_truncated() -> bool {
    WALK_TRUNC.with(|t| t.replace(false))
}

fn canonical_dir(fsx: &Fsx, p: &Path) -> PathBuf {
    match fsx.cache_for(p) {
        Ok(cache) => {
            let real = cache.canonicalize(p);
            if real.path.as_os_str().is_empty() {
                normalize(p)
            } else {
                real.path
            }
        }
        Err(HostPath) => normalize(p),
    }
}

struct WalkCx {
    stack: Vec<PathBuf>,
    seen: HashSet<PathBuf>,
    dirs: usize,
    truncated: bool,
    dedupe: bool,
}

impl WalkCx {
    fn new(dedupe: bool) -> Self {
        Self {
            stack: Vec::new(),
            seen: HashSet::new(),
            dirs: 0,
            truncated: false,
            dedupe,
        }
    }

    fn enter(&mut self, fsx: &Fsx, dir: &Path) -> bool {
        if self.truncated {
            return false;
        }
        let id = canonical_dir(fsx, dir);
        if self.stack.iter().any(|p| p == &id) {
            return false;
        }
        if self.dedupe && !self.seen.insert(id.clone()) {
            return false;
        }
        if self.dirs >= MAX_WALK_DIRS {
            self.truncated = true;
            WALK_TRUNC.with(|t| t.set(true));
            return false;
        }
        self.dirs += 1;
        self.stack.push(id);
        true
    }

    fn leave(&mut self) {
        self.stack.pop();
    }
}

/// Directory names never walked.
pub fn skip_dir(name: &str) -> bool {
    matches!(
        name,
        "node_modules" | ".git" | ".hg" | ".svn" | ".turbotrace" | ".turbo" | ".next"
    )
}

/// Lexically normalizes `p` (`.` and `..` segments; `..` at the root is
/// dropped).
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

/// Stands for the user's home directory in paths ([`join`]): `~/.kube/config`
/// is `/~/.kube/config`. The real directory depends on the machine and is never
/// looked up.
pub const HOME: &str = "/~";

/// `base.join(rel)`, normalized (an absolute `rel` replaces `base`). A `rel` in
/// the home directory (`~` or `~/x`, as shells and CI configuration write it)
/// is not below `base`: it is the path below [`HOME`], outside every
/// repository.
pub fn join(base: &Path, rel: &str) -> PathBuf {
    match rel.strip_prefix('~') {
        Some("") => PathBuf::from(HOME),
        Some(rest) if rest.starts_with('/') => normalize(&Path::new(HOME).join(&rest[1..])),
        _ => normalize(&base.join(rel)),
    }
}

fn join_written(fsx: &Fsx, base: &Path, rel: &str) -> PathBuf {
    join_written_at(fsx.fs.base(), base, rel)
}

/// [`Fsx::join_written`] with the repository root given directly: `None`
/// outside a confined cache.
pub fn join_written_at(repo: Option<&Path>, base: &Path, rel: &str) -> PathBuf {
    if !rel.starts_with(['/', '~'])
        && let Some(root) = repo
        && let Ok(below) = base.strip_prefix(root)
        && let seen = crate::fs::seen_from_elsewhere(Some(below.components().count()), rel)
        && let [reading] = seen.readings.as_slice()
    {
        return root.join(&reading.rel);
    }
    join(base, rel)
}

fn readings(fsx: &Fsx, spelled: &Path) -> Vec<(PathBuf, String)> {
    let Some(text) = spelled.to_str() else {
        return Vec::new();
    };
    let Some(root) = fsx.fs.base() else {
        return Vec::new();
    };
    crate::fs::seen_from_elsewhere(None, text)
        .readings
        .into_iter()
        .map(|e| (root.join(&e.rel), e.sentence(text, &e.rel)))
        .collect()
}

fn name_of(p: &Path) -> std::borrow::Cow<'_, str> {
    p.file_name().unwrap_or_default().to_string_lossy()
}

fn walk_files(fsx: &Fsx, root: &Path, f: &mut dyn FnMut(&Path)) -> bool {
    if fsx.cache_for(root).is_err() {
        return true;
    }
    listed(root, "**");
    !walk(fsx, root, 0, false, &mut Entered::new(), &mut Vec::new(), f)
}

fn walk(
    fsx: &Fsx,
    dir: &Path,
    depth: usize,
    linked: bool,
    entered: &mut Entered,
    stack: &mut Vec<PathBuf>,
    f: &mut dyn FnMut(&Path),
) -> bool {
    if depth > MAX_DEPTH {
        return true;
    }
    let id = canonical_dir(fsx, dir);
    if stack.iter().any(|p| p == &id) {
        return true;
    }
    stack.push(id);
    let truncated = walk_at(fsx, dir, depth, linked, entered, stack, f);
    stack.pop();
    truncated
}

fn walk_at(
    fsx: &Fsx,
    dir: &Path,
    depth: usize,
    linked: bool,
    entered: &mut Entered,
    stack: &mut Vec<PathBuf>,
    f: &mut dyn FnMut(&Path),
) -> bool {
    if linked {
        listed_behind(fsx, dir);
    }
    let Some(entries) = entries(fsx, dir) else {
        return false;
    };
    let mut truncated = false;
    for e in entries {
        if e.link {
            asked(&e.path);
        }
        if e.dir {
            if skip_dir(&name_of(&e.path)) {
                continue;
            }
            match enters(fsx, &e, depth + 1, entered) {
                Enter::Walk(key) => {
                    if walk(fsx, &e.path, depth + 1, linked || e.link, entered, stack, f) {
                        entered.mark_truncated(&key);
                        truncated = true;
                    }
                }
                Enter::Skip {
                    truncated: short,
                    alias,
                } => {
                    if alias {
                        truncated |= replay(fsx, &e.path, depth + 1, false, stack, f);
                    }
                    truncated |= short;
                }
            }
        } else {
            f(&e.path);
        }
    }
    truncated
}

#[derive(Clone, Copy)]
struct Walked {
    depth: usize,
    truncated: bool,
}

#[derive(Default)]
struct Entered {
    plain: HashMap<PathBuf, Walked>,
    links: HashMap<PathBuf, Walked>,
}

impl Entered {
    fn new() -> Self {
        Self::default()
    }

    fn mark_truncated(&mut self, key: &WalkKey) {
        match key {
            WalkKey::Plain(path) => {
                if let Some(w) = self.plain.get_mut(path) {
                    w.truncated = true;
                }
            }
            WalkKey::Link(path) => {
                if let Some(w) = self.links.get_mut(path) {
                    w.truncated = true;
                }
            }
        }
    }
}

enum WalkKey {
    Plain(PathBuf),
    Link(PathBuf),
}

enum Enter {
    Walk(WalkKey),
    Skip { truncated: bool, alias: bool },
}

fn enters(fsx: &Fsx, e: &Entry, depth: usize, entered: &mut Entered) -> Enter {
    if depth > MAX_DEPTH {
        return Enter::Skip {
            truncated: true,
            alias: false,
        };
    }
    if !e.link {
        if let Some(prev) = entered.plain.get(&e.path)
            && depth >= prev.depth
        {
            return Enter::Skip {
                truncated: prev.truncated,
                alias: false,
            };
        }
        entered.plain.insert(
            e.path.clone(),
            Walked {
                depth,
                truncated: false,
            },
        );
        return Enter::Walk(WalkKey::Plain(e.path.clone()));
    }
    let real = fsx.fs.canonicalize(&e.path);
    if let Some(prev) = entered.links.get(&real.path)
        && depth >= prev.depth
    {
        crossed(&real.links);
        return Enter::Skip {
            truncated: prev.truncated,
            alias: true,
        };
    }
    entered.links.insert(
        real.path.clone(),
        Walked {
            depth,
            truncated: false,
        },
    );
    Enter::Walk(WalkKey::Link(real.path))
}

const MAX_REPLAY_VISITS: u16 = 5;

struct ReplayBudget {
    counted: std::collections::HashMap<PathBuf, u16>,
    budget: usize,
}

fn real_dir(fsx: &Fsx, path: &Path) -> PathBuf {
    match fsx.cache_for(path) {
        Ok(cache) => crate::record::pause(|| cache.canonicalize(path).path),
        Err(HostPath) => path.to_path_buf(),
    }
}

fn replay(
    fsx: &Fsx,
    dir: &Path,
    depth: usize,
    dirs: bool,
    stack: &[PathBuf],
    f: &mut dyn FnMut(&Path),
) -> bool {
    let mut ancestors: HashSet<PathBuf> = stack.iter().cloned().collect();
    let mut budget = ReplayBudget {
        counted: std::collections::HashMap::new(),
        budget: 0,
    };
    let key = real_dir(fsx, dir);
    replay_inner(fsx, dir, depth, dirs, &key, &mut budget, &mut ancestors, f)
}

#[allow(clippy::too_many_arguments)]
fn replay_inner(
    fsx: &Fsx,
    dir: &Path,
    depth: usize,
    dirs: bool,
    key: &Path,
    budget: &mut ReplayBudget,
    ancestors: &mut HashSet<PathBuf>,
    f: &mut dyn FnMut(&Path),
) -> bool {
    if depth > MAX_DEPTH {
        return true;
    }
    if !ancestors.insert(canonical_dir(fsx, dir)) {
        return true;
    }
    listed_behind(fsx, dir);
    let Some(entries) = entries(fsx, dir) else {
        return false;
    };
    let visits = budget.counted.entry(key.to_path_buf()).or_insert(0);
    if *visits < MAX_REPLAY_VISITS {
        *visits += 1;
        budget.budget = budget.budget.saturating_add(entries.len());
    }
    let mut truncated = false;
    for e in entries {
        if e.link {
            asked(&e.path);
        }
        if e.dir {
            if skip_dir(&name_of(&e.path)) {
                continue;
            }
            if dirs {
                f(&e.path);
            }
            if e.link {
                if budget.budget == 0 {
                    truncated = true;
                    continue;
                }
                let real = real_dir(fsx, &e.path);
                if ancestors.contains(&canonical_dir(fsx, &e.path)) {
                    truncated = true;
                    continue;
                }
                let mut branch = ancestors.clone();
                budget.budget -= 1;
                truncated |=
                    replay_inner(fsx, &e.path, depth + 1, dirs, &real, budget, &mut branch, f);
                continue;
            }
            let child_key = key.join(name_of(&e.path).as_ref());
            truncated |= replay_inner(
                fsx,
                &e.path,
                depth + 1,
                dirs,
                &child_key,
                budget,
                ancestors,
                f,
            );
        } else if !dirs {
            f(&e.path);
        }
    }
    truncated
}

fn walk_dirs(fsx: &Fsx, root: &Path, f: &mut dyn FnMut(&Path)) -> bool {
    if !is_dir(fsx, root) {
        return true;
    }
    listed(root, "**");
    !walk_dirs_inner(fsx, root, 0, false, &mut Entered::new(), &mut Vec::new(), f)
}

fn walk_dirs_inner(
    fsx: &Fsx,
    dir: &Path,
    depth: usize,
    linked: bool,
    entered: &mut Entered,
    stack: &mut Vec<PathBuf>,
    f: &mut dyn FnMut(&Path),
) -> bool {
    if depth > MAX_DEPTH {
        return true;
    }
    let id = canonical_dir(fsx, dir);
    if stack.iter().any(|p| p == &id) {
        return true;
    }
    stack.push(id);
    let truncated = walk_dirs_at(fsx, dir, depth, linked, entered, stack, f);
    stack.pop();
    truncated
}

fn walk_dirs_at(
    fsx: &Fsx,
    dir: &Path,
    depth: usize,
    linked: bool,
    entered: &mut Entered,
    stack: &mut Vec<PathBuf>,
    f: &mut dyn FnMut(&Path),
) -> bool {
    f(dir);
    if linked {
        listed_behind(fsx, dir);
    }
    let Some(entries) = entries(fsx, dir) else {
        return false;
    };
    let mut truncated = false;
    for e in entries {
        if e.link {
            asked(&e.path);
        }
        if e.dir {
            if skip_dir(&name_of(&e.path)) {
                continue;
            }
            match enters(fsx, &e, depth + 1, entered) {
                Enter::Walk(key) => {
                    if walk_dirs_inner(fsx, &e.path, depth + 1, linked || e.link, entered, stack, f)
                    {
                        entered.mark_truncated(&key);
                        truncated = true;
                    }
                }
                Enter::Skip {
                    truncated: short,
                    alias,
                } => {
                    if alias {
                        f(&e.path);
                        truncated |= replay(fsx, &e.path, depth + 1, true, stack, f);
                    }
                    truncated |= short;
                }
            }
        }
    }
    truncated
}

fn walk_real_dirs(fsx: &Fsx, root: &Path, f: &mut dyn FnMut(&Path)) {
    fn go(fsx: &Fsx, dir: &Path, depth: usize, f: &mut dyn FnMut(&Path)) {
        if depth > MAX_DEPTH {
            return;
        }
        f(dir);
        let Some(entries) = entries(fsx, dir) else {
            return;
        };
        for e in entries {
            if e.dir && !e.link && !skip_dir(&name_of(&e.path)) {
                go(fsx, &e.path, depth + 1, f);
            }
        }
    }
    if !is_dir(fsx, root) {
        return;
    }
    listed(root, "**");
    go(fsx, root, 0, f);
}

/// How a deduplicated recovery walk's filters see a directory path: its
/// traversal priority `rank` and an exact `state` key for the route's filter
/// state.
///
/// Two routes to one canonical directory are deduplicated only when their
/// filter states agree. A scalar rank alone is not enough: an excluded route
/// and an accepted route can have the same rank while an include or exclude
/// pattern treats their descendant paths differently (a filename-specific
/// regex exclusion, for example). Intersecting their state keys preserves
/// both routes while still collapsing routes the filters cannot tell apart.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RouteFilter {
    /// A route revisits a canonical directory and filter state only when its
    /// rank is higher than the rank already walked.
    pub rank: usize,
    /// The exact filter state of the route's path.
    pub state: Vec<u64>,
}

impl RouteFilter {
    /// A route with an explicit rank and filter state.
    pub fn new(rank: usize, state: Vec<u64>) -> Self {
        Self { rank, state }
    }

    /// A route whose filters do not depend on the path beyond the rank.
    pub fn rank_only(rank: usize) -> Self {
        Self {
            rank,
            state: Vec::new(),
        }
    }
}

type RouteKey = (PathBuf, Vec<u64>);
type RoutePoint = (usize, usize);

#[derive(Default)]
struct SeenRoutes {
    routes: std::collections::HashMap<RouteKey, Vec<RoutePoint>>,
}

impl SeenRoutes {
    fn admit(&mut self, key: RouteKey, rank: usize, depth: usize) -> bool {
        let routes = self.routes.entry(key).or_default();
        if routes
            .iter()
            .any(|&(prev_rank, prev_depth)| prev_rank >= rank && prev_depth <= depth)
        {
            return false;
        }
        routes.retain(|&(prev_rank, prev_depth)| !(rank >= prev_rank && depth <= prev_depth));
        routes.push((rank, depth));
        true
    }
}

fn walk_files_dedup(
    fsx: &Fsx,
    root: &Path,
    prune: &mut dyn FnMut(&Path) -> bool,
    filter: &mut dyn FnMut(&Path) -> Option<RouteFilter>,
    f: &mut dyn FnMut(&Path),
) {
    fn go(
        fsx: &Fsx,
        dir: &Path,
        depth: usize,
        seen: &mut SeenRoutes,
        prune: &mut dyn FnMut(&Path) -> bool,
        filter: &mut dyn FnMut(&Path) -> Option<RouteFilter>,
        f: &mut dyn FnMut(&Path),
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let Some(RouteFilter { rank: rk, state }) = filter(dir) else {
            return;
        };
        let key = (real_dir(fsx, dir), state);
        if !seen.admit(key, rk, depth) {
            return;
        }
        let Some(entries) = entries(fsx, dir) else {
            return;
        };
        for e in entries {
            if e.dir {
                if skip_dir(&name_of(&e.path)) || prune(&e.path) {
                    continue;
                }
                go(fsx, &e.path, depth + 1, seen, prune, filter, f);
            } else {
                f(&e.path);
            }
        }
    }
    if !is_dir(fsx, root) {
        return;
    }
    listed(root, "**");
    let mut seen = SeenRoutes::default();
    go(fsx, root, 0, &mut seen, prune, filter, f);
}

fn walk_dirs_dedup(
    fsx: &Fsx,
    root: &Path,
    prune: &mut dyn FnMut(&Path) -> bool,
    filter: &mut dyn FnMut(&Path) -> Option<RouteFilter>,
    f: &mut dyn FnMut(&Path),
) {
    fn go(
        fsx: &Fsx,
        dir: &Path,
        depth: usize,
        seen: &mut SeenRoutes,
        prune: &mut dyn FnMut(&Path) -> bool,
        filter: &mut dyn FnMut(&Path) -> Option<RouteFilter>,
        f: &mut dyn FnMut(&Path),
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let Some(RouteFilter { rank: rk, state }) = filter(dir) else {
            return;
        };
        let key = (real_dir(fsx, dir), state);
        if !seen.admit(key, rk, depth) {
            return;
        }
        f(dir);
        let Some(entries) = entries(fsx, dir) else {
            return;
        };
        for e in entries {
            if e.dir && !skip_dir(&name_of(&e.path)) && !prune(&e.path) {
                go(fsx, &e.path, depth + 1, seen, prune, filter, f);
            }
        }
    }
    if !is_dir(fsx, root) {
        return;
    }
    listed(root, "**");
    let mut seen = SeenRoutes::default();
    go(fsx, root, 0, &mut seen, prune, filter, f);
}

fn walk_real_files(fsx: &Fsx, root: &Path, f: &mut dyn FnMut(&Path)) {
    fn go(fsx: &Fsx, dir: &Path, depth: usize, f: &mut dyn FnMut(&Path)) {
        if depth > MAX_DEPTH {
            return;
        }
        let Some(entries) = entries(fsx, dir) else {
            return;
        };
        for e in entries {
            if e.dir {
                if !e.link && !skip_dir(&name_of(&e.path)) {
                    go(fsx, &e.path, depth + 1, f);
                }
            } else {
                f(&e.path);
            }
        }
    }
    if !is_dir(fsx, root) {
        return;
    }
    listed(root, "**");
    go(fsx, root, 0, f);
}

/// How the glob library of a runner treats a symbolic link to a directory on
/// the way to a match ([`expand_glob`]). Measured with the runners (jest 29.7
/// and 30.5, vitest 2.1 and 3.2, Python 3.14).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Links {
    /// Never entered: jest's file map lists no file behind a link.
    Skip,
    /// node-glob, which expands jest's `projects`: a link is entered where a
    /// segment of the pattern names it (a literal, a `*`), and a `**` ends
    /// at a link: it matches the link and what the following segments name
    /// below it, and does not go on below it.
    NodeGlob,
    /// Entered like a directory at every depth: tinyglobby and fast-glob
    /// (vitest's `projects`), Python's `glob` (pytest's `testpaths`).
    Follow,
}

const MAX_LINKS: usize = 4;

#[derive(Copy, Clone)]
struct At<'a> {
    dir: &'a Path,
    rel: &'a str,
    depth: usize,
    links: usize,
    states: u64,
}

fn matching(fsx: &Fsx, at: At<'_>, want: &Wanted<'_>, cx: &mut WalkCx, f: &mut dyn FnMut(&Entry)) {
    let (levels, glob) = (want.levels, &want.glob);
    if at.depth > MAX_DEPTH || !cx.enter(fsx, at.dir) {
        return;
    }
    if at.links > 0 {
        listed_behind(fsx, at.dir);
    }
    let entries = entries(fsx, at.dir);
    let Some(entries) = entries else {
        cx.leave();
        return;
    };
    for e in entries {
        let name = name_of(&e.path);
        if e.dir && skip_dir(&name) {
            continue;
        }
        let rel = if at.rel.is_empty() {
            name.to_string()
        } else {
            format!("{}/{name}", at.rel)
        };
        let node_glob = want.links == Links::NodeGlob;
        let states = if node_glob {
            want.step(at.states, &name, e.link)
        } else {
            at.states
        };
        if levels.is_none_or(|n| at.depth + 1 == n)
            && want.literal.is_none_or(|l| rel.contains(l))
            && glob.matches(&rel)
            && (at.links == 0 || !node_glob || want.accepts(states))
        {
            if e.link {
                asked(&e.path);
            }
            f(&e);
        }
        if !levels.is_none_or(|n| at.depth + 1 < n) {
            continue;
        }
        let below = At {
            dir: &e.path,
            rel: &rel,
            depth: at.depth + 1,
            links: at.links + usize::from(e.link),
            states,
        };
        if !e.link {
            if e.dir {
                matching(fsx, below, want, cx, f);
            }
            continue;
        }
        let enters = match want.links {
            Links::Skip => false,
            Links::Follow => true,
            Links::NodeGlob => states != 0,
        };
        if enters && at.links < MAX_LINKS {
            asked(below.dir);
            if e.dir {
                matching(fsx, below, want, cx, f);
            }
        }
    }
    cx.leave();
}

enum Segment {
    Deep,
    Name(Glob),
}

struct Wanted<'a> {
    glob: Glob,
    levels: Option<usize>,
    literal: Option<&'a str>,
    links: Links,
    segments: Vec<Segment>,
}

impl<'a> Wanted<'a> {
    fn new(pattern: &'a str, links: Links) -> Option<Self> {
        let segments: Vec<Segment> = pattern
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| match s {
                "**" => Some(Segment::Deep),
                s => Glob::new(s).ok().map(Segment::Name),
            })
            .collect::<Option<_>>()?;
        Some(Wanted {
            glob: Glob::new(pattern).ok()?,
            levels: (!pattern.contains("**")).then(|| pattern.split('/').count()),
            literal: pattern
                .split('/')
                .filter(|s| !s.is_empty() && !s.contains(['*', '?', '[', ']', '{', '}', ',']))
                .max_by_key(|s| s.len()),
            links: if segments.len() > 62 && links == Links::NodeGlob {
                Links::Follow
            } else {
                links
            },
            segments,
        })
    }

    fn at<'d>(&self, root: &'d Path) -> At<'d> {
        At {
            dir: root,
            rel: "",
            depth: 0,
            links: 0,
            states: 1,
        }
    }

    fn closed(&self, mut states: u64) -> u64 {
        for (i, s) in self.segments.iter().enumerate() {
            if states & (1 << i) != 0 && matches!(s, Segment::Deep) {
                states |= 1 << (i + 1);
            }
        }
        states
    }

    fn step(&self, states: u64, name: &str, link: bool) -> u64 {
        let states = self.closed(states);
        let mut next = 0;
        for (i, s) in self.segments.iter().enumerate() {
            if states & (1 << i) == 0 {
                continue;
            }
            match s {
                Segment::Deep => {
                    next |= 1 << (i + 1);
                    if !link {
                        next |= 1 << i;
                    }
                }
                Segment::Name(g) if g.matches(name) => next |= 1 << (i + 1),
                Segment::Name(_) => {}
            }
        }
        next
    }

    fn accepts(&self, states: u64) -> bool {
        self.closed(states) & (1 << self.segments.len()) != 0
    }
}

fn walk_files_matching(fsx: &Fsx, root: &Path, pattern: &str, f: &mut dyn FnMut(&Path)) {
    if fsx.cache_for(root).is_err() {
        return;
    }
    let Some(want) = Wanted::new(pattern, Links::Skip) else {
        walk_files(fsx, root, f);
        return;
    };
    listed(root, pattern);
    let mut cx = WalkCx::new(false);
    matching(fsx, want.at(root), &want, &mut cx, &mut |e| {
        if !e.dir {
            f(&e.path);
        }
    });
}

fn widen(rest: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut braces = 0i32;
    for seg in rest.split('/').filter(|s| !s.is_empty()) {
        let open = braces + seg.matches('{').count() as i32 - seg.matches('}').count() as i32;
        if braces != 0
            || open != 0
            || seg.contains(['(', ')', '|', '\\', '!'])
            || seg.contains("..")
        {
            out.push("**");
            return out.join("/");
        }
        braces = open;
        out.push(if seg == "**" {
            "**"
        } else if seg.contains("**") || seg.contains(['[', ']']) {
            "*"
        } else {
            seg
        });
    }
    out.join("/")
}

fn expand_glob(fsx: &Fsx, pattern: &str, dirs: bool, links: Links) -> Vec<PathBuf> {
    let first_meta = pattern
        .find(['*', '?', '[', '{', '('])
        .unwrap_or(pattern.len());
    let (base, rest) = match pattern[..first_meta].rfind('/') {
        Some(i) => (&pattern[..i.max(1)], &pattern[i + 1..]),
        None => (".", pattern),
    };
    let Ok(re) = regex::Regex::new(&crate::glob_regex::glob_to_regex(pattern).0) else {
        return Vec::new();
    };
    let base = Path::new(base);
    if fsx.cache_for(base).is_err() {
        return Vec::new();
    }
    let mut wide = widen(rest);
    if Glob::new(&wide).is_err() {
        wide = "**".to_owned();
    }
    let Some(want) = Wanted::new(&wide, links) else {
        return Vec::new();
    };
    listed(base, &wide);
    let mut out = Vec::new();
    if dirs && re.is_match(&base.to_string_lossy()) && is_dir(fsx, base) {
        out.push(base.to_path_buf());
    }
    let mut cx = WalkCx::new(false);
    matching(fsx, want.at(base), &want, &mut cx, &mut |e| {
        if e.dir == dirs && re.is_match(&e.path.to_string_lossy()) {
            out.push(e.path.clone());
        }
    });
    out
}

fn is_link(fsx: &Fsx, p: &Path) -> bool {
    match fsx.cache_for(p) {
        Ok(cache) => {
            asked(p);
            cache.stat(p).is_some_and(|s| s.is_symlink)
        }
        Err(HostPath) => false,
    }
}

fn first_existing(fsx: &Fsx, dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names.iter().map(|n| dir.join(n)).find(|p| is_file(fsx, p))
}

/// The 1-based line of the first occurrence of `word` (as a property name) in
/// `src`, or 0.
pub fn line_of_field(src: &[u8], word: &str) -> u32 {
    let w = word.as_bytes();
    if w.is_empty() {
        return 0;
    }
    let mut i = 0;
    while let Some(off) = src
        .get(i..)
        .and_then(|s| s.windows(w.len()).position(|x| x == w))
    {
        let at = i + off;
        let before = at.checked_sub(1).map(|j| src[j]);
        let after = src.get(at + w.len()).copied();
        let ident =
            |b: Option<u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$');
        if !ident(before) && !ident(after) {
            return src[..at].iter().filter(|b| **b == b'\n').count() as u32 + 1;
        }
        i = at + w.len();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn using<R>(cache: &Arc<DirCache>, f: impl FnOnce(&Fsx) -> R) -> R {
        f(&Fsx::new(Arc::clone(cache)))
    }

    #[test]
    fn normalize_paths() {
        assert_eq!(
            normalize(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(join(Path::new("/a/b"), "../x"), PathBuf::from("/a/x"));
        assert_eq!(join(Path::new("/a/b"), "/abs"), PathBuf::from("/abs"));
    }

    #[test]
    fn the_home_directory_is_not_below_the_base() {
        let base = Path::new("/repo/pkg");
        assert_eq!(
            join(base, "~/.kube/config"),
            PathBuf::from("/~/.kube/config")
        );
        assert_eq!(join(base, "~"), PathBuf::from("/~"));
        assert_eq!(join(base, "~/"), PathBuf::from("/~"));
        assert_eq!(join(base, "~lib/x"), PathBuf::from("/repo/pkg/~lib/x"));
        assert_eq!(join(base, "a/~/x"), PathBuf::from("/repo/pkg/a/~/x"));
    }

    #[test]
    fn a_confined_cache_never_looks_at_host_paths() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        let (repo, host) = (t.join("repo"), t.join("host"));
        std::fs::create_dir_all(repo.join("d")).unwrap();
        std::fs::create_dir_all(host.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(t.join("store")).unwrap();
        std::fs::write(repo.join("a.txt"), "x").unwrap();
        std::fs::write(host.join("h.txt"), "x").unwrap();
        std::fs::write(host.join("node_modules/pkg/package.json"), "{}").unwrap();
        std::fs::write(t.join("store/s.txt"), "x").unwrap();
        let fs = Arc::new(DirCache::with_recording());
        fs.confine(&repo, [t.join("store")]);
        let frame = crate::record::start();
        using(&fs, |fsx| {
            assert!(fsx.is_file(&repo.join("a.txt")));
            assert!(fsx.is_dir(&repo.join("d")));
            assert!(!fsx.exists(&repo.join("missing")));
            assert!(!fsx.exists(&host.join("h.txt")));
            assert!(!fsx.is_file(&host.join("h.txt")));
            assert!(!fsx.is_dir(&host));
            assert!(fsx.read(host.join("h.txt")).is_err());
            assert!(fsx.read_dir(&host).is_none());
            assert!(fsx.realpath(&host.join("h.txt")).is_none());
            assert!(!fsx.exists(&Path::new(HOME).join(".npmrc")));
            assert!(!fsx.is_dir(&t));
            assert!(fsx.read_dir(&t).is_none());
            assert!(fsx.is_file(&t.join("store/s.txt")));
            assert!(fsx.is_file(&host.join("node_modules/pkg/package.json")));
        });
        let obs = frame.finish();
        assert!(obs.missing.contains(&repo.join("missing")), "{obs:?}");
        assert!(
            !obs.missing
                .iter()
                .chain(&obs.reads)
                .any(|p| p.starts_with(&host) && !p.starts_with(host.join("node_modules"))),
            "{obs:?}"
        );
        assert!(!obs.listings.iter().any(|(d, _)| d.starts_with(&host)));
        let open = Arc::new(DirCache::new());
        using(&open, |fsx| assert!(fsx.is_file(&host.join("h.txt"))));
    }

    #[test]
    fn routes_through_the_shared_cache_and_records_probes() {
        let t = std::env::temp_dir().join(format!("fsx-{}", std::process::id()));
        std::fs::create_dir_all(t.join("d")).unwrap();
        std::fs::write(t.join("a.txt"), "x").unwrap();
        let fs = Arc::new(DirCache::with_recording());
        let frame = crate::record::start();
        let (a, missing, listed) = using(&fs, |fsx| {
            (
                fsx.read_to_string(t.join("a.txt")).unwrap(),
                fsx.is_file(&t.join("jest.config.js")),
                fsx.read_dir(&t).unwrap(),
            )
        });
        let obs = frame.finish();
        assert_eq!(a, "x");
        assert!(!missing);
        assert_eq!(listed, [(t.join("a.txt"), false), (t.join("d"), true)]);
        assert!(obs.missing.contains(&t.join("jest.config.js")), "{obs:?}");
        assert!(obs.reads.contains(&t.join("a.txt")), "{obs:?}");
        let fresh = Fsx::new(Arc::new(DirCache::new()));
        assert!(fresh.is_file(&t.join("a.txt")));
        std::fs::remove_dir_all(&t).unwrap();
    }

    fn touch(root: &Path, rel: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }

    #[test]
    fn the_log_has_every_question_whatever_the_answer() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "a.txt");
        touch(&t, "d/b.txt");
        let fsx = Fsx::new(Arc::new(DirCache::new()));
        let (_, log) = with_log(|| {
            assert!(fsx.is_file(&t.join("a.txt")));
            assert!(fsx.is_dir(&t.join("d")));
            assert!(!fsx.is_dir(&t.join("a.txt")));
            assert!(!fsx.exists(&t.join("nope")));
            assert!(fsx.read(t.join("d/b.txt")).is_ok());
            assert!(fsx.read(t.join("d/nope.txt")).is_err());
            assert!(fsx.read_manifest(t.join("package.json")).is_err());
            part("p", || assert!(fsx.exists(&t.join("p.txt")) || true));
        });
        let asked: Vec<&Path> = log
            .asked
            .iter()
            .map(|p| p.strip_prefix(&t).unwrap())
            .collect();
        assert_eq!(
            asked,
            [
                "a.txt",
                "d",
                "a.txt",
                "nope",
                "d/b.txt",
                "d/nope.txt",
                "package.json"
            ]
            .map(Path::new)
        );
        assert_eq!(log.parts.len(), 1);
        assert_eq!(log.parts[0].1.asked, [t.join("p.txt")]);
        assert!(fsx.is_file(&t.join("a.txt")));
        let (_, outer) = with_log(|| {
            let (_, inner) = with_log(|| fsx.is_file(&t.join("a.txt")));
            assert_eq!(inner.asked.len(), 1);
            fsx.is_dir(&t.join("d"))
        });
        assert_eq!(outer.asked, [t.join("a.txt"), t.join("d")]);
    }

    #[test]
    fn walks_are_logged_as_the_listing_they_are() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        for f in [
            "packages/a/jest.config.js",
            "packages/a/src/__mocks__/m.js",
            "packages/a/src/x.js",
            "packages/b/deep/jest.config.js",
            "packages/node_modules/n/jest.config.js",
            "elsewhere/__mocks__/e.js",
        ] {
            touch(&t, f);
        }
        crate::os::symlink(t.join("elsewhere"), t.join("packages/link")).unwrap();
        let fs = Arc::new(DirCache::new());
        using(&fs, |fsx| walks(fsx, &t));
    }

    fn walks(fsx: &Fsx, t: &Path) {
        let rel = |ps: Vec<PathBuf>| -> Vec<String> {
            ps.iter()
                .map(|p| p.strip_prefix(t).unwrap().to_string_lossy().into_owned())
                .collect()
        };
        let glob = |pattern: &str, dirs: bool| {
            let (found, log) = with_log(|| {
                fsx.expand_glob(&format!("{}/{pattern}", t.display()), dirs, Links::Skip)
            });
            assert_eq!(log.listed.len(), 1, "{:?}", log.listed);
            let (dir, listed) = log.listed[0].clone();
            let asked = rel(log.asked);
            (rel(found), rel(vec![dir]).remove(0), listed, asked)
        };
        let (found, dir, listed, asked) = glob("packages/*", true);
        assert_eq!(found, ["packages/a", "packages/b", "packages/link"]);
        assert_eq!((dir.as_str(), listed.as_str()), ("packages", "*"));
        assert_eq!(asked, ["packages/link"]);
        let (found, dir, listed, _) = glob("packages/*/jest.config.js", false);
        assert_eq!(found, ["packages/a/jest.config.js"]);
        assert_eq!(
            (dir.as_str(), listed.as_str()),
            ("packages", "*/jest.config.js")
        );
        let (found, _, listed, _) = glob("{packages,elsewhere}/*", true);
        assert_eq!(
            found,
            [
                "elsewhere/__mocks__",
                "packages/a",
                "packages/b",
                "packages/link"
            ]
        );
        assert_eq!(listed, "{packages,elsewhere}/*");
        let (found, _, listed, _) = glob("packages/@(a|b)", true);
        assert_eq!(found, ["packages/a", "packages/b"]);
        assert_eq!(listed, "**");
        let (found, _, listed, _) = glob("packages/**/jest.config.js", false);
        assert_eq!(
            found,
            [
                "packages/a/jest.config.js",
                "packages/b/deep/jest.config.js"
            ]
        );
        assert_eq!(listed, "**/jest.config.js");

        let mut found = Vec::new();
        let (_, log) = with_log(|| {
            fsx.walk_files_matching(&t.join("packages"), "**/__mocks__/**", &mut |p| {
                found.push(p.to_path_buf())
            })
        });
        assert_eq!(rel(found), ["packages/a/src/__mocks__/m.js"]);
        assert_eq!(
            log.listed,
            [(t.join("packages"), "**/__mocks__/**".to_owned())]
        );
        let mut found = Vec::new();
        let (_, log) =
            with_log(|| fsx.walk_files(&t.join("packages"), &mut |p| found.push(p.to_path_buf())));
        assert!(rel(found).contains(&"packages/link/__mocks__/e.js".to_owned()));
        assert_eq!(
            log.listed,
            [
                (t.join("packages"), "**".to_owned()),
                (t.join("elsewhere"), "*".to_owned()),
                (t.join("elsewhere/__mocks__"), "*".to_owned()),
            ]
        );
        assert!(
            log.links.contains(&t.join("packages/link")),
            "{:?}",
            log.links
        );
        assert_eq!(log.asked, [t.join("packages/link")]);
    }

    #[test]
    fn a_walk_costs_one_route_per_real_directory_per_depth() {
        const DEPTH: usize = 12;
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        let level = |i: usize| t.join(format!("src/l{i}"));
        for i in 0..=DEPTH {
            std::fs::create_dir_all(level(i)).unwrap();
        }
        touch(&t, &format!("src/l{DEPTH}/a.css"));
        for i in 0..DEPTH {
            for alias in ["x", "y"] {
                crate::os::symlink(format!("../l{}", i + 1), level(i).join(alias)).unwrap();
            }
        }
        let fs = Arc::new(DirCache::new());
        let mut css = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_files(&t.join("src"), &mut |p| {
                if p.extension().is_some_and(|e| e == "css") {
                    css.push(p.to_path_buf());
                }
            })
        });
        assert!(css.contains(&level(DEPTH).join("a.css")), "{css:?}");
        let max_css = (MAX_DEPTH + 1) * (DEPTH + 1);
        assert!(css.len() <= max_css, "{}", css.len());
        let mut dirs = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_dirs(&t.join("src"), &mut |d| dirs.push(d.to_path_buf()))
        });
        for i in 0..=DEPTH {
            assert!(dirs.contains(&level(i)), "{dirs:?}");
        }
        assert!(
            dirs.len() <= 3 * (MAX_DEPTH + 1) * (DEPTH + 1) + 1,
            "{}",
            dirs.len()
        );
    }

    #[test]
    fn a_walk_bounds_ordinary_child_fanout() {
        const DEPTH: usize = 18;
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        let level = |i: usize| t.join(format!("src/l{i}"));
        for i in 0..=DEPTH {
            std::fs::create_dir_all(level(i)).unwrap();
        }
        touch(&t, &format!("src/l{DEPTH}/a.css"));
        for i in 0..DEPTH {
            for branch in ["x", "y"] {
                let d = level(i).join(branch);
                std::fs::create_dir_all(&d).unwrap();
                crate::os::symlink(format!("../../l{}", i + 1), d.join("next")).unwrap();
            }
        }
        let fs = Arc::new(DirCache::new());
        let mut css = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_files(&t.join("src"), &mut |p| {
                if p.extension().is_some_and(|e| e == "css") {
                    css.push(p.to_path_buf());
                }
            });
        });
        assert!(
            css.contains(&level(DEPTH).join("a.css")),
            "{} files",
            css.len()
        );
        let bound = 4 * (MAX_DEPTH + 1) * (DEPTH + 1);
        assert!(css.len() <= bound, "{} > {bound}", css.len());
    }

    #[test]
    fn a_walk_keeps_a_route_per_depth_to_a_shared_target() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "shared/foo.test.ts");
        std::fs::create_dir_all(t.join("src/fixtures")).unwrap();
        crate::os::symlink("../../shared", t.join("src/fixtures/shared")).unwrap();
        crate::os::symlink("../shared", t.join("src/lib")).unwrap();
        let fs = Arc::new(DirCache::new());
        let mut files = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_files(&t.join("src"), &mut |p| files.push(p.to_path_buf()))
        });
        assert!(
            files.contains(&t.join("src/fixtures/shared/foo.test.ts")),
            "{files:?}"
        );
        assert!(files.contains(&t.join("src/lib/foo.test.ts")), "{files:?}");
    }

    #[test]
    fn a_replayed_alias_reports_a_nested_link_directory() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "actual/nested/package.json");
        touch(&t, "packages/_shared/ui/index.ts");
        crate::os::symlink("ui", t.join("packages/_shared/alt")).unwrap();
        std::fs::create_dir_all(t.join("packages/y")).unwrap();
        crate::os::symlink("../_shared/ui", t.join("packages/y/ui")).unwrap();
        crate::os::symlink(
            "../../../actual/nested",
            t.join("packages/_shared/ui/nested"),
        )
        .unwrap();
        let fs = Arc::new(DirCache::new());
        let mut dirs = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_dirs(&t.join("packages"), &mut |d| dirs.push(d.to_path_buf()))
        });
        assert!(dirs.contains(&t.join("packages/y/ui/nested")), "{dirs:?}");
    }

    #[test]
    fn a_replayed_alias_reports_files_behind_a_nested_link() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "actual/nested/foo.test.ts");
        touch(&t, "packages/_shared/ui/index.ts");
        crate::os::symlink("ui", t.join("packages/_shared/alt")).unwrap();
        std::fs::create_dir_all(t.join("packages/y")).unwrap();
        crate::os::symlink("../_shared/ui", t.join("packages/y/ui")).unwrap();
        crate::os::symlink(
            "../../../actual/nested",
            t.join("packages/_shared/ui/nested"),
        )
        .unwrap();
        let fs = Arc::new(DirCache::new());
        let mut files = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_files(&t.join("packages"), &mut |p| files.push(p.to_path_buf()))
        });
        assert!(
            files.contains(&t.join("packages/y/ui/nested/foo.test.ts")),
            "{files:?}"
        );
    }

    #[test]
    fn a_replayed_alias_reports_files_behind_deep_nested_links() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "actual/deep/foo.test.ts");
        std::fs::create_dir_all(t.join("actual/nested")).unwrap();
        crate::os::symlink("../deep", t.join("actual/nested/link")).unwrap();
        touch(&t, "packages/_shared/ui/index.ts");
        crate::os::symlink("ui", t.join("packages/_shared/alt")).unwrap();
        std::fs::create_dir_all(t.join("packages/y")).unwrap();
        crate::os::symlink("../_shared/ui", t.join("packages/y/ui")).unwrap();
        crate::os::symlink(
            "../../../actual/nested",
            t.join("packages/_shared/ui/nested"),
        )
        .unwrap();
        let fs = Arc::new(DirCache::new());
        let mut files = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_files(&t.join("packages"), &mut |p| files.push(p.to_path_buf()))
        });
        assert!(
            files.contains(&t.join("packages/y/ui/nested/link/foo.test.ts")),
            "{files:?}"
        );
    }

    #[test]
    fn a_replayed_alias_reports_no_files_to_a_directory_walk() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "shared/file.ts");
        std::fs::create_dir_all(t.join("src")).unwrap();
        crate::os::symlink("../shared", t.join("src/a")).unwrap();
        crate::os::symlink("../shared", t.join("src/b")).unwrap();
        let fs = Arc::new(DirCache::new());
        let mut dirs = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_dirs(&t.join("src"), &mut |d| dirs.push(d.to_path_buf()))
        });
        assert!(!dirs.contains(&t.join("src/b/file.ts")), "{dirs:?}");
    }

    #[test]
    fn a_walk_keeps_a_real_directory_a_link_reached_first() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "packages/a/package.json");
        std::fs::create_dir_all(t.join("attic")).unwrap();
        crate::os::symlink("../packages/a", t.join("attic/a")).unwrap();
        touch(&t, "packages/app/package.json");
        touch(&t, "packages/shared/package.json");
        crate::os::symlink("../shared", t.join("packages/app/shared")).unwrap();
        let fs = Arc::new(DirCache::new());
        let mut dirs = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_dirs(&t, &mut |d| dirs.push(d.to_path_buf()))
        });
        assert!(dirs.contains(&t.join("attic/a")), "{dirs:?}");
        assert!(dirs.contains(&t.join("packages/a")), "{dirs:?}");
        assert!(dirs.contains(&t.join("packages/app/shared")), "{dirs:?}");
        assert!(dirs.contains(&t.join("packages/shared")), "{dirs:?}");
    }

    #[test]
    fn a_route_the_depth_limit_stops_does_not_claim_its_target() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        let root = t.join("src");
        touch(&t, "target/a.css");
        let to_target = |dir: &Path| {
            let mut rel = PathBuf::new();
            for _ in dir.strip_prefix(&root).unwrap().components() {
                rel.push("..");
            }
            rel.push("..");
            rel.push("target");
            rel
        };
        let mut deep = root.join("a");
        for i in 1..MAX_DEPTH {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        crate::os::symlink(to_target(&deep), deep.join("x")).unwrap();
        std::fs::create_dir_all(root.join("z")).unwrap();
        crate::os::symlink(to_target(&root.join("z")), root.join("z/y")).unwrap();
        let fs = Arc::new(DirCache::new());
        let mut css = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_files(&root, &mut |p| {
                if p.extension().is_some_and(|e| e == "css") {
                    css.push(p.to_path_buf());
                }
            })
        });
        assert_eq!(css, [root.join("z/y/a.css")], "{css:?}");
    }

    #[test]
    fn a_walk_keeps_a_matching_workspace_alias() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "packages/_shared/ui/package.json");
        crate::os::symlink("_shared/ui", t.join("packages/ui")).unwrap();
        let fs = Arc::new(DirCache::new());
        let mut dirs = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_dirs(&t.join("packages"), &mut |d| dirs.push(d.to_path_buf()));
        });
        assert!(dirs.contains(&t.join("packages/ui")), "dirs = {dirs:?}");
        assert!(
            dirs.contains(&t.join("packages/_shared/ui")),
            "dirs = {dirs:?}"
        );
        let mut files = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_files(&t.join("packages"), &mut |p| files.push(p.to_path_buf()));
        });
        assert!(
            files.contains(&t.join("packages/ui/package.json")),
            "files = {files:?}"
        );
    }

    #[test]
    fn a_walk_keeps_a_matching_alias_a_nonmatching_alias_reached_first() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "packages/_shared/ui/package.json");
        crate::os::symlink("ui", t.join("packages/_shared/alt")).unwrap();
        crate::os::symlink("_shared/ui", t.join("packages/ui")).unwrap();
        let fs = Arc::new(DirCache::new());
        let mut dirs = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_dirs(&t.join("packages"), &mut |d| dirs.push(d.to_path_buf()));
        });
        assert!(dirs.contains(&t.join("packages/ui")), "dirs = {dirs:?}");
        assert!(
            dirs.contains(&t.join("packages/_shared/ui")),
            "dirs = {dirs:?}"
        );
    }

    #[test]
    fn a_shallow_route_walks_a_target_a_deep_route_truncated() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        let target = t.join("target");
        for i in 0..=5 {
            let dir = if i == 0 {
                target.clone()
            } else {
                target.join(format!("d{i}"))
            };
            std::fs::create_dir_all(dir).unwrap();
        }
        touch(&t, "target/d1/d2/d3/d4/d5/leaf.ts");
        let root = t.join("repo");
        let mut deep = root.join("a");
        std::fs::create_dir_all(&deep).unwrap();
        for i in 2..=60 {
            deep = deep.join(format!("d{i}"));
            std::fs::create_dir_all(&deep).unwrap();
        }
        crate::os::symlink(&target, deep.join("to-target")).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        crate::os::symlink(&target, root.join("shallow")).unwrap();
        let fs = Arc::new(DirCache::new());
        let mut found = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_files(&root, &mut |p| {
                if p.file_name().is_some_and(|n| n == "leaf.ts") {
                    found.push(p.to_path_buf());
                }
            });
        });
        assert_eq!(
            found,
            [root.join("shallow/d1/d2/d3/d4/d5/leaf.ts")],
            "found = {found:?}"
        );
    }

    #[test]
    fn a_walk_keeps_each_alias_at_a_depth() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "shared/foo.test.ts");
        for alias in ["a", "b"] {
            std::fs::create_dir_all(t.join(format!("src/{alias}"))).unwrap();
            crate::os::symlink("../../shared", t.join(format!("src/{alias}/shared"))).unwrap();
        }
        let fs = Arc::new(DirCache::new());
        let mut files = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_files(&t.join("src"), &mut |p| files.push(p.to_path_buf()))
        });
        let kept: Vec<&PathBuf> = files
            .iter()
            .filter(|p| !p.starts_with(t.join("src/a")))
            .collect();
        assert!(
            files.contains(&t.join("src/a/shared/foo.test.ts")),
            "{files:?}"
        );
        assert!(
            kept.contains(&&t.join("src/b/shared/foo.test.ts")),
            "kept = {kept:?}"
        );
    }

    #[test]
    fn a_walk_keeps_the_directories_below_a_skipped_alias() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "packages/_shared/ui/nested/package.json");
        std::fs::create_dir_all(t.join("packages/x")).unwrap();
        std::fs::create_dir_all(t.join("packages/y")).unwrap();
        crate::os::symlink("../_shared/ui", t.join("packages/x/alt")).unwrap();
        crate::os::symlink("../_shared/ui", t.join("packages/y/ui")).unwrap();
        let fs = Arc::new(DirCache::new());
        let mut dirs = Vec::new();
        using(&fs, |fsx| {
            fsx.walk_dirs(&t.join("packages"), &mut |d| dirs.push(d.to_path_buf()))
        });
        assert!(dirs.contains(&t.join("packages/y/ui")), "dirs = {dirs:?}");
        assert!(
            dirs.contains(&t.join("packages/y/ui/nested")),
            "dirs = {dirs:?}"
        );
    }

    #[test]
    fn a_runner_glob_as_a_listing() {
        assert_eq!(widen("*"), "*");
        assert_eq!(widen("*/"), "*");
        assert_eq!(widen("*/jest.config.js"), "*/jest.config.js");
        assert_eq!(widen("**/x-*.js"), "**/x-*.js");
        assert_eq!(widen("{a,b}/*"), "{a,b}/*");
        assert_eq!(widen("[ab]*/x"), "*/x");
        assert_eq!(widen("a**b/x"), "*/x");
        assert_eq!(widen("a/@(b|c)/d"), "a/**");
        assert_eq!(widen("!(a)/x"), "**");
        assert_eq!(widen("{a/b,c}/x"), "**");
        assert_eq!(widen("a/{1..3}/x"), "a/**");
    }

    #[test]
    fn walk_enters_a_physical_directory_once() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let leaf = root.join("leaf");
        std::fs::create_dir(&leaf).unwrap();
        std::fs::write(leaf.join("f.txt"), b"x").unwrap();
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        crate::os::symlink(&leaf, sub.join("a")).unwrap();
        crate::os::symlink(&leaf, sub.join("b")).unwrap();
        crate::os::symlink(root, sub.join("up")).unwrap();
        let fsx = Fsx::new(Arc::new(DirCache::new()));
        let mut files = Vec::new();
        let complete = fsx.walk_files(&sub, &mut |p| {
            if p.ends_with("f.txt") {
                files.push(p.to_path_buf());
            }
        });
        files.sort();
        assert!(!complete);
        assert_eq!(
            files,
            vec![
                sub.join("a/f.txt"),
                sub.join("b/f.txt"),
                sub.join("up/leaf/f.txt"),
            ]
        );
        let mut dirs = 0;
        let complete_dirs = fsx.walk_dirs(root, &mut |_| dirs += 1);
        assert!(!complete_dirs);
        assert!(dirs < 64, "{dirs}");
    }

    #[test]
    fn field_lines() {
        let src = b"module.exports = {\n  roots: [],\n  testMatch: ['x'],\n};\n";
        assert_eq!(line_of_field(src, "testMatch"), 3);
        assert_eq!(line_of_field(src, "test"), 0);
        assert_eq!(line_of_field(src, "roots"), 2);
    }

    #[test]
    fn fsx_handle_reads_and_probes_through_the_active_cache() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        touch(&t, "a.txt");
        touch(&t, "d/b.txt");
        let fs = Arc::new(DirCache::with_recording());
        let frame = crate::record::start();
        let (out, handle_log) = using(&fs, |fsx| {
            with_log(|| {
                let a = fsx.read_to_string(t.join("a.txt")).unwrap();
                let listed = fsx.read_dir(&t.join("d")).unwrap();
                let probe = fsx.first_existing(&t.join("d"), &["missing", "b.txt"]);
                let missing = fsx.is_file(&t.join("jest.config.js"));
                let real = fsx.realpath(&t.join("a.txt"));
                (a, listed, probe, missing, real)
            })
        });
        let obs = frame.finish();
        assert_eq!(out.0, "x");
        assert_eq!(out.1, [(t.join("d/b.txt"), false)]);
        assert_eq!(out.2, Some(t.join("d/b.txt")));
        assert!(!out.3);
        assert_eq!(out.4, Some(t.join("a.txt")));
        assert!(obs.missing.contains(&t.join("jest.config.js")), "{obs:?}");
        assert!(obs.reads.contains(&t.join("a.txt")), "{obs:?}");
        let (_, module_log) = using(&fs, |fsx| {
            with_log(|| {
                let _ = fsx.read_to_string(t.join("a.txt")).unwrap();
                let _ = fsx.read_dir(&t.join("d")).unwrap();
                let _ = fsx.first_existing(&t.join("d"), &["missing", "b.txt"]);
                let _ = fsx.is_file(&t.join("jest.config.js"));
                let _ = fsx.realpath(&t.join("a.txt"));
            })
        });
        assert_eq!(handle_log, module_log);
    }

    #[test]
    fn nested_fsx_handles_keep_their_own_cache() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        let (one, two) = (t.join("one"), t.join("two"));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        std::fs::write(one.join("a.txt"), "one").unwrap();
        std::fs::write(two.join("b.txt"), "two").unwrap();
        let (one_fs, two_fs) = (Arc::new(DirCache::new()), Arc::new(DirCache::new()));
        one_fs.confine(&one, []);
        two_fs.confine(&two, []);
        using(&one_fs, |fsx| {
            assert_eq!(fsx.read_to_string(one.join("a.txt")).unwrap(), "one");
            assert!(!fsx.is_file(&two.join("b.txt")));
            using(&two_fs, |fsx| {
                assert_eq!(fsx.read_to_string(two.join("b.txt")).unwrap(), "two");
                assert!(!fsx.is_file(&one.join("a.txt")));
            });
            assert_eq!(fsx.read_to_string(one.join("a.txt")).unwrap(), "one");
            assert!(!fsx.is_file(&two.join("b.txt")));
        });
    }

    #[test]
    fn fsx_handle_does_not_look_up_host_paths_in_a_confined_cache() {
        let t = tempfile::tempdir().unwrap();
        let t = t.path().canonicalize().unwrap();
        let (repo, host) = (t.join("repo"), t.join("host"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(repo.join("a.txt"), "x").unwrap();
        std::fs::write(host.join("h.txt"), "x").unwrap();
        let fs = Arc::new(DirCache::with_recording());
        fs.confine(&repo, []);
        let frame = crate::record::start();
        using(&fs, |fsx| {
            assert!(fsx.is_file(&repo.join("a.txt")));
            assert!(!fsx.exists(&host.join("h.txt")));
            assert!(!fsx.is_file(&host.join("h.txt")));
            assert!(fsx.read(host.join("h.txt")).is_err());
            assert!(fsx.read_dir(&host).is_none());
            assert_eq!(fsx.realpath(&host.join("h.txt")), None);
        });
        let obs = frame.finish();
        assert!(
            !obs.missing
                .iter()
                .chain(&obs.reads)
                .any(|p| p.starts_with(&host)),
            "{obs:?}"
        );
        assert!(!obs.listings.iter().any(|(d, _)| d.starts_with(&host)));
        let open = Fsx::new(Arc::new(DirCache::new()));
        assert!(open.is_file(&host.join("h.txt")));
    }

    #[test]
    fn fsx_handle_sees_content_stand_ins() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("package.json");
        std::fs::write(&p, "{\"scripts\":{\"build\":\"tsc\"}}").unwrap();
        let fsx = Fsx::new(Arc::new(DirCache::new()));
        with_contents(vec![(p.clone(), br#"{"name":"p"}"#.to_vec())], || {
            assert_eq!(fsx.read_to_string(&p).unwrap(), r#"{"name":"p"}"#);
            assert_eq!(
                fsx.read_manifest(&p).unwrap(),
                fsx.read_manifest(&p).unwrap()
            );
        });
        assert_eq!(
            fsx.read_to_string(&p).unwrap(),
            "{\"scripts\":{\"build\":\"tsc\"}}"
        );
    }
}
