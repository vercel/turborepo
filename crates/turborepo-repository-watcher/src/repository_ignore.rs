#[cfg(unix)]
use std::ffi::OsString;
use std::{
    any::Any,
    collections::HashSet,
    fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, RwLock},
};

use tokio::sync::Mutex;
#[cfg(target_os = "macos")]
use tracing::warn;
#[cfg(windows)]
use turbopath::AbsoluteSystemPathBuf;
use turborepo_filewatch::{WatchIgnore, WatchIgnoreRefresh, WatchIgnoreRefreshFuture};
use turborepo_scm::{GitCli, IgnoreSnapshot};

/// A repository-wide, immutable-at-read-time view of Git's ignore rules.
///
/// The rules themselves are [`IgnoreSnapshot`]'s; this type owns only the swap.
/// A refresh builds a new snapshot and installs it under one `RwLock`, while
/// event-path checks take a read lock and touch neither the filesystem nor git.
#[derive(Clone)]
pub struct RepositoryIgnore {
    root: Arc<PathBuf>,
    match_root: Arc<PathBuf>,
    git: Option<Arc<GitCli>>,
    state: Arc<RwLock<RepositoryState>>,
    refresh_lock: Arc<Mutex<()>>,
}

struct RepositoryState {
    ignore: IgnoreSnapshot,
    /// Paths git tracks, relative to the Turbo root, and the directories that
    /// hold them.
    tracked: HashSet<PathBuf>,
    tracked_ancestors: HashSet<PathBuf>,
    control_paths: HashSet<PathBuf>,
    derived_controls: HashSet<PathBuf>,
}

/// Where git reports the files that decide which ignore rules apply. Writing to
/// one of them is an event the watcher turns into a refresh.
#[derive(Clone)]
struct GitContext {
    index: Option<PathBuf>,
    /// Config files can change core.excludesFile and core.worktree. They are
    /// also useful controls in linked worktrees, where the administrative
    /// directory is outside the worktree.
    config: HashSet<PathBuf>,
}

impl RepositoryIgnore {
    pub fn new(root: &Path) -> Self {
        let root = Arc::new(normalize_lexically(root));
        let match_root = Arc::new(normalize_path(&root));
        let git = git_cli(&match_root).map(Arc::new);
        let state = RepositoryState::load(&match_root, git.as_deref());
        Self {
            root,
            match_root,
            git,
            state: Arc::new(RwLock::new(state)),
            refresh_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Re-read repository ignore rules and tracked index state.
    ///
    /// Returns whether the refresh observed a change that consumers cannot
    /// discover from the triggering event alone: a different set of ignore
    /// sources or worktree root, or a tracked path whose ignore relevance
    /// flipped.
    pub fn refresh(&self) -> bool {
        self.refresh_with(|| self.load_snapshot())
    }

    fn load_snapshot(&self) -> RepositoryState {
        RepositoryState::load(&self.match_root, self.git.as_deref())
    }

    fn install_snapshot(&self, replacement: RepositoryState) -> bool {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sources_changed = state.control_paths != replacement.control_paths;
        let worktree_changed = state.ignore.root() != replacement.ignore.root();
        let tracked_relevance_changed = state
            .tracked
            .symmetric_difference(&replacement.tracked)
            .any(|path| {
                let path = self.match_root.join(path);
                state.ignore.is_ignored_path(&path, false)
                    || replacement.ignore.is_ignored_path(&path, false)
            });
        *state = replacement;
        sources_changed || worktree_changed || tracked_relevance_changed
    }

    fn refresh_with(&self, load: impl FnOnce() -> RepositoryState) -> bool {
        let _refresh = self.refresh_lock.blocking_lock();
        let replacement = load();
        self.install_snapshot(replacement)
    }

    async fn refresh_with_async(
        &self,
        load: impl FnOnce() -> RepositoryState + Send + 'static,
    ) -> Result<(Vec<PathBuf>, bool), tokio::task::JoinError> {
        let _refresh = self.refresh_lock.lock().await;
        let previous_controls = self.control_paths();
        let snapshot = turborepo_blocking::spawn_blocking(load).await?;
        let changed = self.install_snapshot(snapshot);
        Ok((previous_controls, changed))
    }

    /// Classify one event's paths and refresh the snapshot when they touch
    /// ignore rules or their controls.
    ///
    /// The new snapshot loads on a blocking thread and is installed here on
    /// the awaiting event loop.
    pub(crate) async fn refresh_for_event(
        &self,
        paths: &[PathBuf],
    ) -> Result<WatchIgnoreRefresh, tokio::task::JoinError> {
        let invalidates_consumers = paths.iter().any(|path| self.invalidates_consumers(path));
        if !paths.iter().any(|path| self.should_refresh(path)) {
            return Ok(WatchIgnoreRefresh {
                invalidates_consumers,
                previous_controls: None,
            });
        }
        let repository_ignore = self.clone();
        let (previous_controls, changed) = self
            .refresh_with_async(move || repository_ignore.load_snapshot())
            .await?;
        Ok(WatchIgnoreRefresh {
            invalidates_consumers: invalidates_consumers || changed,
            previous_controls: Some(previous_controls),
        })
    }

    pub fn is_gitignore(path: &Path) -> bool {
        path.file_name().is_some_and(|name| name == ".gitignore")
    }

    pub fn should_refresh(&self, path: &Path) -> bool {
        Self::is_gitignore(path)
            || self
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .control_paths
                .contains(&normalize_event_path(&self.root, &self.match_root, path))
    }

    /// Returns whether changing `path` requires conservative invalidation.
    ///
    /// Ignore files inside the Turbo root are ordinary filesystem inputs: once
    /// the snapshot is refreshed, consumers can apply their normal scoped
    /// semantics to the event. An inherited ignore file cannot be represented
    /// by an in-root event (and may change the relevance of the root itself),
    /// so it must invalidate every consumer.
    ///
    /// Control paths whose contribution a refresh re-derives in full are
    /// deferred to that refresh instead: writing to them is not evidence that
    /// anything about the ignore rules moved.
    pub fn invalidates_consumers(&self, path: &Path) -> bool {
        let path = normalize_event_path(&self.root, &self.match_root, path);
        if !Self::is_gitignore(&path) {
            let state = self
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            return state.control_paths.contains(&path) && !state.derived_controls.contains(&path);
        }
        !path.starts_with(self.match_root.as_path())
    }

    pub fn control_paths(&self) -> Vec<PathBuf> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .control_paths
            .iter()
            .cloned()
            .collect()
    }

    /// Returns whether a path should participate in default Git-aware inputs.
    /// Explicit input globs should be checked before this method.
    pub fn is_relevant(&self, path: &Path, is_dir: bool) -> bool {
        let path = normalize_event_path(&self.root, &self.match_root, path);
        let Ok(relative) = path.strip_prefix(self.match_root.as_path()) else {
            return false;
        };
        if relative
            .components()
            .any(|component| component.as_os_str() == ".git")
        {
            return false;
        }
        if Self::is_gitignore(&path) {
            return true;
        }

        let state = self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.tracked.contains(relative)
            || (is_dir && state.tracked_ancestors.contains(relative))
        {
            return true;
        }
        !state.ignore.is_ignored_path(&path, is_dir)
    }
}

impl WatchIgnore for RepositoryIgnore {
    fn refresh_for_event<'a>(&'a self, paths: &'a [PathBuf]) -> WatchIgnoreRefreshFuture<'a> {
        Box::pin(async move { RepositoryIgnore::refresh_for_event(self, paths).await })
    }

    fn control_paths(&self) -> Vec<PathBuf> {
        RepositoryIgnore::control_paths(self)
    }

    fn is_relevant(&self, path: &Path, is_dir: bool) -> bool {
        RepositoryIgnore::is_relevant(self, path, is_dir)
    }

    fn should_refresh(&self, path: &Path) -> bool {
        RepositoryIgnore::should_refresh(self, path)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl RepositoryState {
    fn load(root: &Path, git: Option<&GitCli>) -> Self {
        // Re-discovering the snapshot makes an explicit refresh observe changes
        // to core.excludesFile and core.worktree.
        let ignore = IgnoreSnapshot::load_with(git, root, |global_exclude| {
            global_exclude_is_watchable(root, global_exclude)
        });
        let context = GitContext::discover(git);
        let mut state = Self {
            control_paths: context.control_paths(root, &ignore),
            derived_controls: context.derived_controls(),
            ignore,
            tracked: HashSet::new(),
            tracked_ancestors: HashSet::new(),
        };
        state.load_tracked(root, git);
        state
    }

    fn load_tracked(&mut self, turbo_root: &Path, git: Option<&GitCli>) {
        let Some(git) = git else {
            return;
        };
        let worktree_root = self.ignore.root().to_path_buf();
        let dir = git_dir(&worktree_root);
        let Ok(stdout) = git.output_in(&dir, ["ls-files", "-z", "--cached", "--full-name"]) else {
            return;
        };
        for raw in stdout
            .split(|byte| *byte == 0)
            .filter(|raw| !raw.is_empty())
        {
            let absolute = normalize_lexically(&worktree_root.join(bytes_to_path(raw)));
            let Ok(path) = absolute.strip_prefix(turbo_root) else {
                continue;
            };
            let path = path.to_path_buf();
            self.tracked.insert(path.clone());
            let mut ancestor = path.parent();
            while let Some(path) = ancestor.filter(|path| !path.as_os_str().is_empty()) {
                self.tracked_ancestors.insert(path.to_path_buf());
                ancestor = path.parent();
            }
        }
    }
}

impl GitContext {
    fn discover(git: Option<&GitCli>) -> Self {
        let Some(git) = git else {
            return Self {
                index: None,
                config: HashSet::new(),
            };
        };
        Self {
            index: git.git_path("index"),
            config: git
                .git_path("config")
                .into_iter()
                .chain(git.git_path("config.worktree"))
                .collect(),
        }
    }

    fn control_paths(&self, turbo_root: &Path, ignore: &IgnoreSnapshot) -> HashSet<PathBuf> {
        let mut paths = HashSet::new();
        paths.extend(self.index.iter().cloned());
        paths.extend(self.config.iter().cloned());
        paths.extend(ignore.info_exclude_path().map(Path::to_path_buf));
        paths.extend(ignore.global_exclude_path().map(Path::to_path_buf));
        paths.extend(
            directories_between(ignore.root(), turbo_root)
                .into_iter()
                .map(|directory| directory.join(".gitignore")),
        );
        paths
    }

    /// Control paths that only matter through state a refresh re-derives: the
    /// index through the tracked set, and the config files through the ignore
    /// sources they name. Comparing the refreshed state is exact, so a write
    /// that leaves it alone is not a reason to invalidate consumers.
    fn derived_controls(&self) -> HashSet<PathBuf> {
        let mut paths = self.config.clone();
        paths.extend(self.index.iter().cloned());
        paths
    }
}

/// The watcher can only honor a global excludes file whose changes it can
/// observe. The macOS backend cannot watch a file on another device, so rules
/// it holds would stop applying with no event to say so.
fn global_exclude_is_watchable(root: &Path, global_exclude: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        if paths_share_device(root, global_exclude) {
            return true;
        }
        warn!(
            path = %global_exclude.display(),
            "ignoring cross-device global excludes because changes cannot be watched"
        );
        false
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (root, global_exclude);
        true
    }
}

#[cfg(target_os = "macos")]
fn paths_share_device(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    fn device_of(path: &Path) -> Option<u64> {
        path.ancestors()
            .find_map(|candidate| fs::metadata(candidate).ok())
            .map(|metadata| metadata.dev())
    }

    matches!(
        (device_of(left), device_of(right)),
        (Some(left), Some(right)) if left == right
    )
}

fn git_cli(root: &Path) -> Option<GitCli> {
    GitCli::new(git_dir(root)).ok()
}

fn git_dir(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Ok(abs) = AbsoluteSystemPathBuf::try_from(path)
        && let Ok(real) = abs.to_realpath()
    {
        return real.into();
    }
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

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

fn bytes_to_path(raw: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(OsString::from_vec(raw.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(raw).into_owned())
    }
}

fn normalize_event_path(root: &Path, match_root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        let path = normalize_lexically(path);
        path.strip_prefix(root)
            .map_or(path.clone(), |relative| match_root.join(relative))
    } else {
        normalize_lexically(&match_root.join(path))
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut suffix = Vec::new();
    let mut ancestor = path;
    loop {
        if let Ok(canonical) = fs::canonicalize(ancestor) {
            let mut normalized = canonical;
            for component in suffix.iter().rev() {
                normalized.push(component);
            }
            return normalize_lexically(&normalized);
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                suffix.push(name.to_os_string());
                ancestor = parent;
            }
            _ => return normalize_lexically(path),
        }
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = normalized
                    .components()
                    .next_back()
                    .is_some_and(|last| matches!(last, Component::Normal(_)));
                if can_pop {
                    normalized.pop();
                } else if !path.is_absolute() {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::{Arc, Mutex, mpsc},
        thread,
    };

    use turborepo_scm::IgnoreSnapshot;

    use super::{RepositoryIgnore, RepositoryState, normalize_lexically};

    fn git(root: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn nested_root_uses_all_git_ignore_sources_with_correct_precedence() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let root = worktree.join("projects/turbo");
        fs::create_dir_all(root.join("pkg/kept")).unwrap();
        git(&worktree, &["init", "-q"]);

        let global = temp.path().join("global-ignore");
        fs::write(&global, "*.global\nprecedence.txt\n").unwrap();
        git(
            &worktree,
            &["config", "core.excludesFile", "../global-ignore"],
        );
        fs::write(worktree.join(".gitignore"), "*.parent\nprecedence.txt\n").unwrap();
        fs::write(
            worktree.join("projects/.gitignore"),
            "!turbo/precedence.txt\n",
        )
        .unwrap();
        fs::write(root.join(".gitignore"), "root.tmp\n!precedence.txt\n").unwrap();
        fs::write(root.join("pkg/.gitignore"), "*.tmp\n!kept/\n").unwrap();
        fs::write(root.join(".ignore"), "visible.txt\n").unwrap();
        fs::write(root.join("tracked.global"), "tracked").unwrap();
        fs::write(worktree.join(".git/info/exclude"), "*.info\n").unwrap();
        git(&worktree, &["add", "-f", "projects/turbo/tracked.global"]);

        let model = RepositoryIgnore::new(&root);
        assert!(!model.is_relevant(&root.join("value.parent"), false));
        assert!(!model.is_relevant(&root.join("value.global"), false));
        assert!(!model.is_relevant(&root.join("value.info"), false));
        assert!(!model.is_relevant(&root.join("root.tmp"), false));
        assert!(!model.is_relevant(&root.join("pkg/nope.tmp"), false));
        assert!(model.is_relevant(&root.join("pkg/kept/value.txt"), false));
        assert!(model.is_relevant(&root.join("precedence.txt"), false));
        assert!(model.is_relevant(&root.join("tracked.global"), false));
        assert!(model.is_relevant(&root.join("visible.txt"), false));

        let normalized_global = fs::canonicalize(&global).unwrap();
        assert!(
            model
                .control_paths()
                .iter()
                .any(|path| path == &normalized_global)
        );
        assert!(
            model
                .control_paths()
                .iter()
                .any(|path| path == &fs::canonicalize(worktree.join(".gitignore")).unwrap())
        );
        assert!(model.should_refresh(&normalized_global));
    }

    #[test]
    fn does_not_apply_ignore_files_below_ignored_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        for directory in [
            "ignored/nested",
            "excluded",
            "partial/kept",
            "partial/dropped",
        ] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        git(&root, &["init", "-q"]);
        fs::write(
            root.join(".gitignore"),
            "ignored/\npartial/*\n!partial/kept/\n",
        )
        .unwrap();
        fs::write(root.join(".git/info/exclude"), "excluded/\n").unwrap();
        // Git never reads these, so they cannot re-include anything.
        fs::write(root.join("ignored/.gitignore"), "!*\n").unwrap();
        fs::write(root.join("ignored/nested/.gitignore"), "!*\n").unwrap();
        fs::write(root.join("excluded/.gitignore"), "!*\n").unwrap();
        fs::write(root.join("partial/dropped/.gitignore"), "!*\n").unwrap();
        fs::write(root.join("partial/kept/.gitignore"), "*.tmp\n").unwrap();

        let model = RepositoryIgnore::new(&root);
        let root = fs::canonicalize(&root).unwrap();
        assert!(!model.is_relevant(&root.join("ignored/nested/value.txt"), false));
        assert!(!model.is_relevant(&root.join("excluded/value.txt"), false));
        assert!(!model.is_relevant(&root.join("partial/dropped/value.txt"), false));
        assert!(!model.is_relevant(&root.join("partial/kept/value.tmp"), false));
        assert!(model.is_relevant(&root.join("partial/kept/value.txt"), false));
    }

    #[test]
    fn whitelists_and_ignored_directories_decide_relevance() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir_all(root.join("build/sub")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "*.log\n!keep.log\nbuild/\n").unwrap();
        for file in ["keep.log", "drop.log", "build/sub/out.txt", "src/main.rs"] {
            fs::write(root.join(file), "contents").unwrap();
        }

        let model = RepositoryIgnore::new(&root);
        assert!(
            model.is_relevant(&root.join("keep.log"), false),
            "a negation re-includes the path it names"
        );
        assert!(!model.is_relevant(&root.join("drop.log"), false));
        assert!(!model.is_relevant(&root.join("build"), true));
        assert!(!model.is_relevant(&root.join("build/sub/out.txt"), false));
        assert!(model.is_relevant(&root.join("src/main.rs"), false));
    }

    #[test]
    fn refreshes_global_excludes_and_nested_rules() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let root = worktree.join("nested/turbo");
        fs::create_dir_all(root.join("pkg")).unwrap();
        git(&worktree, &["init", "-q"]);
        let global = temp.path().join("global-ignore");
        fs::write(&global, "before.txt\n").unwrap();
        git(
            &worktree,
            &["config", "core.excludesFile", global.to_str().unwrap()],
        );
        fs::write(root.join("pkg/.gitignore"), "before.tmp\n").unwrap();

        let model = RepositoryIgnore::new(&root);
        assert!(!model.is_relevant(&root.join("before.txt"), false));
        assert!(!model.is_relevant(&root.join("pkg/before.tmp"), false));

        fs::write(&global, "after.txt\n").unwrap();
        fs::write(root.join("pkg/.gitignore"), "after.tmp\n").unwrap();
        model.refresh();
        assert!(model.is_relevant(&root.join("before.txt"), false));
        assert!(model.is_relevant(&root.join("pkg/before.tmp"), false));
        assert!(!model.is_relevant(&root.join("after.txt"), false));
        assert!(!model.is_relevant(&root.join("pkg/after.tmp"), false));

        let replacement_global = temp.path().join("replacement-global-ignore");
        fs::write(&replacement_global, "replacement.txt\n").unwrap();
        git(
            &worktree,
            &[
                "config",
                "core.excludesFile",
                replacement_global.to_str().unwrap(),
            ],
        );
        model.refresh();
        let controls = model.control_paths();
        assert!(!controls.contains(&fs::canonicalize(&global).unwrap()));
        assert!(controls.contains(&fs::canonicalize(&replacement_global).unwrap()));
    }

    #[test]
    fn index_refresh_invalidates_only_when_ignore_relevance_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(root.join("visible.txt"), "visible").unwrap();
        fs::write(root.join("ignored.txt"), "ignored").unwrap();

        let model = RepositoryIgnore::new(root);
        git(root, &["add", "visible.txt"]);
        assert!(!model.refresh(), "tracking an unignored path is irrelevant");

        git(root, &["add", "-f", "ignored.txt"]);
        assert!(
            model.refresh(),
            "tracking an ignored path changes relevance"
        );
    }

    #[test]
    fn only_inherited_gitignore_changes_conservatively_invalidate() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let root = worktree.join("nested/turbo");
        fs::create_dir_all(root.join("pkg")).unwrap();
        git(&worktree, &["init", "-q"]);
        let inherited = worktree.join("nested/.gitignore");
        let root_ignore = root.join(".gitignore");
        let nested = root.join("pkg/.gitignore");
        fs::write(&inherited, "ignored\n").unwrap();
        fs::write(&root_ignore, "ignored\n").unwrap();
        fs::write(&nested, "ignored\n").unwrap();

        let model = RepositoryIgnore::new(&root);
        assert!(model.should_refresh(&inherited));
        assert!(model.invalidates_consumers(&inherited));
        assert!(model.should_refresh(&root_ignore));
        assert!(!model.invalidates_consumers(&root_ignore));
        assert!(model.should_refresh(&nested));
        assert!(!model.invalidates_consumers(&nested));
    }

    #[test]
    fn config_refresh_invalidates_only_when_ignore_sources_change() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("worktree");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();

        let model = RepositoryIgnore::new(&root);
        let config = fs::canonicalize(root.join(".git/config")).unwrap();
        assert!(model.should_refresh(&config));
        assert!(
            !model.invalidates_consumers(&config),
            "a config write is not evidence that the ignore sources moved"
        );

        git(&root, &["config", "watch.unrelated", "1"]);
        assert!(
            !model.refresh(),
            "a config key unrelated to ignore rules changes nothing"
        );

        let global = temp.path().join("global-ignore");
        fs::write(&global, "excluded.txt\n").unwrap();
        git(
            &root,
            &["config", "core.excludesFile", global.to_str().unwrap()],
        );
        assert!(
            model.refresh(),
            "pointing core.excludesFile at a new file changes the ignore sources"
        );
        assert!(!model.is_relevant(&root.join("excluded.txt"), false));

        git(&root, &["config", "--unset", "core.excludesFile"]);
        assert!(
            model.refresh(),
            "dropping core.excludesFile changes the ignore sources"
        );
        assert!(model.is_relevant(&root.join("excluded.txt"), false));
    }

    #[test]
    fn core_worktree_change_invalidates_consumers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("worktree");
        let alternate = temp.path().join("alternate");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&alternate).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join(".git/info/exclude"), "/excluded.txt\n").unwrap();

        let model = RepositoryIgnore::new(&root);
        assert!(!model.is_relevant(&root.join("excluded.txt"), false));

        git(
            &root,
            &["config", "core.worktree", alternate.to_str().unwrap()],
        );
        assert!(model.refresh(), "changing the worktree root is observable");
        assert!(model.is_relevant(&root.join("excluded.txt"), false));
    }

    #[test]
    fn refreshes_are_serialized_while_loading() {
        fn state(root: &Path, control: PathBuf) -> RepositoryState {
            RepositoryState {
                ignore: IgnoreSnapshot::load(None, root),
                tracked: HashSet::new(),
                tracked_ancestors: HashSet::new(),
                control_paths: HashSet::from([control.clone()]),
                derived_controls: HashSet::from([control]),
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let model = RepositoryIgnore::new(temp.path());
        let older_control = temp.path().join("older");
        let newer_control = temp.path().join("newer");
        let (older_entered_tx, older_entered_rx) = mpsc::channel();
        let (release_older_tx, release_older_rx) = mpsc::channel();
        let older_model = model.clone();
        let older_root = temp.path().to_path_buf();
        let older = thread::spawn(move || {
            older_model.refresh_with(|| {
                older_entered_tx.send(()).unwrap();
                release_older_rx.recv().unwrap();
                state(&older_root, older_control)
            })
        });
        older_entered_rx.recv().unwrap();

        assert!(
            model.refresh_lock.try_lock().is_err(),
            "the refresh lock must cover state loading"
        );

        release_older_tx.send(()).unwrap();
        older.join().unwrap();
        model.refresh_with(|| state(temp.path(), newer_control.clone()));
        assert_eq!(model.control_paths(), vec![newer_control]);
    }

    #[tokio::test]
    async fn event_refresh_loads_snapshot_on_blocking_thread() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "before.txt\n").unwrap();

        let model = RepositoryIgnore::new(&root);
        let caller = thread::current().id();
        let observed = Arc::new(Mutex::new(None));
        let observed_in_load = observed.clone();
        let loader = model.clone();
        let (previous_controls, changed) = model
            .refresh_with_async(move || {
                *observed_in_load.lock().unwrap() = Some(thread::current().id());
                loader.load_snapshot()
            })
            .await
            .unwrap();

        assert_ne!(
            observed.lock().unwrap().unwrap(),
            caller,
            "the snapshot must load on a blocking thread"
        );
        assert!(
            !changed,
            "an unchanged repository must not report a refresh change"
        );
        assert!(
            previous_controls
                .iter()
                .any(|path| path.ends_with(".gitignore")),
            "the refresh must capture previous control paths: {previous_controls:?}"
        );
    }

    #[tokio::test]
    async fn refresh_for_event_updates_ignored_paths_and_skips_ordinary_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        git(&root, &["init", "-q"]);
        let gitignore = root.join(".gitignore");
        fs::write(&gitignore, "before.txt\n").unwrap();
        fs::write(root.join("before.txt"), "before").unwrap();
        fs::write(root.join("after.txt"), "after").unwrap();

        let model = RepositoryIgnore::new(&root);
        assert!(!model.is_relevant(&root.join("before.txt"), false));
        assert!(model.is_relevant(&root.join("after.txt"), false));

        let ordinary = model
            .refresh_for_event(&[root.join("src/main.rs")])
            .await
            .unwrap();
        assert!(!ordinary.invalidates_consumers);
        assert!(
            ordinary.previous_controls.is_none(),
            "ordinary paths must not refresh the snapshot"
        );

        fs::write(&gitignore, "after.txt\n").unwrap();
        let refresh = model.refresh_for_event(&[gitignore]).await.unwrap();
        assert!(
            !refresh.invalidates_consumers,
            "an in-root .gitignore is an ordinary scoped event"
        );
        assert!(refresh.previous_controls.is_some());
        assert!(model.is_relevant(&root.join("before.txt"), false));
        assert!(!model.is_relevant(&root.join("after.txt"), false));
    }

    #[tokio::test]
    async fn inherited_gitignore_event_refreshes_snapshot_and_invalidates() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let root = worktree.join("nested/turbo");
        fs::create_dir_all(&root).unwrap();
        git(&worktree, &["init", "-q"]);
        let inherited = worktree.join("nested/.gitignore");
        fs::write(&inherited, "before.txt\n").unwrap();
        fs::write(root.join("before.txt"), "before").unwrap();
        fs::write(root.join("after.txt"), "after").unwrap();

        let model = RepositoryIgnore::new(&root);
        assert!(!model.is_relevant(&root.join("before.txt"), false));
        assert!(model.is_relevant(&root.join("after.txt"), false));

        fs::write(&inherited, "after.txt\n").unwrap();
        let refresh = model.refresh_for_event(&[inherited]).await.unwrap();
        assert!(refresh.invalidates_consumers);
        assert!(refresh.previous_controls.is_some());
        assert!(model.is_relevant(&root.join("before.txt"), false));
        assert!(!model.is_relevant(&root.join("after.txt"), false));
    }

    #[test]
    fn normalizes_parent_components_without_io() {
        assert_eq!(
            normalize_lexically(Path::new("/repo/nested/../.git/info/exclude")),
            Path::new("/repo/.git/info/exclude")
        );
        assert_eq!(
            normalize_lexically(Path::new("../../repo/./file")),
            Path::new("../../repo/file")
        );
    }

    #[test]
    fn non_git_directory_applies_local_gitignore_without_git_controls() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
        fs::write(root.join("pkg/ignored.tmp"), "ignored").unwrap();
        fs::write(root.join("pkg/kept.txt"), "kept").unwrap();

        let model = RepositoryIgnore::new(&root);
        assert!(!model.is_relevant(&root.join("pkg/ignored.tmp"), false));
        assert!(model.is_relevant(&root.join("pkg/kept.txt"), false));
        assert!(!model.is_relevant(&temp.path().join("outside.txt"), false));
        let controls = model.control_paths();
        assert!(controls.contains(&fs::canonicalize(root.join(".gitignore")).unwrap()));
        assert!(
            controls
                .iter()
                .all(|path| !path.starts_with(fs::canonicalize(&root).unwrap().join(".git"))),
            "a directory outside a repository has no git controls: {controls:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn global_excludes_default_ignore_file_is_a_control() {
        // The default global ignore file needs HOME and XDG_CONFIG_HOME of its
        // own, so assert in a child process rather than mutating this one.
        if let Some(root) = std::env::var_os("TURBO_REPOSITORY_IGNORE_TEST_ROOT") {
            let root = PathBuf::from(root);
            let repo = root.join("repo");
            let global = root.join("xdg/git/ignore");

            let model = RepositoryIgnore::new(&repo);
            assert!(
                model
                    .control_paths()
                    .iter()
                    .any(|path| path.ends_with("git/ignore")),
                "the default file is a control before it exists: {:?}",
                model.control_paths()
            );
            assert!(
                model.is_relevant(&repo.join("notes.log"), false),
                "an absent default ignore file hides nothing"
            );

            fs::write(&global, "*.tmp\n").unwrap();
            model.refresh();
            assert!(model.is_relevant(&repo.join("notes.log"), false));
            assert!(!model.is_relevant(&repo.join("notes.tmp"), false));
            assert!(
                model
                    .control_paths()
                    .contains(&fs::canonicalize(&global).unwrap()),
                "a symlinked XDG_CONFIG_HOME is watched under its canonical spelling: {:?}",
                model.control_paths()
            );
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        // A temporary directory can sit behind a symlink, and every located
        // path is normalized, so give the child one canonical spelling and a
        // separate symlinked spelling for XDG_CONFIG_HOME.
        let root = fs::canonicalize(temp.path()).unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(root.join("xdg/git")).unwrap();
        std::os::unix::fs::symlink(root.join("xdg"), root.join("xdg-link")).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("notes.log"), "log").unwrap();
        fs::write(repo.join("notes.tmp"), "scratch").unwrap();

        let status = Command::new(std::env::current_exe().unwrap())
            .arg("global_excludes_default_ignore_file_is_a_control")
            .env("TURBO_REPOSITORY_IGNORE_TEST_ROOT", &root)
            .env("HOME", root.join("xdg-link"))
            .env("XDG_CONFIG_HOME", root.join("xdg-link"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn tracked_non_utf8_paths_remain_relevant() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "*\n").unwrap();
        let name = OsString::from_vec(b"tracked-\xff".to_vec());
        let path = root.join(name);
        fs::write(&path, "tracked").unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["add", "-f", "--"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );

        let model = RepositoryIgnore::new(root);
        assert!(model.is_relevant(&path, false));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn non_utf8_repo_directory_preserves_git_ignore_and_tracked_state() {
        use std::{
            ffi::OsString,
            os::unix::{ffi::OsStringExt, fs::symlink},
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(OsString::from_vec(b"repo-\xff".to_vec()));
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "*.txt\n").unwrap();
        fs::write(root.join("tracked.txt"), "tracked").unwrap();
        fs::write(root.join("untracked.txt"), "untracked").unwrap();
        git(&root, &["add", "-f", "tracked.txt"]);

        let model = RepositoryIgnore::new(&root);
        assert!(model.is_relevant(&root.join("tracked.txt"), false));
        assert!(!model.is_relevant(&root.join("untracked.txt"), false));

        let link = temp.path().join("utf8-link");
        symlink(&root, &link).unwrap();
        let linked = RepositoryIgnore::new(&link);
        assert!(linked.is_relevant(&link.join("tracked.txt"), false));
        assert!(!linked.is_relevant(&link.join("untracked.txt"), false));
    }
}
