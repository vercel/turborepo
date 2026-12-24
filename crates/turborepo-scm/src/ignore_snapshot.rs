#![allow(clippy::disallowed_methods)]

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use ignore::{
    DirEntry, Match, WalkBuilder, WalkParallel,
    gitignore::{Gitignore, GitignoreBuilder},
};
use tracing::warn;
use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};

use crate::{
    GitCli,
    git_cli::{normalize_path, resolve_path},
};

/// A repository-wide snapshot of Git's ignore rules: every `.gitignore`
/// matcher, `info/exclude`, and the global excludes file.
///
/// `info/exclude` and the global excludes file are located by asking git —
/// `rev-parse --git-path info/exclude` and `config --path --get
/// core.excludesFile` — so a linked worktree and a custom `core.excludesFile`
/// are honored instead of being assumed to live at fixed paths under `.git`
/// and in the user's XDG config.
#[derive(Clone)]
pub struct IgnoreSnapshot {
    /// The directory the ancestor chain stops at, and therefore the outermost
    /// directory a matcher may live in: the worktree root for
    /// [`IgnoreSnapshot::load`] and the git root for
    /// [`IgnoreSnapshot::build`].
    root: PathBuf,
    /// Per-directory `.gitignore` matchers, keyed by the directory that holds
    /// each file. A matcher's patterns are scoped to that directory.
    matchers: HashMap<PathBuf, Arc<Gitignore>>,
    info_exclude: Option<Arc<Gitignore>>,
    global_exclude: Option<Arc<Gitignore>>,
    info_exclude_path: Option<PathBuf>,
    global_exclude_path: Option<PathBuf>,
}

impl IgnoreSnapshot {
    /// Build a snapshot from the tracked `.gitignore` paths and the excludes
    /// git reports for `root`.
    ///
    /// `gitignore_paths` must already be sorted and deduplicated, and contain
    /// only files literally named `.gitignore`; git attaches no meaning to
    /// files that merely end in that suffix.
    pub fn build(git: &GitCli, root: &Path, gitignore_paths: &[&str]) -> Self {
        use rayon::prelude::*;

        // Building each matcher compiles globs, so spread it across threads.
        let matchers: HashMap<PathBuf, Arc<Gitignore>> = gitignore_paths
            .par_iter()
            .filter_map(|rel| gitignore_matcher(&root.join(rel)))
            .collect();

        let info_exclude_path = git.git_path("info/exclude");
        let global_exclude_path = global_excludes_path(git, root);

        Self {
            info_exclude: matcher_at(root, info_exclude_path.as_deref()),
            global_exclude: matcher_at(root, global_exclude_path.as_deref()),
            info_exclude_path,
            global_exclude_path,
            matchers,
            root: root.to_path_buf(),
        }
    }

    /// Load every ignore rule git reads for `root`: each `.gitignore` from the
    /// worktree root down to `root`, every nested `.gitignore` below `root`
    /// that git would read, `info/exclude`, and the global excludes file.
    ///
    /// Pass `None` for `git` when the git executable is unavailable: the
    /// nearest `.git` directory and the default global excludes file are then
    /// located from the filesystem instead of asking git.
    pub fn load(git: Option<&GitCli>, root: &Path) -> Self {
        Self::load_with(git, root, |_| true)
    }

    /// Load the rules needed to walk `walk_root` inside `root`: like
    /// [`Self::load`], but nested `.gitignore` discovery is limited to the
    /// `walk_root` subtree instead of scanning the whole repository.
    pub fn load_for_walk(git: Option<&GitCli>, root: &Path, walk_root: &Path) -> Self {
        Self::load_scoped(git, root, walk_root, |_| true)
    }

    /// [`Self::load`], except that `keep_global_exclude` decides whether the
    /// global excludes file may be used. A caller that must observe changes to
    /// every rule it applies, such as the file watcher, declines the files it
    /// cannot watch.
    pub fn load_with(
        git: Option<&GitCli>,
        root: &Path,
        keep_global_exclude: impl Fn(&Path) -> bool,
    ) -> Self {
        Self::load_scoped(git, root, root, keep_global_exclude)
    }

    fn load_scoped(
        git: Option<&GitCli>,
        root: &Path,
        walk_root: &Path,
        keep_global_exclude: impl Fn(&Path) -> bool,
    ) -> Self {
        // Every matcher is keyed by the directory it lives in, so the root the
        // walk starts from and the paths checked against the snapshot have to
        // agree on how they spell a directory.
        let root = normalize_path(root);
        let logical_walk_root = walk_root.to_path_buf();
        let walk_root = normalize_path(walk_root);
        let (worktree_root, info_exclude_path, global_exclude_path) = match git {
            Some(git) => {
                let discovered = discover_git_dir(&root);
                let worktree_root = worktree_root(git)
                    .or_else(|| {
                        discovered
                            .as_ref()
                            .map(|(worktree_root, _)| worktree_root.clone())
                    })
                    .unwrap_or_else(|| root.clone());
                let info_exclude_path = git.git_path("info/exclude").or_else(|| {
                    discovered.map(|(_, git_dir)| git_dir.join("info").join("exclude"))
                });
                let global_exclude_path = global_excludes_path(git, &worktree_root);
                (worktree_root, info_exclude_path, global_exclude_path)
            }
            None => {
                let (worktree_root, git_dir) = match discover_git_dir(&root) {
                    Some((worktree_root, git_dir)) => (worktree_root, Some(git_dir)),
                    None => (root.clone(), None),
                };
                let info_exclude_path = git_dir.map(|git_dir| git_dir.join("info").join("exclude"));
                let global_exclude_path = default_global_excludes_path(&worktree_root);
                (worktree_root, info_exclude_path, global_exclude_path)
            }
        };
        let global_exclude_path = global_exclude_path.filter(|path| keep_global_exclude(path));
        // Compare the caller's logical spelling with the canonical walk root
        // after aligning Windows' verbatim prefix, so an ordinary path does
        // not trigger the symlink-root scans below.
        #[cfg(windows)]
        let logical_walk_root = align_windows_path_spelling(&logical_walk_root, &worktree_root);

        let mut snapshot = Self {
            info_exclude: matcher_at(&worktree_root, info_exclude_path.as_deref()),
            global_exclude: matcher_at(&worktree_root, global_exclude_path.as_deref()),
            info_exclude_path,
            global_exclude_path,
            matchers: HashMap::new(),
            root: worktree_root.clone(),
        };

        let mut loaded = HashSet::new();
        // Git consults every .gitignore from the worktree root down to the
        // directory holding the path, which includes the ancestors of a nested
        // Turbo root. `info/exclude` and the global excludes file take part in
        // the walk below, so they are loaded above, before any directory is
        // judged.
        for directory in directories_between(&worktree_root, &walk_root) {
            snapshot.add_gitignore(&directory.join(".gitignore"), &mut loaded);
        }
        snapshot.add_nested_gitignores(&walk_root, &mut loaded);
        if logical_walk_root != walk_root {
            // A symlinked package root still walks with its logical path, so
            // load the rules scoped to that path's ancestors and subtree as
            // well as the physical target's.
            for directory in directories_between(&worktree_root, &logical_walk_root) {
                snapshot.add_gitignore(&directory.join(".gitignore"), &mut loaded);
            }
            snapshot.add_nested_gitignores(&logical_walk_root, &mut loaded);
        }
        snapshot
    }

    /// A snapshot with no ignore rules, for a walk that does not apply them.
    pub fn empty(root: &Path) -> Self {
        Self {
            root: normalize_path(root),
            matchers: HashMap::new(),
            info_exclude: None,
            global_exclude: None,
            info_exclude_path: None,
            global_exclude_path: None,
        }
    }

    /// The directory the ancestor chain stops at: the worktree root for
    /// [`Self::load`] and the git root for [`Self::build`].
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Walk `root` with this snapshot as the only source of ignore rules.
    ///
    /// The walker does not read ignore files from disk: `.gitignore`,
    /// `info/exclude`, and the global excludes file come from the snapshot.
    /// Hidden files are yielded and `.git` metadata is skipped, matching the
    /// repository contents Git reports.
    pub fn walk(&self, root: impl AsRef<Path>) -> IgnoreWalk {
        let root = root.as_ref().to_path_buf();
        // Keep the caller's spelling when it already lives under the snapshot
        // root, as `build` does not normalize its root. Otherwise normalize so
        // a symlinked path (such as `/var` on macOS) still matches the loaded
        // matchers.
        let match_root = if root.starts_with(&self.root) {
            root.clone()
        } else {
            normalize_path(&root)
        };
        IgnoreWalk {
            snapshot: self.clone(),
            root,
            match_root,
            apply_rules: true,
            follow_links: false,
            sort_by_file_name: false,
            filter: None,
        }
    }

    /// Where `info/exclude` lives, whether or not it exists.
    pub fn info_exclude_path(&self) -> Option<&Path> {
        self.info_exclude_path.as_deref()
    }

    /// Where the global excludes file lives, whether or not it exists. `None`
    /// when git names none, or when the caller declined the file it named.
    pub fn global_exclude_path(&self) -> Option<&Path> {
        self.global_exclude_path.as_deref()
    }

    /// Whether no ignore rule can apply.
    pub fn is_empty(&self) -> bool {
        self.matchers.is_empty() && self.info_exclude.is_none() && self.global_exclude.is_none()
    }

    /// The `.gitignore` matcher that lives in `dir`, if any.
    pub fn matcher_for_dir(&self, dir: &Path) -> Option<&Arc<Gitignore>> {
        self.matchers.get(dir)
    }

    /// Collect the matchers applicable to entries of `dir`, ordered deepest
    /// first, into `chain` (cleared first).
    pub fn ancestor_chain(&self, dir: &Path, chain: &mut Vec<Arc<Gitignore>>) {
        self.ancestor_chain_with(dir, None, chain);
    }

    fn ancestor_chain_with(
        &self,
        dir: &Path,
        extra: Option<&HashMap<PathBuf, Arc<Gitignore>>>,
        chain: &mut Vec<Arc<Gitignore>>,
    ) {
        chain.clear();
        let mut current = dir;
        loop {
            if let Some(matcher) = self.matchers.get(current) {
                chain.push(matcher.clone());
            } else if let Some(matcher) = extra.and_then(|extra| extra.get(current)) {
                chain.push(matcher.clone());
            }
            if current == self.root {
                break;
            }
            let Some(parent) = current.parent() else {
                break;
            };
            current = parent;
        }
    }

    /// Adds newly discovered `.gitignore` files to the snapshot, returning
    /// `true` if any added matcher contains whitelist (negation) rules.
    pub fn add_gitignores(&mut self, gitignore_paths: &[&str]) -> bool {
        let mut has_whitelists = false;
        for rel in gitignore_paths {
            let path = self.root.join(rel);
            if !path.exists() {
                continue;
            }
            let Some((directory, matcher)) = gitignore_matcher(&path) else {
                continue;
            };
            has_whitelists |= matcher.num_whitelists() > 0;
            self.matchers.insert(directory, matcher);
        }
        has_whitelists
    }

    /// Evaluates whether `path` or any of its ancestor directories beneath
    /// `self.root` is ignored using the full ancestor chain followed by
    /// `info/exclude` and the global excludes file.
    pub fn is_ignored_path(&self, path: &Path, is_dir: bool) -> bool {
        // Callers may hand over a path without Windows' verbatim prefix (for
        // example one produced by `dunce`). Align the spelling lexically so
        // ancestor and matcher lookups match `self.root` without resolving
        // symlinks in caller-supplied paths.
        #[cfg(windows)]
        let normalized = align_windows_path_spelling(path, &self.root);
        #[cfg(windows)]
        let path = normalized.as_path();

        if self.is_ignored_by_ancestors(path, is_dir) {
            return true;
        }
        // Git cannot re-include a file beneath an excluded directory, so one
        // ignored ancestor settles the path.
        let mut current = path.parent();
        while let Some(directory) = current {
            if directory == self.root || !directory.starts_with(&self.root) {
                break;
            }
            if self.is_ignored_by_ancestors(directory, true) {
                return true;
            }
            current = directory.parent();
        }
        false
    }

    /// Apply git's precedence rules to a chain of ancestor matchers ordered
    /// deepest-first, then `info/exclude`, then the global excludes file: the
    /// first matcher with a verdict for `path` wins.
    ///
    /// Checking only `path` itself (not its parents) is sound because the
    /// caller prunes ignored directories, so every ancestor of a visited entry
    /// has already been ruled non-ignored, mirroring git's rule that files
    /// under an excluded directory cannot be re-included.
    pub fn is_ignored(&self, chain: &[Arc<Gitignore>], path: &Path, is_dir: bool) -> bool {
        let matchers = chain.iter().map(Arc::as_ref).chain(self.excludes());
        first_verdict(matchers, path, is_dir)
    }

    /// The verdict of the matcher in `path`'s own directory and of every
    /// directory above it up to [`Self::root`], deepest first, then the two
    /// git-owned excludes files.
    fn is_ignored_by_ancestors(&self, path: &Path, is_dir: bool) -> bool {
        let mut current = path.parent();
        while let Some(directory) = current {
            if !directory.starts_with(&self.root) {
                break;
            }
            if let Some(matcher) = self.matchers.get(directory)
                && let Some(ignored) = verdict(matcher, path, is_dir)
            {
                return ignored;
            }
            if directory == self.root {
                break;
            }
            current = directory.parent();
        }
        first_verdict(self.excludes(), path, is_dir)
    }

    fn excludes(&self) -> impl Iterator<Item = &Gitignore> {
        self.info_exclude
            .as_deref()
            .into_iter()
            .chain(self.global_exclude.as_deref())
    }

    fn is_root_ignored(&self, match_root: &Path, root: &Path) -> bool {
        let is_dir = fs::metadata(root).is_ok_and(|metadata| metadata.is_dir());
        self.is_ignored_path(match_root, is_dir)
    }

    /// Add the matcher for one `.gitignore` file, once per path.
    fn add_gitignore(&mut self, path: &Path, loaded: &mut HashSet<PathBuf>) {
        if !loaded.insert(path.to_path_buf()) || !path.is_file() {
            return;
        }
        if let Some((directory, matcher)) = gitignore_matcher(path) {
            self.matchers.insert(directory, matcher);
        }
    }

    /// Discover the `.gitignore` files below `root`, skipping ignored
    /// directories.
    fn add_nested_gitignores(&mut self, root: &Path, loaded: &mut HashSet<PathBuf>) {
        // Git never reads a .gitignore below an ignored directory, and cannot
        // re-include anything there, so skipping those subtrees keeps start-up
        // independent of what is inside directories like `node_modules`.
        let mut chain = Vec::new();
        let mut directories = vec![root.to_path_buf()];
        while let Some(directory) = directories.pop() {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            let mut children = Vec::new();
            for entry in entries.filter_map(Result::ok) {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    if entry.file_name() != ".git" {
                        children.push(entry.path());
                    }
                } else if kind.is_file() && entry.file_name() == ".gitignore" {
                    self.add_gitignore(&entry.path(), loaded);
                }
            }
            // The directory's own .gitignore is loaded above, before its
            // children are checked against it.
            self.ancestor_chain(&directory, &mut chain);
            directories.extend(
                children
                    .into_iter()
                    .filter(|child| !self.is_ignored(&chain, child, true)),
            );
        }
    }
}

type EntryFilter = Arc<dyn Fn(&DirEntry) -> bool + Send + Sync + 'static>;

/// A directory walk whose ignore rules come from an [`IgnoreSnapshot`].
///
/// Builder options cover only traversal and entry selection. Ignore-rule policy
/// stays with the snapshot.
pub struct IgnoreWalk {
    snapshot: IgnoreSnapshot,
    root: PathBuf,
    match_root: PathBuf,
    apply_rules: bool,
    follow_links: bool,
    sort_by_file_name: bool,
    filter: Option<EntryFilter>,
}

impl IgnoreWalk {
    /// Whether to follow symbolic links. Disabled by default.
    pub fn follow_links(mut self, yes: bool) -> Self {
        self.follow_links = yes;
        self
    }

    /// Order each directory's entries by file name. Disabled by default.
    pub fn sort_by_file_name(mut self) -> Self {
        self.sort_by_file_name = true;
        self
    }

    /// Whether the snapshot's ignore rules apply. Enabled by default; disabling
    /// them leaves only traversal settings.
    pub fn ignore_rules(mut self, yes: bool) -> Self {
        self.apply_rules = yes;
        self
    }

    /// Add an entry filter that runs alongside the snapshot's rules.
    pub fn filter_entry<F>(mut self, filter: F) -> Self
    where
        F: Fn(&DirEntry) -> bool + Send + Sync + 'static,
    {
        self.filter = Some(Arc::new(filter));
        self
    }

    /// Build a single-threaded walk.
    pub fn build(self) -> ignore::Walk {
        if self.apply_rules && self.snapshot.is_root_ignored(&self.match_root, &self.root) {
            return WalkBuilder::empty().build();
        }
        self.builder().build()
    }

    /// Build a parallel walk.
    pub fn build_parallel(self) -> WalkParallel {
        if self.apply_rules && self.snapshot.is_root_ignored(&self.match_root, &self.root) {
            return WalkBuilder::empty().build_parallel();
        }
        self.builder().build_parallel()
    }

    fn builder(&self) -> WalkBuilder {
        let mut builder = WalkBuilder::new(&self.root);
        builder
            .hidden(false)
            .ignore(false)
            .git_ignore(false)
            .git_exclude(false)
            .git_global(false)
            .parents(false)
            .require_git(false);
        if self.follow_links {
            builder.follow_links(true);
        }
        if self.sort_by_file_name {
            builder.sort_by_file_name(|left, right| left.cmp(right));
        }

        let snapshot = self.snapshot.clone();
        let root = self.root.clone();
        let match_root = self.match_root.clone();
        let apply_rules = self.apply_rules;
        let follow_links = self.follow_links;
        let filter = self.filter.clone();
        let extra_matchers = Arc::new(Mutex::new(HashMap::<PathBuf, Arc<Gitignore>>::new()));
        if apply_rules && follow_links {
            let mut extra = extra_matchers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            load_linked_gitignore(&snapshot, &match_root, &mut extra);
        }
        let extra_matchers_for_filter = extra_matchers.clone();
        builder.filter_entry(move |entry| {
            if entry.file_name() == ".git" {
                return false;
            }
            let relative = match entry.path().strip_prefix(&root) {
                Ok(relative) => relative,
                Err(_) => entry.path(),
            };
            let path = if relative.as_os_str().is_empty() {
                match_root.clone()
            } else {
                match_root.join(relative)
            };
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            if apply_rules {
                let parent = path.parent().unwrap_or(match_root.as_path());
                let chain = {
                    let extra = extra_matchers_for_filter
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let mut chain = Vec::new();
                    snapshot.ancestor_chain_with(parent, Some(&extra), &mut chain);
                    chain
                };
                if snapshot.is_ignored(&chain, &path, is_dir) {
                    return false;
                }
            }
            if let Some(filter) = filter.as_ref()
                && !filter(entry)
            {
                return false;
            }
            if apply_rules && follow_links && is_dir {
                let mut extra = extra_matchers_for_filter
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                load_linked_gitignore(&snapshot, &path, &mut extra);
            }
            true
        });
        builder
    }
}

/// Load the `.gitignore` of a directory reached through a followed link when
/// the snapshot did not already read it from that logical path.
fn load_linked_gitignore(
    snapshot: &IgnoreSnapshot,
    directory: &Path,
    extra: &mut HashMap<PathBuf, Arc<Gitignore>>,
) {
    if snapshot.matcher_for_dir(directory).is_some() || extra.contains_key(directory) {
        return;
    }
    let path = directory.join(".gitignore");
    if !path.is_file() {
        return;
    }
    if let Some((directory, matcher)) = gitignore_matcher(&path) {
        extra.insert(directory, matcher);
    }
}

/// Feeds an ignore file's lines into `builder`, reading it through a
/// regular-file, bounded reader instead of the builder's own `add`: a
/// `.gitignore` comes from the checkout, so a committed link to a host stream
/// is refused rather than read until memory runs out.
fn add_gitignore_lines(builder: &mut GitignoreBuilder, path: &Path) {
    let Ok(contents) = read_regular_file_bounded(path, MAX_CONFIG_FILE_BYTES) else {
        return;
    };
    for (i, line) in contents.lines().enumerate() {
        let line = if i == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        let _ = builder.add_line(None, line);
    }
}

/// The matcher for one `.gitignore` file, with the directory that scopes it.
fn gitignore_matcher(path: &Path) -> Option<(PathBuf, Arc<Gitignore>)> {
    let directory = path.parent()?.to_path_buf();
    let mut builder = GitignoreBuilder::new(&directory);
    add_gitignore_lines(&mut builder, path);
    let matcher = builder.build().ok()?;
    (!matcher.is_empty()).then(|| (directory, Arc::new(matcher)))
}

/// Build a matcher for a git-owned ignore file (`info/exclude` or the global
/// excludes file), which lives outside the checkout and is read directly.
fn build_matcher(base: &Path, path: &Path) -> Option<Arc<Gitignore>> {
    if !path.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(base);
    if let Some(error) = builder.add(path) {
        warn!(%error, path = %path.display(), "invalid Git ignore file");
    }
    match builder.build() {
        Ok(matcher) if !matcher.is_empty() => Some(Arc::new(matcher)),
        Ok(_) => None,
        Err(error) => {
            warn!(%error, path = %path.display(), "invalid Git ignore file");
            None
        }
    }
}

fn matcher_at(base: &Path, path: Option<&Path>) -> Option<Arc<Gitignore>> {
    path.and_then(|path| build_matcher(base, path))
}

#[cfg(windows)]
fn align_windows_path_spelling(path: &Path, root: &Path) -> PathBuf {
    use std::ffi::OsString;

    const VERBATIM_PREFIX: &str = r"\\?\";

    let root_is_verbatim = root.to_string_lossy().starts_with(VERBATIM_PREFIX);
    let path_is_verbatim = path.to_string_lossy().starts_with(VERBATIM_PREFIX);
    if root_is_verbatim && !path_is_verbatim {
        let mut prefixed = OsString::from(VERBATIM_PREFIX);
        prefixed.push(path.as_os_str());
        PathBuf::from(prefixed)
    } else {
        path.to_path_buf()
    }
}

/// The first matcher with a verdict decides, and no verdict means git does not
/// ignore the path.
fn first_verdict<'a>(
    mut matchers: impl Iterator<Item = &'a Gitignore>,
    path: &Path,
    is_dir: bool,
) -> bool {
    matchers
        .find_map(|matcher| verdict(matcher, path, is_dir))
        .unwrap_or(false)
}

fn verdict(matcher: &Gitignore, path: &Path, is_dir: bool) -> Option<bool> {
    match matcher.matched(path, is_dir) {
        Match::None => None,
        Match::Ignore(_) => Some(true),
        Match::Whitelist(_) => Some(false),
    }
}

/// The top of the worktree git runs in, which can be an ancestor of a nested
/// Turbo root.
fn worktree_root(git: &GitCli) -> Option<PathBuf> {
    let stdout = git.output(["rev-parse", "--show-toplevel"]).ok()?;
    resolve_path(git.root(), stdout.split(|byte| *byte == b'\n').next()?)
}

/// Locate the nearest `.git` directory above `root` without invoking git,
/// returning the worktree root and the common git directory that holds
/// `info/exclude`. Supports both a `.git` directory and a linked worktree's
/// `.git` file with a `commondir` pointer.
fn discover_git_dir(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut current = Some(root);
    while let Some(directory) = current {
        let dot_git = directory.join(".git");
        match fs::metadata(&dot_git) {
            Ok(metadata) if metadata.is_dir() => {
                return Some((normalize_path(directory), normalize_path(&dot_git)));
            }
            Ok(metadata) if metadata.is_file() => {
                let contents = read_regular_file_bounded(&dot_git, MAX_CONFIG_FILE_BYTES).ok()?;
                let line = contents.lines().next()?.strip_prefix("gitdir:")?.trim();
                let git_dir = if Path::new(line).is_absolute() {
                    PathBuf::from(line)
                } else {
                    directory.join(line)
                };
                let git_dir = normalize_path(&git_dir);
                let common_dir =
                    read_regular_file_bounded(git_dir.join("commondir"), MAX_CONFIG_FILE_BYTES)
                        .ok()
                        .and_then(|contents| {
                            contents
                                .lines()
                                .next()
                                .map(str::trim)
                                .filter(|line| !line.is_empty())
                                .map(|line| {
                                    if Path::new(line).is_absolute() {
                                        PathBuf::from(line)
                                    } else {
                                        git_dir.join(line)
                                    }
                                })
                        })
                        .map(|path| normalize_path(&path))
                        .unwrap_or(git_dir);
                return Some((normalize_path(directory), common_dir));
            }
            _ => {}
        }
        current = directory.parent();
    }
    None
}

/// The default global excludes file the ignore crate locates
/// (`$XDG_CONFIG_HOME/git/ignore`, else `~/.config/git/ignore`, or a global
/// config `core.excludesFile`).
fn default_global_excludes_path(worktree_root: &Path) -> Option<PathBuf> {
    let default = ignore::gitignore::gitconfig_excludes_path()?;
    let default = if default.is_absolute() {
        default
    } else {
        worktree_root.join(default)
    };
    Some(normalize_path(&default))
}

/// Ask git for the global excludes file (`core.excludesFile`). Git resolves a
/// relative answer against the top of the worktree.
///
/// When git reports the setting unset, it falls back to the default ignore file
/// the ignore crate locates (`$XDG_CONFIG_HOME/git/ignore`, else
/// `~/.config/git/ignore`), so this does too. That path is named whether or not
/// the file exists, and normalized like the configured answer, so a caller can
/// compare it with an event path and watch for the file to appear.
///
/// A setting git answers with an empty value is not unset: git reads no global
/// excludes file at all, which is how a user turns the default file off.
fn global_excludes_path(git: &GitCli, worktree_root: &Path) -> Option<PathBuf> {
    match git.output(["config", "--path", "--null", "--get", "core.excludesFile"]) {
        Ok(stdout) => resolve_path(worktree_root, stdout.split(|byte| *byte == 0).next()?),
        Err(_) => default_global_excludes_path(worktree_root),
    }
}

/// `base` followed by each directory on the way down to `descendant`.
fn directories_between(base: &Path, descendant: &Path) -> Vec<PathBuf> {
    let Ok(relative) = descendant.strip_prefix(base) else {
        return vec![descendant.to_path_buf()];
    };
    let mut directories = vec![base.to_path_buf()];
    let mut current = base.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        directories.push(current.clone());
    }
    directories
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
    };

    use super::{IgnoreSnapshot, global_excludes_path};
    use crate::GitCli;

    fn git(dir: &Path, args: &[&str]) {
        let Ok(status) = Command::new("git").arg("-C").arg(dir).args(args).status() else {
            panic!("failed to spawn git {args:?}");
        };
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn load_reads_gitignores_from_disk_and_skips_ignored_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        for directory in ["ignored/nested", "kept"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        git(&root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        // Git never reads these, so loading them would only cost start-up.
        fs::write(root.join("ignored/.gitignore"), "!*\n").unwrap();
        fs::write(root.join("ignored/nested/.gitignore"), "!*\n").unwrap();
        fs::write(root.join("kept/.gitignore"), "*.tmp\n").unwrap();

        let root = fs::canonicalize(&root).unwrap();
        let snapshot = IgnoreSnapshot::load(Some(&GitCli::new(&root).unwrap()), &root);

        assert_eq!(snapshot.root(), root);
        assert!(snapshot.matcher_for_dir(&root).is_some());
        assert!(snapshot.matcher_for_dir(&root.join("kept")).is_some());
        assert!(snapshot.matcher_for_dir(&root.join("ignored")).is_none());
        assert!(
            snapshot
                .matcher_for_dir(&root.join("ignored/nested"))
                .is_none()
        );

        assert!(snapshot.is_ignored_path(&root.join("kept/value.tmp"), false));
        assert!(!snapshot.is_ignored_path(&root.join("kept"), true));
        assert!(!snapshot.is_ignored_path(&root.join("kept/value.txt"), false));
        assert!(snapshot.is_ignored_path(&root.join("ignored/nested/value.txt"), false));
    }

    #[test]
    fn load_inherits_gitignores_above_a_nested_root() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let root = worktree.join("projects/turbo");
        fs::create_dir_all(&root).unwrap();
        git(&worktree, &["init", "-q"]);
        fs::write(worktree.join(".gitignore"), "*.parent\n").unwrap();
        fs::write(worktree.join("projects/.gitignore"), "*.middle\n").unwrap();
        fs::write(root.join(".gitignore"), "*.local\n").unwrap();

        let root = fs::canonicalize(&root).unwrap();
        let snapshot = IgnoreSnapshot::load(Some(&GitCli::new(&root).unwrap()), &root);

        assert_eq!(
            snapshot.root(),
            fs::canonicalize(&worktree).unwrap(),
            "the ancestor chain runs from the worktree root"
        );
        assert!(snapshot.is_ignored_path(&root.join("value.parent"), false));
        assert!(snapshot.is_ignored_path(&root.join("value.middle"), false));
        assert!(snapshot.is_ignored_path(&root.join("value.local"), false));
        assert!(!snapshot.is_ignored_path(&root.join("value.txt"), false));
    }

    #[test]
    fn load_reports_an_inherited_rule_that_ignores_the_root() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let root = worktree.join("projects/turbo");
        fs::create_dir_all(root.join("src")).unwrap();
        git(&worktree, &["init", "-q"]);
        // Git cannot re-include anything below an ignored directory, so the
        // Turbo root and everything under it stop counting as inputs.
        fs::write(worktree.join(".gitignore"), "projects/turbo/\n").unwrap();

        let root = fs::canonicalize(&root).unwrap();
        let snapshot = IgnoreSnapshot::load(Some(&GitCli::new(&root).unwrap()), &root);

        assert!(snapshot.is_ignored_path(&root, true));
        assert!(snapshot.is_ignored_path(&root.join("src/index.ts"), false));
        assert_eq!(snapshot.walk(&root).build().count(), 0);
    }

    fn walked_paths(snapshot: &IgnoreSnapshot, root: &Path) -> Vec<String> {
        let mut paths: Vec<String> = snapshot
            .walk(root)
            .build()
            .map(|entry| {
                let Ok(entry) = entry else {
                    panic!("walk failed");
                };
                match entry.path().strip_prefix(root) {
                    Ok(relative) => relative.to_string_lossy().into_owned(),
                    Err(_) => panic!("walked path outside root: {}", entry.path().display()),
                }
            })
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn walk_applies_snapshot_rules_and_skips_git_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(root.join("ignored")).unwrap();
        fs::create_dir_all(root.join("kept")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/config"), "[core]\n").unwrap();
        fs::write(root.join(".gitignore"), "*.tmp\n!kept/kept.tmp\nignored/\n").unwrap();
        fs::write(root.join(".ignore"), "kept/visible.txt\n").unwrap();
        fs::write(root.join("kept/visible.txt"), "visible").unwrap();
        fs::write(root.join("kept/kept.tmp"), "kept").unwrap();
        fs::write(root.join("kept/drop.tmp"), "drop").unwrap();
        fs::write(root.join("ignored/nested.txt"), "nested").unwrap();
        fs::write(root.join("top.txt"), "top").unwrap();

        let snapshot = IgnoreSnapshot::load(None, &root);
        let paths = walked_paths(&snapshot, &root);

        assert!(paths.contains(&".gitignore".to_string()));
        assert!(paths.contains(&".ignore".to_string()));
        assert!(paths.contains(&"kept/visible.txt".to_string()));
        assert!(paths.contains(&"kept/kept.tmp".to_string()));
        assert!(paths.contains(&"top.txt".to_string()));
        assert!(!paths.contains(&"kept/drop.tmp".to_string()));
        assert!(!paths.iter().any(|path| path.starts_with("ignored/")));
        assert!(
            !paths
                .iter()
                .any(|path| path == ".git" || path.starts_with(".git/"))
        );
    }

    #[test]
    fn walk_at_snapshot_root_stops_ignore_checks_at_the_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("blocked-checkout");
        let root = outer.join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join("keep.txt"), "keep").unwrap();
        let global = temp.path().join("global-ignore");
        fs::write(&global, "blocked-checkout/\n").unwrap();
        git(
            &root,
            &["config", "core.excludesFile", global.to_str().unwrap()],
        );

        let root = fs::canonicalize(&root).unwrap();
        let snapshot = IgnoreSnapshot::load(Some(&GitCli::new(&root).unwrap()), &root);

        assert!(!snapshot.is_ignored_path(&root, true));
        assert!(
            walked_paths(&snapshot, &root).contains(&"keep.txt".to_string()),
            "the walk starts at the snapshot root even with a matching ancestor"
        );
    }

    #[test]
    fn load_without_git_reads_info_exclude_and_default_global_exclude() {
        // Isolate HOME and XDG_CONFIG_HOME in a child process so the default
        // global ignore file is under our control.
        if let Some(root) = std::env::var_os("TURBO_NO_GIT_EXCLUDES_TEST_ROOT") {
            let root = PathBuf::from(root);
            let repo = root.join("repo");
            let snapshot = IgnoreSnapshot::load(None, &repo);
            assert_eq!(
                snapshot.info_exclude_path(),
                Some(repo.join(".git/info/exclude").as_path())
            );
            assert_eq!(
                snapshot.global_exclude_path(),
                Some(root.join("git/ignore").as_path())
            );
            assert!(snapshot.is_ignored_path(&repo.join("secret.txt"), false));
            assert!(snapshot.is_ignored_path(&repo.join("notes.log"), false));
            assert!(!snapshot.is_ignored_path(&repo.join("keep.txt"), false));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("git")).unwrap();
        fs::write(root.join("git/ignore"), "*.log\n").unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::write(repo.join(".git/info/exclude"), "secret.txt\n").unwrap();
        for name in ["secret.txt", "notes.log", "keep.txt"] {
            fs::write(repo.join(name), "content").unwrap();
        }

        let status = Command::new(std::env::current_exe().unwrap())
            .arg("load_without_git_reads_info_exclude_and_default_global_exclude")
            .env("TURBO_NO_GIT_EXCLUDES_TEST_ROOT", &root)
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", &root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn load_falls_back_to_filesystem_when_git_rejects_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let root = worktree.join("projects/turbo");
        fs::create_dir_all(&root).unwrap();
        git(&worktree, &["init", "-q"]);
        fs::write(worktree.join(".gitignore"), "*.parent\n").unwrap();
        fs::write(worktree.join(".git/info/exclude"), "secret.txt\n").unwrap();
        fs::write(root.join("keep.txt"), "keep").unwrap();
        fs::write(root.join("drop.parent"), "drop").unwrap();
        fs::write(root.join("secret.txt"), "secret").unwrap();

        let worktree = fs::canonicalize(worktree).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let cli = GitCli::with_bin("false", worktree.as_path());
        let snapshot = IgnoreSnapshot::load(Some(&cli), &root);

        assert_eq!(snapshot.root(), worktree);
        assert_eq!(
            snapshot.info_exclude_path(),
            Some(worktree.join(".git/info/exclude").as_path())
        );
        assert!(snapshot.is_ignored_path(&root.join("drop.parent"), false));
        assert!(snapshot.is_ignored_path(&root.join("secret.txt"), false));
        assert!(!snapshot.is_ignored_path(&root.join("keep.txt"), false));
    }

    #[test]
    fn load_for_walk_scans_only_the_package_subtree() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let package_a = root.join("packages/a");
        let package_b = root.join("packages/b");
        fs::create_dir_all(&package_a).unwrap();
        fs::create_dir_all(&package_b).unwrap();
        fs::write(root.join(".gitignore"), "*.root\n").unwrap();
        fs::write(package_a.join(".gitignore"), "*.a\n").unwrap();
        fs::write(package_b.join(".gitignore"), "*.b\n").unwrap();

        let snapshot = IgnoreSnapshot::load_for_walk(None, &root, &package_a);

        assert_eq!(snapshot.root(), root);
        assert!(snapshot.matcher_for_dir(&root).is_some());
        assert!(snapshot.matcher_for_dir(&package_a).is_some());
        assert!(snapshot.matcher_for_dir(&package_b).is_none());
        assert!(snapshot.is_ignored_path(&package_a.join("value.root"), false));
        assert!(snapshot.is_ignored_path(&package_a.join("value.a"), false));
        assert!(!snapshot.is_ignored_path(&package_a.join("keep.txt"), false));
    }

    #[test]
    fn load_with_declines_the_global_excludes_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        let global = temp.path().join("global-ignore");
        fs::write(&global, "*.global\n").unwrap();
        git(
            &root,
            &["config", "core.excludesFile", global.to_str().unwrap()],
        );

        let root = fs::canonicalize(&root).unwrap();
        let cli = GitCli::new(&root).unwrap();
        let kept = IgnoreSnapshot::load(Some(&cli), &root);
        assert_eq!(
            kept.global_exclude_path(),
            Some(fs::canonicalize(&global).unwrap().as_path())
        );
        assert!(kept.is_ignored_path(&root.join("value.global"), false));

        let declined = IgnoreSnapshot::load_with(Some(&cli), &root, |_| false);
        assert_eq!(declined.global_exclude_path(), None);
        assert!(!declined.is_ignored_path(&root.join("value.global"), false));
    }

    #[test]
    fn empty_core_excludes_file_reads_no_global_ignore_file() {
        // The default global ignore file needs XDG_CONFIG_HOME of its own, so
        // assert in a child process rather than mutating this one.
        if let Some(root) = std::env::var_os("TURBO_EMPTY_EXCLUDES_TEST_ROOT") {
            let root = PathBuf::from(root);
            let default = fs::canonicalize(root.join("git/ignore")).unwrap();

            let disabled = root.join("disabled");
            let cli = GitCli::new(&disabled).unwrap();
            let snapshot = IgnoreSnapshot::load(Some(&cli), &disabled);
            assert_eq!(
                snapshot.global_exclude_path(),
                None,
                "an empty core.excludesFile reads no global ignore file"
            );
            assert!(!snapshot.is_ignored_path(&disabled.join("notes.log"), false));

            let enabled = root.join("enabled");
            let cli = GitCli::new(&enabled).unwrap();
            let snapshot = IgnoreSnapshot::load(Some(&cli), &enabled);
            assert_eq!(snapshot.global_exclude_path(), Some(default.as_path()));
            assert!(snapshot.is_ignored_path(&enabled.join("notes.log"), false));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("git")).unwrap();
        fs::write(root.join("git/ignore"), "*.log\n").unwrap();
        for name in ["disabled", "enabled"] {
            let repo = root.join(name);
            fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-q"]);
            fs::write(repo.join("notes.log"), "log").unwrap();
        }
        git(&root.join("disabled"), &["config", "core.excludesFile", ""]);

        let status = Command::new(std::env::current_exe().unwrap())
            .arg("empty_core_excludes_file_reads_no_global_ignore_file")
            .env("TURBO_EMPTY_EXCLUDES_TEST_ROOT", &root)
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", &root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn global_excludes_path_falls_back_to_default_ignore_file() {
        // Isolate HOME and XDG_CONFIG_HOME without mutating the test process.
        if let Some(root) = std::env::var_os("TURBO_GLOBAL_EXCLUDES_TEST_ROOT") {
            let root = PathBuf::from(root);
            let cli = GitCli::new(&root).unwrap();
            assert_eq!(
                global_excludes_path(&cli, &root),
                Some(root.join("git/ignore"))
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        // A temporary directory can sit behind a symlink, and the answer is
        // normalized, so hand the child one spelling for all three variables.
        let root = fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("git")).unwrap();
        std::fs::write(root.join("git/ignore"), "fallback.txt\n").unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .arg("global_excludes_path_falls_back_to_default_ignore_file")
            .env("TURBO_GLOBAL_EXCLUDES_TEST_ROOT", &root)
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", &root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }
}
