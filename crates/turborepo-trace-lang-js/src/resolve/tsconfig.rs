use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use dashmap::DashMap;
use oxc_resolver::{
    ResolveError, ResolveOptions, TsConfig, TsconfigDiscovery, TsconfigOptions, TsconfigReferences,
};
use turborepo_trace_core::{DirCache, Observations, fs::normalize, glob::Glob, record};

use super::{
    CachedFs, Oxc, in_node_modules,
    overlay::{Entry, Overlay},
};

pub(super) const CONFIG_NAMES: [&str; 2] = ["tsconfig.json", "jsconfig.json"];

const MAX_REFERENCE_COVERAGE: usize = 1 << 20;

#[derive(Debug)]
pub(super) struct Config {
    pub(super) config: Arc<TsConfig>,
    pub(super) path: PathBuf,
    owner: Arc<Owner>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Governing {
    None,
    Level(usize),
    Fallback(usize),
    Reference(usize, usize),
}

#[derive(Debug)]
pub(super) struct Walk {
    pub(super) levels: Vec<(PathBuf, Option<Arc<DirConfig>>)>,
    pub(super) governing: Governing,
    pub(super) config: Option<Arc<TsConfig>>,
}

#[derive(Debug)]
pub(super) struct DirConfig {
    pub(super) path: PathBuf,
    pub(super) config: Option<Config>,
    refs: Vec<Config>,
    pub(super) ref_paths: Vec<PathBuf>,
    pub(super) errors: Vec<String>,
    pub(super) only_missing: bool,
    pub(super) observed: Arc<Observations>,
    pub(super) ref_observed: Vec<Arc<Observations>>,
}

pub(super) struct Load {
    pub(super) config: Result<Arc<TsConfig>, ResolveError>,
    pub(super) observed: Arc<Observations>,
}

fn coverage(config: &Result<Arc<TsConfig>, ResolveError>) -> usize {
    let Ok(c) = config else {
        return 0;
    };
    [&c.files, &c.include, &c.exclude]
        .into_iter()
        .flatten()
        .map(Vec::len)
        .sum()
}

enum Reference {
    Load(Arc<Load>),
    OverBudget(Arc<Observations>),
}

#[derive(Debug, Default)]
pub(super) struct LevelRecord {
    pub(super) inputs: Observations,
    pub(super) key: Arc<Observations>,
}

pub(super) struct Tsconfigs {
    fs: CachedFs,
    fallback: bool,
    loads: DashMap<PathBuf, Arc<Load>>,
    owners: DashMap<(PathBuf, bool, bool), Arc<Owner>>,
    spent: AtomicUsize,
    budget: usize,
    over_budget: DashMap<PathBuf, Arc<Observations>>,
    dirs: DashMap<PathBuf, Option<Arc<DirConfig>>>,
    files: DashMap<PathBuf, Option<Arc<TsConfig>>>,
    records: DashMap<(PathBuf, Option<usize>), Arc<LevelRecord>>,
    overlay: Option<Arc<Overlay>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LevelDiff {
    Same,
    Whole,
    Refs(Vec<PathBuf>),
}

impl std::fmt::Debug for Tsconfigs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tsconfigs")
            .field("fallback", &self.fallback)
            .finish_non_exhaustive()
    }
}

impl Tsconfigs {
    pub(super) fn new(fs: CachedFs, fallback: bool) -> Self {
        Tsconfigs {
            overlay: fs.overlay().cloned(),
            fs,
            fallback,
            loads: DashMap::new(),
            owners: DashMap::new(),
            spent: AtomicUsize::new(0),
            budget: MAX_REFERENCE_COVERAGE,
            over_budget: DashMap::new(),
            dirs: DashMap::new(),
            files: DashMap::new(),
            records: DashMap::new(),
        }
    }

    pub(super) fn load(&self, path: &Path) -> Arc<Load> {
        if let Some(l) = self.loads.get(path) {
            return Arc::clone(&l);
        }
        let l = self.parse(path);
        self.loads.insert(path.to_path_buf(), Arc::clone(&l));
        l
    }

    fn parse(&self, path: &Path) -> Arc<Load> {
        let loader = Oxc::new_with_file_system(self.fs.for_loader(), loader_options());
        let (config, observed) = record::capture(|| loader.resolve_tsconfig(path));
        Arc::new(Load {
            config,
            observed: Arc::new(kept_directories(self.fs.cache(), observed)),
        })
    }

    fn load_reference(&self, path: &Path) -> Reference {
        if let Some(l) = self.loads.get(path) {
            return Reference::Load(Arc::clone(&l));
        }
        if let Some(o) = self.over_budget.get(path) {
            return Reference::OverBudget(Arc::clone(&o));
        }
        let l = self.parse(path);
        match self.loads.entry(path.to_path_buf()) {
            dashmap::mapref::entry::Entry::Occupied(e) => Reference::Load(Arc::clone(e.get())),
            dashmap::mapref::entry::Entry::Vacant(e) => {
                if let Some(o) = self.over_budget.get(path) {
                    return Reference::OverBudget(Arc::clone(&o));
                }
                if self.afford(coverage(&l.config)) {
                    e.insert(Arc::clone(&l));
                    Reference::Load(l)
                } else {
                    drop(e);
                    let observed = Arc::clone(&l.observed);
                    let entry = self
                        .over_budget
                        .entry(path.to_path_buf())
                        .or_insert_with(|| Arc::clone(&observed));
                    Reference::OverBudget(Arc::clone(entry.value()))
                }
            }
        }
    }

    fn afford(&self, entries: usize) -> bool {
        let mut spent = self.spent.load(Ordering::Relaxed);
        loop {
            let Some(next) = spent.checked_add(entries) else {
                return false;
            };
            if next > self.budget {
                return false;
            }
            match self.spent.compare_exchange_weak(
                spent,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(current) => spent = current,
            }
        }
    }

    fn owner(
        &self,
        path: &Path,
        config: &Arc<TsConfig>,
        jsconfig: bool,
        has_refs: bool,
    ) -> Arc<Owner> {
        let key = (path.to_path_buf(), jsconfig, has_refs);
        if let Some(o) = self.owners.get(&key) {
            return Arc::clone(&o);
        }
        let o = Arc::new(Owner::new(config, jsconfig, has_refs));
        self.owners.insert(key, Arc::clone(&o));
        o
    }

    pub(super) fn clear(&self) {
        self.loads.clear();
        self.owners.clear();
        self.over_budget.clear();
        self.spent.store(0, Ordering::Relaxed);
        self.dirs.clear();
        self.files.clear();
        self.records.clear();
    }

    pub(super) fn level_record(
        &self,
        dir: &Path,
        governing: Option<usize>,
        make: impl FnOnce() -> LevelRecord,
    ) -> Arc<LevelRecord> {
        let key = (dir.to_path_buf(), governing);
        if let Some(r) = self.records.get(&key) {
            return Arc::clone(&r);
        }
        let r = Arc::new(make());
        self.records.insert(key, Arc::clone(&r));
        r
    }

    pub(super) fn governing(
        &self,
        fs: &DirCache,
        file: &Path,
        package_dir: Option<&Path>,
    ) -> Option<Arc<TsConfig>> {
        if in_node_modules(fs, file) || !file.is_absolute() {
            return None;
        }
        if let Some(g) = self.files.get(file) {
            return g.clone();
        }
        let g = self.discover(fs, file, package_dir);
        self.files.insert(file.to_path_buf(), g.clone());
        g
    }

    fn discover(
        &self,
        fs: &DirCache,
        file: &Path,
        package_dir: Option<&Path>,
    ) -> Option<Arc<TsConfig>> {
        self.find(fs, file, package_dir, &mut |_, _| {}).0
    }

    pub(super) fn walk(&self, fs: &DirCache, file: &Path, package_dir: Option<&Path>) -> Walk {
        if in_node_modules(fs, file) || !file.is_absolute() {
            return Walk {
                levels: Vec::new(),
                governing: Governing::None,
                config: None,
            };
        }
        let mut levels = Vec::new();
        let (config, governing) = self.find(fs, file, package_dir, &mut |d, dc| {
            levels.push((d.to_path_buf(), dc.cloned()));
        });
        Walk {
            levels,
            governing,
            config,
        }
    }

    fn find(
        &self,
        fs: &DirCache,
        file: &Path,
        package_dir: Option<&Path>,
        visit: &mut dyn FnMut(&Path, Option<&Arc<DirConfig>>),
    ) -> (Option<Arc<TsConfig>>, Governing) {
        let file_str = file.to_string_lossy();
        let mut fallback: Option<(Arc<TsConfig>, usize)> = None;
        let found = |c: &Config| Arc::clone(&c.config);
        let mut cur = file.parent();
        let mut level = 0usize;
        while let Some(d) = cur {
            cur = d.parent();
            let dc = self.dir_config(fs, d);
            visit(d, dc.as_ref());
            let at = level;
            level += 1;
            let Some(dc) = dc else {
                continue;
            };
            if let Some(r) = dc.refs.iter().find(|r| r.owner.covers(file, &file_str)) {
                let idx = dc.ref_paths.iter().position(|p| *p == r.path).unwrap_or(0);
                return (Some(found(r)), Governing::Reference(at, idx));
            }
            let Some(c) = &dc.config else {
                continue;
            };
            if !c.owner.solution && c.owner.covers(file, &file_str) {
                return (Some(found(c)), Governing::Level(at));
            }
            if fallback.is_none() && package_dir.is_none_or(|p| d.starts_with(p)) {
                fallback = Some((found(c), at));
            }
        }
        match fallback {
            Some((c, at)) if self.fallback => (Some(c), Governing::Fallback(at)),
            _ => (None, Governing::None),
        }
    }

    pub(super) fn dir_config(&self, fs: &DirCache, d: &Path) -> Option<Arc<DirConfig>> {
        if let Some(c) = self.dirs.get(d) {
            return c.clone();
        }
        let c = self.load_dir(fs, d).map(Arc::new);
        self.dirs.insert(d.to_path_buf(), c.clone());
        c
    }

    fn load_dir(&self, fs: &DirCache, d: &Path) -> Option<DirConfig> {
        let overlaid = |p: &Path| self.overlay.as_ref().and_then(|o| o.entry(fs, p));
        let on_disk = |p: &Path| match &self.overlay {
            Some(o) => o.on_disk(fs, p).into_owned(),
            None => p.to_path_buf(),
        };
        let (path, js) = CONFIG_NAMES
            .iter()
            .map(|n| d.join(n))
            .zip([false, true])
            .find(|(p, _)| match overlaid(p) {
                Some(e) => e == Entry::File,
                None => fs.is_file(&on_disk(p)),
            })?;
        // oxc clears `references` when loading with references disabled: read them from
        // the file. A file that oxc could not parse has none here either.
        let text = match self.overlay.as_ref().and_then(|o| o.read(fs, &path)) {
            Some(r) => r,
            None => fs.read_cached(&on_disk(&path)),
        };
        let ref_paths: Vec<PathBuf> = text
            .ok()
            .and_then(|b| String::from_utf8(b.to_vec()).ok())
            .and_then(|s| TsConfig::parse(true, &path, &path, s).ok())
            .map(|t| {
                t.references
                    .iter()
                    .map(|r| normalize(&d.join(&r.path)))
                    .filter(|p| *p != path && *p != d)
                    .collect()
            })
            .unwrap_or_default();
        let mut errors = Vec::new();
        let mut only_missing = true;
        let mut failed = |e: &oxc_resolver::ResolveError| {
            only_missing &= matches!(e, oxc_resolver::ResolveError::TsconfigNotFound(_));
        };
        let own = self.load(&path);
        let config = match &own.config {
            Ok(c) => Some(Config {
                owner: self.owner(&path, c, js, !ref_paths.is_empty()),
                config: Arc::clone(c),
                path: path.clone(),
            }),
            Err(e) => {
                failed(e);
                errors.push(format!("not loaded, its `paths` are ignored: {e}"));
                None
            }
        };
        let mut refs = Vec::new();
        let mut ref_observed = Vec::with_capacity(ref_paths.len());
        let mut afforded = true;
        for r in &ref_paths {
            let l = match self.load_reference(r) {
                Reference::Load(l) => l,
                Reference::OverBudget(observed) => {
                    afforded = false;
                    errors.push(format!(
                        "skipped project reference {}: its coverage does not fit the {} entries \
                         discovery keeps for references",
                        r.display(),
                        self.budget,
                    ));
                    ref_observed.push(observed);
                    continue;
                }
            };
            match &l.config {
                Ok(c) => refs.push(Config {
                    owner: self.owner(r, c, false, false),
                    config: Arc::clone(c),
                    path: r.clone(),
                }),
                Err(e) => {
                    failed(e);
                    errors.push(format!("skipped project reference {}: {e}", r.display()));
                }
            }
            ref_observed.push(Arc::clone(&l.observed));
        }
        only_missing &= afforded;
        Some(DirConfig {
            path,
            config,
            refs,
            ref_paths,
            errors,
            only_missing,
            observed: Arc::clone(&own.observed),
            ref_observed,
        })
    }
}

fn kept_directories(fs: &DirCache, mut observed: Observations) -> Observations {
    if observed.listings.is_empty() {
        return observed;
    }
    let real = |p: &Path| fs.canonicalize(p).path;
    let read: Vec<PathBuf> = (observed.reads.iter())
        .chain(&observed.view_reads)
        .chain(&observed.loader_reads)
        .flat_map(|r| [real(r), r.clone()])
        .collect();
    let listings = std::mem::take(&mut observed.listings)
        .into_iter()
        .filter(|(parent, pattern)| {
            let Some(name) = record::pattern_name(pattern) else {
                return true;
            };
            let dir = parent.join(name);
            let there = real(&dir);
            !read
                .iter()
                .any(|r| r.starts_with(&dir) || r.starts_with(&there))
        })
        .collect();
    observed.listings = listings;
    observed
}

fn loader_options() -> ResolveOptions {
    ResolveOptions {
        builtin_modules: true,
        symlinks: false,
        node_path: false,
        tsconfig: Some(TsconfigDiscovery::Manual(TsconfigOptions {
            config_file: PathBuf::from("/"),
            references: TsconfigReferences::Disabled,
        })),
        ..ResolveOptions::default()
    }
}

pub(super) fn recorded(fs: &DirCache, observed: Observations) -> Observations {
    let mut out = Observations {
        path_reads: observed.path_reads,
        packages: observed.packages,
        links: observed.links,
        key: observed.key,
        ..Observations::default()
    };
    let base = fs.base();
    let machines = |p: &Path| -> bool {
        let Some(base) = base else {
            return false;
        };
        if p.starts_with(base) {
            return false;
        }
        let Some(above) = base.ancestors().skip(1).find(|a| p.starts_with(a)) else {
            return false;
        };
        let mut rest = p.strip_prefix(above).unwrap_or(p).components();
        let first = rest.next();
        rest.next().is_none() || first.is_some_and(|c| c.as_os_str() == "node_modules")
    };
    let real = |p: PathBuf, out: &mut Observations| -> PathBuf {
        if in_node_modules(fs, &p) {
            if let Some(name) = installed_name(&p) {
                out.packages.push(name);
            }
            return p;
        }
        let rp = fs.canonicalize(&p);
        if rp.links.is_empty()
            || rp
                .links
                .iter()
                .any(|(l, _)| base.is_some_and(|b| !l.starts_with(b)))
        {
            return p;
        }
        for (link, _) in rp.links {
            out.reads.push(link.clone());
            out.links.push(link);
        }
        rp.path
    };
    for p in observed.missing {
        if !machines(&p) {
            let p = real(p, &mut out);
            out.missing.push(p);
        }
    }
    for p in observed.reads {
        let p = real(p, &mut out);
        out.reads.push(p);
    }
    for p in observed.view_reads {
        if !machines(&p) {
            let p = real(p, &mut out);
            out.view_reads.push(p);
        }
    }
    for p in observed.loader_reads {
        if !machines(&p) {
            let p = real(p, &mut out);
            out.loader_reads.push(p);
        }
    }
    for (parent, pattern) in observed.listings {
        let Some(name) = record::pattern_name(&pattern) else {
            out.listings.push((parent, pattern));
            continue;
        };
        let at = parent.join(&name);
        if machines(&at) {
            continue;
        }
        let at = real(at, &mut out);
        if let (Some(parent), Some(name)) = (at.parent(), at.file_name()) {
            out.listings.push((
                parent.to_path_buf(),
                record::literal_pattern(&name.to_string_lossy()),
            ));
        }
    }
    out.dedup();
    out
}

fn installed_name(p: &Path) -> Option<String> {
    let mut after: Option<Vec<&str>> = None;
    for c in p.components() {
        let c = c.as_os_str().to_str()?;
        if c == "node_modules" {
            after = Some(Vec::new());
        } else if let Some(a) = &mut after
            && a.len() < 2
        {
            a.push(c);
        }
    }
    match after?.as_slice() {
        [scope, name, ..] if scope.starts_with('@') => Some(format!("{scope}/{name}")),
        [name, ..] if !name.starts_with('@') => Some((*name).to_owned()),
        _ => None,
    }
}

impl DirConfig {
    pub(super) fn loaded(&self, path: &Path) -> bool {
        self.refs.iter().any(|r| r.path == path)
    }

    pub(super) fn reference_covers(&self, path: &Path, file: &Path, file_str: &str) -> bool {
        self.refs
            .iter()
            .any(|r| r.path == path && r.owner.covers(file, file_str))
    }

    pub(super) fn diff(&self, other: &DirConfig) -> LevelDiff {
        if self.path != other.path || self.errors != other.errors {
            return LevelDiff::Whole;
        }
        match (&self.config, &other.config) {
            (Some(a), Some(b)) if a.owner.same(&b.owner) => {}
            (None, None) => {}
            _ => return LevelDiff::Whole,
        }
        let common = |a: &[PathBuf], b: &[PathBuf]| -> Vec<PathBuf> {
            a.iter().filter(|r| b.contains(r)).cloned().collect()
        };
        let both = common(&self.ref_paths, &other.ref_paths);
        if both != common(&other.ref_paths, &self.ref_paths) {
            return LevelDiff::Whole;
        }
        let find = |dc: &'_ DirConfig, r: &Path| -> Option<usize> {
            dc.refs.iter().position(|c| c.path == r)
        };
        let mut differ: Vec<PathBuf> = Vec::new();
        for r in self.ref_paths.iter().chain(&other.ref_paths) {
            if differ.contains(r) {
                continue;
            }
            let same = both.contains(r)
                && match (find(self, r), find(other, r)) {
                    (Some(a), Some(b)) => self.refs[a].owner.same(&other.refs[b].owner),
                    (None, None) => true,
                    _ => false,
                };
            if !same {
                differ.push(r.clone());
            }
        }
        if differ.is_empty() {
            LevelDiff::Same
        } else {
            LevelDiff::Refs(differ)
        }
    }
}

#[derive(Debug)]
struct Owner {
    dir: PathBuf,
    allow_js: bool,
    solution: bool,
    files: Option<Vec<PathBuf>>,
    include: Option<Vec<Pattern>>,
    exclude: Option<Vec<Pattern>>,
}

#[derive(Debug)]
struct Pattern {
    exact: String,
    glob: Glob,
    any_file: bool,
}

impl Pattern {
    fn new(p: &Path) -> Self {
        let exact = p.to_string_lossy().into_owned();
        let last = exact.rsplit('/').next().unwrap_or(&exact);
        let glob = if last.contains(['.', '*', '?']) {
            exact.clone()
        } else {
            format!("{}/**/*", exact.trim_end_matches('/'))
        };
        Pattern {
            any_file: glob.ends_with('*'),
            glob: Glob::new_lenient(&literal_glob(&glob)),
            exact,
        }
    }

    fn matches(&self, path: &str, ext_allowed: bool) -> bool {
        if self.exact == path {
            return true;
        }
        if self.any_file && !ext_allowed {
            return false;
        }
        self.glob.matches(path)
    }
}

fn literal_glob(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    for c in pattern.chars() {
        if matches!(c, '[' | ']' | '{' | '}' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

impl Owner {
    fn same(&self, other: &Owner) -> bool {
        let pats = |v: &Option<Vec<Pattern>>| {
            v.as_ref()
                .map(|v| v.iter().map(|p| p.exact.clone()).collect::<Vec<_>>())
        };
        self.dir == other.dir
            && self.allow_js == other.allow_js
            && self.solution == other.solution
            && self.files == other.files
            && pats(&self.include) == pats(&other.include)
            && pats(&self.exclude) == pats(&other.exclude)
    }

    fn new(c: &TsConfig, jsconfig: bool, has_refs: bool) -> Self {
        let pats = |v: &Option<Vec<PathBuf>>| {
            v.as_ref()
                .map(|v| v.iter().map(|p| Pattern::new(p)).collect::<Vec<_>>())
        };
        Owner {
            dir: c.directory().to_path_buf(),
            allow_js: c.compiler_options.allow_js.unwrap_or(jsconfig),
            solution: has_refs
                && matches!(c.files.as_deref(), Some([]))
                && matches!(c.include.as_deref(), Some([])),
            files: c.files.clone(),
            include: pats(&c.include),
            exclude: pats(&c.exclude),
        }
    }

    fn covers(&self, path: &Path, path_str: &str) -> bool {
        if self
            .files
            .as_ref()
            .is_some_and(|f| f.iter().any(|f| f == path))
        {
            return true;
        }
        let (ts, js) = match path.extension().and_then(|e| e.to_str()) {
            Some("ts" | "tsx" | "mts" | "cts") => (true, false),
            Some("js" | "jsx" | "mjs" | "cjs") => (false, true),
            Some(_) => (false, false),
            None => return false,
        };
        if js && !self.allow_js {
            return false;
        }
        let ext_allowed = ts || js;
        let included = match &self.include {
            None => self.files.is_none() && path.starts_with(&self.dir) && ext_allowed,
            Some(p) => p.iter().any(|p| p.matches(path_str, ext_allowed)),
        };
        included
            && !self
                .exclude
                .as_ref()
                .is_some_and(|p| p.iter().any(|p| p.matches(path_str, ext_allowed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(json: &str, jsconfig: bool) -> Owner {
        let mut c = TsConfig::parse(
            true,
            Path::new("/p/tsconfig.json"),
            Path::new("/p/tsconfig.json"),
            json.to_string(),
        )
        .unwrap();
        // `build()` is internal to oxc; absolutize like it does.
        let abs = |v: &mut Option<Vec<PathBuf>>| {
            if let Some(v) = v {
                for p in v.iter_mut() {
                    *p = normalize(&Path::new("/p").join(&*p));
                }
            }
        };
        abs(&mut c.files);
        abs(&mut c.include);
        abs(&mut c.exclude);
        Owner::new(&c, jsconfig, false)
    }

    fn covers(o: &Owner, p: &str) -> bool {
        o.covers(Path::new(p), p)
    }

    /// A temporary tree as a repository root is given (its links resolved: the
    /// temporary directory lies behind one on macOS).
    fn root(dir: &tempfile::TempDir) -> PathBuf {
        turborepo_trace_core::fs::normalize(&std::fs::canonicalize(dir.path()).unwrap())
    }

    fn write(root: &Path, rel: &str, contents: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, contents).unwrap();
    }

    fn discovery(cache: &Arc<DirCache>) -> Tsconfigs {
        Tsconfigs::new(CachedFs::new_shared(Arc::clone(cache)), true)
    }

    fn retained(dc: &DirConfig) -> usize {
        let size = |o: &Owner| {
            o.files.as_ref().map_or(0, Vec::len)
                + o.include.as_ref().map_or(0, Vec::len)
                + o.exclude.as_ref().map_or(0, Vec::len)
        };
        dc.refs.iter().map(|c| size(&c.owner)).sum()
    }

    #[test]
    fn references_to_one_config_share_its_coverage() {
        let d = tempfile::tempdir().unwrap();
        let r = root(&d);
        write(&r, "package.json", "{}");
        write(&r, "shared/tsconfig.json", r#"{"files":["a.ts","b.ts"]}"#);
        let refs = r#"{"references":[{"path":"../shared/tsconfig.json"}]}"#;
        write(&r, "a/tsconfig.json", refs);
        write(&r, "b/tsconfig.json", refs);
        let cache = Arc::new(DirCache::new());
        let tsconfigs = discovery(&cache);
        let a = tsconfigs.dir_config(&cache, &r.join("a")).unwrap();
        let b = tsconfigs.dir_config(&cache, &r.join("b")).unwrap();
        assert_eq!(a.refs.len(), 1);
        assert_eq!(b.refs.len(), 1);
        assert!(Arc::ptr_eq(&a.refs[0].config, &b.refs[0].config));
        assert!(Arc::ptr_eq(&a.refs[0].owner, &b.refs[0].owner));
        assert!(covers(
            &a.refs[0].owner,
            &r.join("shared/a.ts").to_string_lossy()
        ));
    }

    #[test]
    fn reference_aliases_stop_at_the_coverage_the_run_affords() {
        let d = tempfile::tempdir().unwrap();
        let r = root(&d);
        write(&r, "package.json", "{}");
        write(&r, "coverage.json", r#"{"files":["a.ts","b.ts","c.ts"]}"#);
        let aliases = 8;
        for i in 0..aliases {
            turborepo_trace_core::os::symlink("coverage.json", r.join(format!("alias{i}.json")))
                .unwrap();
        }
        let refs: Vec<String> = (0..aliases)
            .map(|i| format!(r#"{{"path":"./alias{i}.json"}}"#))
            .collect();
        write(
            &r,
            "tsconfig.json",
            &format!(r#"{{"references":[{}]}}"#, refs.join(",")),
        );
        let cache = Arc::new(DirCache::new());
        let mut tsconfigs = discovery(&cache);
        tsconfigs.budget = 9;
        let dc = tsconfigs.dir_config(&cache, &r).unwrap();
        assert_eq!(dc.refs.len(), 3, "{:?}", dc.errors);
        assert_eq!(retained(&dc), 9);
        assert_eq!(dc.errors.len(), aliases - 3, "{:?}", dc.errors);
        assert!(
            dc.errors
                .iter()
                .all(|e| e.contains("skipped project reference"))
        );
        let a = r.join("a.ts").to_string_lossy().into_owned();
        assert!(dc.refs.iter().all(|c| c.owner.covers(Path::new(&a), &a)));
    }

    #[test]
    fn coverage_follows_typescript() {
        let o = owner(
            r#"{"include":["**/*.ts","**/*.js","src"],"exclude":["gen"]}"#,
            false,
        );
        assert!(covers(&o, "/p/a/x.ts"));
        assert!(covers(&o, "/p/src/x.tsx"), "directory pattern");
        assert!(!covers(&o, "/p/a/x.js"), "js without allowJs");
        assert!(!covers(&o, "/p/gen/x.ts"), "excluded");
        assert!(!covers(&o, "/q/x.ts"), "outside");

        let o = owner(
            r#"{"compilerOptions":{"allowJs":true},"include":["**/*.ts","**/*.js"]}"#,
            false,
        );
        assert!(covers(&o, "/p/a/x.js"));
        assert!(!covers(&o, "/p/a/x.jsx"), "explicit extensions only");

        let o = owner(r#"{}"#, false);
        assert!(covers(&o, "/p/a/b.mts"));
        assert!(!covers(&o, "/p/a/b.js"));
        assert!(!covers(&o, "/p/a/b.json"));
        let o = owner(r#"{}"#, true);
        assert!(covers(&o, "/p/a/b.jsx"));
        let o = owner(r#"{"files":["a.ts"]}"#, false);
        assert!(covers(&o, "/p/a.ts"));
        assert!(!covers(&o, "/p/b.ts"));
    }

    #[test]
    fn tsconfig_patterns_read_brackets_and_braces_literally() {
        let o = owner(r#"{"include":["src/app/[lang]/**/*.ts"]}"#, false);
        assert!(covers(&o, "/p/src/app/[lang]/page.ts"));
        assert!(!covers(&o, "/p/src/app/l/page.ts"));

        let o = owner(
            r#"{"include":["**/*.ts"],"exclude":["src/{gen,out}/**"]}"#,
            false,
        );
        assert!(covers(&o, "/p/src/gen/x.ts"));
        assert!(!covers(&o, "/p/src/{gen,out}/x.ts"));
    }
}
