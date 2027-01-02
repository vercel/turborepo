use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use globwalk::{PatternSet, WalkError};
use notify::Event;
use radix_trie::{Trie, TrieCommon};
use thiserror::Error;
use tokio::{
    select,
    sync::{broadcast, mpsc, oneshot, watch},
};
use tracing::{debug, trace};
#[cfg(test)]
use turbopath::PathRelation;
use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf};
#[cfg(test)]
use turborepo_filewatch::cookies::{CookieWatcher, CookieWriter, CookiedRequest};
use turborepo_filewatch::{WatchInterest, WatchScope, WatchSource};
use turborepo_repository::discovery::DiscoveryResponse;
use turborepo_scm::{Error as SCMError, GitHashes, SCM};

use crate::{
    RepositoryIgnore,
    debouncer::{Debouncer, PendingRefresh, RefreshCompletion, RefreshVersion},
    globwatcher::{GlobSet, event_may_be_directory},
    package_changes_watcher::path_is_under_prefix,
    package_watcher::DiscoveryData,
    scm_resource::SCMResource,
};

pub struct HashWatcher {
    _exit_tx: oneshot::Sender<()>,
    _handle: tokio::task::JoinHandle<()>,
    query_tx: mpsc::Sender<Query>,
    slowest_files: Arc<turborepo_scm::SlowestFiles>,
    ignore_prefixes: Arc<RwLock<Vec<String>>>,
    #[cfg(test)]
    cookie_writer: Option<CookieWriter>,
    #[cfg(test)]
    sync_tx: Option<mpsc::Sender<CookiedRequest<oneshot::Sender<()>>>>,
    #[cfg(test)]
    ready_rx: Option<watch::Receiver<bool>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum InputGlobs {
    Default,
    DefaultWithExtras(GlobSet),
    Specific(GlobSet),
}

impl InputGlobs {
    pub fn from_raw(raw: Vec<String>, include_default: bool) -> Result<Self, WalkError> {
        if raw.is_empty() {
            return Ok(Self::Default);
        }
        let (includes, excludes): (Vec<_>, Vec<_>) = {
            let mut includes = vec![];
            let mut excludes = vec![];
            for pattern in raw {
                if let Some(exclude) = pattern.strip_prefix('!') {
                    excludes.push(exclude.to_string());
                } else {
                    includes.push(pattern);
                }
            }
            (includes, excludes)
        };
        let glob_set = GlobSet::new(PatternSet::new(&includes, &excludes))?;
        if include_default {
            Ok(Self::DefaultWithExtras(glob_set))
        } else {
            Ok(Self::Specific(glob_set))
        }
    }

    fn is_package_local(&self) -> bool {
        match self {
            InputGlobs::Default => true,
            InputGlobs::DefaultWithExtras(glob_set) => glob_set.is_package_local(),
            InputGlobs::Specific(glob_set) => glob_set.is_package_local(),
        }
    }

    pub(crate) fn as_inputs(&self) -> Vec<String> {
        match self {
            InputGlobs::Default => Vec::new(),
            InputGlobs::DefaultWithExtras(glob_set) | InputGlobs::Specific(glob_set) => {
                glob_set.as_inputs()
            }
        }
    }

    pub fn include_default_files(&self) -> bool {
        match self {
            InputGlobs::Default | InputGlobs::DefaultWithExtras(..) => true,
            InputGlobs::Specific(..) => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HashSpec {
    pub package_path: AnchoredSystemPathBuf,
    pub inputs: InputGlobs,
}

impl HashSpec {
    fn is_package_local(&self) -> bool {
        self.inputs.is_package_local()
    }
}

#[derive(Error, Debug)]
pub enum Error {
    #[error("Package hashing encountered an error: {0}")]
    HashingError(String),
    #[error("File hashing is not available: {0}")]
    Unavailable(String),
    #[error("Package not found: {} {:?}", .0.package_path, .0.inputs)]
    UnknownPackage(HashSpec),
    #[error("Unsupported: glob traverses out of the package")]
    UnsupportedGlob,
}

impl From<watch::error::RecvError> for Error {
    fn from(e: watch::error::RecvError) -> Self {
        Self::Unavailable(e.to_string())
    }
}

impl From<oneshot::error::RecvError> for Error {
    fn from(e: oneshot::error::RecvError) -> Self {
        Self::Unavailable(e.to_string())
    }
}

impl<T> From<mpsc::error::SendError<T>> for Error {
    fn from(e: mpsc::error::SendError<T>) -> Self {
        Self::Unavailable(e.to_string())
    }
}

impl HashWatcher {
    pub fn new(
        repo_root: AbsoluteSystemPathBuf,
        package_discovery: watch::Receiver<Option<DiscoveryData>>,
        file_events: impl Into<WatchSource>,
        scm: SCM,
    ) -> Self {
        Self::new_inner(
            repo_root,
            package_discovery,
            file_events.into(),
            scm,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_cookies(
        repo_root: AbsoluteSystemPathBuf,
        package_discovery: watch::Receiver<Option<DiscoveryData>>,
        file_events: impl Into<WatchSource>,
        scm: SCM,
        cookie_writer: CookieWriter,
    ) -> Self {
        Self::new_inner(
            repo_root,
            package_discovery,
            file_events.into(),
            scm,
            Some(cookie_writer),
        )
    }

    fn new_inner(
        repo_root: AbsoluteSystemPathBuf,
        package_discovery: watch::Receiver<Option<DiscoveryData>>,
        file_events: WatchSource,
        scm: SCM,
        #[cfg(test)] cookie_writer: Option<CookieWriter>,
    ) -> Self {
        let (exit_tx, exit_rx) = oneshot::channel();
        let (query_tx, query_rx) = mpsc::channel(16);
        #[cfg(test)]
        let (sync_tx, sync_rx, cookie_root, ready_tx, ready_rx) = match cookie_writer.as_ref() {
            Some(writer) => {
                let (tx, rx) = mpsc::channel(16);
                let (r_tx, r_rx) = watch::channel(false);
                (
                    Some(tx),
                    Some(rx),
                    Some(writer.root().to_owned()),
                    Some(r_tx),
                    Some(r_rx),
                )
            }
            None => (None, None, None, None, None),
        };
        let slowest_files = Arc::new(turborepo_scm::SlowestFiles::new());
        let scm = scm.with_slowest_files_recorder(slowest_files.clone());
        let ignore_prefixes = Arc::new(RwLock::new(Vec::new()));
        let subscriber = Subscriber::new(
            repo_root,
            package_discovery,
            scm,
            query_rx,
            ignore_prefixes.clone(),
        );
        #[cfg(test)]
        let subscriber = match (sync_rx, cookie_root, ready_tx) {
            (Some(sync_rx), Some(cookie_root), Some(ready_tx)) => {
                subscriber.with_cookies(sync_rx, cookie_root, ready_tx)
            }
            _ => subscriber,
        };
        let handle = tokio::spawn(subscriber.watch(exit_rx, file_events));
        Self {
            _exit_tx: exit_tx,
            _handle: handle,
            query_tx,
            slowest_files,
            ignore_prefixes,
            #[cfg(test)]
            cookie_writer,
            #[cfg(test)]
            sync_tx,
            #[cfg(test)]
            ready_rx,
        }
    }

    #[cfg(test)]
    #[expect(clippy::result_large_err, reason = "retain hash-watcher error details")]
    pub(crate) async fn sync(&self, timeout: Duration) -> Result<(), Error> {
        let (Some(cookie_writer), Some(sync_tx), Some(ready_rx)) =
            (&self.cookie_writer, &self.sync_tx, &self.ready_rx)
        else {
            return Err(Error::Unavailable(
                "hash watcher was not configured with cookies".to_string(),
            ));
        };
        let mut ready_rx = ready_rx.clone();
        tokio::time::timeout(timeout, ready_rx.wait_for(|ready| *ready))
            .await
            .map_err(|_| Error::Unavailable("hash watcher startup timed out".to_string()))??;
        let (tx, rx) = oneshot::channel();
        let req = cookie_writer
            .cookie_request(tx)
            .await
            .map_err(|e| Error::Unavailable(e.to_string()))?;
        sync_tx
            .send(req)
            .await
            .map_err(|_| Error::Unavailable("hash watcher sync channel closed".to_string()))?;
        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| Error::Unavailable("hash watcher sync timed out".to_string()))??;
        Ok(())
    }

    /// Update repository-relative prefixes the hash watcher must ignore.
    ///
    /// Build byproducts such as Cargo's `target/` are excluded from change
    /// notifications by the active `WatchSpec`; the hash watcher follows the
    /// same policy so continuous writes cannot keep a package hash pending.
    pub fn set_ignore_prefixes(&self, prefixes: Vec<String>) {
        *self
            .ignore_prefixes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = prefixes;
    }

    /// Snapshot the slowest-to-hash files, slowest-first by hashing duration
    /// (in-flight files use their elapsed-so-far). Used to diagnose a startup
    /// that stalls on hashing a large file.
    pub fn slowest_files(&self) -> Vec<turborepo_scm::SlowestFile> {
        self.slowest_files.snapshot()
    }

    #[expect(clippy::result_large_err, reason = "retain hash-watcher error details")]
    pub async fn get_file_hashes(&self, hash_spec: HashSpec) -> Result<Arc<GitHashes>, Error> {
        let (tx, rx) = oneshot::channel();
        self.query_tx.send(Query::GetHash(hash_spec, tx)).await?;
        rx.await?
    }

    /// Replace the package paths supplied by the repository graph.
    ///
    /// Package discovery only reports JavaScript workspaces. The repository
    /// graph also knows about native execution scopes, so watch mode registers
    /// those paths here to make their content hashes available for
    /// deduplication.
    #[expect(clippy::result_large_err, reason = "retain hash-watcher error details")]
    pub async fn set_package_paths(
        &self,
        package_paths: HashSet<AnchoredSystemPathBuf>,
    ) -> Result<(), Error> {
        let (tx, rx) = oneshot::channel();
        self.query_tx
            .send(Query::SetPackagePaths(package_paths, tx))
            .await?;
        rx.await?;
        Ok(())
    }
}

#[cfg(test)]
type HashHook = Arc<
    dyn Fn(
            HashSpec,
            RefreshVersion,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<GitHashes, SCMError>> + Send>,
        > + Send
        + Sync,
>;

struct Subscriber {
    repo_root: AbsoluteSystemPathBuf,
    package_discovery: watch::Receiver<Option<DiscoveryData>>,
    query_rx: mpsc::Receiver<Query>,
    scm: SCMResource,
    next_version: AtomicUsize,
    flushes: Arc<AtomicUsize>,
    ignore_prefixes: Arc<RwLock<Vec<String>>>,
    #[cfg(test)]
    sync_rx: Option<mpsc::Receiver<CookiedRequest<oneshot::Sender<()>>>>,
    #[cfg(test)]
    cookie_root: Option<AbsoluteSystemPathBuf>,
    #[cfg(test)]
    ready_tx: Option<watch::Sender<bool>>,
    #[cfg(test)]
    hash_hook: Option<HashHook>,
}

#[derive(Debug)]
enum Query {
    GetHash(HashSpec, oneshot::Sender<Result<Arc<GitHashes>, Error>>),
    SetPackagePaths(HashSet<AnchoredSystemPathBuf>, oneshot::Sender<()>),
}

enum HashState {
    Hashes(Arc<GitHashes>),
    Pending {
        refresh: PendingRefresh,
        txs: Vec<oneshot::Sender<Result<Arc<GitHashes>, Error>>>,
    },
    Unavailable(String),
}
// Our Trie keys off of a String because of the orphan rule. Keys are required
// to be TrieKey, but this crate doesn't own TrieKey or AnchoredSystemPathBuf.
// We *could* implement TrieKey in AnchoredSystemPathBuf and avoid the String
// conversion, if we decide we want to add the radix_trie dependency to
// turbopath.
struct FileHashes(Trie<String, HashMap<InputGlobs, HashState>>);

struct PackageWatchScope {
    inputs: HashSet<InputGlobs>,
}

struct WatchScopeState {
    initialized: bool,
    packages: Trie<String, PackageWatchScope>,
}

impl Default for WatchScopeState {
    fn default() -> Self {
        Self {
            initialized: false,
            packages: Trie::new(),
        }
    }
}

struct DynamicWatchScope {
    repo_root: AbsoluteSystemPathBuf,
    state: Arc<RwLock<WatchScopeState>>,
    physical_interest: WatchInterest,
    #[cfg(test)]
    cookie_root: Option<AbsoluteSystemPathBuf>,
}

impl DynamicWatchScope {
    #[cfg(test)]
    fn new(
        repo_root: AbsoluteSystemPathBuf,
        repository_ignore: Arc<RepositoryIgnore>,
        ignore_prefixes: Arc<RwLock<Vec<String>>>,
    ) -> (Self, WatchScope) {
        Self::new_inner(
            repo_root,
            repository_ignore,
            ignore_prefixes,
            #[cfg(test)]
            None,
        )
    }

    fn new_inner(
        repo_root: AbsoluteSystemPathBuf,
        repository_ignore: Arc<RepositoryIgnore>,
        ignore_prefixes: Arc<RwLock<Vec<String>>>,
        #[cfg(test)] cookie_root: Option<AbsoluteSystemPathBuf>,
    ) -> (Self, WatchScope) {
        let state = Arc::new(RwLock::new(WatchScopeState::default()));
        #[cfg(test)]
        let predicate_cookie_root = cookie_root.clone();
        let dynamic = Self {
            repo_root: repo_root.clone(),
            state: state.clone(),
            physical_interest: WatchInterest::new(),
            #[cfg(test)]
            cookie_root,
        };
        #[cfg(test)]
        if let Some(root) = dynamic.cookie_root.as_ref() {
            dynamic
                .physical_interest
                .extend([root.as_std_path().to_path_buf()]);
        }
        let physical_interest = dynamic.physical_interest.clone();
        let scope = WatchScope::event_filter(move |event| {
            let kind = event.kind;
            event.paths.retain(|path| {
                let Ok(absolute_path) = AbsoluteSystemPathBuf::try_from(path.as_path()) else {
                    return true;
                };
                #[cfg(test)]
                if let Some(cookie_root) = predicate_cookie_root.as_ref()
                    && cookie_root.relation_to_path(&absolute_path) == PathRelation::Parent
                {
                    return true;
                }
                let Ok(path) = repo_root.anchor(&absolute_path) else {
                    return false;
                };
                if ignore_prefixes
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                    .any(|prefix| path_is_under_prefix(&path, prefix))
                {
                    return false;
                }
                let state = state
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !state.initialized {
                    return repository_ignore.is_relevant(absolute_path.as_std_path(), false);
                }
                if RepositoryIgnore::is_gitignore(absolute_path.as_std_path()) {
                    return true;
                }
                let Some(package_trie) = state.packages.get_ancestor(path.as_str()) else {
                    return false;
                };
                let Some(package) = package_trie.value() else {
                    return false;
                };
                let Some(package_path) = package_trie
                    .key()
                    .and_then(|path| AnchoredSystemPath::new(path).ok())
                else {
                    return false;
                };
                let Some(path_in_package) = path.strip_prefix(package_path) else {
                    return false;
                };
                let path_in_package = path_in_package.to_unix();
                let may_be_directory = event_may_be_directory(kind, absolute_path.as_std_path());
                let default_relevant =
                    repository_ignore.is_relevant(absolute_path.as_std_path(), false);

                package.inputs.iter().any(|inputs| match inputs {
                    InputGlobs::Default => default_relevant,
                    InputGlobs::DefaultWithExtras(globs) => {
                        globs.matches_or_affects_subtree(&path_in_package, may_be_directory)
                            || default_relevant
                    }
                    InputGlobs::Specific(globs) => {
                        globwalk::PACKAGE_CONFIG_INPUTS.contains(&path_in_package.as_str())
                            || globs.matches_or_affects_subtree(&path_in_package, may_be_directory)
                    }
                })
            });
        })
        .with_physical_interest(physical_interest);
        (dynamic, scope)
    }

    fn replace(&self, hashes: &FileHashes) {
        let mut packages = Trie::new();
        for package_path in hashes.0.keys() {
            let Some(states) = hashes.0.get(package_path) else {
                continue;
            };
            let package = PackageWatchScope {
                inputs: states.keys().cloned().collect(),
            };
            packages.insert(package_path.clone(), package);
        }
        *self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = WatchScopeState {
            initialized: true,
            packages,
        };

        let state = self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[cfg_attr(
            not(test),
            expect(unused_mut, reason = "test cookies append cookie_root")
        )]
        let mut paths: Vec<_> = state
            .packages
            .iter()
            .flat_map(|(package_path, package)| {
                let package_root = self.repo_root.as_std_path().join(package_path);
                package.inputs.iter().flat_map(move |inputs| match inputs {
                    InputGlobs::Default => Vec::new(),
                    InputGlobs::DefaultWithExtras(globs) | InputGlobs::Specific(globs) => globs
                        .literal_prefixes()
                        .map(|prefix| package_root.join(prefix))
                        .collect(),
                })
            })
            .collect();
        #[cfg(test)]
        if let Some(cookie_root) = self.cookie_root.as_ref() {
            paths.push(cookie_root.as_std_path().to_path_buf());
        }
        self.physical_interest.replace(paths);
    }

    fn insert(&self, spec: &HashSpec) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(package) = state.packages.get_mut(spec.package_path.as_str()) {
            package.inputs.insert(spec.inputs.clone());
        } else {
            state.packages.insert(
                spec.package_path.as_str().to_owned(),
                PackageWatchScope {
                    inputs: HashSet::from([spec.inputs.clone()]),
                },
            );
        }
    }

    fn prepare_spec(&self, spec: &HashSpec) {
        let package_root = self
            .repo_root
            .as_std_path()
            .join(spec.package_path.as_str());
        let paths = match &spec.inputs {
            InputGlobs::Default => Vec::new(),
            InputGlobs::DefaultWithExtras(globs) | InputGlobs::Specific(globs) => globs
                .literal_prefixes()
                .map(|prefix| package_root.join(prefix))
                .collect(),
        };
        self.physical_interest.extend(paths);
    }

    async fn flush(&self) {
        self.physical_interest.flush().await;
    }
}

impl FileHashes {
    fn new() -> Self {
        Self(Trie::new())
    }

    fn drop_matching<F>(&mut self, mut f: F, reason: &str)
    where
        F: FnMut(&AnchoredSystemPath) -> bool,
    {
        let mut previous = std::mem::take(&mut self.0);

        // radix_trie doesn't have an into_iter() implementation, so we have a slightly
        // inefficient method for removing matching values. Fortunately, we only
        // need to do this when the package layout changes. It's O(n) in the
        // number of packages, on top of the trie internals.
        let keys = previous.keys().map(|k| k.to_owned()).collect::<Vec<_>>();
        for key in keys {
            let Some(previous_value) = previous.remove(&key) else {
                continue;
            };
            let Ok(path_key) = AnchoredSystemPath::new(&key) else {
                self.0.insert(key, previous_value);
                continue;
            };
            if !f(path_key) {
                self.0.insert(key, previous_value);
            } else {
                for state in previous_value.into_values() {
                    if let HashState::Pending { txs, .. } = state {
                        for tx in txs {
                            let _ = tx.send(Err(Error::Unavailable(reason.to_string())));
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn get_changed_specs(&self, file_path: &AnchoredSystemPath) -> HashSet<HashSpec> {
        self.get_changed_specs_for_event(file_path, false)
    }

    fn get_changed_specs_for_event(
        &self,
        file_path: &AnchoredSystemPath,
        may_be_directory: bool,
    ) -> HashSet<HashSpec> {
        let mut changed = HashSet::new();
        if RepositoryIgnore::is_gitignore(file_path.as_path()) {
            let ignore_dir = file_path.parent();
            for (package_key, specs) in self.0.iter() {
                let Ok(package_path) = AnchoredSystemPath::new(package_key) else {
                    continue;
                };
                let applies = match ignore_dir {
                    None => true,
                    Some(dir) if dir.as_str().is_empty() => true,
                    Some(dir) => package_path.strip_prefix(dir).is_some(),
                };
                if !applies {
                    continue;
                }
                for input_globs in specs.keys() {
                    match input_globs {
                        InputGlobs::Default => {
                            changed.insert(HashSpec {
                                package_path: package_path.to_owned(),
                                inputs: InputGlobs::Default,
                            });
                        }
                        inputs @ InputGlobs::DefaultWithExtras(_) => {
                            changed.insert(HashSpec {
                                package_path: package_path.to_owned(),
                                inputs: inputs.clone(),
                            });
                        }
                        InputGlobs::Specific(_) => {}
                    }
                }
            }
        }

        if let Some(specs) = self
            .0
            .get_ancestor(file_path.as_str())
            .and_then(|subtrie| subtrie.key().map(|key| (key, subtrie)))
            .and_then(|(package_path, subtrie)| {
                let Ok(package_path) = AnchoredSystemPath::new(package_path) else {
                    return None;
                };
                if let Some(package_path_to_file) = file_path.strip_prefix(package_path) {
                    subtrie
                        .value()
                        .map(|specs| (package_path, package_path_to_file.to_unix(), specs))
                } else {
                    None
                }
            })
            .map(|(package_path, change_in_package, input_globs)| {
                input_globs
                    .keys()
                    .filter_map(|input_globs| match input_globs {
                        InputGlobs::Default => Some(HashSpec {
                            package_path: package_path.to_owned(),
                            inputs: InputGlobs::Default,
                        }),
                        inputs @ InputGlobs::DefaultWithExtras(_) => Some(HashSpec {
                            package_path: package_path.to_owned(),
                            inputs: inputs.clone(),
                        }),
                        inputs @ InputGlobs::Specific(glob_set)
                            if globwalk::PACKAGE_CONFIG_INPUTS
                                .contains(&change_in_package.as_str())
                                || glob_set.matches_or_affects_subtree(
                                    &change_in_package,
                                    may_be_directory,
                                ) =>
                        {
                            Some(HashSpec {
                                package_path: package_path.to_owned(),
                                inputs: inputs.clone(),
                            })
                        }
                        _ => None,
                    })
                    .collect::<HashSet<_>>()
            })
        {
            changed.extend(specs);
        }
        changed
    }

    fn drain(&mut self, reason: &str) {
        self.drop_matching(|_| true, reason);
    }

    fn contains_key(&self, key: &HashSpec) -> bool {
        self.0
            .get(key.package_path.as_str())
            .and_then(|states| states.get(&key.inputs))
            .is_some()
    }

    fn insert(&mut self, key: HashSpec, value: HashState) {
        if let Some(states) = self.0.get_mut(key.package_path.as_str()) {
            states.insert(key.inputs, value);
        } else {
            let mut states = HashMap::new();
            states.insert(key.inputs, value);
            self.0.insert(key.package_path.as_str().to_owned(), states);
        }
    }

    fn get_mut(&mut self, key: &HashSpec) -> Option<&mut HashState> {
        self.0
            .get_mut(key.package_path.as_str())
            .and_then(|states| states.get_mut(&key.inputs))
    }
}

struct HashUpdate {
    spec: HashSpec,
    version: RefreshVersion,
    result: Result<GitHashes, SCMError>,
}

impl Subscriber {
    fn new(
        repo_root: AbsoluteSystemPathBuf,
        package_discovery: watch::Receiver<Option<DiscoveryData>>,
        scm: SCM,
        query_rx: mpsc::Receiver<Query>,
        ignore_prefixes: Arc<RwLock<Vec<String>>>,
    ) -> Self {
        Self {
            repo_root,
            package_discovery,
            scm: SCMResource::new(scm),
            query_rx,
            next_version: AtomicUsize::new(0),
            flushes: Arc::new(AtomicUsize::new(0)),
            ignore_prefixes,
            #[cfg(test)]
            sync_rx: None,
            #[cfg(test)]
            cookie_root: None,
            #[cfg(test)]
            ready_tx: None,
            #[cfg(test)]
            hash_hook: None,
        }
    }

    #[cfg(test)]
    fn with_cookies(
        mut self,
        sync_rx: mpsc::Receiver<CookiedRequest<oneshot::Sender<()>>>,
        cookie_root: AbsoluteSystemPathBuf,
        ready_tx: watch::Sender<bool>,
    ) -> Self {
        self.sync_rx = Some(sync_rx);
        self.cookie_root = Some(cookie_root);
        self.ready_tx = Some(ready_tx);
        self
    }

    fn is_ignored_prefix(&self, path: &AnchoredSystemPath) -> bool {
        self.ignore_prefixes
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|prefix| path_is_under_prefix(path, prefix))
    }

    async fn watch(mut self, mut exit_rx: oneshot::Receiver<()>, file_events: WatchSource) {
        debug!("starting file hash watcher");
        let repository_ignore = file_events
            .repository_ignore::<RepositoryIgnore>()
            .unwrap_or_else(|| Arc::new(RepositoryIgnore::new(self.repo_root.as_std_path())));
        #[cfg(test)]
        let mut cookie_watcher = self
            .cookie_root
            .clone()
            .map(CookieWatcher::<oneshot::Sender<()>>::new);
        let (dynamic_scope, scope) = DynamicWatchScope::new_inner(
            self.repo_root.clone(),
            repository_ignore,
            self.ignore_prefixes.clone(),
            #[cfg(test)]
            self.cookie_root.clone(),
        );
        let mut file_events_recv = match file_events.subscribe(scope).await {
            Ok(subscription) => subscription,
            Err(e) => {
                debug!("file hash watcher exited: {:?}", e);
                return;
            }
        };
        let (hash_update_tx, mut hash_update_rx) = mpsc::channel::<HashUpdate>(16);
        let mut hashes = FileHashes::new();
        let mut graph_package_paths = HashSet::new();

        let mut package_data = self.package_discovery.borrow().to_owned();
        self.handle_package_data_update(
            &package_data,
            &graph_package_paths,
            &mut hashes,
            &hash_update_tx,
        );
        dynamic_scope.replace(&hashes);
        #[cfg(test)]
        if cookie_watcher.is_some() {
            dynamic_scope.flush().await;
            if let Some(ready_tx) = self.ready_tx.as_ref() {
                let _ = ready_tx.send(true);
            }
        }
        let mut package_discovery_open = true;
        #[cfg(test)]
        let mut sync_rx = self.sync_rx.take();
        loop {
            select! {
                biased;
                _ = &mut exit_rx => {
                    debug!("file hash watcher exited");
                    return;
                },
                package_discovery_result = self.package_discovery.changed(), if package_discovery_open => {
                    if package_discovery_result.is_ok() {
                        self.package_discovery.borrow().clone_into(&mut package_data);
                        self.handle_package_data_update(
                            &package_data,
                            &graph_package_paths,
                            &mut hashes,
                            &hash_update_tx,
                        );
                        dynamic_scope.replace(&hashes);
                    } else {
                        // `changed()` remains immediately ready after all senders are dropped.
                        // Disable this biased branch so it cannot starve the remaining inputs,
                        // while retaining the most recently observed package and hash state.
                        package_discovery_open = false;
                    }
                },
                file_event = file_events_recv.recv() => {
                    match file_event {
                        Ok(Ok(event)) => {
                            #[cfg(test)]
                            if let Some(watcher) = cookie_watcher.as_mut() {
                                let mut is_cookie = false;
                                for path in &event.paths {
                                    if let Ok(abs_path) = AbsoluteSystemPathBuf::try_from(path.as_path())
                                        && let Some(ready) = watcher.pop_ready_requests(event.kind, &abs_path)
                                    {
                                        is_cookie = true;
                                        if self.package_discovery.has_changed().unwrap_or(false) {
                                            self.package_discovery.borrow_and_update().clone_into(&mut package_data);
                                            self.handle_package_data_update(
                                                &package_data,
                                                &graph_package_paths,
                                                &mut hashes,
                                                &hash_update_tx,
                                            );
                                            dynamic_scope.replace(&hashes);
                                            dynamic_scope.flush().await;
                                        }
                                        for tx in ready {
                                            let _ = tx.send(());
                                        }
                                    }
                                }
                                if is_cookie {
                                    continue;
                                }
                            }
                            if event
                                .paths
                                .iter()
                                .any(|path| AbsoluteSystemPathBuf::try_from(path.as_path()).is_err())
                            {
                                self.flush_and_rehash(
                                    &mut hashes,
                                    &hash_update_tx,
                                    &package_data,
                                    &graph_package_paths,
                                    "non-UTF-8 file event",
                                );
                            } else {
                                self.handle_file_event(event, &mut hashes, &hash_update_tx);
                            }
                        },
                        Ok(Err(e)) => {
                            debug!("file watcher error: {:?}", e);
                            self.flush_and_rehash(&mut hashes, &hash_update_tx, &package_data, &graph_package_paths, &format!("file watcher error: {e}"));
                        },
                        Err(broadcast::error::RecvError::Closed) => {
                            debug!("file watcher closed");
                            hashes.drain("file watcher closed");
                            return;
                        },
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            debug!("file watcher lagged");
                            self.flush_and_rehash(&mut hashes, &hash_update_tx, &package_data, &graph_package_paths, "file watcher lagged");
                        },
                    }
                },
                hash_update = hash_update_rx.recv() => {
                    if let Some(hash_update) = hash_update {
                        self.handle_hash_update(hash_update, &mut hashes, &hash_update_tx);
                    } else {
                        unreachable!("hash update channel closed, but we have a live reference to it");
                    }
                },
                Some(query) = self.query_rx.recv() => {
                    self.handle_query(
                        query,
                        &package_data,
                        &mut graph_package_paths,
                        &mut hashes,
                        &hash_update_tx,
                        &dynamic_scope,
                    ).await;
                },
                Some(sync_req) = async {
                    #[cfg(test)]
                    {
                        match sync_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    }
                    #[cfg(not(test))]
                    {
                        std::future::pending::<Option<()>>().await
                    }
                } => {
                    #[cfg(test)]
                    if let Some(watcher) = cookie_watcher.as_mut()
                        && let Some(tx) = watcher.check_request(sync_req)
                    {
                        if self.package_discovery.has_changed().unwrap_or(false) {
                            self.package_discovery.borrow_and_update().clone_into(&mut package_data);
                            self.handle_package_data_update(
                                &package_data,
                                &graph_package_paths,
                                &mut hashes,
                                &hash_update_tx,
                            );
                            dynamic_scope.replace(&hashes);
                            dynamic_scope.flush().await;
                        }
                        let _ = tx.send(());
                    }
                    #[cfg(not(test))]
                    {
                        let () = sync_req;
                    }
                }
            }
        }
    }

    fn flush_and_rehash(
        &self,
        hashes: &mut FileHashes,
        hash_update_tx: &mpsc::Sender<HashUpdate>,
        package_data: &Option<Result<DiscoveryResponse, String>>,
        graph_package_paths: &HashSet<AnchoredSystemPathBuf>,
        reason: &str,
    ) {
        self.flushes.fetch_add(1, Ordering::SeqCst);
        hashes.drain(reason);
        self.handle_package_data_update(package_data, graph_package_paths, hashes, hash_update_tx);
    }

    async fn handle_query(
        &self,
        query: Query,
        package_data: &Option<Result<DiscoveryResponse, String>>,
        graph_package_paths: &mut HashSet<AnchoredSystemPathBuf>,
        hashes: &mut FileHashes,
        hash_update_tx: &mpsc::Sender<HashUpdate>,
        dynamic_scope: &DynamicWatchScope,
    ) {
        match query {
            Query::GetHash(spec, tx) => {
                if !spec.is_package_local() {
                    let _ = tx.send(Err(Error::UnsupportedGlob));
                    trace!("unsupported glob in query {:?}", spec);
                    return;
                }
                let known_package = hashes.contains_key(&spec)
                    || hashes.contains_key(&HashSpec {
                        package_path: spec.package_path.clone(),
                        inputs: InputGlobs::Default,
                    });
                if known_package && path_traverses_symlink(&self.repo_root, &spec.package_path) {
                    self.spawn_uncached_package_hash(spec, tx);
                    return;
                }
                if let Some(state) = hashes.get_mut(&spec) {
                    match state {
                        HashState::Hashes(hashes) => {
                            let _ = tx.send(Ok(Arc::clone(hashes)));
                        }
                        HashState::Pending { txs, .. } => {
                            txs.push(tx);
                        }
                        HashState::Unavailable(e) => {
                            let _ = tx.send(Err(Error::HashingError(e.clone())));
                        }
                    }
                } else if !matches!(spec.inputs, InputGlobs::Default)
                    && hashes.contains_key(&HashSpec {
                        package_path: spec.package_path.clone(),
                        inputs: InputGlobs::Default,
                    })
                {
                    dynamic_scope.prepare_spec(&spec);
                    dynamic_scope.flush().await;
                    dynamic_scope.insert(&spec);
                    let refresh = self.queue_package_hash(&spec, hash_update_tx, true);
                    hashes.insert(
                        spec,
                        HashState::Pending {
                            refresh,
                            txs: vec![tx],
                        },
                    );
                } else {
                    let _ = tx.send(Err(Error::UnknownPackage(spec)));
                }
            }
            Query::SetPackagePaths(package_paths, tx) => {
                *graph_package_paths = package_paths;
                self.handle_package_data_update(
                    package_data,
                    graph_package_paths,
                    hashes,
                    hash_update_tx,
                );
                dynamic_scope.replace(hashes);
                let _ = tx.send(());
            }
        }
    }

    fn handle_hash_update(
        &self,
        update: HashUpdate,
        hashes: &mut FileHashes,
        hash_update_tx: &mpsc::Sender<HashUpdate>,
    ) {
        let HashUpdate {
            spec,
            version,
            result,
        } = update;
        let Some(state) = hashes.get_mut(&spec) else {
            return;
        };
        let HashState::Pending {
            refresh,
            txs: pending_queries,
        } = state
        else {
            return;
        };
        match refresh.complete(version) {
            RefreshCompletion::IgnoreStale => {}
            RefreshCompletion::Rerun => {
                *refresh = self.queue_package_hash(&spec, hash_update_tx, false);
            }
            RefreshCompletion::Publish => match result {
                Ok(hashes) => {
                    let hashes = Arc::new(hashes);
                    for pending_query in pending_queries.drain(..) {
                        let _ = pending_query.send(Ok(Arc::clone(&hashes)));
                    }
                    *state = HashState::Hashes(hashes);
                }
                Err(e) => {
                    let error = e.to_string();
                    for pending_query in pending_queries.drain(..) {
                        let _ = pending_query.send(Err(Error::HashingError(error.clone())));
                    }
                    *state = HashState::Unavailable(error);
                }
            },
        }
    }

    fn spawn_uncached_package_hash(
        &self,
        spec: HashSpec,
        tx: oneshot::Sender<Result<Arc<GitHashes>, Error>>,
    ) {
        let repo_root = self.repo_root.clone();
        let scm = self.scm.clone();
        tokio::task::spawn(async move {
            let scm_permit = scm.acquire_scm().await;
            let scm_instance = scm_permit.clone();
            let result = tokio::task::spawn_blocking(move || {
                let inputs = spec.inputs.as_inputs();
                scm_instance.get_package_file_hashes(
                    &repo_root,
                    &spec.package_path,
                    &inputs,
                    spec.inputs.include_default_files(),
                    None,
                )
            })
            .await;
            let response = match result {
                Ok(Ok(hashes)) => Ok(Arc::new(hashes)),
                Ok(Err(e)) => Err(Error::HashingError(e.to_string())),
                Err(e) => Err(Error::HashingError(e.to_string())),
            };
            let _ = tx.send(response);
        });
    }

    fn queue_package_hash(
        &self,
        spec: &HashSpec,
        hash_update_tx: &mpsc::Sender<HashUpdate>,
        immediate: bool,
    ) -> PendingRefresh {
        let (versions, debouncer) =
            self.queue_package_hashes_batch(vec![spec.clone()], hash_update_tx, immediate);
        let Some(version) = versions.into_iter().next() else {
            unreachable!("one version per queued spec");
        };
        PendingRefresh::new(version, debouncer)
    }

    fn queue_package_hashes_batch(
        &self,
        specs: Vec<HashSpec>,
        hash_update_tx: &mpsc::Sender<HashUpdate>,
        immediate: bool,
    ) -> (Vec<RefreshVersion>, Arc<Debouncer>) {
        let versions: Vec<RefreshVersion> = specs
            .iter()
            .map(|_| RefreshVersion(self.next_version.fetch_add(1, Ordering::SeqCst)))
            .collect();
        let task_versions = versions.clone();
        let tx = hash_update_tx.clone();
        let repo_root = self.repo_root.clone();
        let scm = self.scm.clone();
        let debouncer = if immediate {
            Debouncer::new(Duration::from_millis(0))
        } else {
            Debouncer::default()
        };
        let debouncer = Arc::new(debouncer);
        let debouncer_copy = debouncer.clone();
        let flushes = self.flushes.clone();
        let queued_at = flushes.load(Ordering::SeqCst);
        let is_flushed = move || flushes.load(Ordering::SeqCst) != queued_at;
        #[cfg(test)]
        let hash_hook = self.hash_hook.clone();
        tokio::task::spawn(async move {
            debouncer_copy.debounce().await;
            #[cfg(test)]
            if let Some(hook) = hash_hook {
                if is_flushed() {
                    return;
                }
                for (spec, version) in specs.into_iter().zip(task_versions) {
                    if is_flushed() {
                        break;
                    }
                    let result = hook(spec.clone(), version).await;
                    if tx
                        .send(HashUpdate {
                            spec,
                            version,
                            result,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                return;
            }
            let scm_permit = scm.acquire_scm().await;
            if is_flushed() {
                return;
            }
            let scm_instance = scm_permit.clone();
            let blocking_handle = tokio::task::spawn_blocking(move || {
                let batch_packages: Vec<_> = specs.iter().map(|s| s.package_path.clone()).collect();
                let index = scm_instance.build_repo_index_for_packages(&repo_root, &batch_packages);
                let scm_instance = match index {
                    Some(index) => scm_instance.with_repo_index(Arc::new(index)),
                    None => scm_instance,
                };
                for (spec, version) in specs.into_iter().zip(task_versions) {
                    if is_flushed() {
                        break;
                    }
                    let inputs = spec.inputs.as_inputs();
                    let result = scm_instance.get_package_file_hashes(
                        &repo_root,
                        &spec.package_path,
                        &inputs,
                        spec.inputs.include_default_files(),
                        None,
                    );
                    trace!("hashing complete for {:?}", spec);
                    if tx
                        .blocking_send(HashUpdate {
                            spec,
                            version,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            blocking_handle.await.ok();
        });
        (versions, debouncer)
    }

    fn handle_file_event(
        &self,
        event: Event,
        hashes: &mut FileHashes,
        hash_update_tx: &mpsc::Sender<HashUpdate>,
    ) {
        let mut changed_specs: HashSet<HashSpec> = HashSet::new();
        for path in event.paths {
            let Ok(path) = AbsoluteSystemPathBuf::try_from(path) else {
                continue;
            };
            let Ok(repo_relative_change_path) = self.repo_root.anchor(&path) else {
                continue;
            };
            if self.is_ignored_prefix(&repo_relative_change_path) {
                continue;
            }
            trace!("file change at {:?}", repo_relative_change_path);
            let may_be_directory = event_may_be_directory(event.kind, path.as_std_path());
            let changed_specs_for_path =
                hashes.get_changed_specs_for_event(&repo_relative_change_path, may_be_directory);
            if !changed_specs_for_path.is_empty() {
                trace!("specs changed: {:?}", changed_specs_for_path);
                changed_specs.extend(changed_specs_for_path);
            } else {
                trace!("Ignoring change to {repo_relative_change_path}");
            }
        }

        let immediate = false;
        let mut new_specs_by_package: HashMap<_, Vec<HashSpec>> = HashMap::new();
        for spec in changed_specs {
            match hashes.get_mut(&spec) {
                None => {
                    new_specs_by_package
                        .entry(spec.package_path.clone())
                        .or_default()
                        .push(spec);
                }
                Some(entry) => {
                    if let HashState::Pending { refresh, .. } = entry {
                        refresh.invalidate();
                    } else {
                        let refresh = self.queue_package_hash(&spec, hash_update_tx, immediate);
                        *entry = HashState::Pending {
                            refresh,
                            txs: vec![],
                        };
                    }
                }
            }
        }

        for (_package_path, specs) in new_specs_by_package {
            let (versions, debouncer) =
                self.queue_package_hashes_batch(specs.clone(), hash_update_tx, immediate);
            for (spec, version) in specs.into_iter().zip(versions) {
                hashes.insert(
                    spec,
                    HashState::Pending {
                        refresh: PendingRefresh::new(version, debouncer.clone()),
                        txs: vec![],
                    },
                );
            }
        }
    }

    fn handle_package_data_update(
        &self,
        package_data: &Option<Result<DiscoveryResponse, String>>,
        graph_package_paths: &HashSet<AnchoredSystemPathBuf>,
        hashes: &mut FileHashes,
        hash_update_tx: &mpsc::Sender<HashUpdate>,
    ) {
        debug!("handling package data {:?}", package_data);
        let mut package_paths = graph_package_paths.clone();
        if let Some(Ok(data)) = package_data {
            package_paths.extend(
                data.workspaces
                    .iter()
                    .filter_map(|ws| self.repo_root.anchor(ws.workspace_root()).ok()),
            );
        } else if package_paths.is_empty() {
            hashes.drain("package discovery is unavailable");
            return;
        }

        hashes.drop_matching(
            |package_path| !package_paths.contains(package_path),
            "package was removed",
        );
        let immediate = false;
        let specs: Vec<_> = package_paths
            .into_iter()
            .map(|package_path| HashSpec {
                package_path,
                inputs: InputGlobs::Default,
            })
            .filter(|spec| !hashes.contains_key(spec))
            .collect();
        if !specs.is_empty() {
            let (versions, debouncer) =
                self.queue_package_hashes_batch(specs.clone(), hash_update_tx, immediate);
            for (spec, version) in specs.into_iter().zip(versions) {
                hashes.insert(
                    spec,
                    HashState::Pending {
                        refresh: PendingRefresh::new(version, debouncer.clone()),
                        txs: vec![],
                    },
                );
            }
        }
        tracing::debug!(
            ?package_data,
            ?graph_package_paths,
            "updated hash watcher package paths"
        );
    }
}

fn path_traverses_symlink(
    repo_root: &AbsoluteSystemPathBuf,
    package_path: &AnchoredSystemPath,
) -> bool {
    let mut current = repo_root.as_std_path().to_path_buf();
    for component in package_path.as_path().components() {
        current.push(component);
        if std::fs::symlink_metadata(&current).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::{
        assert_matches,
        collections::HashSet,
        process::Command,
        sync::{Arc, RwLock},
        time::{Duration, Instant},
    };

    use tempfile::{TempDir, tempdir};
    use turbopath::{
        AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf,
    };
    use turborepo_filewatch::{FileSystemWatcher, WatchSource, cookies::CookieWriter};
    use turborepo_scm::{GitHashes, OidHash, SCM};

    use super::{DynamicWatchScope, FileHashes, HashState, Query, Subscriber};
    use crate::{
        RepositoryIgnore,
        debouncer::{Debouncer, PendingRefresh, RefreshVersion},
        globwatcher::GlobSet,
        hash_watcher::{HashSpec, HashWatcher, InputGlobs},
        package_watcher::PackageWatcher,
    };

    fn make_glob_set(raw_includes: Vec<String>, raw_excludes: Vec<String>) -> GlobSet {
        GlobSet::new(globwalk::PatternSet::new(&raw_includes, &raw_excludes)).unwrap()
    }

    fn fs_watcher(root: &AbsoluteSystemPath) -> FileSystemWatcher {
        FileSystemWatcher::new_with_default_cookie_dir(
            root,
            Arc::new(RepositoryIgnore::new(root.as_std_path())),
        )
        .unwrap()
    }

    async fn start_hash_watcher(
        repo_root: &AbsoluteSystemPath,
    ) -> (FileSystemWatcher, PackageWatcher, HashWatcher) {
        let watcher = fs_watcher(repo_root);

        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(
            watcher.cookie_dir(),
            Duration::from_millis(100),
            recv.clone(),
        );

        let scm = SCM::new(repo_root);
        assert!(!scm.is_manual());
        let package_watcher =
            PackageWatcher::new(repo_root.to_owned(), recv, cookie_writer, false).unwrap();
        let mut package_discovery = package_watcher.watch_discovery();
        // Don't spend the hash assertion's timeout on initial package discovery.
        {
            let initial = tokio::time::timeout(
                Duration::from_secs(10),
                package_discovery.wait_for(Option::is_some),
            )
            .await
            .expect("initial package discovery timed out")
            .expect("package watcher closed before discovery");
            assert_matches!(&*initial, Some(Ok(_)));
        }
        let hash_watcher = HashWatcher::new(
            repo_root.to_owned(),
            package_discovery,
            watcher.watch(),
            scm,
        );
        (watcher, package_watcher, hash_watcher)
    }

    fn commit_all(repo_root: &AbsoluteSystemPath) {
        let status = Command::new("git")
            .args(["add", "."])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        assert!(status.success(), "git add failed");

        let status = Command::new("git")
            .args(["commit", "-m", "Commit", "--allow-empty"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        assert!(status.success(), "git commit failed");
    }

    fn setup_fixture() -> (TempDir, AbsoluteSystemPathBuf) {
        let tmp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let status = Command::new("git")
            .args(["init"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        assert!(status.success(), "git init failed");

        let status = Command::new("git")
            .args(["config", "user.name", "test"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        assert!(status.success(), "git config user.name failed");

        let status = Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        assert!(status.success(), "git config user.email failed");
        repo_root
            .join_component(".gitignore")
            .create_with_contents("dist/\n")
            .unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents(
                r#"{"workspaces": ["packages/*"], "packageManager": "npm@10.0.0"}"#,
            )
            .unwrap();
        repo_root
            .join_component("package-lock.json")
            .create_with_contents("{}")
            .unwrap();
        let packages = repo_root.join_component("packages");

        let foo_dir = packages.join_component("foo");
        foo_dir.join_component("out").create_dir_all().unwrap();
        foo_dir.join_component("dist").create_dir_all().unwrap();
        foo_dir
            .join_component(".gitignore")
            .create_with_contents("out/\n")
            .unwrap();
        foo_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name": "foo"}"#)
            .unwrap();
        foo_dir
            .join_component("foo-file")
            .create_with_contents("foo file contents")
            .unwrap();

        let bar_dir = packages.join_component("bar");
        bar_dir.join_component("dist").create_dir_all().unwrap();
        bar_dir
            .join_component("package.json")
            .create_with_contents(r#"{"name": "bar"}"#)
            .unwrap();
        bar_dir
            .join_component("bar-file")
            .create_with_contents("bar file contents")
            .unwrap();
        commit_all(&repo_root);

        (tmp, repo_root)
    }

    fn create_fixture_branch(repo_root: &AbsoluteSystemPath) {
        let bar_dir = repo_root.join_components(&["packages", "bar"]);
        bar_dir.join_component("bar-file").remove().unwrap();
        bar_dir
            .join_component("baz-file")
            .create_with_contents("baz file contents")
            .unwrap();

        let status = Command::new("git")
            .args(["branch", "test-branch"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        assert!(status.success(), "git branch failed");

        let status = Command::new("git")
            .args(["checkout", "test-branch"])
            .current_dir(repo_root.as_std_path())
            .status()
            .unwrap();
        assert!(status.success(), "git checkout failed");

        commit_all(repo_root);
    }

    #[test]
    fn dynamic_watch_scope_inserts_hash_specs_incrementally() {
        let (_tmp, repo_root) = setup_fixture();
        let foo_path = AnchoredSystemPathBuf::try_from("packages/foo").unwrap();
        let bar_path = AnchoredSystemPathBuf::try_from("packages/bar").unwrap();
        let mut hashes = FileHashes::new();
        for package_path in [foo_path.clone(), bar_path.clone()] {
            hashes.insert(
                HashSpec {
                    package_path,
                    inputs: InputGlobs::Default,
                },
                HashState::Unavailable("test".to_owned()),
            );
        }

        let (scope, _watch_scope) = DynamicWatchScope::new(
            repo_root.clone(),
            Arc::new(RepositoryIgnore::new(repo_root.as_std_path())),
            Arc::new(RwLock::new(Vec::new())),
        );
        scope.replace(&hashes);

        let inputs = InputGlobs::from_raw(vec!["out/**".to_owned()], false).unwrap();
        scope.insert(&HashSpec {
            package_path: foo_path.clone(),
            inputs: inputs.clone(),
        });

        let state = scope
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            state
                .packages
                .get(foo_path.as_str())
                .unwrap()
                .inputs
                .contains(&inputs)
        );
        assert_eq!(
            state.packages.get(bar_path.as_str()).unwrap().inputs.len(),
            1
        );
    }

    #[tokio::test]
    async fn repository_graph_package_paths_are_hashable_without_js_discovery() {
        let (_tmp, repo_root) = setup_fixture();
        let native_dir = repo_root.join_components(&["crates", "native"]);
        native_dir.create_dir_all().unwrap();
        native_dir
            .join_component("Cargo.toml")
            .create_with_contents("[package]\nname = \"native\"\nversion = \"0.1.0\"\n")
            .unwrap();
        let source = native_dir.join_components(&["src", "lib.rs"]);
        source.ensure_dir().unwrap();
        source
            .create_with_contents("pub fn value() -> u8 { 1 }\n")
            .unwrap();
        commit_all(&repo_root);

        let watcher = fs_watcher(&repo_root);
        let (_package_discovery_tx, package_discovery_rx) = tokio::sync::watch::channel(None);
        let hash_watcher = HashWatcher::new(
            repo_root.clone(),
            package_discovery_rx,
            watcher.watch(),
            SCM::new(&repo_root),
        );
        let native_path = repo_root.anchor(&native_dir).unwrap();
        hash_watcher
            .set_package_paths(HashSet::from([native_path.clone()]))
            .await
            .unwrap();

        let spec = HashSpec {
            package_path: native_path.clone(),
            inputs: InputGlobs::Default,
        };
        let hashes = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(hashes) = hash_watcher.get_file_hashes(spec.clone()).await {
                    break hashes;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("repository graph package path should become hashable");
        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("Cargo.toml").unwrap()));
        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("src/lib.rs").unwrap()));

        hash_watcher
            .set_package_paths(HashSet::new())
            .await
            .unwrap();
        assert_matches!(
            hash_watcher.get_file_hashes(spec).await,
            Err(crate::hash_watcher::Error::UnknownPackage(unknown_spec))
                if unknown_spec.package_path == native_path
        );
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_basic_file_changes() {
        let (_tmp, repo_root) = setup_fixture();

        let (_watcher, _package_watcher, hash_watcher) = start_hash_watcher(&repo_root).await;

        let foo_path = repo_root.join_components(&["packages", "foo"]);
        retry_get_hash(
            &hash_watcher,
            HashSpec {
                package_path: repo_root.anchor(&foo_path).unwrap(),
                inputs: InputGlobs::Default,
            },
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "9317666a2e7b729b740c706ab79724952c97bde4"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
                (".gitignore", "89f9ac04aac6c8ee66e158853e7d0439b3ec782d"),
            ]),
        )
        .await;

        let foo_file_path = repo_root.join_components(&["packages", "foo", "foo-file"]);
        foo_file_path
            .create_with_contents("new foo-file contents")
            .unwrap();
        retry_get_hash(
            &hash_watcher,
            HashSpec {
                package_path: repo_root.anchor(&foo_path).unwrap(),
                inputs: InputGlobs::Default,
            },
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "5f6796bbd23dcdc9d30d07a2d8a4817c34b7f1e7"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
                (".gitignore", "89f9ac04aac6c8ee66e158853e7d0439b3ec782d"),
            ]),
        )
        .await;

        repo_root
            .join_components(&["packages", "foo", "out", "some-file"])
            .create_with_contents("an ignored file")
            .unwrap();
        repo_root
            .join_components(&["packages", "foo", "dist", "some-other-file"])
            .create_with_contents("an ignored file")
            .unwrap();
        foo_file_path
            .create_with_contents("even more foo-file contents")
            .unwrap();
        retry_get_hash(
            &hash_watcher,
            HashSpec {
                package_path: repo_root.anchor(&foo_path).unwrap(),
                inputs: InputGlobs::Default,
            },
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "0cb73634538618658f092cd7a3a373c243513a6a"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
                (".gitignore", "89f9ac04aac6c8ee66e158853e7d0439b3ec782d"),
            ]),
        )
        .await;
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_large_file_recorded_as_slowest() {
        let (_tmp, repo_root) = setup_fixture();

        let big_path = repo_root.join_components(&["packages", "foo", "big.bin"]);
        big_path
            .create_with_contents(vec![0u8; 8 * 1024 * 1024])
            .unwrap();

        let (_watcher, _package_watcher, hash_watcher) = start_hash_watcher(&repo_root).await;

        let foo_path = repo_root.join_components(&["packages", "foo"]);
        let spec = HashSpec {
            package_path: repo_root.anchor(&foo_path).unwrap(),
            inputs: InputGlobs::Default,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if hash_watcher.get_file_hashes(spec.clone()).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let slowest = hash_watcher.slowest_files();
        assert!(
            slowest.iter().any(|f| f.path.as_str().ends_with("big.bin")),
            "expected big.bin in slowest files, got: {:?}",
            slowest.iter().map(|f| f.path.as_str()).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_switch_branch() {
        let (_tmp, repo_root) = setup_fixture();

        let (_watcher, _package_watcher, hash_watcher) = start_hash_watcher(&repo_root).await;

        let bar_path = repo_root.join_components(&["packages", "bar"]);
        let bar_spec = HashSpec {
            package_path: repo_root.anchor(&bar_path).unwrap(),
            inputs: InputGlobs::Default,
        };

        retry_get_hash(
            &hash_watcher,
            bar_spec.clone(),
            Duration::from_secs(2),
            make_expected(vec![
                ("bar-file", "b9bdb1e4875f7397b3f68c104bc249de0ecd3f8e"),
                ("package.json", "b39117e03f0dbe217b957f58a2ad78b993055088"),
            ]),
        )
        .await;

        create_fixture_branch(&repo_root);

        retry_get_hash(
            &hash_watcher,
            bar_spec,
            Duration::from_secs(2),
            make_expected(vec![
                ("baz-file", "a5395ccf1b8966f3ea805aff0851eac13acb3540"),
                ("package.json", "b39117e03f0dbe217b957f58a2ad78b993055088"),
            ]),
        )
        .await;
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_non_existent_package() {
        let (_tmp, repo_root) = setup_fixture();

        let (_watcher, _package_watcher, hash_watcher) = start_hash_watcher(&repo_root).await;

        let foo_path = repo_root.join_components(&["packages", "foo"]);
        retry_get_hash(
            &hash_watcher,
            HashSpec {
                package_path: repo_root.anchor(&foo_path).unwrap(),
                inputs: InputGlobs::Default,
            },
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "9317666a2e7b729b740c706ab79724952c97bde4"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
                (".gitignore", "89f9ac04aac6c8ee66e158853e7d0439b3ec782d"),
            ]),
        )
        .await;

        let non_existent_path = repo_root.join_components(&["packages", "non-existent"]);
        let relative_non_existent_path = repo_root.anchor(&non_existent_path).unwrap();
        let result = hash_watcher
            .get_file_hashes(HashSpec {
                package_path: relative_non_existent_path.clone(),
                inputs: InputGlobs::Default,
            })
            .await;
        assert_matches!(result, Err(crate::hash_watcher::Error::UnknownPackage(unknown_spec)) if unknown_spec.package_path == relative_non_existent_path);
    }

    async fn retry_get_hash(
        hash_watcher: &HashWatcher,
        spec: HashSpec,
        timeout: Duration,
        expected: GitHashes,
    ) {
        let deadline = Instant::now() + timeout;
        let mut error = None;
        let mut last_value = None;
        while Instant::now() < deadline {
            match hash_watcher.get_file_hashes(spec.clone()).await {
                Ok(hashes) => {
                    if *hashes == expected {
                        return;
                    } else {
                        last_value = Some(hashes);
                    }
                }
                Err(e) => {
                    error = Some(e);
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("failed to get expected hashes. Error {error:?}, last hashes: {last_value:?}");
    }

    fn make_expected(expected: Vec<(&str, &str)>) -> GitHashes {
        let mut map = GitHashes::new();
        for (path, hash) in expected {
            map.insert(
                RelativeUnixPathBuf::new(path).unwrap(),
                OidHash::from_hex_str(hash),
            );
        }
        map
    }

    #[test]
    fn test_file_hashes_ancestor() {
        let mut hashes = FileHashes::new();

        let root = AnchoredSystemPathBuf::try_from("").unwrap();
        let foo_path = root.join_components(&["apps", "foo"]);
        let foo_spec = HashSpec {
            package_path: foo_path.clone(),
            inputs: InputGlobs::Default,
        };
        hashes.insert(foo_spec, HashState::Hashes(Arc::new(GitHashes::new())));
        let foo_bar_path = root.join_components(&["apps", "foobar"]);
        let foo_bar_spec = HashSpec {
            package_path: foo_bar_path.clone(),
            inputs: InputGlobs::Default,
        };
        hashes.insert(foo_bar_spec, HashState::Hashes(Arc::new(GitHashes::new())));

        let foo_candidate = foo_path.join_component("README.txt");
        let result = hashes.get_changed_specs(&foo_candidate);
        assert_eq!(result.len(), 1);
        assert_eq!(result.into_iter().next().unwrap().package_path, foo_path);

        let foo_bar_candidate = foo_bar_path.join_component("README.txt");
        let result = hashes.get_changed_specs(&foo_bar_candidate);
        assert_eq!(
            result.into_iter().next().unwrap().package_path,
            foo_bar_path
        );

        let sibling = root.join_components(&["apps", "sibling"]);
        let result = hashes.get_changed_specs(&sibling);
        assert!(result.is_empty());

        let decoy = root.join_components(&["apps", "foodecoy"]);
        let result = hashes.get_changed_specs(&decoy);
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn closed_package_discovery_does_not_starve_queries_or_shutdown() {
        let tmp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let (package_discovery_tx, package_discovery_rx) = tokio::sync::watch::channel(None);
        let (query_tx, query_rx) = tokio::sync::mpsc::channel(1);
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        let (file_event_tx, file_events) = WatchSource::channel();
        let subscriber = Subscriber::new(
            repo_root,
            package_discovery_rx,
            SCM::Manual(turborepo_scm::FileHashMode::ContentOnly),
            query_rx,
            Arc::new(RwLock::new(Vec::new())),
        );
        let handle = tokio::spawn(subscriber.watch(exit_rx, file_events));

        tokio::time::timeout(Duration::from_secs(1), async {
            while file_event_tx.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("subscriber should start");

        drop(package_discovery_tx);
        let unknown_spec = HashSpec {
            package_path: AnchoredSystemPathBuf::try_from("packages/unknown").unwrap(),
            inputs: InputGlobs::Default,
        };
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        query_tx
            .send(Query::GetHash(unknown_spec, response_tx))
            .await
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(1), response_rx)
            .await
            .expect("closed package discovery must not starve queries")
            .unwrap();
        assert_matches!(response, Err(super::Error::UnknownPackage(_)));

        drop(file_event_tx);
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("subscriber should stop when file watching closes")
            .unwrap();
        drop(exit_tx);
    }

    #[tokio::test]
    async fn file_event_during_hashing_defers_follow_up_hash() {
        let tmp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let (package_discovery_tx, package_discovery_rx) = tokio::sync::watch::channel(None);
        let (query_tx, query_rx) = tokio::sync::mpsc::channel(1);
        let (hash_update_tx, mut hash_update_rx) = tokio::sync::mpsc::channel(1);
        let subscriber = Subscriber::new(
            repo_root.clone(),
            package_discovery_rx,
            SCM::Manual(turborepo_scm::FileHashMode::ContentOnly),
            query_rx,
            Arc::new(RwLock::new(Vec::new())),
        );

        let package_dir = repo_root.join_components(&["packages", "foo"]);
        let package_path = repo_root.anchor(&package_dir).unwrap();
        let spec = HashSpec {
            package_path: package_path.clone(),
            inputs: InputGlobs::Default,
        };
        let debouncer = Arc::new(Debouncer::new(Duration::from_millis(0)));
        debouncer.debounce().await;

        let mut hashes = FileHashes::new();
        hashes.insert(
            spec.clone(),
            HashState::Pending {
                refresh: PendingRefresh::new(RefreshVersion(0), debouncer),
                txs: vec![],
            },
        );

        let changed_file = package_dir.join_component("large.bin");
        subscriber.handle_file_event(
            notify::Event {
                kind: notify::EventKind::Modify(notify::event::ModifyKind::Data(
                    notify::event::DataChange::Content,
                )),
                paths: vec![changed_file.into()],
                attrs: Default::default(),
            },
            &mut hashes,
            &hash_update_tx,
        );

        match hashes.get_mut(&spec).expect("spec should still be tracked") {
            HashState::Pending { refresh, .. } => assert!(refresh.is_rerun_scheduled()),
            _ => panic!("expected pending hash"),
        }
        assert!(hash_update_rx.try_recv().is_err());

        drop(query_tx);
        drop(package_discovery_tx);
    }

    #[tokio::test]
    async fn repeated_flushes_only_run_the_latest_hashes() {
        let (_tmp, repo_root) = setup_fixture();
        let (_package_discovery_tx, package_discovery_rx) = tokio::sync::watch::channel(None);
        let (_query_tx, query_rx) = tokio::sync::mpsc::channel(1);
        let (hash_update_tx, mut hash_update_rx) = tokio::sync::mpsc::channel(64);
        let subscriber = Subscriber::new(
            repo_root.clone(),
            package_discovery_rx,
            SCM::new(&repo_root),
            query_rx,
            Arc::new(RwLock::new(Vec::new())),
        );
        let package_paths = ["packages/foo", "packages/bar"]
            .map(|path| AnchoredSystemPathBuf::try_from(path).unwrap())
            .into_iter()
            .collect::<HashSet<_>>();

        let mut hashes = FileHashes::new();
        for _ in 0..20 {
            subscriber.flush_and_rehash(
                &mut hashes,
                &hash_update_tx,
                &None,
                &package_paths,
                "test rescan",
            );
        }

        drop(hash_update_tx);
        let mut updated = Vec::new();
        while let Some(update) = hash_update_rx.recv().await {
            assert!(update.result.is_ok());
            match hashes.get_mut(&update.spec) {
                Some(HashState::Pending { refresh, .. }) => {
                    assert_eq!(refresh.version(), update.version)
                }
                _ => panic!("expected pending hash"),
            }
            updated.push(update.spec.package_path);
        }
        assert_eq!(updated.len(), package_paths.len());
        assert_eq!(updated.into_iter().collect::<HashSet<_>>(), package_paths);
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_basic_file_changes_with_inputs() {
        let (_tmp, repo_root) = setup_fixture();

        let (_watcher, _package_watcher, hash_watcher) = start_hash_watcher(&repo_root).await;

        let foo_path = repo_root.join_components(&["packages", "foo"]);
        let foo_inputs = make_glob_set(vec!["*-file".to_string()], vec![]);
        let foo_spec = HashSpec {
            package_path: repo_root.anchor(&foo_path).unwrap(),
            inputs: InputGlobs::Specific(foo_inputs),
        };
        retry_get_hash(
            &hash_watcher,
            foo_spec.clone(),
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "9317666a2e7b729b740c706ab79724952c97bde4"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
            ]),
        )
        .await;

        let foo_file_path = repo_root.join_components(&["packages", "foo", "foo-file"]);
        foo_file_path
            .create_with_contents("new foo-file contents")
            .unwrap();
        retry_get_hash(
            &hash_watcher,
            foo_spec.clone(),
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "5f6796bbd23dcdc9d30d07a2d8a4817c34b7f1e7"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
            ]),
        )
        .await;
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_switch_branch_with_inputs() {
        let (_tmp, repo_root) = setup_fixture();

        let (_watcher, _package_watcher, hash_watcher) = start_hash_watcher(&repo_root).await;

        let bar_path = repo_root.join_components(&["packages", "bar"]);

        let bar_inputs = make_glob_set(vec!["*z-file".to_string()], vec![]);
        let bar_spec = HashSpec {
            package_path: repo_root.anchor(&bar_path).unwrap(),
            inputs: InputGlobs::Specific(bar_inputs),
        };

        retry_get_hash(
            &hash_watcher,
            bar_spec.clone(),
            Duration::from_secs(2),
            make_expected(vec![(
                "package.json",
                "b39117e03f0dbe217b957f58a2ad78b993055088",
            )]),
        )
        .await;

        create_fixture_branch(&repo_root);

        retry_get_hash(
            &hash_watcher,
            bar_spec,
            Duration::from_secs(2),
            make_expected(vec![
                ("baz-file", "a5395ccf1b8966f3ea805aff0851eac13acb3540"),
                ("package.json", "b39117e03f0dbe217b957f58a2ad78b993055088"),
            ]),
        )
        .await;
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_inputs_with_turbo_defaults() {
        let (_tmp, repo_root) = setup_fixture();
        let foo_path = repo_root.join_components(&["packages", "foo"]);
        let ignored_file_path = foo_path.join_components(&["out", "ignored-file"]);
        ignored_file_path.ensure_dir().unwrap();
        ignored_file_path
            .create_with_contents("included in inputs")
            .unwrap();

        let (_watcher, _package_watcher, hash_watcher) = start_hash_watcher(&repo_root).await;

        let extra_foo_inputs = make_glob_set(vec!["out/*-file".to_string()], vec![]);
        let foo_spec = HashSpec {
            package_path: repo_root.anchor(&foo_path).unwrap(),
            inputs: InputGlobs::DefaultWithExtras(extra_foo_inputs),
        };

        retry_get_hash(
            &hash_watcher,
            foo_spec.clone(),
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "9317666a2e7b729b740c706ab79724952c97bde4"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
                (".gitignore", "89f9ac04aac6c8ee66e158853e7d0439b3ec782d"),
                (
                    "out/ignored-file",
                    "e77845e6da275119a0a5a38dbb824773a45f66b3",
                ),
            ]),
        )
        .await;

        ignored_file_path
            .create_with_contents("included in inputs again")
            .unwrap();

        retry_get_hash(
            &hash_watcher,
            foo_spec.clone(),
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "9317666a2e7b729b740c706ab79724952c97bde4"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
                (".gitignore", "89f9ac04aac6c8ee66e158853e7d0439b3ec782d"),
                (
                    "out/ignored-file",
                    "9fdccf172d999222f3b2103d99a8658de7b21fc6",
                ),
            ]),
        )
        .await;

        let foo_file_path = repo_root.join_components(&["packages", "foo", "foo-file"]);
        foo_file_path
            .create_with_contents("new foo-file contents")
            .unwrap();
        retry_get_hash(
            &hash_watcher,
            foo_spec,
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "5f6796bbd23dcdc9d30d07a2d8a4817c34b7f1e7"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
                (".gitignore", "89f9ac04aac6c8ee66e158853e7d0439b3ec782d"),
                (
                    "out/ignored-file",
                    "9fdccf172d999222f3b2103d99a8658de7b21fc6",
                ),
            ]),
        )
        .await;
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn test_negative_inputs() {
        let (_tmp, repo_root) = setup_fixture();

        let (_watcher, _package_watcher, hash_watcher) = start_hash_watcher(&repo_root).await;

        let foo_path = repo_root.join_components(&["packages", "foo"]);
        let dist_path = foo_path.join_component("dist");
        dist_path
            .join_component("some-dist-file")
            .create_with_contents("dist file")
            .unwrap();
        dist_path
            .join_component("extra-file")
            .create_with_contents("extra file")
            .unwrap();
        let foo_inputs = InputGlobs::from_raw(
            vec!["!dist/extra-file".to_string(), "**/*-file".to_string()],
            false,
        )
        .unwrap();
        let foo_spec = HashSpec {
            package_path: repo_root.anchor(&foo_path).unwrap(),
            inputs: foo_inputs,
        };

        retry_get_hash(
            &hash_watcher,
            foo_spec.clone(),
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "9317666a2e7b729b740c706ab79724952c97bde4"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
                (
                    "dist/some-dist-file",
                    "21aa527e5ea52d11bf53f493df0dbe6d659b6a30",
                ),
            ]),
        )
        .await;

        dist_path
            .join_component("some-dist-file")
            .create_with_contents("new dist file contents")
            .unwrap();
        retry_get_hash(
            &hash_watcher,
            foo_spec.clone(),
            Duration::from_secs(2),
            make_expected(vec![
                ("foo-file", "9317666a2e7b729b740c706ab79724952c97bde4"),
                ("package.json", "395351bdd7167f351af3396d3225ebe97a7a4d13"),
                (
                    "dist/some-dist-file",
                    "03d4fc427f0bccc1ca7053fc889fa73e54a402fa",
                ),
            ]),
        )
        .await;
    }

    #[derive(Debug, Clone)]
    enum HashWatcherStep {
        FileEdit(usize),
        QueryHash(usize),
        FlushAndRehash,
        AdvanceMs(u64),
        ReleaseGated { idx: usize, fail: bool },
        DeliverPendingUpdate,
        DeliverStaleUpdate(usize),
    }

    fn hash_watcher_step_strategy() -> impl proptest::strategy::Strategy<Value = HashWatcherStep> {
        use proptest::prelude::*;
        prop_oneof![
            4 => (0usize..2usize).prop_map(HashWatcherStep::FileEdit),
            3 => (0usize..2usize).prop_map(HashWatcherStep::QueryHash),
            1 => Just(HashWatcherStep::FlushAndRehash),
            5 => prop_oneof![Just(4u64), Just(10u64), Just(15u64)]
                .prop_map(HashWatcherStep::AdvanceMs),
            4 => (0usize..8usize, prop_oneof![3 => Just(false), 1 => Just(true)])
                .prop_map(|(idx, fail)| HashWatcherStep::ReleaseGated { idx, fail }),
            4 => Just(HashWatcherStep::DeliverPendingUpdate),
            3 => (0usize..8usize).prop_map(HashWatcherStep::DeliverStaleUpdate),
        ]
    }

    fn hash_watcher_proptest_config(cases: u32) -> proptest::test_runner::Config {
        proptest::test_runner::contextualize_config(proptest::test_runner::Config {
            cases,
            source_file: Some(file!()),
            failure_persistence: Some(Box::new(
                proptest::test_runner::FileFailurePersistence::WithSource("proptest-regressions"),
            )),
            ..proptest::test_runner::Config::default()
        })
    }

    fn encode_hash_tag(epoch: usize, version: usize) -> OidHash {
        OidHash::from_hex_str(&format!("{epoch:020x}{version:020x}"))
    }

    fn parse_hash_epoch(oid: &str) -> Option<usize> {
        if oid.len() != 40 {
            return None;
        }
        usize::from_str_radix(&oid[..20], 16).ok()
    }

    fn verify_hash_watcher_sequence(
        repo_root: &AbsoluteSystemPathBuf,
        repository_ignore: &Arc<RepositoryIgnore>,
        steps: Vec<HashWatcherStep>,
    ) -> Result<(), proptest::test_runner::TestCaseError> {
        use std::{
            collections::HashMap,
            sync::atomic::{AtomicUsize, Ordering},
        };

        use proptest::{prop_assert, prop_assert_eq, prop_assert_ne};
        use tokio::sync::{mpsc, oneshot};

        use super::HashUpdate;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();

        rt.block_on(async move {
            const PKG_NAMES: [&str; 2] = ["foo", "bar"];
            let pkg_paths: [AnchoredSystemPathBuf; 2] = [
                repo_root
                    .anchor(repo_root.join_components(&["packages", PKG_NAMES[0]]))
                    .unwrap(),
                repo_root
                    .anchor(repo_root.join_components(&["packages", PKG_NAMES[1]]))
                    .unwrap(),
            ];
            let specs: [HashSpec; 2] = [
                HashSpec {
                    package_path: pkg_paths[0].clone(),
                    inputs: InputGlobs::Default,
                },
                HashSpec {
                    package_path: pkg_paths[1].clone(),
                    inputs: InputGlobs::Default,
                },
            ];
            let package_paths: HashSet<AnchoredSystemPathBuf> =
                specs.iter().map(|s| s.package_path.clone()).collect();
            let edit_epochs = [Arc::new(AtomicUsize::new(1)), Arc::new(AtomicUsize::new(1))];

            struct GatedJob {
                version: RefreshVersion,
                snapshot_epoch: usize,
                release_tx: oneshot::Sender<bool>,
            }

            let (started_tx, mut started_rx) = mpsc::unbounded_channel::<GatedJob>();
            let hook_epochs = [edit_epochs[0].clone(), edit_epochs[1].clone()];
            let bar_path = pkg_paths[1].clone();
            let hook = Arc::new(move |spec: HashSpec, version: RefreshVersion| {
                let pkg = usize::from(spec.package_path == bar_path);
                let epoch_ref = hook_epochs[pkg].clone();
                let started_tx = started_tx.clone();
                Box::pin(async move {
                    let snapshot_epoch = epoch_ref.load(Ordering::SeqCst);
                    let (release_tx, release_rx) = oneshot::channel::<bool>();
                    let _ = started_tx.send(GatedJob {
                        version,
                        snapshot_epoch,
                        release_tx,
                    });
                    let fail = release_rx.await.unwrap_or(false);
                    if fail {
                        Err(turborepo_scm::Error::GitVersion(format!(
                            "err-epoch-{snapshot_epoch}"
                        )))
                    } else {
                        let mut map = GitHashes::new();
                        map.insert(
                            RelativeUnixPathBuf::new("src.rs").unwrap(),
                            encode_hash_tag(snapshot_epoch, version.0),
                        );
                        Ok(map)
                    }
                })
                    as std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = Result<GitHashes, turborepo_scm::Error>,
                                > + Send,
                        >,
                    >
            });

            let (_package_discovery_tx, package_discovery_rx) = tokio::sync::watch::channel(None);
            let (_query_tx, query_rx) = mpsc::channel(1);
            let (hash_update_tx, mut hash_update_rx) = mpsc::channel(128);
            let mut subscriber = Subscriber::new(
                repo_root.clone(),
                package_discovery_rx,
                SCM::Manual(turborepo_scm::FileHashMode::ContentOnly),
                query_rx,
                Arc::new(RwLock::new(Vec::new())),
            );
            subscriber.hash_hook = Some(hook);

            let (dynamic_scope, _watch_scope) = DynamicWatchScope::new(
                repo_root.clone(),
                repository_ignore.clone(),
                Arc::new(RwLock::new(Vec::new())),
            );
            let mut hashes = FileHashes::new();
            let mut graph_package_paths = package_paths.clone();
            subscriber.handle_package_data_update(
                &None,
                &graph_package_paths,
                &mut hashes,
                &hash_update_tx,
            );
            dynamic_scope.replace(&hashes);

            let yield_tasks = || async {
                for _ in 0..6 {
                    tokio::task::yield_now().await;
                }
            };

            type HashQueryResult = Result<Arc<GitHashes>, super::Error>;
            let mut gated: Vec<GatedJob> = Vec::new();
            let mut pending_queries: Vec<(usize, usize, oneshot::Receiver<HashQueryResult>)> =
                Vec::new();
            let mut stale_pool: Vec<(usize, RefreshVersion)> = Vec::new();
            let mut job_epochs: HashMap<RefreshVersion, usize> = HashMap::new();
            let mut published_epochs = [0usize; 2];

            let collect_started =
                |started_rx: &mut mpsc::UnboundedReceiver<GatedJob>,
                 gated: &mut Vec<GatedJob>,
                 job_epochs: &mut HashMap<RefreshVersion, usize>| {
                    while let Ok(job) = started_rx.try_recv() {
                        job_epochs.insert(job.version, job.snapshot_epoch);
                        gated.push(job);
                    }
                };

            let snapshot_state = |hashes: &mut FileHashes, spec: &HashSpec| -> String {
                match hashes.get_mut(spec) {
                    Some(HashState::Hashes(map)) => format!(
                        "Hashes({:?})",
                        map.get(&RelativeUnixPathBuf::new("src.rs").unwrap())
                            .map(|h| (**h).to_owned())
                    ),
                    Some(HashState::Unavailable(err)) => format!("Unavailable({err})"),
                    Some(HashState::Pending { refresh, txs }) => format!(
                        "Pending({:?},rerun={},txs={})",
                        refresh.version(),
                        refresh.is_rerun_scheduled(),
                        txs.len()
                    ),
                    None => "None".to_owned(),
                }
            };

            yield_tasks().await;
            collect_started(&mut started_rx, &mut gated, &mut job_epochs);

            for step in steps {
                match step {
                    HashWatcherStep::FileEdit(pkg) => {
                        edit_epochs[pkg].fetch_add(1, Ordering::SeqCst);
                        let changed =
                            repo_root.join_components(&["packages", PKG_NAMES[pkg], "src.rs"]);
                        subscriber.handle_file_event(
                            notify::Event {
                                kind: notify::EventKind::Modify(notify::event::ModifyKind::Data(
                                    notify::event::DataChange::Content,
                                )),
                                paths: vec![changed.into()],
                                attrs: Default::default(),
                            },
                            &mut hashes,
                            &hash_update_tx,
                        );
                        yield_tasks().await;
                    }
                    HashWatcherStep::QueryHash(pkg) => {
                        let min_epoch = match hashes.get_mut(&specs[pkg]) {
                            Some(HashState::Hashes(_)) => published_epochs[pkg],
                            _ => edit_epochs[pkg].load(Ordering::SeqCst),
                        };
                        let (tx, mut rx) = oneshot::channel();
                        subscriber
                            .handle_query(
                                Query::GetHash(specs[pkg].clone(), tx),
                                &None,
                                &mut graph_package_paths,
                                &mut hashes,
                                &hash_update_tx,
                                &dynamic_scope,
                            )
                            .await;
                        if let Ok(resp) = rx.try_recv() {
                            if let Ok(map) = resp {
                                let tag = map
                                    .get(&RelativeUnixPathBuf::new("src.rs").unwrap())
                                    .map(|h| &**h)
                                    .unwrap_or("");
                                prop_assert_ne!(tag, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
                                let epoch = parse_hash_epoch(tag).unwrap_or(0);
                                prop_assert!(
                                    epoch >= min_epoch,
                                    "query for pkg {} returned stale epoch {} < {}",
                                    pkg,
                                    epoch,
                                    min_epoch
                                );
                            }
                        } else {
                            pending_queries.push((pkg, min_epoch, rx));
                        }
                    }
                    HashWatcherStep::FlushAndRehash => {
                        subscriber.flush_and_rehash(
                            &mut hashes,
                            &hash_update_tx,
                            &None,
                            &graph_package_paths,
                            "synthetic flush",
                        );
                        for (pkg, _, mut rx) in pending_queries.drain(..) {
                            let resp = rx.try_recv();
                            prop_assert!(
                                matches!(resp, Ok(Err(super::Error::Unavailable(_)))),
                                "flush_and_rehash must reject pre-flush query for pkg {}",
                                pkg
                            );
                        }
                        yield_tasks().await;
                    }
                    HashWatcherStep::AdvanceMs(ms) => {
                        tokio::time::advance(Duration::from_millis(ms)).await;
                        yield_tasks().await;
                    }
                    HashWatcherStep::ReleaseGated { idx, fail } => {
                        if !gated.is_empty() {
                            let pos = idx % gated.len();
                            let job = gated.remove(pos);
                            let _ = job.release_tx.send(fail);
                            yield_tasks().await;
                        }
                    }
                    HashWatcherStep::DeliverPendingUpdate => {
                        if let Ok(update) = hash_update_rx.try_recv() {
                            let pkg = usize::from(update.spec.package_path == pkg_paths[1]);
                            let update_version = update.version;
                            let update_is_ok = update.result.is_ok();
                            let update_epoch =
                                job_epochs.get(&update_version).copied().unwrap_or(0);
                            stale_pool.push((pkg, update_version));

                            let active_version = match hashes.get_mut(&specs[pkg]) {
                                Some(HashState::Pending { refresh, .. }) => Some(refresh.version()),
                                _ => None,
                            };
                            let before = snapshot_state(&mut hashes, &specs[pkg]);
                            subscriber.handle_hash_update(update, &mut hashes, &hash_update_tx);
                            yield_tasks().await;

                            if active_version != Some(update_version) {
                                prop_assert_eq!(
                                    snapshot_state(&mut hashes, &specs[pkg]),
                                    before,
                                    "stale hash update must not mutate state"
                                );
                            } else {
                                let latest_epoch = edit_epochs[pkg].load(Ordering::SeqCst);
                                if update_epoch < latest_epoch {
                                    prop_assert!(
                                        matches!(
                                            hashes.get_mut(&specs[pkg]),
                                            Some(HashState::Pending { refresh, .. })
                                                if refresh.version() != update_version
                                        ),
                                        "invalidated hash run from epoch {} must queue a fresh \
                                         rerun at epoch {}",
                                        update_epoch,
                                        latest_epoch
                                    );
                                } else {
                                    match hashes.get_mut(&specs[pkg]) {
                                        Some(HashState::Hashes(_)) => {
                                            prop_assert!(update_is_ok);
                                            prop_assert!(update_epoch >= published_epochs[pkg]);
                                            published_epochs[pkg] = update_epoch;
                                        }
                                        Some(HashState::Unavailable(_)) => {
                                            prop_assert!(!update_is_ok);
                                        }
                                        Some(HashState::Pending { refresh, .. }) => {
                                            // A shared-debouncer batch can receive an edit after
                                            // debounce fired but before this spec's turn in the
                                            // batch, conservatively queueing a fresh rerun.
                                            prop_assert_ne!(refresh.version(), update_version);
                                        }
                                        None => {
                                            prop_assert!(false, "spec disappeared after update");
                                        }
                                    }
                                }
                            }
                        }
                    }
                    HashWatcherStep::DeliverStaleUpdate(idx) => {
                        if !stale_pool.is_empty() {
                            let (pkg, stale_version) = stale_pool[idx % stale_pool.len()];
                            let active_version = match hashes.get_mut(&specs[pkg]) {
                                Some(HashState::Pending { refresh, .. }) => Some(refresh.version()),
                                _ => None,
                            };
                            if active_version != Some(stale_version) {
                                let before = snapshot_state(&mut hashes, &specs[pkg]);
                                let mut stale_map = GitHashes::new();
                                stale_map.insert(
                                    RelativeUnixPathBuf::new("src.rs").unwrap(),
                                    OidHash::from_hex_str(
                                        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                                    ),
                                );
                                subscriber.handle_hash_update(
                                    HashUpdate {
                                        spec: specs[pkg].clone(),
                                        version: stale_version,
                                        result: Ok(stale_map),
                                    },
                                    &mut hashes,
                                    &hash_update_tx,
                                );
                                prop_assert_eq!(
                                    snapshot_state(&mut hashes, &specs[pkg]),
                                    before,
                                    "re-delivered stale hash update must never overwrite state"
                                );
                            }
                        }
                    }
                }

                collect_started(&mut started_rx, &mut gated, &mut job_epochs);

                let mut still_pending = Vec::new();
                for (pkg, min_epoch, mut rx) in pending_queries.drain(..) {
                    match rx.try_recv() {
                        Ok(Ok(map)) => {
                            let tag = map
                                .get(&RelativeUnixPathBuf::new("src.rs").unwrap())
                                .map(|h| &**h)
                                .unwrap_or("");
                            prop_assert_ne!(tag, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
                            let epoch = parse_hash_epoch(tag).unwrap_or(0);
                            prop_assert!(
                                epoch >= min_epoch,
                                "resolved pending query for pkg {} saw stale epoch {} < {}",
                                pkg,
                                epoch,
                                min_epoch
                            );
                        }
                        Ok(Err(_)) => {}
                        Err(oneshot::error::TryRecvError::Empty) => {
                            still_pending.push((pkg, min_epoch, rx));
                        }
                        Err(oneshot::error::TryRecvError::Closed) => {
                            prop_assert!(
                                false,
                                "pending query sender was dropped without replying"
                            );
                        }
                    }
                }
                pending_queries = still_pending;
            }

            // Quiescent drain: complete all pending work, recover any Unavailable
            // state via a fresh edit, and confirm every package settles to Hashes.
            for _ in 0..10 {
                tokio::time::advance(Duration::from_millis(20)).await;
                yield_tasks().await;
                collect_started(&mut started_rx, &mut gated, &mut job_epochs);
                for job in gated.drain(..) {
                    let _ = job.release_tx.send(false);
                }
                yield_tasks().await;
                while let Ok(update) = hash_update_rx.try_recv() {
                    subscriber.handle_hash_update(update, &mut hashes, &hash_update_tx);
                    yield_tasks().await;
                }
                collect_started(&mut started_rx, &mut gated, &mut job_epochs);

                let mut recovered = false;
                for (pkg, spec) in specs.iter().enumerate() {
                    if matches!(hashes.get_mut(spec), Some(HashState::Unavailable(_))) {
                        edit_epochs[pkg].fetch_add(1, Ordering::SeqCst);
                        let changed =
                            repo_root.join_components(&["packages", PKG_NAMES[pkg], "src.rs"]);
                        subscriber.handle_file_event(
                            notify::Event {
                                kind: notify::EventKind::Modify(notify::event::ModifyKind::Data(
                                    notify::event::DataChange::Content,
                                )),
                                paths: vec![changed.into()],
                                attrs: Default::default(),
                            },
                            &mut hashes,
                            &hash_update_tx,
                        );
                        recovered = true;
                    }
                }
                if recovered {
                    yield_tasks().await;
                    continue;
                }

                let all_ready = specs
                    .iter()
                    .all(|spec| matches!(hashes.get_mut(spec), Some(HashState::Hashes(_))));
                if all_ready && gated.is_empty() {
                    break;
                }
            }

            prop_assert!(
                gated.is_empty(),
                "gated hash jobs remained after quiescent drain: {}",
                gated.len()
            );
            prop_assert!(
                hash_update_rx.try_recv().is_err(),
                "undelivered hash updates remained after quiescent drain"
            );
            for (pkg, spec) in specs.iter().enumerate() {
                prop_assert!(
                    matches!(hashes.get_mut(spec), Some(HashState::Hashes(_))),
                    "spec for pkg {} failed to settle to Hashes after quiescent drain: {}",
                    pkg,
                    snapshot_state(&mut hashes, spec)
                );
            }

            for (pkg, min_epoch, mut rx) in pending_queries.drain(..) {
                let resp = rx.try_recv();
                prop_assert!(
                    matches!(resp, Ok(Ok(_)) | Ok(Err(super::Error::HashingError(_)))),
                    "pending query for pkg {} failed to settle cleanly: {:?}",
                    pkg,
                    resp
                );
                if let Ok(Ok(map)) = resp {
                    let tag = map
                        .get(&RelativeUnixPathBuf::new("src.rs").unwrap())
                        .map(|h| &**h)
                        .unwrap_or("");
                    let epoch = parse_hash_epoch(tag).unwrap_or(0);
                    prop_assert!(epoch >= min_epoch);
                }
            }

            for (pkg, spec) in specs.iter().enumerate() {
                let (tx, mut rx) = oneshot::channel();
                subscriber
                    .handle_query(
                        Query::GetHash(spec.clone(), tx),
                        &None,
                        &mut graph_package_paths,
                        &mut hashes,
                        &hash_update_tx,
                        &dynamic_scope,
                    )
                    .await;
                let reply = rx.try_recv();
                prop_assert!(
                    matches!(reply, Ok(Ok(_))),
                    "final cached GetHash for pkg {} must reply immediately with Hashes, got {:?}",
                    pkg,
                    reply
                );
                let map = reply.unwrap().unwrap();
                let tag = map
                    .get(&RelativeUnixPathBuf::new("src.rs").unwrap())
                    .map(|h| &**h)
                    .unwrap_or("");
                prop_assert_eq!(
                    parse_hash_epoch(tag),
                    Some(edit_epochs[pkg].load(Ordering::SeqCst)),
                    "final hash for pkg {} must reflect latest edit epoch",
                    pkg
                );
            }

            Ok(())
        })
    }

    #[test]
    fn hash_watcher_rejects_stale_updates_and_preserves_invalidation_freshness() {
        let tmp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let repository_ignore = Arc::new(RepositoryIgnore::new(repo_root.as_std_path()));
        let mut runner = proptest::test_runner::TestRunner::new(hash_watcher_proptest_config(64));
        runner
            .run(
                &proptest::collection::vec(hash_watcher_step_strategy(), 1..35),
                |steps| verify_hash_watcher_sequence(&repo_root, &repository_ignore, steps),
            )
            .unwrap();
    }

    #[test]
    #[ignore = "extended hash watcher invalidation exploration"]
    fn hash_watcher_invalidations_extended_exploration() {
        let tmp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let repository_ignore = Arc::new(RepositoryIgnore::new(repo_root.as_std_path()));
        let mut runner = proptest::test_runner::TestRunner::new(hash_watcher_proptest_config(512));
        runner
            .run(
                &proptest::collection::vec(hash_watcher_step_strategy(), 1..50),
                |steps| verify_hash_watcher_sequence(&repo_root, &repository_ignore, steps),
            )
            .unwrap();
    }
}
