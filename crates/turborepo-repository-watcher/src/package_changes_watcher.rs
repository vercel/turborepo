#![allow(clippy::disallowed_methods)]

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use notify::Event;
use radix_trie::{Trie, TrieCommon};
use tokio::sync::{Mutex, Notify, broadcast, oneshot, watch};
use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf};
use turborepo_config::{CONFIG_FILE, CONFIG_FILE_JSONC, resolve_turbo_config_path};
use turborepo_ecosystems::repository_loader::{LoadOptions, RepositoryLoader};
use turborepo_filewatch::{WatchScope, WatchSource};
use turborepo_repository::{
    change_mapper::{
        ChangeMapper, GlobalDepsPackageChangeMapper, LockfileContents, PackageChanges,
    },
    discovery::DiscoveryResponse,
    global_deps::GlobalDepsMatcher,
    package_graph::{PackageGraph, PackageName, RepositoryDiscoverySnapshot, WorkspacePackage},
    toolchain::WatchSpec,
};
use turborepo_scm::GitHashes;
use turborepo_turbo_json::{RootConfig, TurboJson, TurboJsonLoader, TurboJsonReader};

use crate::{
    PackageChangeEvent, PackageChangesWatcher as PackageChangesWatcherTrait,
    RepositoryDiscoveryError, RepositoryIgnore,
    hash_watcher::{Error as HashWatcherError, HashSpec, HashWatcher, InputGlobs},
};

/// Watches for changes to a package's files and directories.
pub struct PackageChangesWatcher {
    _exit_tx: oneshot::Sender<()>,
    _handle: tokio::task::JoinHandle<()>,
    package_change_events_rx: broadcast::Receiver<PackageChangeEvent>,
    repository_discovery_rx: watch::Receiver<Option<Arc<RepositoryDiscoverySnapshot>>>,
}

/// The number of events that can be buffered in the channel.
/// A little arbitrary, so feel free to tune accordingly.
const CHANGE_EVENT_CHANNEL_CAPACITY: usize = 50;

/// Default ceiling (seconds) for waiting on the file watcher / initial hash to
/// become ready during `turbo watch` startup. A large file dominating the
/// initial hash can legitimately take a while, so this is generous.
const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 120;

/// Resolve the startup readiness timeout, honoring
/// `TURBO_WATCH_STARTUP_TIMEOUT` (seconds). Shared by the package-changes
/// subscriber and the watch client so the inner wait can never be shorter than
/// the outer one — otherwise the subscriber would give up before the client's
/// retry loop could report why.
pub fn startup_timeout_secs() -> u64 {
    std::env::var("TURBO_WATCH_STARTUP_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_STARTUP_TIMEOUT_SECS)
}

impl PackageChangesWatcher {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        repo_root: AbsoluteSystemPathBuf,
        file_events: WatchSource,
        package_discovery: watch::Receiver<Option<Result<DiscoveryResponse, String>>>,
        hash_watcher: Arc<HashWatcher>,
        custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
        single_package: bool,
        allow_no_package_manager: bool,
        graph_features: RepositoryLoader,
    ) -> Self {
        let (exit_tx, exit_rx) = oneshot::channel();
        let (package_change_events_tx, package_change_events_rx) =
            broadcast::channel(CHANGE_EVENT_CHANNEL_CAPACITY);
        let (repository_discovery_tx, repository_discovery_rx) = watch::channel(None);
        let subscriber = Subscriber::new(
            repo_root,
            file_events,
            package_change_events_tx,
            repository_discovery_tx,
            package_discovery,
            hash_watcher,
            custom_turbo_json_path,
            single_package,
            allow_no_package_manager,
            graph_features,
        );

        let _handle = tokio::spawn(subscriber.watch(exit_rx));
        Self {
            _exit_tx: exit_tx,
            _handle,
            package_change_events_rx,
            repository_discovery_rx,
        }
    }
}

impl PackageChangesWatcherTrait for PackageChangesWatcher {
    async fn package_changes(&self) -> broadcast::Receiver<PackageChangeEvent> {
        self.package_change_events_rx.resubscribe()
    }

    async fn repository_discovery(
        &self,
    ) -> Option<Result<Arc<RepositoryDiscoverySnapshot>, RepositoryDiscoveryError>> {
        self.repository_discovery_rx.borrow().clone().map(Ok)
    }

    async fn repository_discovery_blocking(
        &self,
    ) -> Result<Arc<RepositoryDiscoverySnapshot>, RepositoryDiscoveryError> {
        let mut receiver = self.repository_discovery_rx.clone();
        loop {
            if let Some(snapshot) = receiver.borrow_and_update().clone() {
                return Ok(snapshot);
            }
            receiver
                .changed()
                .await
                .map_err(|_| RepositoryDiscoveryError::Unavailable)?;
        }
    }
}

enum ChangedFiles {
    All,
    // Trie doesn't support PathBuf as a key on Windows, so we need to use `String`
    Some(Box<Trie<String, ()>>),
}

impl ChangedFiles {
    fn is_empty(&self) -> bool {
        match self {
            ChangedFiles::All => false,
            ChangedFiles::Some(trie) => trie.is_empty(),
        }
    }
}

impl Default for ChangedFiles {
    fn default() -> Self {
        ChangedFiles::Some(Box::new(Trie::new()))
    }
}

/// A batch of file changes closes once changes have been quiet for this long,
/// so the events of one save (write, close, rename) are classified together.
const CHANGE_SETTLE: std::time::Duration = std::time::Duration::from_millis(20);
/// A batch never stays open longer than this, and consecutive batches start at
/// least this far apart, so a long stream of changes is classified at the same
/// cadence as a fixed 100ms poll.
const CHANGE_BATCH_WINDOW: std::time::Duration = std::time::Duration::from_millis(100);

/// Accumulate file events between classification batches. The trie coalesces
/// repeated paths; a non-UTF-8 path conservatively requests full rediscovery.
fn accumulate_changed_files(changed_files: &mut ChangedFiles, paths: Vec<std::path::PathBuf>) {
    if let ChangedFiles::Some(trie) = changed_files {
        for path in paths {
            if let Some(path) = path.to_str() {
                trie.insert(path.to_string(), ());
            } else {
                tracing::warn!(
                    ?path,
                    "non-UTF-8 file event requires conservative rediscovery"
                );
                *changed_files = ChangedFiles::All;
                break;
            }
        }
    }
}

struct Subscriber {
    file_events: WatchSource,
    package_discovery: watch::Receiver<Option<Result<DiscoveryResponse, String>>>,
    changed_files: Mutex<RefCell<ChangedFiles>>,
    repo_root: AbsoluteSystemPathBuf,
    repository_ignore: Arc<RepositoryIgnore>,
    watch_spec: Arc<RwLock<WatchSpec>>,
    watch_spec_ready: Arc<AtomicBool>,
    package_change_events_tx: broadcast::Sender<PackageChangeEvent>,
    repository_discovery_tx: watch::Sender<Option<Arc<RepositoryDiscoverySnapshot>>>,
    hash_watcher: Arc<HashWatcher>,
    custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
    single_package: bool,
    allow_no_package_manager: bool,
    graph_features: RepositoryLoader,
}

fn is_in_git_folder(path: &AnchoredSystemPath) -> bool {
    path.components().any(|c| c.as_str() == ".git")
}

#[cfg(test)]
fn ancestors_is_ignored(
    gitignore: &ignore::gitignore::Gitignore,
    path: &AnchoredSystemPath,
) -> bool {
    path.ancestors()
        .enumerate()
        .any(|(index, ancestor)| gitignore.matched(ancestor, index != 0).is_ignore())
}

struct RepoState {
    package_paths: HashSet<AnchoredSystemPathBuf>,
    root_turbo_json: Option<TurboJson>,
    pkg_dep_graph: PackageGraph,
}

fn workspace_membership_changed(
    repo_root: &AbsoluteSystemPathBuf,
    discovery: &DiscoveryResponse,
    graph: &PackageGraph,
) -> bool {
    let directories = discovery
        .workspaces
        .iter()
        .filter(|workspace| workspace.workspace_root().as_str() != repo_root.as_str())
        .map(|workspace| {
            repo_root
                .anchor(workspace.workspace_root())
                .map(|path| path.to_unix().to_string())
        })
        .collect::<Result<HashSet<_>, _>>();
    let Ok(directories) = directories else {
        return false;
    };
    let installed = graph
        .change_knowledge()
        .package_directories()
        .values()
        .cloned()
        .collect::<HashSet<_>>();
    directories != installed
}

/// Build repository scopes independently of file-watcher startup and hashing.
#[allow(
    clippy::result_large_err,
    reason = "the bootstrap result uses the repository's typed package graph diagnostics"
)]
async fn initialize_package_graph(
    repo_root: &AbsoluteSystemPathBuf,
    single_package: bool,
    allow_no_package_manager: bool,
    graph_features: RepositoryLoader,
) -> Option<PackageGraph> {
    let observation = match graph_features.observe_root(repo_root) {
        Ok(observation) => observation,
        Err(error) => {
            tracing::debug!(
                ?error,
                "root package.json not available, package watcher not available"
            );
            return None;
        }
    };
    // Change classification requires every toolchain's authoritative scopes.
    // Runs may narrow their discovery, but watch bootstraps the whole graph.
    match graph_features
        .load(
            observation,
            LoadOptions::new()
                .with_single_package_mode(single_package)
                .with_allow_no_package_manager(allow_no_package_manager),
        )
        .await
    {
        Ok(graph) => Some(graph),
        Err(_) => {
            tracing::debug!("package graph not available, package watcher not available");
            None
        }
    }
}

fn publish_watch_spec(graph: &PackageGraph, watch_spec: &RwLock<WatchSpec>, ready: &AtomicBool) {
    *watch_spec
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = graph.active_watch_spec();
    ready.store(true, Ordering::Release);
}

/// Files changed since the hash baselines, rebuilt after the watcher lost
/// events.
enum RescanDiff {
    Files(Box<Trie<String, ()>>),
    /// A later rescan invalidated the hashes before they finished.
    Superseded,
    /// The hashes cannot be compared, so the change set stays unknown.
    Unknown,
}

struct PackageHashBaseline {
    path: AnchoredSystemPathBuf,
    hashes: Arc<GitHashes>,
}

impl PackageHashBaseline {
    fn changed_paths<'a>(
        &'a self,
        hashes: &'a GitHashes,
        package_paths: &'a HashSet<AnchoredSystemPathBuf>,
        watch_spec: &'a WatchSpec,
        protected_config: Option<&'a AnchoredSystemPathBuf>,
    ) -> impl Iterator<Item = AnchoredSystemPathBuf> + 'a {
        let added_or_modified = hashes
            .iter()
            .filter(|(file, hash)| self.hashes.get(*file) != Some(*hash));
        let removed = self
            .hashes
            .iter()
            .filter(|(file, _)| !hashes.contains_key(*file));
        added_or_modified
            .chain(removed)
            .filter_map(move |(file, _)| {
                let path = self.path.join(&file.to_anchored_system_path_buf());
                // Nested packages maintain their own, more recent baselines.
                let nested = path
                    .ancestors()
                    .take_while(|ancestor| *ancestor != self.path.as_ref())
                    .any(|ancestor| package_paths.contains(ancestor));
                // Direct events under build byproducts are dropped before they
                // reach this point; recovered paths must follow the same rule.
                let protected = protected_config.is_some_and(|config| config == &path);
                let byproduct = watch_spec
                    .ignore_prefixes
                    .iter()
                    .any(|prefix| path_is_under_prefix(&path, prefix));
                (!nested && (!byproduct || protected)).then_some(path)
            })
    }
}

fn baseline_matches(
    baseline: Option<&PackageHashBaseline>,
    path: &AnchoredSystemPath,
    hashes: &GitHashes,
) -> bool {
    baseline.is_some_and(|baseline| {
        baseline.path.as_str() == path.as_str() && baseline.hashes.as_ref() == hashes
    })
}

fn hash_scopes(pkg_dep_graph: &PackageGraph) -> impl Iterator<Item = WorkspacePackage> + '_ {
    pkg_dep_graph
        .package_task_contexts()
        .map(|context| WorkspacePackage {
            name: context.package().clone(),
            path: context.directory().to_owned(),
        })
}

/// The result of classifying a batch of changed files.
/// Separates the "what happened" decision from the async side effects.
///
/// Note: `.gitignore` changes are handled by the caller *before* calling
/// `classify_changed_files`, so they don't appear as a variant here.
/// This matches the original behavior where gitignore reloads were a
/// side-effect that didn't short-circuit processing of other files in
/// the same batch.
#[derive(Debug)]
enum FileChangeAction {
    /// A turbo config file changed, triggering full rediscovery
    ConfigChanged,
    /// The change mapper failed to classify files. The caller should
    /// trigger rediscovery as a safe fallback. Kept separate from
    /// `ConfigChanged` so callers can log at the appropriate severity.
    MapperFailed,
    /// A global input that became a task input was deleted. The caller should
    /// trigger rediscovery, which reruns the tasks that include the file.
    GlobalInputDeleted,
    /// Files changed that map to specific packages (after gitignore
    /// and .git filtering, before watched-package filtering).
    /// The second field carries the filtered file set for task-level
    /// input matching in watch mode.
    PackagesChanged(PackageChanges, HashSet<AnchoredSystemPathBuf>),
    /// All changed files were filtered out (gitignored, .git, etc.)
    NoRelevantChanges,
}

/// Classify a batch of changed files into an action. This is the synchronous,
/// side-effect-free core of the Subscriber's polling loop. It does not perform
/// any I/O or send any events -- callers act on the returned action.
///
/// `.gitignore` changes are NOT handled here. The caller must check for
/// and reload the gitignore *before* calling this function, so that
/// co-occurring file changes in the same batch are still processed.
fn classify_changed_files(
    trie: &Trie<String, ()>,
    repo_root: &AbsoluteSystemPathBuf,
    repository_ignore: &RepositoryIgnore,
    custom_turbo_json_path: Option<&AbsoluteSystemPathBuf>,
    change_mapper: &ChangeMapper<'_, GlobalDepsPackageChangeMapper>,
    watch_spec: &WatchSpec,
    global_inputs: &[String],
) -> FileChangeAction {
    let turbo_json_path = repo_root.join_component(CONFIG_FILE);
    let turbo_jsonc_path = repo_root.join_component(CONFIG_FILE_JSONC);

    let standard_config_changed = trie.get(turbo_json_path.as_str()).is_some()
        || trie.get(turbo_jsonc_path.as_str()).is_some();

    let custom_config_changed = custom_turbo_json_path
        .map(|path| trie.get(path.as_str()).is_some())
        .unwrap_or(false);

    if standard_config_changed || custom_config_changed {
        return FileChangeAction::ConfigChanged;
    }

    // Whether an anchored path is under an ecosystem build-byproduct directory.
    let in_ignored_prefix = |path: &AnchoredSystemPathBuf| {
        watch_spec
            .ignore_prefixes
            .iter()
            .any(|prefix| path_is_under_prefix(path, prefix))
    };

    // Ecosystem workspace-definition files (e.g. Cargo manifests and
    // the Cargo lockfile) define the package set and its edges; the watcher's
    // package graph is stale after any of them change, so trigger full
    // rediscovery. Definition-named files inside a byproduct directory
    // (e.g. a Cargo.toml cargo itself writes under target/) are exempt.
    if !watch_spec.definition_file_names.is_empty() || !watch_spec.definition_paths.is_empty() {
        let definition_changed = trie.keys().any(|p| {
            let Some(anchored) = AbsoluteSystemPathBuf::new(p)
                .ok()
                .and_then(|p| repo_root.anchor(p).ok())
            else {
                return false;
            };
            if in_ignored_prefix(&anchored) {
                return false;
            }
            let unix = anchored.to_unix();
            watch_spec
                .definition_paths
                .iter()
                .any(|path| unix.as_str() == path)
                || watch_spec.definition_file_names.iter().any(|name| {
                    std::path::Path::new(p)
                        .file_name()
                        .is_some_and(|file_name| file_name == name.as_str())
                })
        });
        if definition_changed {
            return FileChangeAction::ConfigChanged;
        }
    }

    let changed_files: HashSet<_> = trie
        .keys()
        .filter_map(|p| {
            let p = match AbsoluteSystemPathBuf::new(p) {
                Ok(p) => p,
                Err(_) => {
                    tracing::warn!(%p, "skipping non-absolute path from file watcher");
                    return None;
                }
            };
            repo_root.anchor(p).ok()
        })
        .filter(|p| {
            repository_ignore
                .is_relevant(repo_root.as_std_path().join(p.as_path()).as_path(), false)
                && !is_in_git_folder(p)
        })
        // Ecosystem build byproducts (e.g. Cargo's target/) are written
        // continuously by the very tasks a change would re-trigger; letting
        // them through would create a feedback loop. Usually gitignored and
        // dropped above, but the loop must not depend on that.
        .filter(|p| !in_ignored_prefix(p))
        .collect();

    if changed_files.is_empty() {
        return FileChangeAction::NoRelevantChanges;
    }

    // A global input that is also a task input is not a global dependency to
    // the mapper above, so its change stays a partial event. The watch task
    // filter drops paths that no longer exist before matching them against
    // inputs, so a deletion would select no task at all.
    if !global_inputs.is_empty() {
        let matcher = GlobalDepsMatcher::new_ignoring_invalid(
            global_inputs.iter().map(String::as_str),
            |glob, error| {
                tracing::warn!(%glob, %error, "invalid global dependency glob; ignoring");
            },
        );
        let deleted_global_input = matcher.is_ok_and(|matcher| {
            changed_files
                .iter()
                .any(|path| matcher.is_match(&path.clean()) && !repo_root.resolve(path).exists())
        });
        if deleted_global_input {
            return FileChangeAction::GlobalInputDeleted;
        }
    }

    match change_mapper.changed_packages(changed_files.clone(), LockfileContents::Unchanged) {
        Ok(changes) => FileChangeAction::PackagesChanged(changes, changed_files),
        Err(err) => {
            tracing::warn!(
                ?err,
                "change mapper failed, triggering rediscovery as fallback"
            );
            FileChangeAction::MapperFailed
        }
    }
}

pub(crate) fn path_is_under_prefix(path: &AnchoredSystemPath, prefix: &str) -> bool {
    let path = path.to_unix();
    path.as_str() == prefix
        || path
            .as_str()
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

impl RepoState {
    fn get_change_mapper(&self) -> Option<ChangeMapper<'_, GlobalDepsPackageChangeMapper>> {
        // With `watchUsingTaskInputs`, global inputs are each task's inputs, so
        // a global input change must reach the task filter with its changed
        // files rather than rediscovering every package.
        let global_deps = self.root_turbo_json.iter().flat_map(|turbo| {
            if turbo.future_flags.watch_using_task_inputs {
                turbo.global_deps_for_hash()
            } else {
                turbo.global_deps.as_slice()
            }
            .iter()
            .map(String::as_str)
        });
        let Ok(package_change_mapper) =
            GlobalDepsPackageChangeMapper::new(&self.pkg_dep_graph, global_deps)
        else {
            tracing::debug!("package change mapper not available, package watcher not available");
            return None;
        };
        // Global dependencies are passed to the detector above; repository and
        // watch-spec ignore rules are applied before files reach this mapper.
        Some(ChangeMapper::new(
            &self.pkg_dep_graph,
            vec![],
            package_change_mapper,
        ))
    }
}

impl Subscriber {
    #[expect(clippy::too_many_arguments)]
    fn new(
        repo_root: AbsoluteSystemPathBuf,
        file_events: WatchSource,
        package_change_events_tx: broadcast::Sender<PackageChangeEvent>,
        repository_discovery_tx: watch::Sender<Option<Arc<RepositoryDiscoverySnapshot>>>,
        package_discovery: watch::Receiver<Option<Result<DiscoveryResponse, String>>>,
        hash_watcher: Arc<HashWatcher>,
        custom_turbo_json_path: Option<AbsoluteSystemPathBuf>,
        single_package: bool,
        allow_no_package_manager: bool,
        graph_features: RepositoryLoader,
    ) -> Self {
        // Try to canonicalize the custom path to match what the file watcher reports
        let normalized_custom_path = custom_turbo_json_path.map(|path| {
            // Check if the custom turbo.json path is outside the repository
            if repo_root.anchor(&path).is_err() {
                tracing::warn!(
                    "turbo.json is located outside of repository at {}. Changes to this file will \
                     not be watched.",
                    path
                );
            }

            match path.to_realpath() {
                Ok(real_path) => {
                    tracing::info!(
                        "PackageChangesWatcher: monitoring custom turbo.json at: {} \
                         (canonicalized: {})",
                        path,
                        real_path
                    );
                    real_path
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to canonicalize custom turbo.json path {}: {}, using original path",
                        path,
                        e
                    );
                    path
                }
            }
        });

        let repository_ignore = file_events
            .repository_ignore::<RepositoryIgnore>()
            .unwrap_or_else(|| Arc::new(RepositoryIgnore::new(repo_root.as_std_path())));
        Subscriber {
            repo_root,
            file_events,
            changed_files: Default::default(),
            repository_ignore,
            watch_spec: Arc::new(RwLock::new(WatchSpec::default())),
            // Before the first graph generation is published, retain every
            // in-repository event. This closes the discovery/subscription race
            // without consulting live toolchains for bootstrap facts.
            watch_spec_ready: Arc::new(AtomicBool::new(false)),
            package_change_events_tx,
            repository_discovery_tx,
            package_discovery,
            hash_watcher,
            custom_turbo_json_path: normalized_custom_path,
            single_package,
            allow_no_package_manager,
            graph_features,
        }
    }

    #[allow(
        clippy::result_large_err,
        reason = "config conversion preserves the turbo.json parser's typed diagnostics"
    )]
    async fn initialize_repo_state(&self) -> Option<RepoState> {
        // Select configuration before observing roots so every generation's
        // registry and config reader use the same effective future flags.
        // Use custom turbo.json path if provided, otherwise use standard paths
        let config_path = if let Some(custom_path) = &self.custom_turbo_json_path {
            custom_path.clone()
        } else {
            match resolve_turbo_config_path(&self.repo_root) {
                Ok(path) => path,
                Err(_) => {
                    tracing::warn!(
                        "Found both turbo.json and turbo.jsonc in {}. Using turbo.json for \
                         watching.",
                        self.repo_root
                    );
                    self.repo_root.join_component(CONFIG_FILE)
                }
            }
        };

        // Read and validate the selected root config once per generation so
        // graph discovery and the task loader reuse the same parsed value and
        // reject invalid config rather than reusing an old plan.
        let selected_root = match RootConfig::read(&self.repo_root, &config_path).and_then(|root| {
            if let Some(root) = &root {
                TurboJson::try_from(root)?;
            }
            Ok(root)
        }) {
            Ok(config) => config,
            Err(error) => {
                tracing::debug!(
                    ?error,
                    "selected turbo config unavailable to package watcher"
                );
                return None;
            }
        };
        let graph_features = match &selected_root {
            Some(config) => self
                .graph_features
                .with_future_flags(&config.future_flags()),
            // API callers and no-turbo fixtures can inject a registry without
            // authoring a config. Preserve that only while config is absent.
            None => self.graph_features.clone(),
        };
        let pkg_dep_graph = initialize_package_graph(
            &self.repo_root,
            self.single_package,
            self.allow_no_package_manager,
            graph_features,
        )
        .await?;

        let package_paths: HashSet<_> = hash_scopes(&pkg_dep_graph)
            .map(|package| package.path)
            .collect();
        if let Err(error) = self
            .hash_watcher
            .set_package_paths(package_paths.clone())
            .await
        {
            tracing::debug!(
                ?error,
                "repository graph package paths unavailable to hash watcher"
            );
        }

        let has_selected_config = selected_root.is_some();
        let reader = TurboJsonReader::new(self.repo_root.clone()).with_root_config(selected_root);
        let root_turbo_json = if pkg_dep_graph.resolved_single_package(self.single_package) {
            let root_scripts = pkg_dep_graph
                .package_task_context(&PackageName::Root)
                .map(|context| {
                    context
                        .native_tasks()
                        .tasks()
                        .iter()
                        .filter(|task| task.participates() || task.authored())
                        .map(|task| task.name().to_string())
                        .collect()
                })
                .unwrap_or_default();
            TurboJsonLoader::single_package(reader, config_path, root_scripts)
        } else {
            // A native-only graph still has Turbo's root task namespace, but
            // it does not have a root JavaScript scope to synthesize config
            // from. Workspace loading preserves that distinction.
            TurboJsonLoader::workspace(
                reader,
                config_path,
                pkg_dep_graph.package_scope_directories(),
            )
        }
        .load(&PackageName::Root)
        .map(|config| config.cloned());
        let root_turbo_json = match root_turbo_json {
            Ok(Some(config)) => Some(config),
            Ok(None) if has_selected_config => {
                tracing::debug!("selected turbo config unavailable to package watcher");
                return None;
            }
            Ok(None) => None,
            Err(error) if has_selected_config => {
                tracing::debug!(
                    ?error,
                    "selected turbo config unavailable to package watcher"
                );
                return None;
            }
            Err(_) => None,
        };

        publish_watch_spec(&pkg_dep_graph, &self.watch_spec, &self.watch_spec_ready);
        self.hash_watcher
            .set_ignore_prefixes(pkg_dep_graph.active_watch_spec().ignore_prefixes);

        self.repository_discovery_tx.send_replace(Some(Arc::new(
            pkg_dep_graph.repository_discovery_snapshot(),
        )));

        Some(RepoState {
            package_paths,
            root_turbo_json,
            pkg_dep_graph,
        })
    }

    async fn record_package_change(
        &self,
        repo_state: &RepoState,
        watch_spec: &WatchSpec,
        changed_files: &mut HashSet<AnchoredSystemPathBuf>,
        pkg: &WorkspacePackage,
        package_file_hashes: &mut HashMap<PackageName, PackageHashBaseline>,
    ) -> bool {
        let Some(context) = repo_state.pkg_dep_graph.package_task_context(&pkg.name) else {
            return true;
        };
        let package_path = context.directory().to_owned();
        let Ok(hash) = self
            .hash_watcher
            .get_file_hashes(HashSpec {
                package_path: package_path.clone(),
                // Keep package-level hashing broad; task-input filtering is
                // applied downstream using the changed-file set.
                inputs: InputGlobs::Default,
            })
            .await
        else {
            return true;
        };

        let previous = package_file_hashes.get(&pkg.name);
        if baseline_matches(previous, &package_path, &hash) {
            tracing::debug!("hashes are the same, no need to rerun");
            return false;
        }
        // Hashing can finish after another edit. Report all inputs whose
        // hashes we are about to acknowledge, or the next batch will see
        // the same hash and suppress the edit's own notification.
        if repo_state
            .root_turbo_json
            .as_ref()
            .is_some_and(|t| t.future_flags.watch_using_task_inputs)
            && let Some(previous) = previous.filter(|b| b.path == package_path)
        {
            let protected_config = self
                .custom_turbo_json_path
                .as_ref()
                .and_then(|path| self.repo_root.anchor(path).ok());
            changed_files.extend(previous.changed_paths(
                &hash,
                &repo_state.package_paths,
                watch_spec,
                protected_config.as_ref(),
            ));
        }
        package_file_hashes.insert(
            pkg.name.clone(),
            PackageHashBaseline {
                path: package_path,
                hashes: hash,
            },
        );
        true
    }

    async fn hash_baseline(
        &self,
        pkg_dep_graph: &PackageGraph,
    ) -> HashMap<PackageName, PackageHashBaseline> {
        let mut hashes = HashMap::new();
        for package in hash_scopes(pkg_dep_graph) {
            if let Ok(hash) = self
                .hash_watcher
                .get_file_hashes(HashSpec {
                    package_path: package.path.clone(),
                    inputs: InputGlobs::Default,
                })
                .await
            {
                hashes.insert(
                    package.name,
                    PackageHashBaseline {
                        path: package.path,
                        hashes: hash,
                    },
                );
            }
        }
        hashes
    }

    async fn changed_files_since_baseline(
        &self,
        repo_state: &RepoState,
        package_file_hashes: &mut HashMap<PackageName, PackageHashBaseline>,
    ) -> RescanDiff {
        let protected_config = self
            .custom_turbo_json_path
            .as_ref()
            .and_then(|path| self.repo_root.anchor(path).ok());
        // Config events bypass ignore rules, but default hashes do not include
        // untracked, ignored configs. Preserve the conservative fallback when
        // their changes cannot be recovered from the package baselines.
        let config_paths = [
            self.repo_root.join_component(CONFIG_FILE),
            self.repo_root.join_component(CONFIG_FILE_JSONC),
        ];
        if config_paths
            .iter()
            .chain(self.custom_turbo_json_path.iter())
            .any(|path| {
                !self
                    .repository_ignore
                    .is_relevant(path.as_std_path(), false)
            })
        {
            return RescanDiff::Unknown;
        }

        let watch_spec = repo_state.pkg_dep_graph.active_watch_spec();
        let mut trie = Trie::new();
        let mut fresh = Vec::new();
        let mut baseline_missing = false;
        for package in hash_scopes(&repo_state.pkg_dep_graph) {
            let hashes = self
                .hash_watcher
                .get_file_hashes(HashSpec {
                    package_path: package.path.clone(),
                    inputs: InputGlobs::Default,
                })
                .await;
            let hashes = match hashes {
                Ok(hashes) => hashes,
                Err(HashWatcherError::Unavailable(reason)) => {
                    tracing::debug!("rescan hashes for {} superseded: {reason}", package.name);
                    return RescanDiff::Superseded;
                }
                Err(error) => {
                    tracing::debug!("rescan hashes for {} failed: {error}", package.name);
                    return RescanDiff::Unknown;
                }
            };
            let Some(baseline) = package_file_hashes
                .get(&package.name)
                .filter(|baseline| baseline.path == package.path)
            else {
                // Record it now, or every later rescan reruns all tasks.
                tracing::debug!("rescan baseline for {} missing", package.name);
                baseline_missing = true;
                fresh.push((
                    package.name,
                    PackageHashBaseline {
                        path: package.path,
                        hashes,
                    },
                ));
                continue;
            };
            for path in baseline.changed_paths(
                &hashes,
                &repo_state.package_paths,
                &watch_spec,
                protected_config.as_ref(),
            ) {
                trie.insert(self.repo_root.resolve(&path).to_string(), ());
            }
            fresh.push((
                package.name,
                PackageHashBaseline {
                    path: package.path,
                    hashes,
                },
            ));
        }
        package_file_hashes.extend(fresh);
        if baseline_missing {
            return RescanDiff::Unknown;
        }
        RescanDiff::Files(Box::new(trie))
    }

    /// Reinitialize repo state, refresh hash baselines, then announce
    /// rediscovery. Baselines are refreshed before the full rerun starts so
    /// later ordinary events do not recover changes rediscovery already
    /// acknowledged. Byproduct prefixes are excluded from the hash watcher so
    /// persistent output writers do not delay the refresh.
    async fn rediscover_and_reinit(
        &self,
    ) -> Option<(RepoState, HashMap<PackageName, PackageHashBaseline>)> {
        let repo_state = self.initialize_repo_state().await?;
        let baselines = self.hash_baseline(&repo_state.pkg_dep_graph).await;
        let _ = self
            .package_change_events_tx
            .send(PackageChangeEvent::Rediscover);
        Some((repo_state, baselines))
    }

    async fn watch(self, exit_rx: oneshot::Receiver<()>) {
        let timeout_secs = startup_timeout_secs();
        let repo_root = self.repo_root.clone();
        let repository_ignore = self.repository_ignore.clone();
        let watch_spec = self.watch_spec.clone();
        let watch_spec_ready = self.watch_spec_ready.clone();
        let gitignore_path = repo_root.join_component(".gitignore");
        let config_paths = [
            repo_root.join_component(CONFIG_FILE),
            repo_root.join_component(CONFIG_FILE_JSONC),
        ];
        let custom_config_path = self.custom_turbo_json_path.clone();
        let scope = WatchScope::event_filter(move |event| {
            event.paths.retain(|path| {
                if path.to_str().is_none() {
                    return true;
                }
                let Ok(absolute_path) = AbsoluteSystemPathBuf::try_from(path.as_path()) else {
                    return false;
                };
                if absolute_path == gitignore_path
                    || config_paths.contains(&absolute_path)
                    || custom_config_path
                        .as_ref()
                        .is_some_and(|config_path| absolute_path == *config_path)
                {
                    return true;
                }
                let Ok(path) = repo_root.anchor(&absolute_path) else {
                    return false;
                };
                if !watch_spec_ready.load(Ordering::Acquire) {
                    return true;
                }
                let watch_spec = watch_spec
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let in_ignored_prefix = watch_spec
                    .ignore_prefixes
                    .iter()
                    .any(|prefix| path_is_under_prefix(&path, prefix));
                if in_ignored_prefix {
                    return false;
                }
                let is_definition = watch_spec
                    .definition_paths
                    .iter()
                    .any(|definition| path.to_unix().as_str() == definition)
                    || watch_spec.definition_file_names.iter().any(|name| {
                        path.as_path()
                            .file_name()
                            .is_some_and(|file_name| file_name == name.as_str())
                    });
                if is_definition {
                    return true;
                }
                repository_ignore.is_relevant(absolute_path.as_std_path(), false)
                    && !is_in_git_folder(&path)
            });
        });
        let file_events_result = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            self.file_events.subscribe(scope),
        )
        .await;
        let Ok(mut file_events) = file_events_result
            .map_err(|_elapsed| {
                tracing::warn!(
                    "timed out waiting for file watching to become ready after {timeout_secs}s. \
                     This usually means the file watcher backend failed to initialize, or a very \
                     large file is slowing the initial hash."
                );
            })
            .and_then(|r| {
                r.map_err(|_| {
                    tracing::debug!("file watching shut down, package watcher not available");
                })
            })
        else {
            return;
        };

        // Wakes the classification loop when changed files are pending, so an
        // idle watcher waits for changes instead of polling for them.
        let changes_pending = Notify::new();

        // This just processes the events and puts the changed files into a `Trie`.
        // Must be fast to avoid lagging the file events channel.
        let event_fut = async {
            loop {
                match file_events.recv().await {
                    Ok(Ok(Event { paths, .. })) => {
                        let changed_files = self.changed_files.lock().await;
                        accumulate_changed_files(&mut changed_files.borrow_mut(), paths);
                        changes_pending.notify_one();
                    }
                    Ok(Err(err)) => {
                        tracing::error!("file event error: {:?}", err);
                        *self.changed_files.lock().await.borrow_mut() = ChangedFiles::All;
                        changes_pending.notify_one();
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        tracing::warn!("file event lagged");
                        // Lagged essentially means we're not keeping up with
                        // the file events, so
                        // we can catch up by declaring all files changed
                        *self.changed_files.lock().await.borrow_mut() = ChangedFiles::All;
                        changes_pending.notify_one();
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        tracing::debug!("file event channel closed");
                        break;
                    }
                }
            }
        };

        let changes_fut = async {
            let root_pkg = WorkspacePackage::root();

            let Some(mut repo_state) = self.initialize_repo_state().await else {
                return;
            };
            // Pre-populate hash baselines for all known packages. Without
            // this, the first file change for each package would always be
            // treated as "new" (no old hash to compare against), causing
            // spurious rebuilds from build output writes on the initial run.
            let mut package_file_hashes = self.hash_baseline(&repo_state.pkg_dep_graph).await;

            let mut change_mapper = match repo_state.get_change_mapper() {
                Some(change_mapper) => change_mapper,
                None => {
                    return;
                }
            };

            // Macro to avoid repeating the rediscover+reinit+rebuild-mapper
            // pattern. The borrow checker prevents extracting this into a method
            // because `change_mapper` borrows from `repo_state`.
            macro_rules! rediscover {
                ($self:expr, $repo_state:ident, $change_mapper:ident, $package_file_hashes:ident) => {{
                    let Some((new_state, baselines)) = $self.rediscover_and_reinit().await else {
                        break;
                    };
                    $repo_state = new_state;
                    $package_file_hashes = baselines;
                    $change_mapper = match $repo_state.get_change_mapper() {
                        Some(m) => m,
                        None => break,
                    };
                }};
            }

            self.package_change_events_tx
                .send(PackageChangeEvent::Rediscover)
                .ok();
            let mut last_batch_at: Option<tokio::time::Instant> = None;
            let mut package_discovery = self.package_discovery.clone();
            let mut pending_discovery = package_discovery
                .borrow_and_update()
                .clone()
                .and_then(Result::ok);
            let mut discovery_open = true;

            loop {
                if let Some(discovery) = pending_discovery.take()
                    && !repo_state
                        .pkg_dep_graph
                        .resolved_single_package(self.single_package)
                    && workspace_membership_changed(
                        &self.repo_root,
                        &discovery,
                        &repo_state.pkg_dep_graph,
                    )
                {
                    if let Some((new_state, baselines)) = self.rediscover_and_reinit().await {
                        repo_state = new_state;
                        package_file_hashes = baselines;
                        change_mapper = match repo_state.get_change_mapper() {
                            Some(mapper) => mapper,
                            None => break,
                        };
                    } else {
                        pending_discovery = Some(discovery);
                    }
                }

                tokio::select! {
                    result = package_discovery.changed(), if discovery_open => {
                        discovery_open = result.is_ok();
                        if discovery_open {
                            pending_discovery = package_discovery.borrow_and_update().clone().and_then(Result::ok);
                        }
                        continue;
                    }
                    _ = changes_pending.notified() => {}
                }
                let close_by = tokio::time::Instant::now() + CHANGE_BATCH_WINDOW;
                loop {
                    let quiet_until = (tokio::time::Instant::now() + CHANGE_SETTLE).min(close_by);
                    let more =
                        tokio::time::timeout_at(quiet_until, changes_pending.notified()).await;
                    if more.is_err() || tokio::time::Instant::now() >= close_by {
                        break;
                    }
                }
                // Consecutive batches start at least CHANGE_BATCH_WINDOW apart.
                if let Some(last_batch_at) = last_batch_at {
                    tokio::time::sleep_until(last_batch_at + CHANGE_BATCH_WINDOW).await;
                }
                let changed_files = {
                    let changed_files = self.changed_files.lock().await;
                    if changed_files.borrow().is_empty() {
                        continue;
                    }

                    changed_files.take()
                };
                last_batch_at = Some(tokio::time::Instant::now());

                // Dropped events leave the change set unknown. Diffing against the
                // hash baselines recovers it, and gitignored files never appear in it.
                let (trie, hashes_verified) = match changed_files {
                    ChangedFiles::Some(trie) => (*trie, false),
                    ChangedFiles::All => match self
                        .changed_files_since_baseline(&repo_state, &mut package_file_hashes)
                        .await
                    {
                        RescanDiff::Files(trie) => (*trie, true),
                        // The hash watcher drained these queries for a later
                        // watcher error, which also reaches this subscriber.
                        RescanDiff::Superseded => {
                            *self.changed_files.lock().await.borrow_mut() = ChangedFiles::All;
                            changes_pending.notify_one();
                            continue;
                        }
                        RescanDiff::Unknown => {
                            rediscover!(self, repo_state, change_mapper, package_file_hashes);
                            continue;
                        }
                    },
                };

                // Classify using foundational change knowledge + active
                // toolchain WatchSpecs (same source as rediscovery reinit).
                let watch_spec = repo_state.pkg_dep_graph.active_watch_spec();
                // `globalConfiguration` moves global inputs into each task's
                // inputs, so these globs are the ones the task filter matches
                // and the ones a deletion has to be rescued for.
                let global_inputs = repo_state
                    .root_turbo_json
                    .as_ref()
                    .filter(|turbo| {
                        turbo.future_flags.global_configuration
                            && turbo.future_flags.watch_using_task_inputs
                    })
                    .map(|turbo| turbo.global_deps.as_slice())
                    .unwrap_or_default();
                let action = classify_changed_files(
                    &trie,
                    &self.repo_root,
                    &self.repository_ignore,
                    self.custom_turbo_json_path.as_ref(),
                    &change_mapper,
                    &watch_spec,
                    global_inputs,
                );
                tracing::debug!(?action, "classified file changes");

                match action {
                    FileChangeAction::ConfigChanged => {
                        tracing::info!(
                            "Detected change to turbo configuration file. Triggering rediscovery."
                        );
                        rediscover!(self, repo_state, change_mapper, package_file_hashes);
                        continue;
                    }
                    FileChangeAction::MapperFailed => {
                        tracing::info!("Change mapper failed. Triggering rediscovery.");
                        rediscover!(self, repo_state, change_mapper, package_file_hashes);
                        continue;
                    }
                    FileChangeAction::GlobalInputDeleted => {
                        tracing::info!("A global input was deleted. Triggering rediscovery.");
                        rediscover!(self, repo_state, change_mapper, package_file_hashes);
                        continue;
                    }
                    FileChangeAction::NoRelevantChanges => {
                        continue;
                    }
                    FileChangeAction::PackagesChanged(PackageChanges::All(_), _) => {
                        rediscover!(self, repo_state, change_mapper, package_file_hashes);
                    }
                    FileChangeAction::PackagesChanged(
                        PackageChanges::Some(filtered_pkgs),
                        mut changed_files,
                    ) => {
                        let mut filtered_pkgs: HashSet<WorkspacePackage> =
                            filtered_pkgs.into_keys().collect();
                        // Only propagate root package changes when the config defines
                        // root tasks; otherwise the event just creates output noise.
                        // In single-package mode the root IS the only package, so
                        // all changes must propagate regardless.
                        if !self.single_package && filtered_pkgs.contains(&root_pkg) {
                            let keep_root =
                                repo_state.root_turbo_json.as_ref().is_some_and(|turbo| {
                                    turbo.has_root_tasks()
                                        || turbo.future_flags.watch_using_task_inputs
                                });
                            if !keep_root {
                                filtered_pkgs.remove(&root_pkg);
                            }
                        }

                        let mut changed_packages = Vec::new();
                        for pkg in filtered_pkgs {
                            if hashes_verified
                                || self
                                    .record_package_change(
                                        &repo_state,
                                        &watch_spec,
                                        &mut changed_files,
                                        &pkg,
                                        &mut package_file_hashes,
                                    )
                                    .await
                            {
                                changed_packages.push(pkg.name);
                            }
                        }
                        let changed_files = Arc::new(changed_files);
                        for name in changed_packages {
                            let _ =
                                self.package_change_events_tx
                                    .send(PackageChangeEvent::Package {
                                        name,
                                        changed_files: changed_files.clone(),
                                    });
                        }
                    }
                }
            }
        };

        tokio::select! {
            biased;
            _ = exit_rx => {
                tracing::debug!("exiting package changes watcher due to signal");
            },
            _ = event_fut => {
                tracing::debug!("exiting package changes watcher due to file event end");
            },
            _ = changes_fut => {
                tracing::debug!("exiting package changes watcher due to process end");
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::HashSet,
        path::PathBuf,
        sync::{
            Arc, RwLock,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use ignore::gitignore::GitignoreBuilder;
    use notify::event::{CreateKind, EventKind};
    use radix_trie::{Trie, TrieCommon};
    use tokio::sync::{broadcast, watch};
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
    use turborepo_ecosystems::repository_loader::RepositoryLoader;
    use turborepo_filewatch::{NotifyError, OptionalWatch, WatchEventSender, WatchSource};
    use turborepo_repository::{
        change_mapper::{ChangeMapper, GlobalDepsPackageChangeMapper, PackageChanges},
        package_graph::{PackageGraph, PackageName, PackageTaskContextKind},
        package_json::PackageJson,
        toolchain::{ProbeEnv, WatchSpec},
    };
    use turborepo_scm::{GitHashes, SCM};
    use turborepo_turbo_json::FutureFlags;

    use super::{
        CONFIG_FILE, ChangedFiles, FileChangeAction, PackageChangeEvent, PackageChangesWatcher,
        PackageHashBaseline, RepositoryIgnore, Subscriber, accumulate_changed_files,
        ancestors_is_ignored, baseline_matches, classify_changed_files, hash_scopes,
        initialize_package_graph, is_in_git_folder, publish_watch_spec,
    };
    use crate::hash_watcher::HashWatcher;

    fn channel_for_root(root: &std::path::Path) -> (WatchEventSender, WatchSource) {
        WatchSource::channel_with_ignore(Arc::new(RepositoryIgnore::new(root)))
    }

    fn anchored(s: &str) -> AnchoredSystemPathBuf {
        AnchoredSystemPathBuf::try_from(s).unwrap()
    }

    fn gitignore_from_lines(root: &str, lines: &[&str]) -> ignore::gitignore::Gitignore {
        let mut builder = GitignoreBuilder::new(root);
        for line in lines {
            builder.add_line(None, line).unwrap();
        }
        builder.build().unwrap()
    }

    /// Build a minimal PackageGraph for testing classify_changed_files.
    /// The graph has a root package and one workspace package at `packages/a`.
    async fn build_test_graph(repo_root: &AbsoluteSystemPathBuf) -> PackageGraph {
        // Write root package.json with npm as package manager
        let root_pkg_json = repo_root.join_component("package.json");
        root_pkg_json
            .create_with_contents(
                r#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["packages/*"]}"#
                    .as_bytes(),
            )
            .unwrap();

        // Write a package-lock.json so npm is detected
        let lockfile = repo_root.join_component("package-lock.json");
        lockfile
            .create_with_contents(r#"{"lockfileVersion":3}"#.as_bytes())
            .unwrap();

        // Write package a
        let pkg_a_dir = repo_root.join_components(&["packages", "a"]);
        pkg_a_dir.create_dir_all().unwrap();
        let pkg_a_json = pkg_a_dir.join_component("package.json");
        pkg_a_json
            .create_with_contents(r#"{"name":"a","scripts":{"build":"echo built"}}"#.as_bytes())
            .unwrap();

        let root_package_json = PackageJson::load(&root_pkg_json).unwrap();
        turborepo_javascript::graph_builder(repo_root, root_package_json)
            .build()
            .await
            .unwrap()
    }

    fn write_cargo_workspace(repo_root: &AbsoluteSystemPathBuf) {
        repo_root
            .join_component("Cargo.toml")
            .create_with_contents(
                b"[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \"native\"\n",
            )
            .unwrap();
        let crate_dir = repo_root.join_components(&["crates", "app"]);
        crate_dir.create_dir_all().unwrap();
        crate_dir
            .join_component("Cargo.toml")
            .create_with_contents(
                b"[package]\nname = \"native-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
        let src = crate_dir.join_components(&["src", "main.rs"]);
        src.ensure_dir().unwrap();
        src.create_with_contents(b"fn main() {}\n").unwrap();
        repo_root
            .join_component("Cargo.lock")
            .create_with_contents(
                b"version = 4\n\n[[package]]\nname = \"native-app\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
    }

    fn canonical_temp_root(tmp: &tempfile::TempDir) -> AbsoluteSystemPathBuf {
        AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string())
            .unwrap()
            .to_realpath()
            .unwrap()
    }

    fn test_subscriber(
        repo_root: &AbsoluteSystemPathBuf,
        single_package: bool,
        cargo_enabled: bool,
    ) -> Subscriber {
        let (_file_events_tx, file_events) = channel_for_root(repo_root.as_std_path());
        let (_discovery_tx, discovery_rx) = watch::channel(None);
        let (_hash_events_tx, hash_events) = channel_for_root(repo_root.as_std_path());
        let future_flags = FutureFlags {
            experimental_cargo_workspaces: cargo_enabled,
            ..FutureFlags::default()
        };
        Subscriber::new(
            repo_root.clone(),
            file_events,
            broadcast::channel(8).0,
            watch::channel(None).0,
            discovery_rx.clone(),
            Arc::new(HashWatcher::new(
                repo_root.clone(),
                discovery_rx,
                hash_events,
                SCM::new(repo_root),
            )),
            None,
            single_package,
            false,
            RepositoryLoader::new(&future_flags),
        )
    }

    async fn initialize_test_state(
        repo_root: &AbsoluteSystemPathBuf,
        cargo_enabled: bool,
    ) -> Option<super::RepoState> {
        test_subscriber(repo_root, false, cargo_enabled)
            .initialize_repo_state()
            .await
    }

    fn cargo_watch_spec() -> WatchSpec {
        WatchSpec {
            definition_file_names: vec!["Cargo.toml".to_string()],
            definition_paths: vec!["Cargo.lock".to_string()],
            ignore_prefixes: vec!["target".to_string()],
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn initializes_pure_cargo_and_preserves_root_and_aggregate_scopes() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = canonical_temp_root(&tmp);
        write_cargo_workspace(&repo_root);
        repo_root
            .join_component("turbo.json")
            .create_with_contents(
                br#"{"futureFlags":{"experimentalCargoWorkspaces":true},"tasks":{"build":{}}}"#,
            )
            .unwrap();

        let state = initialize_test_state(&repo_root, true)
            .await
            .expect("Cargo permits an absent root package.json");
        assert!(!state.pkg_dep_graph.has_root_javascript_scope());
        assert!(state.root_turbo_json.is_some());
        assert_eq!(state.pkg_dep_graph.active_watch_spec(), cargo_watch_spec());

        let scopes: Vec<_> = hash_scopes(&state.pkg_dep_graph).collect();
        assert_eq!(scopes.first().unwrap().name, PackageName::Root);
        assert!(scopes.iter().any(|scope| {
            scope.name.as_ref() == "native"
                && scope.path.as_str().is_empty()
                && state
                    .pkg_dep_graph
                    .package_task_context(&scope.name)
                    .is_some_and(|context| context.kind() == PackageTaskContextKind::Aggregate)
        }));
        assert!(scopes.iter().any(|scope| {
            scope.name.as_ref() == "native-app" && scope.path.to_unix().as_str() == "crates/app"
        }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn initializes_mixed_javascript_and_cargo_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = canonical_temp_root(&tmp);
        write_cargo_workspace(&repo_root);
        repo_root
            .join_component("package.json")
            .create_with_contents(
                br#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["packages/*"]}"#,
            )
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents(br#"{"lockfileVersion":3}"#)
            .unwrap();
        let js_dir = repo_root.join_components(&["packages", "web"]);
        js_dir.create_dir_all().unwrap();
        js_dir
            .join_component("package.json")
            .create_with_contents(br#"{"name":"web"}"#)
            .unwrap();

        let state = initialize_test_state(&repo_root, true)
            .await
            .expect("mixed graph initializes");
        let names: HashSet<_> = hash_scopes(&state.pkg_dep_graph)
            .map(|scope| scope.name)
            .collect();
        for expected in ["//", "web", "native-app", "native"] {
            assert!(
                names.contains(&PackageName::from(expected)),
                "missing {expected}"
            );
        }
        assert!(state.pkg_dep_graph.has_root_javascript_scope());
        assert!(!state.pkg_dep_graph.resolved_single_package(true));
        assert!(!super::workspace_membership_changed(
            &repo_root,
            &discovery_for(&repo_root, &["web"]),
            &state.pkg_dep_graph,
        ));
        assert!(super::workspace_membership_changed(
            &repo_root,
            &discovery_for(&repo_root, &["web", "added"]),
            &state.pkg_dep_graph,
        ));
    }

    #[tokio::test]
    async fn config_generations_refresh_native_watch_specs_and_scopes() {
        for config_name in ["turbo.json", "turbo.jsonc", "custom.json"] {
            let tmp = tempfile::tempdir().unwrap();
            let repo_root = canonical_temp_root(&tmp);
            write_cargo_workspace(&repo_root);
            repo_root
                .join_component("package.json")
                .create_with_contents(
                    br#"{"name":"root","packageManager":"npm@10.0.0","scripts":{"build":"echo"}}"#,
                )
                .unwrap();
            repo_root
                .join_component("package-lock.json")
                .create_with_contents(br#"{"lockfileVersion":3}"#)
                .unwrap();

            // Start with no native injection: the selected config must enable
            // Cargo even on the first generation. Keep the same subscriber.
            let mut subscriber = test_subscriber(&repo_root, true, false);
            let config_path = repo_root.join_component(config_name);
            if config_name == "custom.json" {
                subscriber.custom_turbo_json_path = Some(config_path.clone());
            }
            for enabled in [true, false, true] {
                if config_name == "custom.json" {
                    // The default deliberately disagrees with the custom path.
                    repo_root
                        .join_component("turbo.json")
                        .create_with_contents(
                            format!(
                                r#"{{"futureFlags":{{"experimentalCargoWorkspaces":{}}}}}"#,
                                !enabled
                            )
                            .as_bytes(),
                        )
                        .unwrap();
                }
                let contents = if enabled {
                    r#"{"futureFlags":{"experimentalCargoWorkspaces":true,"watchUsingTaskInputs":true},"tasks":{"build":{}}}"#
                } else {
                    // Removing flags must reset them, not retain old enablement.
                    r#"{"tasks":{"build":{}}}"#
                };
                config_path
                    .create_with_contents(contents.as_bytes())
                    .unwrap();
                let state = subscriber
                    .initialize_repo_state()
                    .await
                    .expect("valid root JavaScript keeps every generation available");
                let expected_spec = if enabled {
                    cargo_watch_spec()
                } else {
                    WatchSpec::default()
                };
                assert_eq!(state.pkg_dep_graph.active_watch_spec(), expected_spec);
                assert_eq!(*subscriber.watch_spec.read().unwrap(), expected_spec);
                assert!(subscriber.watch_spec_ready.load(Ordering::Acquire));
                assert!(state.pkg_dep_graph.has_root_javascript_scope());
                let scopes: HashSet<_> = hash_scopes(&state.pkg_dep_graph)
                    .map(|scope| (scope.name, scope.path.to_unix().to_string()))
                    .collect();
                let mut expected_scopes = HashSet::from([(PackageName::Root, String::new())]);
                if enabled {
                    expected_scopes.insert((PackageName::from("native"), String::new()));
                    expected_scopes
                        .insert((PackageName::from("native-app"), "crates/app".to_string()));
                }
                assert_eq!(scopes, expected_scopes, "{config_name}, enabled={enabled}");
                let flags = state.root_turbo_json.unwrap().future_flags;
                assert_eq!(flags.experimental_cargo_workspaces, enabled);
                assert_eq!(flags.watch_using_task_inputs, enabled);
                let snapshot = subscriber.repository_discovery_tx.borrow().clone().unwrap();

                // Bad selected config must not yield a new state or publish a
                // generation based on the previous registry, even with a valid
                // default config available in the custom-path case.
                for invalid in [
                    "{",
                    r#"{"futureFlags":{"experimentalCargoWorkspaces":"yes"}}"#,
                ] {
                    config_path
                        .create_with_contents(invalid.as_bytes())
                        .unwrap();
                    assert!(subscriber.initialize_repo_state().await.is_none());
                    assert_eq!(*subscriber.watch_spec.read().unwrap(), expected_spec);
                    assert!(Arc::ptr_eq(
                        &snapshot,
                        subscriber
                            .repository_discovery_tx
                            .borrow()
                            .as_ref()
                            .unwrap()
                    ));
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn optional_root_requires_native_workspace_and_preserves_single_package_inventory() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = canonical_temp_root(&tmp);
        let cargo_features = RepositoryLoader::new(&FutureFlags {
            experimental_cargo_workspaces: true,
            ..FutureFlags::default()
        });
        assert!(
            initialize_package_graph(&repo_root, false, false, cargo_features.clone())
                .await
                .is_none(),
            "registered Cargo without a root Cargo.toml must not permit a missing package.json"
        );

        repo_root
            .join_component("Cargo.toml")
            .create_with_contents(b"[package]\nname = \"standalone\"\nversion = \"0.1.0\"\n")
            .unwrap();
        assert!(
            initialize_package_graph(&repo_root, true, false, cargo_features.clone())
                .await
                .is_none(),
            "a standalone manifest is not a workspace root"
        );
        write_cargo_workspace(&repo_root);
        assert!(
            initialize_package_graph(&repo_root, false, false, RepositoryLoader::default(),)
                .await
                .is_none(),
            "a Cargo manifest must not bypass the disabled feature"
        );
        let graph = initialize_package_graph(&repo_root, true, false, cargo_features)
            .await
            .expect("single-package mode preserves the native workspace");
        let names: HashSet<_> = graph
            .package_task_contexts()
            .map(|context| context.package().clone())
            .collect();
        for expected in ["//", "native", "native-app"] {
            assert!(
                names.contains(&PackageName::from(expected)),
                "missing {expected}"
            );
        }
        assert!(!graph.has_root_javascript_scope());
        assert_eq!(graph.active_watch_spec(), cargo_watch_spec());

        // Publish the active native markers even when a caller requested
        // single-package mode. No watcher services are needed for this check.
        let watch_spec = RwLock::new(WatchSpec::default());
        let ready = AtomicBool::new(false);
        publish_watch_spec(&graph, &watch_spec, &ready);
        assert_eq!(
            *watch_spec
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            cargo_watch_spec(),
            "registered Cargo must contribute watch markers in single-package mode"
        );
        assert!(ready.load(Ordering::Acquire));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn malformed_manifests_still_fail_initialization() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = canonical_temp_root(&tmp);
        write_cargo_workspace(&repo_root);

        repo_root
            .join_component("package.json")
            .create_with_contents(b"{")
            .unwrap();
        assert!(
            RepositoryLoader::new(&FutureFlags {
                experimental_cargo_workspaces: true,
                ..FutureFlags::default()
            })
            .observe_root(&repo_root)
            .is_err()
        );
        assert!(initialize_test_state(&repo_root, true).await.is_none());

        repo_root.join_component("package.json").remove().unwrap();
        repo_root
            .join_component("Cargo.toml")
            .create_with_contents(b"[workspace")
            .unwrap();
        assert!(initialize_test_state(&repo_root, true).await.is_none());
    }

    #[test]
    fn stale_baseline_never_suppresses_new_or_relocated_package() {
        let hashes = Arc::new(GitHashes::default());
        let baseline = PackageHashBaseline {
            path: anchored("packages/old"),
            hashes: hashes.clone(),
        };
        assert!(baseline_matches(
            Some(&baseline),
            &anchored("packages/old"),
            hashes.as_ref()
        ));
        assert!(!baseline_matches(
            Some(&baseline),
            &anchored("packages/new"),
            hashes.as_ref()
        ));
        assert!(!baseline_matches(
            None,
            &anchored("packages/new"),
            hashes.as_ref()
        ));
    }

    #[tokio::test]
    async fn single_package_preserves_registered_cargo_watch_spec() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = canonical_temp_root(&tmp);
        repo_root
            .join_component("package.json")
            .create_with_contents(
                br#"{"name":"root","packageManager":"npm@10.0.0","scripts":{"build":"echo"}}"#,
            )
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents(br#"{"lockfileVersion":3}"#)
            .unwrap();
        write_cargo_workspace(&repo_root);

        let subscriber = test_subscriber(&repo_root, true, true);
        assert_eq!(
            *subscriber
                .watch_spec
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            WatchSpec::default()
        );
        let state = subscriber
            .initialize_repo_state()
            .await
            .expect("single-package request preserves the mixed graph");
        let active_spec = state.pkg_dep_graph.active_watch_spec();
        assert_eq!(active_spec, cargo_watch_spec());
        assert!(
            state
                .pkg_dep_graph
                .package_task_context(&PackageName::from("native"))
                .is_some()
        );
        publish_watch_spec(
            &state.pkg_dep_graph,
            &subscriber.watch_spec,
            &subscriber.watch_spec_ready,
        );
        assert_eq!(
            *subscriber
                .watch_spec
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            cargo_watch_spec()
        );
        assert_eq!(
            state
                .pkg_dep_graph
                .package_task_context(&PackageName::Root)
                .and_then(|context| context.toolchain()),
            Some(&turborepo_repository::toolchain::ToolchainId::JAVASCRIPT)
        );
    }

    /// Reusable fixture for `classify_changed_files` tests. Holds a tempdir,
    /// repo root, and package graph so each test only needs to build a trie
    /// and call `classify`.
    struct ClassifyFixture {
        _tmp: tempfile::TempDir,
        repo_root: AbsoluteSystemPathBuf,
        pkg_graph: PackageGraph,
    }

    impl ClassifyFixture {
        async fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let repo_root =
                AbsoluteSystemPathBuf::new(tmp.path().to_str().unwrap().to_string()).unwrap();
            let repo_root = repo_root.to_realpath().unwrap();
            let pkg_graph = build_test_graph(&repo_root).await;
            Self {
                _tmp: tmp,
                repo_root,
                pkg_graph,
            }
        }

        fn classify(
            &self,
            trie: &Trie<String, ()>,
            gitignore_lines: &[&str],
            custom_turbo_json: Option<&AbsoluteSystemPathBuf>,
        ) -> FileChangeAction {
            self.classify_with_spec(
                trie,
                gitignore_lines,
                custom_turbo_json,
                WatchSpec::default(),
            )
        }

        fn classify_with_spec(
            &self,
            trie: &Trie<String, ()>,
            gitignore_lines: &[&str],
            custom_turbo_json: Option<&AbsoluteSystemPathBuf>,
            watch_spec: WatchSpec,
        ) -> FileChangeAction {
            self.classify_with_global_inputs(
                trie,
                gitignore_lines,
                custom_turbo_json,
                watch_spec,
                &[],
            )
        }

        fn classify_with_global_inputs(
            &self,
            trie: &Trie<String, ()>,
            gitignore_lines: &[&str],
            custom_turbo_json: Option<&AbsoluteSystemPathBuf>,
            watch_spec: WatchSpec,
            global_inputs: &[String],
        ) -> FileChangeAction {
            let mapper =
                GlobalDepsPackageChangeMapper::new(&self.pkg_graph, std::iter::empty::<&str>())
                    .unwrap();
            let change_mapper = ChangeMapper::new(&self.pkg_graph, vec![], mapper);
            self.repo_root
                .join_component(".gitignore")
                .create_with_contents(gitignore_lines.join("\n"))
                .unwrap();
            let gitignore = RepositoryIgnore::new(self.repo_root.as_std_path());
            classify_changed_files(
                trie,
                &self.repo_root,
                &gitignore,
                custom_turbo_json,
                &change_mapper,
                &watch_spec,
                global_inputs,
            )
        }
    }

    #[tokio::test]
    async fn classify_deleted_global_input_triggers_rediscovery() {
        let f = ClassifyFixture::new().await;
        let mut trie = Trie::new();
        trie.insert(f.repo_root.join_component("config.txt").to_string(), ());

        assert!(matches!(
            f.classify_with_global_inputs(
                &trie,
                &["node_modules/"],
                None,
                WatchSpec::default(),
                &["config.txt".to_string()],
            ),
            FileChangeAction::GlobalInputDeleted
        ));
    }

    #[tokio::test]
    async fn classify_existing_global_input_stays_a_partial_change() {
        let f = ClassifyFixture::new().await;
        f.repo_root
            .join_component("config.txt")
            .create_with_contents(b"v1")
            .unwrap();
        let mut trie = Trie::new();
        trie.insert(f.repo_root.join_component("config.txt").to_string(), ());

        assert!(matches!(
            f.classify_with_global_inputs(
                &trie,
                &["node_modules/"],
                None,
                WatchSpec::default(),
                &["config.txt".to_string()],
            ),
            FileChangeAction::PackagesChanged(..)
        ));
    }

    #[tokio::test]
    async fn classify_deleted_non_global_input_stays_a_partial_change() {
        let f = ClassifyFixture::new().await;
        let mut trie = Trie::new();
        trie.insert(
            f.repo_root
                .join_components(&["packages", "a", "index.ts"])
                .to_string(),
            (),
        );

        assert!(matches!(
            f.classify_with_global_inputs(
                &trie,
                &["node_modules/"],
                None,
                WatchSpec::default(),
                &["config.txt".to_string()],
            ),
            FileChangeAction::PackagesChanged(..)
        ));
    }

    #[test]
    fn changed_files_default_is_empty() {
        let cf = ChangedFiles::default();
        assert!(cf.is_empty());
    }

    #[test]
    fn changed_files_all_is_not_empty() {
        assert!(!ChangedFiles::All.is_empty());
    }

    #[test]
    fn changed_files_trie_with_entry_is_not_empty() {
        let mut trie = Trie::new();
        trie.insert("/repo/packages/a/src/index.ts".to_string(), ());
        let cf = ChangedFiles::Some(Box::new(trie));
        assert!(!cf.is_empty());
    }

    #[test]
    fn is_in_git_folder_detects_git_paths() {
        assert!(is_in_git_folder(&anchored(".git/objects/abc")));
        assert!(is_in_git_folder(&anchored(".git/HEAD")));
        assert!(is_in_git_folder(&anchored(".git/refs/heads/main")));
        assert!(is_in_git_folder(&anchored("foo/.git/config")));
    }

    #[test]
    fn is_in_git_folder_ignores_non_git_paths() {
        assert!(!is_in_git_folder(&anchored("src/main.rs")));
        assert!(!is_in_git_folder(&anchored("packages/a/index.ts")));
        assert!(!is_in_git_folder(&anchored(".github/workflows/ci.yml")));
        assert!(!is_in_git_folder(&anchored(".gitignore")));
    }

    #[test]
    fn ancestors_is_ignored_matches_directory_pattern() {
        let gitignore = gitignore_from_lines("/repo", &["node_modules/"]);

        assert!(ancestors_is_ignored(
            &gitignore,
            &anchored("node_modules/foo/bar.js")
        ));
        assert!(ancestors_is_ignored(
            &gitignore,
            &anchored("node_modules/package/index.js")
        ));
    }

    #[test]
    fn ancestors_is_ignored_skips_non_matching() {
        let gitignore = gitignore_from_lines("/repo", &["node_modules/"]);

        assert!(!ancestors_is_ignored(&gitignore, &anchored("src/main.rs")));
        assert!(!ancestors_is_ignored(
            &gitignore,
            &anchored("packages/a/index.ts")
        ));
    }

    #[test]
    fn ancestors_is_ignored_nested_directory() {
        let gitignore = gitignore_from_lines("/repo", &["dist/"]);

        assert!(ancestors_is_ignored(
            &gitignore,
            &anchored("packages/a/dist/bundle.js")
        ));
        assert!(!ancestors_is_ignored(
            &gitignore,
            &anchored("packages/a/src/index.ts")
        ));
    }

    #[test]
    fn ancestors_is_ignored_file_pattern() {
        let gitignore = gitignore_from_lines("/repo", &["*.log"]);

        assert!(ancestors_is_ignored(&gitignore, &anchored("debug.log")));
        assert!(!ancestors_is_ignored(&gitignore, &anchored("src/main.rs")));
    }

    #[test]
    fn ancestors_is_ignored_turbo_dir() {
        let gitignore = gitignore_from_lines("/repo", &[".turbo/"]);

        assert!(ancestors_is_ignored(
            &gitignore,
            &anchored(".turbo/cache/abc123")
        ));
        assert!(ancestors_is_ignored(
            &gitignore,
            &anchored("packages/a/.turbo/turbo-build.log")
        ));
    }

    // Tests for classify_changed_files

    #[tokio::test]
    async fn classify_turbo_json_change_triggers_config_changed() {
        let f = ClassifyFixture::new().await;
        let turbo_json_path = f.repo_root.join_component("turbo.json");
        let mut trie = Trie::new();
        trie.insert(turbo_json_path.to_string(), ());

        let action = f.classify(&trie, &["node_modules/"], None);
        assert!(matches!(action, FileChangeAction::ConfigChanged));
    }

    #[tokio::test]
    async fn coalesced_ignored_events_cannot_hide_config_rediscovery() {
        let f = ClassifyFixture::new().await;
        let config = f.repo_root.join_component("turbo.json");
        let git = f.repo_root.join_components(&[".git", "objects", "abc123"]);
        let ignored =
            f.repo_root
                .join_components(&["packages", "a", "node_modules", "dep", "index.js"]);
        let mut pending = ChangedFiles::default();
        for path in [&git, &ignored, &config, &config] {
            accumulate_changed_files(&mut pending, vec![path.as_std_path().to_path_buf()]);
        }
        let ChangedFiles::Some(ref trie) = pending else {
            panic!("UTF-8 paths must remain a scoped batch");
        };
        assert_eq!(trie.len(), 3, "repeated config paths coalesce");
        assert!(matches!(
            f.classify(trie, &["node_modules/"], None),
            FileChangeAction::ConfigChanged
        ));

        let mut ignored_only = ChangedFiles::default();
        accumulate_changed_files(
            &mut ignored_only,
            vec![
                git.as_std_path().to_path_buf(),
                ignored.as_std_path().to_path_buf(),
            ],
        );
        let ChangedFiles::Some(ref trie) = ignored_only else {
            panic!("UTF-8 paths must remain a scoped batch");
        };
        assert!(matches!(
            f.classify(trie, &["node_modules/"], None),
            FileChangeAction::NoRelevantChanges
        ));
    }

    #[tokio::test]
    async fn classify_turbo_jsonc_change_triggers_config_changed() {
        let f = ClassifyFixture::new().await;
        let turbo_jsonc_path = f.repo_root.join_component("turbo.jsonc");
        let mut trie = Trie::new();
        trie.insert(turbo_jsonc_path.to_string(), ());

        let action = f.classify(&trie, &[], None);
        assert!(matches!(action, FileChangeAction::ConfigChanged));
    }

    #[tokio::test]
    async fn classify_cargo_manifest_triggers_rediscovery() {
        let f = ClassifyFixture::new().await;
        let manifest = f
            .repo_root
            .join_components(&["crates", "foo", "Cargo.toml"]);
        let mut trie = Trie::new();
        trie.insert(manifest.to_string(), ());

        // Manifests define the crate set and its edges; the watcher's graph
        // is stale after any manifest change.
        let action = f.classify_with_spec(&trie, &[], None, cargo_watch_spec());
        assert!(matches!(action, FileChangeAction::ConfigChanged));

        // Without the Cargo toolchain registered, the same file is ordinary
        // content.
        let action = f.classify_with_spec(&trie, &[], None, WatchSpec::default());
        assert!(matches!(action, FileChangeAction::PackagesChanged(..)));
    }

    #[tokio::test]
    async fn classify_cargo_lock_triggers_rediscovery() {
        let f = ClassifyFixture::new().await;
        let lock = f.repo_root.join_component("Cargo.lock");
        let mut trie = Trie::new();
        trie.insert(lock.to_string(), ());

        let action = f.classify_with_spec(&trie, &[], None, cargo_watch_spec());
        assert!(matches!(action, FileChangeAction::ConfigChanged));
    }

    #[tokio::test]
    async fn classify_target_dir_writes_ignored() {
        let f = ClassifyFixture::new().await;
        let mut trie = Trie::new();
        // Build byproducts, including a manifest cargo itself writes under
        // target/ — neither may re-trigger the tasks that produced them.
        trie.insert(
            f.repo_root
                .join_components(&["target", "debug", "foo"])
                .to_string(),
            (),
        );
        trie.insert(
            f.repo_root
                .join_components(&["target", "package", "foo", "Cargo.toml"])
                .to_string(),
            (),
        );

        let action = f.classify_with_spec(&trie, &[], None, cargo_watch_spec());
        assert!(
            matches!(action, FileChangeAction::NoRelevantChanges),
            "target/ writes must be dropped, got {action:?}"
        );

        // Without the Cargo toolchain, a directory named target/ is
        // ordinary.
        let action = f.classify_with_spec(&trie, &[], None, WatchSpec::default());
        assert!(matches!(action, FileChangeAction::PackagesChanged(..)));
    }

    #[tokio::test]
    async fn classify_nested_target_directory_prefix_writes_ignored() {
        let f = ClassifyFixture::new().await;
        let mut trie = Trie::new();
        trie.insert(
            f.repo_root
                .join_components(&["build", "cargo", "debug", "app"])
                .to_string(),
            (),
        );
        let spec = WatchSpec {
            ignore_prefixes: vec!["build/cargo".to_string()],
            ..WatchSpec::default()
        };
        let action = f.classify_with_spec(&trie, &[], None, spec);
        assert!(matches!(action, FileChangeAction::NoRelevantChanges));
    }

    #[tokio::test]
    async fn classify_custom_turbo_json_triggers_config_changed() {
        let f = ClassifyFixture::new().await;
        let custom_path = f.repo_root.join_components(&["config", "turbo.json"]);
        let mut trie = Trie::new();
        trie.insert(custom_path.to_string(), ());

        let action = f.classify(&trie, &[], Some(&custom_path));
        assert!(matches!(action, FileChangeAction::ConfigChanged));
    }

    #[tokio::test]
    async fn classify_gitignore_only_change_maps_to_root_package() {
        // .gitignore changes are handled by the caller before classify_changed_files.
        // If the trie still contains the .gitignore path, classify treats it as a
        // normal root-package file change (since .gitignore lives in the repo root).
        let f = ClassifyFixture::new().await;
        let gitignore_path = f.repo_root.join_component(".gitignore");
        let mut trie = Trie::new();
        trie.insert(gitignore_path.to_string(), ());

        let action = f.classify(&trie, &[], None);
        assert!(
            matches!(
                action,
                FileChangeAction::PackagesChanged(PackageChanges::Some(_), _)
            ),
            "expected PackagesChanged(Some) for .gitignore in trie, got {action:?}"
        );
    }

    #[tokio::test]
    async fn classify_gitignore_plus_package_file_detects_package_change() {
        // When .gitignore and a package source file change in the same batch,
        // the caller reloads the gitignore first, then classify_changed_files
        // processes the remaining files including the package source.
        let f = ClassifyFixture::new().await;
        let gitignore_path = f.repo_root.join_component(".gitignore");
        let src_path = f
            .repo_root
            .join_components(&["packages", "a", "src", "index.ts"]);
        let mut trie = Trie::new();
        trie.insert(gitignore_path.to_string(), ());
        trie.insert(src_path.to_string(), ());

        let action = f.classify(&trie, &["node_modules/"], None);
        match action {
            FileChangeAction::PackagesChanged(PackageChanges::Some(pkgs), _) => {
                let pkg_names: HashSet<_> = pkgs.keys().map(|p| p.name.to_string()).collect();
                assert!(
                    pkg_names.contains("a"),
                    "expected package 'a' in {pkg_names:?}"
                );
            }
            other => panic!(
                "expected PackagesChanged(Some) for .gitignore + package change, got {other:?}"
            ),
        }
    }

    #[tokio::test]
    async fn classify_gitignore_plus_config_change_detects_config() {
        // When .gitignore and turbo.json both change in the same batch,
        // classify_changed_files should detect the config change.
        let f = ClassifyFixture::new().await;
        let gitignore_path = f.repo_root.join_component(".gitignore");
        let config_path = f.repo_root.join_component(CONFIG_FILE);
        let mut trie = Trie::new();
        trie.insert(gitignore_path.to_string(), ());
        trie.insert(config_path.to_string(), ());

        let action = f.classify(&trie, &[], None);
        assert!(
            matches!(action, FileChangeAction::ConfigChanged),
            "expected ConfigChanged for .gitignore + turbo.json, got {action:?}"
        );
    }

    #[tokio::test]
    async fn classify_gitignored_files_returns_no_relevant_changes() {
        let f = ClassifyFixture::new().await;
        let ignored_path = f
            .repo_root
            .join_components(&["node_modules", "foo", "index.js"]);
        let mut trie = Trie::new();
        trie.insert(ignored_path.to_string(), ());

        let action = f.classify(&trie, &["node_modules/"], None);
        assert!(matches!(action, FileChangeAction::NoRelevantChanges));
    }

    #[tokio::test]
    async fn classify_git_dir_files_returns_no_relevant_changes() {
        let f = ClassifyFixture::new().await;
        let git_path = f.repo_root.join_components(&[".git", "objects", "abc123"]);
        let mut trie = Trie::new();
        trie.insert(git_path.to_string(), ());

        let action = f.classify(&trie, &[], None);
        assert!(matches!(action, FileChangeAction::NoRelevantChanges));
    }

    #[tokio::test]
    async fn classify_empty_trie_returns_no_relevant_changes() {
        let f = ClassifyFixture::new().await;
        let trie = Trie::new();

        let action = f.classify(&trie, &[], None);
        assert!(matches!(action, FileChangeAction::NoRelevantChanges));
    }

    #[tokio::test]
    async fn classify_package_file_change_returns_packages_changed() {
        let f = ClassifyFixture::new().await;
        let src_path = f
            .repo_root
            .join_components(&["packages", "a", "src", "index.ts"]);
        let mut trie = Trie::new();
        trie.insert(src_path.to_string(), ());

        let action = f.classify(&trie, &["node_modules/"], None);
        match action {
            FileChangeAction::PackagesChanged(PackageChanges::Some(pkgs), _) => {
                let pkg_names: HashSet<_> = pkgs.keys().map(|p| p.name.to_string()).collect();
                assert!(
                    pkg_names.contains("a"),
                    "expected package 'a' in {:?}",
                    pkg_names
                );
            }
            other => panic!("expected PackagesChanged(Some), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn classify_mixed_git_and_real_changes_filters_git() {
        let f = ClassifyFixture::new().await;
        // Mix of .git paths and real package files
        let git_path = f.repo_root.join_components(&[".git", "HEAD"]);
        let src_path = f
            .repo_root
            .join_components(&["packages", "a", "src", "lib.ts"]);
        let mut trie = Trie::new();
        trie.insert(git_path.to_string(), ());
        trie.insert(src_path.to_string(), ());

        let action = f.classify(&trie, &[], None);
        assert!(matches!(
            action,
            FileChangeAction::PackagesChanged(PackageChanges::Some(_), _)
        ));
    }

    #[tokio::test]
    async fn classify_lockfile_change_returns_packages_changed() {
        // When the lockfile changes, the change mapper conservatively marks
        // affected packages. Verify classify propagates the result.
        let f = ClassifyFixture::new().await;

        let lockfile_path = f.repo_root.join_component("package-lock.json");
        let src_path = f
            .repo_root
            .join_components(&["packages", "a", "src", "index.ts"]);
        let mut trie = Trie::new();
        trie.insert(lockfile_path.to_string(), ());
        trie.insert(src_path.to_string(), ());

        let action = f.classify(&trie, &[], None);
        assert!(
            matches!(action, FileChangeAction::PackagesChanged(_, _)),
            "expected PackagesChanged for lockfile change, got {action:?}"
        );
    }

    // Integration tests for the full PackageChangesWatcher pipeline.
    // These feed synthetic notify::Events through a broadcast channel and
    // assert the correct PackageChangeEvents emerge.

    /// Create a notify::Event from AbsoluteSystemPathBufs. Using turbopath
    /// ensures paths are consistently resolved (e.g. /private/var on macOS).
    fn make_notify_event_from(paths: &[&AbsoluteSystemPathBuf]) -> notify::Event {
        notify::Event {
            kind: EventKind::Create(CreateKind::File),
            paths: paths
                .iter()
                .map(|p| p.as_std_path().to_path_buf())
                .collect(),
            attrs: Default::default(),
        }
    }

    /// Set up a git-initialized temp dir with an npm monorepo and return
    /// everything needed to create a PackageChangesWatcher.
    fn setup_git_repo() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_str().unwrap().to_string()).unwrap();
        let repo_root = repo_root.to_realpath().unwrap();

        // git init
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "test"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();

        // Write root package.json
        let root_pkg = repo_root.join_component("package.json");
        root_pkg
            .create_with_contents(
                r#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["packages/*"]}"#
                    .as_bytes(),
            )
            .unwrap();

        let lockfile = repo_root.join_component("package-lock.json");
        lockfile
            .create_with_contents(r#"{"lockfileVersion":3}"#.as_bytes())
            .unwrap();

        // turbo.json
        let turbo_json = repo_root.join_component("turbo.json");
        turbo_json
            .create_with_contents(r#"{"tasks":{"build":{}}}"#.as_bytes())
            .unwrap();

        // .gitignore
        let gitignore = repo_root.join_component(".gitignore");
        gitignore
            .create_with_contents("node_modules/\n.turbo/\n.cache/\n".as_bytes())
            .unwrap();

        // Package a
        let pkg_a_dir = repo_root.join_components(&["packages", "a"]);
        pkg_a_dir.create_dir_all().unwrap();
        pkg_a_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name":"a","scripts":{"build":"echo built"}}"#.as_bytes())
            .unwrap();
        pkg_a_dir
            .join_component("index.ts")
            .create_with_contents(b"export const a = 1;")
            .unwrap();

        // Package b
        let pkg_b_dir = repo_root.join_components(&["packages", "b"]);
        pkg_b_dir.create_dir_all().unwrap();
        pkg_b_dir
            .join_component("package.json")
            .create_with_contents(
                r#"{"name":"b","dependencies":{"a":"*"},"scripts":{"build":"echo built"}}"#
                    .as_bytes(),
            )
            .unwrap();
        pkg_b_dir
            .join_component("index.ts")
            .create_with_contents(b"export const b = 2;")
            .unwrap();

        // Initial commit
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "init", "--quiet"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();

        (tmp, repo_root)
    }

    use turborepo_repository::discovery::DiscoveryResponse;

    /// Holds onto channels that must stay alive for the test watcher to work.
    struct TestWatcherHandle {
        watcher: PackageChangesWatcher,
        file_events_tx: WatchEventSender,
        pkg_discovery_tx: watch::Sender<Option<Result<DiscoveryResponse, String>>>,
        _hash_discovery_tx: watch::Sender<Option<Result<DiscoveryResponse, String>>>,
        hash_events_tx: WatchEventSender,
    }

    /// Create a PackageChangesWatcher backed by a synthetic file event channel.
    fn create_test_watcher(repo_root: &AbsoluteSystemPathBuf) -> TestWatcherHandle {
        create_test_watcher_with_opts(repo_root, false, false)
    }

    fn create_test_watcher_with_opts(
        repo_root: &AbsoluteSystemPathBuf,
        single_package: bool,
        allow_no_package_manager: bool,
    ) -> TestWatcherHandle {
        create_test_watcher_with_graph_features(
            repo_root,
            single_package,
            allow_no_package_manager,
            RepositoryLoader::default(),
        )
    }

    fn create_test_watcher_with_graph_features(
        repo_root: &AbsoluteSystemPathBuf,
        single_package: bool,
        allow_no_package_manager: bool,
        graph_features: RepositoryLoader,
    ) -> TestWatcherHandle {
        create_test_watcher_with_discovery(
            repo_root,
            single_package,
            allow_no_package_manager,
            graph_features,
            None,
        )
    }

    fn create_test_watcher_with_discovery(
        repo_root: &AbsoluteSystemPathBuf,
        single_package: bool,
        allow_no_package_manager: bool,
        graph_features: RepositoryLoader,
        discovery: Option<Result<DiscoveryResponse, String>>,
    ) -> TestWatcherHandle {
        let (file_events_tx, file_events) = channel_for_root(repo_root.as_std_path());
        let (pkg_discovery_tx, pkg_discovery_rx) = watch::channel(discovery);
        let (hash_discovery_tx, hash_discovery_rx) = watch::channel(None);

        let scm = SCM::new(repo_root);

        // Keep hash events sender alive too
        let (hash_events_tx, hash_events) = channel_for_root(repo_root.as_std_path());

        let hash_watcher = Arc::new(HashWatcher::new(
            repo_root.clone(),
            hash_discovery_rx,
            hash_events,
            scm,
        ));

        let watcher = PackageChangesWatcher::new(
            repo_root.clone(),
            file_events,
            pkg_discovery_rx,
            hash_watcher,
            None,
            single_package,
            allow_no_package_manager,
            graph_features,
        );

        TestWatcherHandle {
            watcher,
            file_events_tx,
            pkg_discovery_tx,
            _hash_discovery_tx: hash_discovery_tx,
            hash_events_tx,
        }
    }

    /// Helper to receive a PackageChangeEvent with timeout.
    async fn recv_event(
        rx: &mut broadcast::Receiver<PackageChangeEvent>,
        timeout: Duration,
    ) -> Option<PackageChangeEvent> {
        tokio::time::timeout(timeout, rx.recv())
            .await
            .ok()
            .and_then(|r| r.ok())
    }

    #[tokio::test]
    async fn watcher_sends_initial_rediscover_on_startup() {
        let (_tmp, repo_root) = setup_git_repo();
        let handle = create_test_watcher(&repo_root);
        let mut rx = handle.watcher.package_change_events_rx.resubscribe();

        let event = recv_event(&mut rx, Duration::from_secs(2)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Rediscover)),
            "expected Rediscover, got {:?}",
            event
        );
    }

    /// Send the event a backend emits when it dropped events, as FSEvents does
    /// under a burst of writes.
    async fn send_rescan(hash_events_tx: &WatchEventSender, file_events_tx: &WatchEventSender) {
        let rescan = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        hash_events_tx.send(Ok(rescan.clone())).await.unwrap();
        file_events_tx.send(Ok(rescan)).await.unwrap();
    }

    #[tokio::test]
    async fn rescan_after_ignored_burst_does_not_rerun() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        let cache = repo_root.join_components(&["packages", "a", ".cache"]);
        cache.create_dir_all().unwrap();
        for i in 0..50 {
            cache
                .join_component(&format!("{i}.bin"))
                .create_with_contents(b"ignored")
                .unwrap();
        }
        send_rescan(&handle.hash_events_tx, &handle.file_events_tx).await;
        send_rescan(&handle.hash_events_tx, &handle.file_events_tx).await;

        let event = recv_event(rx, Duration::from_millis(500)).await;
        assert!(event.is_none(), "expected no rerun, got {event:?}");
    }

    #[tokio::test]
    async fn rescan_reports_tracked_change_for_its_package() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        repo_root
            .join_components(&["packages", "a", "index.ts"])
            .create_with_contents(b"export const a = 2;")
            .unwrap();
        send_rescan(&handle.hash_events_tx, &handle.file_events_tx).await;

        let event = recv_event(rx, Duration::from_secs(5)).await;
        match event {
            Some(PackageChangeEvent::Package {
                name,
                changed_files,
            }) => {
                assert_eq!(name.to_string(), "a");
                assert_eq!(
                    *changed_files,
                    HashSet::from([anchored("packages/a/index.ts")])
                );
            }
            other => panic!("expected package a to change, got {other:?}"),
        }
        let event = recv_event(rx, Duration::from_millis(500)).await;
        assert!(event.is_none(), "expected only package a, got {event:?}");
    }

    #[tokio::test]
    async fn rescan_during_startup_rediscovers_once() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;

        // Constant rescans stop hashes from finishing, so no baseline is recorded.
        let started = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    event = rx.recv() => break event.ok(),
                    _ = tokio::time::sleep(Duration::from_millis(1)) => {
                        let rescan = notify::Event::new(EventKind::Other)
                            .set_flag(notify::event::Flag::Rescan);
                        handle.hash_events_tx.send(Ok(rescan)).await.unwrap();
                    }
                }
            }
        })
        .await;
        assert!(matches!(started, Ok(Some(PackageChangeEvent::Rediscover))));

        send_rescan(&handle.hash_events_tx, &handle.file_events_tx).await;
        let event = recv_event(rx, Duration::from_secs(5)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Rediscover)),
            "expected Rediscover without a baseline, got {event:?}"
        );

        send_rescan(&handle.hash_events_tx, &handle.file_events_tx).await;
        let event = recv_event(rx, Duration::from_millis(500)).await;
        assert!(event.is_none(), "expected no second rerun, got {event:?}");
    }

    #[tokio::test]
    async fn rescan_after_turbo_json_change_rediscovers() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        repo_root
            .join_component(CONFIG_FILE)
            .create_with_contents(br#"{"tasks":{"build":{},"lint":{}}}"#)
            .unwrap();
        send_rescan(&handle.hash_events_tx, &handle.file_events_tx).await;

        let event = recv_event(rx, Duration::from_secs(5)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Rediscover)),
            "expected Rediscover, got {event:?}"
        );
    }

    fn discovery_for(repo_root: &AbsoluteSystemPathBuf, packages: &[&str]) -> DiscoveryResponse {
        use turborepo_repository::{discovery::WorkspaceData, package_manager::JsPackageManager};

        DiscoveryResponse {
            workspaces: packages
                .iter()
                .map(|name| {
                    let manifest = if *name == "//" {
                        repo_root.join_component("package.json")
                    } else {
                        repo_root.join_components(&["packages", name, "package.json"])
                    };
                    WorkspaceData::new(manifest, None).unwrap()
                })
                .collect(),
            package_manager: JsPackageManager::npm(),
        }
    }

    #[tokio::test]
    async fn workspace_discovery_adds_packages_and_tracks_later_manifest_edits() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        let manifest = repo_root.join_components(&["packages", "c", "package.json"]);
        manifest.ensure_dir().unwrap();
        manifest
            .create_with_contents(br#"{"name":"c","scripts":{"build":"echo built"}}"#)
            .unwrap();
        handle
            .pkg_discovery_tx
            .send(Some(Ok(discovery_for(&repo_root, &["a", "b", "c"]))))
            .unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        let source = repo_root.join_components(&["packages", "c", "index.ts"]);
        source.create_with_contents(b"export const c = 1;").unwrap();
        let event = make_notify_event_from(&[&source]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Package { name, .. }) if name.to_string() == "c"
        ));

        manifest
            .create_with_contents(
                br#"{"name":"c","dependencies":{"a":"*"},"scripts":{"build":"echo built"}}"#,
            )
            .unwrap();
        let event = make_notify_event_from(&[&manifest]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        handle
            .pkg_discovery_tx
            .send(Some(Ok(discovery_for(&repo_root, &["a", "b", "c"]))))
            .unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Package { name, .. }) if name.to_string() == "c"
        ));
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());
    }

    #[tokio::test]
    async fn workspace_discovery_removes_packages_without_file_events() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));
        std::fs::remove_dir_all(repo_root.join_components(&["packages", "b"]).as_std_path())
            .unwrap();
        handle
            .pkg_discovery_tx
            .send(Some(Ok(discovery_for(&repo_root, &["a"]))))
            .unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));
        let mut discovery = handle.watcher.repository_discovery_rx.clone();
        tokio::time::timeout(
            Duration::from_secs(5),
            discovery.wait_for(|snapshot| {
                snapshot.as_ref().is_some_and(|snapshot| {
                    !snapshot
                        .scopes
                        .iter()
                        .any(|scope| scope.name.to_string() == "b")
                })
            }),
        )
        .await
        .unwrap()
        .unwrap();
        handle
            .pkg_discovery_tx
            .send(Some(Ok(discovery_for(&repo_root, &["a"]))))
            .unwrap();
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());
    }

    #[tokio::test]
    async fn workspace_discovery_unchanged_and_unavailable_preserve_source_events() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));
        for value in [
            Some(Ok(discovery_for(&repo_root, &["b", "a", "//"]))),
            None,
            Some(Err("temporary discovery error".to_string())),
        ] {
            handle.pkg_discovery_tx.send(value).unwrap();
            assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());
        }
        drop(handle.pkg_discovery_tx);
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());

        let source = repo_root.join_components(&["packages", "a", "index.ts"]);
        source.create_with_contents(b"export const a = 2;").unwrap();
        let event = make_notify_event_from(&[&source]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Package { name, .. }) if name.to_string() == "a"
        ));
    }

    #[tokio::test]
    async fn workspace_discovery_processes_initial_value() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher_with_discovery(
            &repo_root,
            false,
            false,
            RepositoryLoader::default(),
            Some(Ok(discovery_for(&repo_root, &["a"]))),
        );
        let rx = &mut handle.watcher.package_change_events_rx;
        for _ in 0..2 {
            assert!(matches!(
                recv_event(rx, Duration::from_secs(5)).await,
                Some(PackageChangeEvent::Rediscover)
            ));
        }
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());

        let source = repo_root.join_components(&["packages", "a", "index.ts"]);
        source.create_with_contents(b"export const a = 2;").unwrap();
        let event = make_notify_event_from(&[&source]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Package { name, .. }) if name.to_string() == "a"
        ));
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());
    }

    #[tokio::test]
    async fn workspace_discovery_closed_stale_snapshot_is_not_reprocessed() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher_with_discovery(
            &repo_root,
            false,
            false,
            RepositoryLoader::default(),
            Some(Ok(discovery_for(&repo_root, &["a"]))),
        );
        let rx = &mut handle.watcher.package_change_events_rx;
        for _ in 0..2 {
            assert!(matches!(
                recv_event(rx, Duration::from_secs(5)).await,
                Some(PackageChangeEvent::Rediscover)
            ));
        }
        drop(handle.pkg_discovery_tx);
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());

        let source = repo_root.join_components(&["packages", "a", "index.ts"]);
        source.create_with_contents(b"export const a = 2;").unwrap();
        let event = make_notify_event_from(&[&source]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Package { name, .. }) if name.to_string() == "a"
        ));
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());
    }

    #[tokio::test]
    async fn workspace_discovery_retries_incomplete_manifest_on_file_event() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        let manifest = repo_root.join_components(&["packages", "c", "package.json"]);
        manifest.ensure_dir().unwrap();
        manifest.create_with_contents(br#"{"name":"c","#).unwrap();
        handle
            .pkg_discovery_tx
            .send(Some(Ok(discovery_for(&repo_root, &["a", "b", "c"]))))
            .unwrap();
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());

        let source = repo_root.join_components(&["packages", "a", "index.ts"]);
        source.create_with_contents(b"export const a = 2;").unwrap();
        let event = make_notify_event_from(&[&source]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Package { name, .. }) if name.to_string() == "a"
        ));
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());

        manifest
            .create_with_contents(br#"{"name":"c","scripts":{"build":"echo built"}}"#)
            .unwrap();
        let event = make_notify_event_from(&[&manifest]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));
        assert!(
            handle
                .watcher
                .repository_discovery_rx
                .borrow()
                .as_ref()
                .unwrap()
                .scopes
                .iter()
                .any(|scope| scope.name.to_string() == "c")
        );
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());

        manifest
            .create_with_contents(
                br#"{"name":"c","dependencies":{"a":"*"},"scripts":{"build":"echo built"}}"#,
            )
            .unwrap();
        let event = make_notify_event_from(&[&manifest]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Package { name, .. }) if name.to_string() == "c"
        ));
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());
    }

    #[tokio::test]
    async fn workspace_discovery_skips_explicit_single_package_mode() {
        let (_tmp, repo_root) = setup_git_repo();
        let mut handle = create_test_watcher_with_discovery(
            &repo_root,
            true,
            false,
            RepositoryLoader::default(),
            Some(Ok(discovery_for(&repo_root, &["a", "b"]))),
        );
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));
        handle
            .pkg_discovery_tx
            .send(Some(Ok(discovery_for(&repo_root, &["a"]))))
            .unwrap();
        assert!(recv_event(rx, Duration::from_millis(250)).await.is_none());
    }

    #[tokio::test]
    async fn subscriber_can_initialize_repo_state() {
        // Verify that our test repo setup is valid for building a PackageGraph
        let (_tmp, repo_root) = setup_git_repo();

        let root_pkg_json = PackageJson::load(&repo_root.join_component("package.json")).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(&repo_root, root_pkg_json)
            .build()
            .await
            .unwrap();

        let pkg_names: Vec<_> = pkg_graph
            .package_task_contexts()
            .map(|context| context.package().to_string())
            .collect();
        assert!(
            pkg_names.iter().any(|n| n == "a"),
            "package 'a' not found in graph. packages: {:?}",
            pkg_names
        );
    }

    #[tokio::test]
    async fn broadcast_resubscribe_through_optional_watch_works() {
        // Verify our test setup pattern: events sent through broadcast::Sender
        // are received by subscribers created via OptionalWatch
        let (file_tx, file_rx) = broadcast::channel::<Result<notify::Event, NotifyError>>(128);
        let (opt_tx, mut opt_watch) = OptionalWatch::new();
        opt_tx.send(Some(file_rx)).unwrap();

        // Simulate what Subscriber does: get the value and resubscribe
        let mut events = opt_watch.get().await.unwrap().resubscribe();

        // Send an event
        let path = PathBuf::from("/tmp/test/file.ts");
        file_tx
            .send(Ok(notify::Event {
                kind: EventKind::Create(CreateKind::File),
                paths: vec![path.clone()],
                attrs: Default::default(),
            }))
            .unwrap();

        // Should receive it
        let received = events.recv().await.unwrap().unwrap();
        assert_eq!(received.paths, vec![path]);
    }

    #[tokio::test]
    async fn classify_works_with_git_repo_fixture() {
        // Direct test: classify_changed_files works with our git repo fixture
        let (_tmp, repo_root) = setup_git_repo();
        let pkg_graph = build_test_graph(&repo_root).await;

        let mapper =
            GlobalDepsPackageChangeMapper::new(&pkg_graph, std::iter::empty::<&str>()).unwrap();
        let change_mapper = ChangeMapper::new(&pkg_graph, vec![], mapper);

        let gitignore = RepositoryIgnore::new(repo_root.as_std_path());

        let changed_file = repo_root.join_components(&["packages", "a", "index.ts"]);
        let mut trie = Trie::new();
        trie.insert(changed_file.to_string(), ());

        let action = classify_changed_files(
            &trie,
            &repo_root,
            &gitignore,
            None,
            &change_mapper,
            &WatchSpec::default(),
            &[],
        );

        match &action {
            FileChangeAction::PackagesChanged(PackageChanges::Some(pkgs), _) => {
                let names: Vec<_> = pkgs.keys().map(|p| p.name.to_string()).collect();
                assert!(names.contains(&"a".to_string()), "got {:?}", names);
            }
            _ => panic!("expected PackagesChanged(Some), got variant"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn channel_events_coalesce_on_a_virtual_poll_tick() {
        let (_tmp, repo_root) = setup_git_repo();
        let handle = create_test_watcher(&repo_root);
        let mut rx = handle.watcher.package_change_events_rx.resubscribe();
        assert!(matches!(
            recv_event(&mut rx, Duration::from_secs(2)).await,
            Some(PackageChangeEvent::Rediscover)
        ));
        assert!(handle.file_events_tx.receiver_count() > 0);

        let changed_file = repo_root.join_components(&["packages", "a", "index.ts"]);
        changed_file
            .create_with_contents(b"export const a = 2;")
            .unwrap();
        let mut batch = ChangedFiles::default();
        for _ in 0..3 {
            accumulate_changed_files(&mut batch, vec![changed_file.as_std_path().to_path_buf()]);
        }
        assert!(matches!(batch, ChangedFiles::Some(ref paths) if paths.len() == 1));
        handle
            .hash_events_tx
            .send(Ok(make_notify_event_from(&[&changed_file])))
            .await
            .unwrap();
        for _ in 0..3 {
            handle
                .file_events_tx
                .send(Ok(make_notify_event_from(&[&changed_file])))
                .await
                .unwrap();
        }
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(100)).await;
        let event = recv_event(&mut rx, Duration::from_secs(2)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Package { .. })),
            "{event:?}"
        );
        tokio::time::advance(Duration::from_millis(300)).await;
        assert!(
            matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
            "watcher remains open and repeated hashes do not emit another change"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watcher_emits_events_for_all_colocated_packages() {
        let (_tmp, repo_root) = setup_git_repo();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(
                br#"{"futureFlags":{"experimentalCargoWorkspaces":true},"tasks":{"build":{}}}"#,
            )
            .unwrap();
        repo_root.join_component("Cargo.toml").create_with_contents(
            b"[workspace]\nmembers = [\"packages/a\"]\nresolver = \"2\"\n\n[workspace.metadata]\nname = \"native\"\n",
        ).unwrap();
        repo_root
            .join_components(&["packages", "a", "Cargo.toml"])
            .create_with_contents(
                b"[package]\nname = \"native-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
        let source = repo_root.join_components(&["packages", "a", "src", "lib.rs"]);
        source.ensure_dir().unwrap();
        source
            .create_with_contents(b"pub const VALUE: u8 = 0;\n")
            .unwrap();
        repo_root
            .join_component("Cargo.lock")
            .create_with_contents(
                b"version = 4\n\n[[package]]\nname = \"native-a\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
        for args in [
            vec!["add", "."],
            vec!["commit", "-m", "add colocated crate", "--quiet"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(repo_root.as_std_path())
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let mut handle = create_test_watcher_with_graph_features(
            &repo_root,
            false,
            false,
            RepositoryLoader::new(&FutureFlags {
                experimental_cargo_workspaces: true,
                ..FutureFlags::default()
            }),
        );
        // Use the original receiver so a fast startup cannot discard Rediscover.
        let rx = &mut handle.watcher.package_change_events_rx;
        // Startup rediscovery is emitted after the initial graph and per-package
        // hash baselines are ready, so source edits below do not race initialization.
        assert!(matches!(
            recv_event(rx, Duration::from_secs(10)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        for value in [1, 2] {
            source
                .create_with_contents(format!("pub const VALUE: u8 = {value};\n"))
                .unwrap();
            let event = make_notify_event_from(&[&source]);
            handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
            handle.file_events_tx.send(Ok(event)).await.unwrap();
            let mut names = HashSet::new();
            for _ in 0..2 {
                let event = recv_event(rx, Duration::from_secs(5)).await;
                let Some(PackageChangeEvent::Package { name, .. }) = event else {
                    panic!("expected an individual package event, got {event:?}");
                };
                names.insert(name.to_string());
            }
            assert_eq!(
                names,
                HashSet::from(["a".to_string(), "native-a".to_string()])
            );
            assert!(
                recv_event(rx, Duration::from_millis(250)).await.is_none(),
                "unrelated packages must not receive events"
            );
        }

        // Both identities must also retain their own unchanged-content baseline.
        let event = make_notify_event_from(&[&source]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        assert!(recv_event(rx, Duration::from_secs(1)).await.is_none());
    }

    #[tokio::test]
    async fn directory_event_cannot_consume_a_later_task_input_change() {
        let (_tmp, repo_root) = setup_git_repo();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(
                br#"{"futureFlags":{"watchUsingTaskInputs":true},"tasks":{"build":{}}}"#,
            )
            .unwrap();
        let config = repo_root.join_component("config.txt");
        config.create_with_contents(b"v1").unwrap();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        // The hash watcher has already seen the write, but the package watcher
        // is still handling an earlier notification for the directory itself.
        config.create_with_contents(b"v2").unwrap();
        handle
            .hash_events_tx
            .send(Ok(make_notify_event_from(&[&config])))
            .await
            .unwrap();
        handle
            .file_events_tx
            .send(Ok(make_notify_event_from(&[&repo_root])))
            .await
            .unwrap();
        let event = recv_event(rx, Duration::from_secs(5)).await;
        assert!(
            matches!(
                &event,
                Some(PackageChangeEvent::Package { name: PackageName::Root, changed_files })
                    if changed_files.contains(&anchored("config.txt"))
            ),
            "task filtering must see the file that changed the hash: {event:?}"
        );
    }

    #[tokio::test]
    async fn rediscovery_baseline_does_not_resurface_in_later_batches() {
        let (_tmp, repo_root) = setup_git_repo();
        let turbo_json = repo_root.join_component("turbo.json");
        turbo_json
            .create_with_contents(
                br#"{"futureFlags":{"watchUsingTaskInputs":true},"tasks":{"build":{}}}"#,
            )
            .unwrap();
        let config = repo_root.join_component("config.txt");
        config.create_with_contents(b"v1").unwrap();
        let mut handle = create_test_watcher(&repo_root);
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        turbo_json
            .create_with_contents(
                br#"{"futureFlags":{"watchUsingTaskInputs":true},"tasks":{"build":{},"lint":{}}}"#,
            )
            .unwrap();
        let event = make_notify_event_from(&[&turbo_json]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        assert!(matches!(
            recv_event(rx, Duration::from_secs(5)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        config.create_with_contents(b"v2").unwrap();
        let event = make_notify_event_from(&[&config]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        let event = recv_event(rx, Duration::from_secs(5)).await;
        match event {
            Some(PackageChangeEvent::Package {
                name: PackageName::Root,
                changed_files,
            }) => {
                assert!(changed_files.contains(&anchored("config.txt")));
                assert!(
                    !changed_files.contains(&anchored(CONFIG_FILE)),
                    "rediscovery edit leaked into a later batch: {changed_files:?}"
                );
            }
            other => panic!("expected the root package to change, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recovered_hash_paths_respect_watch_spec_byproduct_prefixes() {
        let (_tmp, repo_root) = setup_git_repo();
        write_cargo_workspace(&repo_root);
        repo_root
            .join_component("turbo.json")
            .create_with_contents(
                br#"{"futureFlags":{"watchUsingTaskInputs":true,"experimentalCargoWorkspaces":true},"tasks":{"build":{}}}"#,
            )
            .unwrap();
        let target = repo_root.join_components(&["target", "debug", "app"]);
        target.ensure_dir().unwrap();
        target.create_with_contents(b"v1").unwrap();
        let readme = repo_root.join_component("README.md");
        readme.create_with_contents(b"v1").unwrap();
        let mut handle = create_test_watcher_with_graph_features(
            &repo_root,
            false,
            false,
            RepositoryLoader::new(&FutureFlags {
                experimental_cargo_workspaces: true,
                ..FutureFlags::default()
            }),
        );
        let rx = &mut handle.watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(10)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        // Direct target notifications are dropped by the Cargo WatchSpec; the
        // hash watcher still sees the build output change.
        target.create_with_contents(b"v2").unwrap();
        handle
            .hash_events_tx
            .send(Ok(make_notify_event_from(&[&target])))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        readme.create_with_contents(b"v2").unwrap();
        let event = make_notify_event_from(&[&readme]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        let event = recv_event(rx, Duration::from_secs(5)).await;
        match event {
            Some(PackageChangeEvent::Package {
                name: PackageName::Root,
                changed_files,
            }) => {
                assert!(changed_files.contains(&anchored("README.md")));
                assert!(
                    !changed_files.contains(&anchored("target/debug/app")),
                    "recovered byproduct path leaked into a later batch: {changed_files:?}"
                );
            }
            other => panic!("expected the root package to change, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rediscovery_is_not_blocked_by_ignored_byproduct_writes() {
        let (_tmp, repo_root) = setup_git_repo();
        write_cargo_workspace(&repo_root);
        let turbo_json = repo_root.join_component("turbo.json");
        turbo_json
            .create_with_contents(
                br#"{"futureFlags":{"experimentalCargoWorkspaces":true,"watchUsingTaskInputs":true},"tasks":{"build":{}}}"#,
            )
            .unwrap();
        let progress = repo_root.join_components(&["target", "progress.log"]);
        progress.ensure_dir().unwrap();
        progress.create_with_contents(b"v1").unwrap();

        let mut handle = create_test_watcher_with_graph_features(
            &repo_root,
            false,
            false,
            RepositoryLoader::new(&FutureFlags {
                experimental_cargo_workspaces: true,
                ..FutureFlags::default()
            })
            .with_probe_env(ProbeEnv::from_managed_overrides([(
                "CARGO_TARGET_DIR".to_string(),
                repo_root.join_component("target").to_string(),
            )])),
        );
        let TestWatcherHandle {
            watcher,
            hash_events_tx,
            file_events_tx,
            ..
        } = &mut handle;
        let rx = &mut watcher.package_change_events_rx;
        assert!(matches!(
            recv_event(rx, Duration::from_secs(10)).await,
            Some(PackageChangeEvent::Rediscover)
        ));

        // Keep the root package's hash debouncer busy with a byproduct write.
        for _ in 0..6 {
            hash_events_tx
                .send(Ok(make_notify_event_from(&[&progress])))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        turbo_json
            .create_with_contents(
                br#"{"futureFlags":{"experimentalCargoWorkspaces":true,"watchUsingTaskInputs":true},"tasks":{"build":{},"lint":{}}}"#,
            )
            .unwrap();
        file_events_tx
            .send(Ok(make_notify_event_from(&[&turbo_json])))
            .await
            .unwrap();

        let mut tries = 0;
        let event = loop {
            tokio::select! {
                event = rx.recv() => break event.ok(),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {
                    tries += 1;
                    if tries > 400
                        || hash_events_tx
                            .send(Ok(make_notify_event_from(&[&progress])))
                            .await
                            .is_err()
                    {
                        break None;
                    }
                }
            }
        };
        assert!(
            matches!(event, Some(PackageChangeEvent::Rediscover)),
            "rediscovery must not wait for ignored byproduct writes: {event:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watcher_suppresses_file_event_when_content_hash_is_unchanged() {
        let (_tmp, repo_root) = setup_git_repo();
        let handle = create_test_watcher(&repo_root);
        let mut rx = handle.watcher.package_change_events_rx.resubscribe();

        let initial = recv_event(&mut rx, Duration::from_secs(2)).await;
        assert!(matches!(initial, Some(PackageChangeEvent::Rediscover)));
        // The initial Rediscover is published after the hash baseline is ready.
        // The paused clock makes the negative assertion independent of wall time.

        let unchanged_file = repo_root.join_components(&["packages", "a", "index.ts"]);
        unchanged_file
            .create_with_contents(b"export const a = 1;")
            .unwrap();
        let event = make_notify_event_from(&[&unchanged_file]);
        handle.hash_events_tx.send(Ok(event.clone())).await.unwrap();
        handle.file_events_tx.send(Ok(event)).await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(150)).await;

        assert!(
            recv_event(&mut rx, Duration::from_secs(1)).await.is_none(),
            "unchanged content should be deduplicated"
        );
    }

    #[tokio::test]
    async fn watcher_emits_rediscover_for_turbo_json_change() {
        let (_tmp, repo_root) = setup_git_repo();
        let handle = create_test_watcher(&repo_root);
        let file_tx = &handle.file_events_tx;
        let mut rx = handle.watcher.package_change_events_rx.resubscribe();

        // Consume the initial Rediscover
        let _ = recv_event(&mut rx, Duration::from_secs(2)).await;

        // Send a turbo.json change
        let turbo_path = repo_root.join_component("turbo.json");
        file_tx
            .send(Ok(make_notify_event_from(&[&turbo_path])))
            .await
            .unwrap();

        let event = recv_event(&mut rx, Duration::from_secs(3)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Rediscover)),
            "expected Rediscover for turbo.json change, got {:?}",
            event
        );
    }

    #[tokio::test]
    async fn watcher_ignores_git_dir_changes() {
        let (_tmp, repo_root) = setup_git_repo();
        let handle = create_test_watcher(&repo_root);
        let file_tx = &handle.file_events_tx;
        let mut rx = handle.watcher.package_change_events_rx.resubscribe();

        // Consume the initial Rediscover
        let _ = recv_event(&mut rx, Duration::from_secs(2)).await;

        // Send a .git directory change (should be ignored)
        let git_path = repo_root.join_components(&[".git", "objects", "abc123"]);
        file_tx
            .send(Ok(make_notify_event_from(&[&git_path])))
            .await
            .unwrap();

        // The config sentinel may share a poll tick with the .git event;
        // config must still trigger exactly one rediscovery.
        let turbo_path = repo_root.join_component("turbo.json");
        file_tx
            .send(Ok(make_notify_event_from(&[&turbo_path])))
            .await
            .unwrap();

        let event = recv_event(&mut rx, Duration::from_secs(3)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Rediscover)),
            "expected Rediscover from turbo.json sentinel, got {:?}",
            event
        );
    }

    /// Set up a git-initialized temp dir with a single-package (non-monorepo)
    /// layout and return everything needed to create a PackageChangesWatcher.
    fn setup_single_package_git_repo() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_str().unwrap().to_string()).unwrap();
        let repo_root = repo_root.to_realpath().unwrap();

        // git init
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "test"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();

        // Root package.json — no "workspaces" field
        let root_pkg = repo_root.join_component("package.json");
        root_pkg
            .create_with_contents(
                r#"{"name":"my-app","packageManager":"npm@10.0.0","scripts":{"build":"echo built","lint":"echo linted"}}"#
                    .as_bytes(),
            )
            .unwrap();

        let lockfile = repo_root.join_component("package-lock.json");
        lockfile
            .create_with_contents(r#"{"lockfileVersion":3}"#.as_bytes())
            .unwrap();

        // turbo.json with root tasks (no "//" prefix needed in single-package)
        let turbo_json = repo_root.join_component("turbo.json");
        turbo_json
            .create_with_contents(r#"{"tasks":{"build":{},"lint":{}}}"#.as_bytes())
            .unwrap();

        // .gitignore
        let gitignore = repo_root.join_component(".gitignore");
        gitignore
            .create_with_contents("node_modules/\n.turbo/\n".as_bytes())
            .unwrap();

        // Source file
        let src_dir = repo_root.join_component("src");
        src_dir.create_dir_all().unwrap();
        src_dir
            .join_component("index.ts")
            .create_with_contents(b"console.log('hello');")
            .unwrap();

        // Initial commit
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "init", "--quiet"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();

        (tmp, repo_root)
    }

    #[tokio::test]
    async fn single_package_watcher_sends_initial_rediscover() {
        let (_tmp, repo_root) = setup_single_package_git_repo();
        let handle = create_test_watcher_with_opts(&repo_root, true, false);
        let mut rx = handle.watcher.package_change_events_rx.resubscribe();

        let event = recv_event(&mut rx, Duration::from_secs(2)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Rediscover)),
            "expected Rediscover from single-package watcher, got {:?}",
            event
        );
    }

    #[tokio::test]
    async fn single_package_subscriber_can_initialize_repo_state() {
        let (_tmp, repo_root) = setup_single_package_git_repo();

        let root_pkg_json = PackageJson::load(&repo_root.join_component("package.json")).unwrap();
        let pkg_graph = turborepo_javascript::graph_builder(&repo_root, root_pkg_json)
            .with_single_package_mode(true)
            .build()
            .await
            .unwrap();

        let pkg_names: Vec<_> = pkg_graph
            .package_task_contexts()
            .map(|context| context.package().to_string())
            .collect();
        assert!(
            pkg_names.iter().any(|n| n == "//"),
            "root package '//' not found in graph. packages: {:?}",
            pkg_names
        );
    }

    /// Set up a git-initialized pnpm monorepo whose package manager must be
    /// inferred from the lockfile, and return everything needed to create a
    /// PackageChangesWatcher.
    fn setup_pnpm_repo_without_package_manager() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_str().unwrap().to_string()).unwrap();
        let repo_root = repo_root.to_realpath().unwrap();

        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "test"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();

        // Root package.json — no `packageManager` field
        repo_root
            .join_component("package.json")
            .create_with_contents(r#"{"name":"root"}"#.as_bytes())
            .unwrap();
        repo_root
            .join_component("pnpm-workspace.yaml")
            .create_with_contents(r#"packages: ["packages/*"]"#.as_bytes())
            .unwrap();
        repo_root
            .join_component("pnpm-lock.yaml")
            .create_with_contents("lockfileVersion: '6.0'\n".as_bytes())
            .unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(r#"{"tasks":{"build":{}}}"#.as_bytes())
            .unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("node_modules/\n.turbo/\n".as_bytes())
            .unwrap();

        let pkg_a_dir = repo_root.join_components(&["packages", "a"]);
        pkg_a_dir.create_dir_all().unwrap();
        pkg_a_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name":"a","scripts":{"build":"echo built"}}"#.as_bytes())
            .unwrap();
        pkg_a_dir
            .join_component("index.ts")
            .create_with_contents(b"export const a = 1;")
            .unwrap();

        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "init", "--quiet"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();

        (tmp, repo_root)
    }

    #[tokio::test]
    async fn watcher_initializes_without_package_manager_when_allowed() {
        // The watcher only emits the initial Rediscover after the package graph
        // builds, so receiving it proves discovery succeeded without a root
        // `packageManager` field.
        let (_tmp, repo_root) = setup_pnpm_repo_without_package_manager();
        let handle = create_test_watcher_with_opts(&repo_root, false, true);
        let mut rx = handle.watcher.package_change_events_rx.resubscribe();

        let event = recv_event(&mut rx, Duration::from_secs(2)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Rediscover)),
            "expected Rediscover when allow_no_package_manager is set, got {:?}",
            event
        );
    }

    #[tokio::test]
    async fn watcher_ignores_gitignored_paths() {
        let (_tmp, repo_root) = setup_git_repo();
        let handle = create_test_watcher(&repo_root);
        let file_tx = &handle.file_events_tx;
        let mut rx = handle.watcher.package_change_events_rx.resubscribe();

        // Consume the initial Rediscover
        let _ = recv_event(&mut rx, Duration::from_secs(2)).await;

        // Send a node_modules change (gitignored, should be dropped)
        let ignored_path =
            repo_root.join_components(&["packages", "a", "node_modules", "foo", "index.js"]);
        file_tx
            .send(Ok(make_notify_event_from(&[&ignored_path])))
            .await
            .unwrap();

        // The config sentinel may share a poll tick with the ignored event;
        // the only observable event must still be Rediscover.
        let turbo_path = repo_root.join_component("turbo.json");
        file_tx
            .send(Ok(make_notify_event_from(&[&turbo_path])))
            .await
            .unwrap();

        let event = recv_event(&mut rx, Duration::from_secs(3)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Rediscover)),
            "expected Rediscover from turbo.json sentinel, got {:?}",
            event
        );
    }

    #[tokio::test]
    async fn ignored_burst_does_not_hide_following_source_change() {
        let (_tmp, repo_root) = setup_git_repo();
        let handle = create_test_watcher(&repo_root);
        let mut rx = handle.watcher.package_change_events_rx.resubscribe();

        let _ = recv_event(&mut rx, Duration::from_secs(2)).await;
        for index in 0..30_000 {
            let ignored_path =
                repo_root.join_components(&["packages", "a", ".cache", &index.to_string()]);
            handle
                .file_events_tx
                .send(Ok(make_notify_event_from(&[&ignored_path])))
                .await
                .unwrap();
        }
        let source_path = repo_root.join_components(&["packages", "a", "index.ts"]);
        source_path
            .create_with_contents(b"export const a = 2;")
            .unwrap();
        handle
            .hash_events_tx
            .send(Ok(make_notify_event_from(&[&source_path])))
            .await
            .unwrap();
        handle
            .file_events_tx
            .send(Ok(make_notify_event_from(&[&source_path])))
            .await
            .unwrap();

        let event = recv_event(&mut rx, Duration::from_secs(5)).await;
        assert!(
            matches!(event, Some(PackageChangeEvent::Package { .. })),
            "ignored burst should not cause rediscovery before source change, got {event:?}"
        );
    }
}
