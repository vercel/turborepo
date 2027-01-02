use std::{
    collections::{BTreeSet, HashMap, HashSet},
    future::IntoFuture,
    path::PathBuf,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use globwalk::{Matcher, PatternSet, WalkError};
use notify::{
    Event, EventKind,
    event::{CreateKind, ModifyKind, RemoveKind},
};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::{debug, warn};
use turbopath::{AbsoluteSystemPathBuf, PathRelation, RelativeUnixPath};
use turborepo_filewatch::{
    NotifyError, OptionalWatch, WatchInterest, WatchScope, WatchSource, WatchSubscription,
    cookies::{CookieError, CookieWatcher, CookieWriter, CookiedRequest},
};

type Hash = String;
type RegistrationId = u64;
type SharedGlobState = Arc<RwLock<GlobState>>;

#[derive(Clone, Default)]
struct RouteNode {
    children: HashMap<String, RouteNode>,
    glob_sets: HashSet<usize>,
}

#[derive(Clone, Default)]
struct GlobRoutingIndex {
    root: RouteNode,
    root_only: HashSet<usize>,
    unprefixed: HashSet<usize>,
    glob_sets: Vec<Option<GlobSet>>,
    glob_set_ids: HashMap<GlobSet, usize>,
    references: Vec<usize>,
    free_ids: Vec<usize>,
}

impl GlobRoutingIndex {
    #[cfg(test)]
    fn from_glob_sets(glob_sets: impl IntoIterator<Item = GlobSet>) -> Self {
        let mut index = Self::default();
        for glob_set in glob_sets {
            index.insert(glob_set);
        }
        index
    }

    fn insert(&mut self, glob_set: GlobSet) -> usize {
        if let Some(&id) = self.glob_set_ids.get(&glob_set) {
            self.references[id] += 1;
            return 0;
        }

        let id = self.free_ids.pop().unwrap_or(self.glob_sets.len());
        if id == self.glob_sets.len() {
            self.glob_sets.push(None);
            self.references.push(0);
        }
        self.glob_sets[id] = Some(glob_set.clone());
        self.references[id] = 1;
        self.glob_set_ids.insert(glob_set.clone(), id);

        let mut work = 0;
        for raw in glob_set.include.keys() {
            work += 1;
            let prefix = literal_prefix(raw);
            if prefix.as_os_str().is_empty() {
                let routes = if raw.contains('/') {
                    &mut self.unprefixed
                } else {
                    &mut self.root_only
                };
                routes.insert(id);
                continue;
            }

            let mut node = &mut self.root;
            for component in prefix.iter() {
                work += 1;
                node = node
                    .children
                    .entry(component.to_string_lossy().into_owned())
                    .or_default();
            }
            node.glob_sets.insert(id);
        }
        work
    }

    fn remove(&mut self, glob_set: &GlobSet) {
        let Some(&id) = self.glob_set_ids.get(glob_set) else {
            return;
        };
        self.references[id] -= 1;
        if self.references[id] != 0 {
            return;
        }

        for raw in glob_set.include.keys() {
            let prefix = literal_prefix(raw);
            if prefix.as_os_str().is_empty() {
                if raw.contains('/') {
                    self.unprefixed.remove(&id);
                } else {
                    self.root_only.remove(&id);
                }
            } else {
                remove_route(&mut self.root, &mut prefix.iter(), id);
            }
        }
        self.glob_set_ids.remove(glob_set);
        self.glob_sets[id] = None;
        self.free_ids.push(id);
    }

    #[cfg(test)]
    fn matches(&self, path: &RelativeUnixPath) -> bool {
        self.candidates(path).into_iter().any(|id| {
            self.glob_sets[id]
                .as_ref()
                .is_some_and(|set| set.matches(path))
        })
    }

    fn matches_event(&self, path: &RelativeUnixPath, may_be_directory: bool) -> bool {
        self.candidates(path).into_iter().any(|id| {
            self.glob_sets[id]
                .as_ref()
                .is_some_and(|set| set.matches_or_affects_subtree(path, may_be_directory))
        })
    }

    fn candidates(&self, path: &RelativeUnixPath) -> Vec<usize> {
        let mut candidates = self.unprefixed.clone();

        let components = path.as_str().split('/').collect::<Vec<_>>();
        if components.len() == 1 {
            for &id in &self.root_only {
                candidates.insert(id);
            }
        }

        let mut node = &self.root;
        let mut reached_end = true;
        for component in components {
            let Some(child) = node.children.get(component) else {
                reached_end = false;
                break;
            };
            node = child;
            for &id in &node.glob_sets {
                candidates.insert(id);
            }
        }
        if reached_end {
            collect_subtree_glob_sets(node, &mut candidates);
        }

        candidates.into_iter().collect()
    }
}

fn collect_subtree_glob_sets(node: &RouteNode, candidates: &mut HashSet<usize>) {
    for child in node.children.values() {
        for &id in &child.glob_sets {
            candidates.insert(id);
        }
        collect_subtree_glob_sets(child, candidates);
    }
}

fn remove_route<'a>(
    node: &mut RouteNode,
    components: &mut impl Iterator<Item = &'a std::ffi::OsStr>,
    id: usize,
) -> bool {
    if let Some(component) = components.next() {
        let component = component.to_string_lossy();
        if let Some(child) = node.children.get_mut(component.as_ref())
            && remove_route(child, components, id)
        {
            node.children.remove(component.as_ref());
        }
    } else {
        node.glob_sets.remove(&id);
    }
    node.children.is_empty() && node.glob_sets.is_empty()
}

fn literal_prefix_components(raw: &str) -> impl Iterator<Item = String> + '_ {
    raw.split('/')
        .take_while(|component| {
            !component
                .chars()
                .any(|character| matches!(character, '*' | '?' | '[' | ']' | '{' | '}'))
        })
        .filter(|component| !component.is_empty() && *component != ".")
        .map(|component| component.replace("\\:", ":"))
}

fn literal_prefix(raw: &str) -> PathBuf {
    literal_prefix_components(raw).collect()
}

fn path_is_ancestor_of_literal_prefix(path: &RelativeUnixPath, raw_glob: &str) -> bool {
    let path_str = path.as_str();
    if path_str.is_empty() {
        return false;
    }
    let mut path_parts = path_str.split('/');
    let mut prefix_parts = literal_prefix_components(raw_glob);
    loop {
        match (path_parts.next(), prefix_parts.next()) {
            (Some(p), Some(pref)) if p == pref => continue,
            (None, _) => return true,
            _ => return false,
        }
    }
}

fn literal_prefix_is_ancestor_of_path(raw_glob: &str, path: &RelativeUnixPath) -> bool {
    let path_str = path.as_str();
    if path_str.is_empty() {
        return false;
    }
    let mut prefix_parts = literal_prefix_components(raw_glob);
    let mut path_parts = path_str.split('/');
    loop {
        match (prefix_parts.next(), path_parts.next()) {
            (Some(pref), Some(p)) if pref == p => continue,
            (None, _) => return true,
            _ => return false,
        }
    }
}

pub(crate) fn event_may_be_directory(kind: EventKind, path: &std::path::Path) -> bool {
    match kind {
        EventKind::Create(CreateKind::File)
        | EventKind::Remove(RemoveKind::File)
        | EventKind::Modify(ModifyKind::Data(_)) => false,
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => true,
        _ => !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiskEntryKind {
    File,
    Directory,
    Missing,
}

fn disk_entry_kind(path: &std::path::Path) -> DiskEntryKind {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let file_type = meta.file_type();
            if file_type.is_dir() {
                DiskEntryKind::Directory
            } else if file_type.is_file() {
                DiskEntryKind::File
            } else if file_type.is_symlink() {
                match std::fs::metadata(path) {
                    Ok(target) if target.is_dir() => DiskEntryKind::Directory,
                    Ok(_) => DiskEntryKind::File,
                    Err(_) => DiskEntryKind::Missing,
                }
            } else {
                DiskEntryKind::File
            }
        }
        Err(_) => DiskEntryKind::Missing,
    }
}

fn event_disk_entry_kind(kind: EventKind, path: &std::path::Path) -> DiskEntryKind {
    match kind {
        EventKind::Create(CreateKind::File)
        | EventKind::Remove(RemoveKind::File)
        | EventKind::Modify(ModifyKind::Data(_)) => DiskEntryKind::File,
        EventKind::Create(CreateKind::Folder) => DiskEntryKind::Directory,
        _ => disk_entry_kind(path),
    }
}

fn path_matches_prefix(path: &str, prefix: &std::path::Path) -> bool {
    let mut path_parts = path.split('/').filter(|part| !part.is_empty());
    for component in prefix.components() {
        let std::path::Component::Normal(component) = component else {
            continue;
        };
        let Some(part) = path_parts.next() else {
            return false;
        };
        if component.to_str() != Some(part) {
            return false;
        }
    }
    true
}

fn is_under_physical_prefix_str(path: &str, physical_prefixes: &HashMap<PathBuf, usize>) -> bool {
    physical_prefixes
        .keys()
        .any(|prefix| path_matches_prefix(path, prefix))
}

#[derive(Default)]
struct KnownDirectories {
    paths: HashSet<String>,
}

impl KnownDirectories {
    fn contains(&self, path: &RelativeUnixPath) -> bool {
        self.paths.contains(path.as_str())
    }

    fn contains_str(&self, path: &str) -> bool {
        self.paths.contains(path)
    }

    fn insert_str(&mut self, path: &str) {
        let mut current = path;
        while !current.is_empty() {
            if !self.paths.insert(current.to_owned()) {
                break;
            }
            match current.rsplit_once('/') {
                Some((parent, _)) => current = parent,
                None => break,
            }
        }
    }

    fn insert(&mut self, path: &RelativeUnixPath) {
        self.insert_str(path.as_str());
    }

    fn insert_ancestors(&mut self, path: &RelativeUnixPath) {
        if let Some((parent, _)) = path.as_str().rsplit_once('/') {
            self.insert_str(parent);
        }
    }

    fn extend(&mut self, paths: impl IntoIterator<Item = String>) {
        self.paths.extend(paths);
    }

    fn remove_subtree(&mut self, path: &RelativeUnixPath) {
        let target = path.as_str();
        if target.is_empty() {
            return;
        }
        self.paths.remove(target);
        let prefix = format!("{target}/");
        self.paths.retain(|entry| !entry.starts_with(&prefix));
    }

    fn prune_unwatched(&mut self, physical_prefixes: &HashMap<PathBuf, usize>) {
        if physical_prefixes.is_empty() {
            self.paths.clear();
            return;
        }
        if physical_prefixes
            .keys()
            .any(|prefix| prefix.as_os_str().is_empty())
        {
            return;
        }
        self.paths
            .retain(|entry| is_under_physical_prefix_str(entry, physical_prefixes));
    }
}

fn event_may_be_directory_from_known(
    kind: EventKind,
    disk: DiskEntryKind,
    relative_path: &RelativeUnixPath,
    known_directories: &KnownDirectories,
) -> bool {
    match kind {
        EventKind::Create(CreateKind::File)
        | EventKind::Remove(RemoveKind::File)
        | EventKind::Modify(ModifyKind::Data(_)) => false,
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => true,
        _ => match disk {
            DiskEntryKind::Directory => true,
            DiskEntryKind::File => false,
            DiskEntryKind::Missing => known_directories.contains(relative_path),
        },
    }
}

fn directory_to_record_on_event(
    kind: EventKind,
    disk: DiskEntryKind,
    relative_path: &RelativeUnixPath,
    known_directories: &KnownDirectories,
    physical_prefixes: &HashMap<PathBuf, usize>,
) -> Option<String> {
    if matches!(kind, EventKind::Remove(_)) {
        return None;
    }
    if matches!(kind, EventKind::Create(CreateKind::Folder)) || disk == DiskEntryKind::Directory {
        let dir = relative_path.as_str();
        if !dir.is_empty()
            && !known_directories.contains_str(dir)
            && is_under_physical_prefix_str(dir, physical_prefixes)
        {
            return Some(dir.to_owned());
        }
    } else if disk == DiskEntryKind::File
        && let Some((parent, _)) = relative_path.as_str().rsplit_once('/')
        && !parent.is_empty()
        && !known_directories.contains_str(parent)
        && is_under_physical_prefix_str(parent, physical_prefixes)
    {
        return Some(parent.to_owned());
    }
    None
}

fn update_known_directories_after_event(
    state: &mut GlobState,
    kind: EventKind,
    disk: DiskEntryKind,
    path: &RelativeUnixPath,
) {
    let under_watched_prefix =
        is_under_physical_prefix_str(path.as_str(), &state.physical_prefixes);
    match kind {
        EventKind::Create(CreateKind::Folder) => {
            if under_watched_prefix {
                state.known_directories.insert(path);
            }
        }
        EventKind::Remove(_) => {
            if disk == DiskEntryKind::Directory {
                if under_watched_prefix {
                    state.known_directories.insert(path);
                }
            } else {
                state.known_directories.remove_subtree(path);
            }
        }
        EventKind::Create(CreateKind::File) | EventKind::Modify(ModifyKind::Data(_)) => {
            state.known_directories.remove_subtree(path);
            if under_watched_prefix {
                state.known_directories.insert_ancestors(path);
            }
        }
        _ => match disk {
            DiskEntryKind::Directory => {
                if under_watched_prefix {
                    state.known_directories.insert(path);
                }
            }
            DiskEntryKind::File => {
                state.known_directories.remove_subtree(path);
                if under_watched_prefix {
                    state.known_directories.insert_ancestors(path);
                }
            }
            DiskEntryKind::Missing => {
                state.known_directories.remove_subtree(path);
            }
        },
    }
}

fn glob_directory_tracking_depth(raw_glob: &str) -> Option<Option<usize>> {
    if raw_glob.contains("**") {
        return Some(None);
    }
    let prefix_components = literal_prefix_components(raw_glob).count();
    let glob_components = raw_glob
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .count();
    let max_depth = glob_components.saturating_sub(prefix_components + 1);
    if max_depth == 0 {
        None
    } else {
        Some(Some(max_depth))
    }
}

fn collect_directories_for_glob_set(
    root: &turbopath::AbsoluteSystemPath,
    cookie_root: &turbopath::AbsoluteSystemPath,
    glob_set: &GlobSet,
) -> Vec<String> {
    let mut prefix_depths: HashMap<PathBuf, Option<usize>> = HashMap::new();
    for raw_glob in glob_set.include.keys() {
        let Some(depth) = glob_directory_tracking_depth(raw_glob) else {
            continue;
        };
        let prefix = literal_prefix(raw_glob);
        prefix_depths
            .entry(prefix)
            .and_modify(|existing| {
                *existing = match (*existing, depth) {
                    (None, _) | (_, None) => None,
                    (Some(a), Some(b)) => Some(a.max(b)),
                };
            })
            .or_insert(depth);
    }

    let mut discovered = Vec::new();
    for (prefix, max_depth) in prefix_depths {
        let start_dir = if prefix.as_os_str().is_empty() {
            root.as_std_path().to_owned()
        } else {
            root.as_std_path().join(&prefix)
        };
        if !std::fs::metadata(&start_dir).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let start_unix = prefix
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(part) => part.to_str(),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        if !start_unix.is_empty() {
            discovered.push(start_unix.clone());
        }

        let mut stack = vec![(start_dir, start_unix, 0usize)];
        while let Some((dir, dir_unix, depth)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let next_depth = depth + 1;
            for entry in entries.flatten() {
                let entry_path = entry.path();
                if entry_path == cookie_root.as_std_path() {
                    continue;
                }
                let file_name = entry.file_name();
                let Some(name_str) = file_name.to_str() else {
                    continue;
                };
                if name_str == ".git" {
                    continue;
                }
                let child_unix = if dir_unix.is_empty() {
                    name_str.to_owned()
                } else {
                    format!("{dir_unix}/{name_str}")
                };
                if let Ok(rel) = RelativeUnixPath::new(&child_unix)
                    && glob_set.is_excluded(rel)
                {
                    continue;
                }
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    discovered.push(child_unix.clone());
                    if max_depth.is_none_or(|limit| next_depth < limit) {
                        stack.push((entry_path, child_unix, next_depth));
                    }
                } else if file_type.is_symlink()
                    && std::fs::metadata(&entry_path).is_ok_and(|meta| meta.is_dir())
                {
                    discovered.push(child_unix);
                }
            }
        }
    }
    discovered
}

fn glob_affected_by_directory(
    raw_glob: &str,
    path: &RelativeUnixPath,
    may_be_directory: bool,
) -> bool {
    if path_is_ancestor_of_literal_prefix(path, raw_glob) {
        return true;
    }
    if !may_be_directory || !literal_prefix_is_ancestor_of_path(raw_glob, path) {
        return false;
    }
    if raw_glob.contains("**") {
        return true;
    }
    let glob_components = raw_glob
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .count();
    let path_components = path
        .as_str()
        .split('/')
        .filter(|component| !component.is_empty())
        .count();
    path_components < glob_components
}

#[derive(Clone)]
pub struct GlobSet {
    include: HashMap<String, Matcher>,
    exclude: Matcher,
    exclude_raw: BTreeSet<String>,
}

impl GlobSet {
    pub fn new(patterns: PatternSet) -> Result<Self, WalkError> {
        let include = patterns
            .inclusions()
            .iter()
            .map(|raw_glob| {
                let single = PatternSet::new(std::slice::from_ref(raw_glob), &[] as &[String]);
                Ok((raw_glob.clone(), single.matcher()?))
            })
            .collect::<Result<HashMap<_, _>, WalkError>>()?;
        let exclude = PatternSet::new(&[] as &[String], patterns.exclusions()).matcher()?;
        let exclude_raw = patterns.exclusions().iter().cloned().collect();
        Ok(Self {
            include,
            exclude,
            exclude_raw,
        })
    }

    pub fn as_inputs(&self) -> Vec<String> {
        let mut inputs: Vec<String> = self.include.keys().cloned().collect();
        inputs.extend(self.exclude_raw.iter().map(|s| format!("!{s}")));
        inputs
    }

    pub fn matches(&self, input: &RelativeUnixPath) -> bool {
        self.include.values().any(|glob| glob.is_match(input)) && !self.is_excluded(input)
    }

    pub(crate) fn matches_or_affects_subtree(
        &self,
        input: &RelativeUnixPath,
        may_be_directory: bool,
    ) -> bool {
        if self.is_excluded(input) {
            return false;
        }
        self.include.iter().any(|(raw, glob)| {
            glob.is_match(input) || glob_affected_by_directory(raw, input, may_be_directory)
        })
    }

    fn is_excluded(&self, input: &RelativeUnixPath) -> bool {
        self.exclude.is_excluded(input)
    }
}

impl std::fmt::Debug for GlobSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobSet")
            .field("include", &self.include.keys())
            .field("exclude", &self.exclude_raw)
            .finish()
    }
}

impl PartialEq for GlobSet {
    fn eq(&self, other: &Self) -> bool {
        self.include.keys().collect::<HashSet<_>>() == other.include.keys().collect::<HashSet<_>>()
            && self.exclude_raw == other.exclude_raw
    }
}

impl Eq for GlobSet {}

impl std::hash::Hash for GlobSet {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.include.keys().collect::<BTreeSet<_>>().hash(state);
        self.exclude_raw.hash(state);
    }
}

impl GlobSet {
    pub fn is_package_local(&self) -> bool {
        self.include
            .keys()
            .all(|raw_glob| !raw_glob.starts_with("../"))
            && self
                .exclude_raw
                .iter()
                .all(|raw_glob| !raw_glob.starts_with("../"))
    }

    pub(crate) fn literal_prefixes(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.include.keys().map(|raw| literal_prefix(raw))
    }
}

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    CookieError(#[from] CookieError),
    #[error("Failed to send query to glob watcher: {0}")]
    SendError(#[from] mpsc::error::SendError<CookiedRequest<Query>>),
    #[error("Glob watcher has closed.")]
    Closed,
    #[error("Glob watcher request timed out.")]
    Timeout(#[from] tokio::time::error::Elapsed),
    #[error("Glob watching is unavailable.")]
    Unavailable,
}

impl From<mpsc::error::SendError<Query>> for Error {
    fn from(_: mpsc::error::SendError<Query>) -> Self {
        Error::Closed
    }
}

impl From<oneshot::error::RecvError> for Error {
    fn from(_: oneshot::error::RecvError) -> Self {
        Error::Closed
    }
}

pub struct GlobWatcher {
    root: AbsoluteSystemPathBuf,
    cookie_writer: CookieWriter,
    _exit_ch: oneshot::Sender<()>,
    query_ch_lazy: OptionalWatch<mpsc::Sender<CookiedRequest<Query>>>,
    state: SharedGlobState,
    physical_interest: WatchInterest,
    next_registration_id: AtomicU64,
    control_ch: mpsc::UnboundedSender<Control>,
}

#[derive(Clone, Debug)]
pub struct Registration {
    id: RegistrationId,
    hash: Hash,
    glob_set: GlobSet,
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone)]
struct ActiveRegistration {
    id: RegistrationId,
    glob_set: GlobSet,
}

#[derive(Default)]
struct GlobState {
    pending: HashMap<RegistrationId, Registration>,
    active: HashMap<Hash, ActiveRegistration>,
    active_ids: HashMap<RegistrationId, Hash>,
    routing_index: GlobRoutingIndex,
    physical_prefixes: HashMap<PathBuf, usize>,
    known_directories: KnownDirectories,
}

impl GlobState {
    fn prune_unwatched_directories(&mut self) {
        self.known_directories
            .prune_unwatched(&self.physical_prefixes);
    }
}

enum Control {
    Cancel {
        id: RegistrationId,
        done: oneshot::Sender<()>,
    },
}

#[derive(Debug)]
pub enum Query {
    WatchGlobs {
        registration: Registration,
        resp: oneshot::Sender<Result<(), Error>>,
    },
    GetChangedGlobs {
        hash: Hash,
        candidates: HashSet<String>,
        resp: oneshot::Sender<Result<HashSet<String>, Error>>,
    },
}

struct GlobTracker {
    root: AbsoluteSystemPathBuf,

    state: SharedGlobState,

    glob_statuses: HashMap<String, (Matcher, HashSet<Hash>)>,

    exit_signal: oneshot::Receiver<()>,

    recv: WatchSubscription,

    query_recv: mpsc::Receiver<CookiedRequest<Query>>,

    control_recv: mpsc::UnboundedReceiver<Control>,

    cookie_watcher: CookieWatcher<Query>,

    physical_interest: WatchInterest,
}

impl GlobWatcher {
    pub fn new(
        root: AbsoluteSystemPathBuf,
        cookie_writer: CookieWriter,
        source: impl Into<WatchSource>,
    ) -> Self {
        let source = source.into();
        let (exit_ch, exit_signal) = tokio::sync::oneshot::channel();
        let (query_ch_tx, query_ch_lazy) = OptionalWatch::new();
        let (control_ch, control_recv) = mpsc::unbounded_channel();
        let cookie_root = cookie_writer.root().to_owned();
        let state = Arc::new(RwLock::new(GlobState::default()));
        let physical_interest = WatchInterest::new();
        physical_interest.extend([cookie_root.as_std_path().to_owned()]);
        let scope = dynamic_watch_scope(root.clone(), cookie_root.clone(), state.clone())
            .with_physical_interest(physical_interest.clone());
        let tracker_state = state.clone();
        let tracker_physical_interest = physical_interest.clone();
        let watcher_root = root.clone();
        tokio::task::spawn(async move {
            let Ok(recv) = source.subscribe(scope).await else {
                return;
            };

            let (query_ch, query_recv) = mpsc::channel(128);
            if query_ch_tx.send(Some(query_ch)).is_err() {
                tracing::debug!("no queryers for glob watcher, exiting");
                return;
            }

            GlobTracker::new(
                root,
                cookie_root,
                exit_signal,
                recv,
                (query_recv, control_recv),
                (tracker_state, tracker_physical_interest),
            )
            .watch()
            .await
        });
        Self {
            root: watcher_root,
            cookie_writer,
            _exit_ch: exit_ch,
            query_ch_lazy,
            state,
            physical_interest,
            next_registration_id: AtomicU64::new(0),
            control_ch,
        }
    }

    /// Watch a set of globs for a given hash.
    ///
    /// This function will return `Error::Unavailable` if the globwatcher is not
    /// yet available.
    #[expect(clippy::result_large_err, reason = "retain watcher error details")]
    pub async fn watch_globs(
        &self,
        hash: Hash,
        globs: GlobSet,
        timeout: Duration,
    ) -> Result<(), Error> {
        let (tx, rx) = oneshot::channel();
        let registration = Registration {
            id: self.next_registration_id.fetch_add(1, Ordering::Relaxed),
            hash,
            glob_set: globs,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let added_paths = self.add_pending(registration.clone());
        self.physical_interest.extend(added_paths);
        self.physical_interest.flush().await;
        let discovered_dirs = collect_directories_for_glob_set(
            &self.root,
            self.cookie_writer.root(),
            &registration.glob_set,
        );
        if !discovered_dirs.is_empty() {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.pending.contains_key(&registration.id)
                || state.active_ids.contains_key(&registration.id)
            {
                state.known_directories.extend(discovered_dirs);
            }
        }
        let req = Query::WatchGlobs {
            registration: registration.clone(),
            resp: tx,
        };
        if let Err(error) = self.send_request(req).await {
            registration.cancelled.store(true, Ordering::Release);
            self.remove_registration_direct(registration.id);
            return Err(error);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                self.cancel_registration(&registration).await;
                Err(error.into())
            }
            Err(error) => {
                registration.cancelled.store(true, Ordering::Release);
                self.cancel_registration(&registration).await;
                Err(error.into())
            }
        }
    }

    /// Get the globs that have changed for a given hash.
    ///
    /// This function will return `Error::Unavailable` if the globwatcher is not
    /// yet available.
    #[expect(clippy::result_large_err, reason = "retain watcher error details")]
    pub async fn get_changed_globs(
        &self,
        hash: Hash,
        candidates: HashSet<String>,
        timeout: Duration,
    ) -> Result<HashSet<String>, Error> {
        if self.is_available() && !self.has_registration_for(&hash) {
            return Ok(candidates);
        }

        let (tx, rx) = oneshot::channel();
        let req = Query::GetChangedGlobs {
            hash,
            candidates,
            resp: tx,
        };

        self.send_request(req).await?;
        tokio::time::timeout(timeout, rx).await??
    }

    fn is_available(&self) -> bool {
        let mut query_ch = self.query_ch_lazy.clone();
        matches!(query_ch.get_immediate(), Some(Ok(_)))
    }

    fn has_registration_for(&self, hash: &str) -> bool {
        let state = self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active.contains_key(hash)
            || state
                .pending
                .values()
                .any(|registration| registration.hash == hash)
    }

    #[expect(clippy::result_large_err, reason = "retain watcher error details")]
    async fn send_request(&self, req: Query) -> Result<(), Error> {
        let cookied_request = self.cookie_writer.cookie_request(req).await?;
        let mut query_ch = self.query_ch_lazy.clone();
        let query_ch = query_ch
            .get_immediate()
            .ok_or(Error::Unavailable)?
            .map(|ch| ch.clone())
            .map_err(|_| Error::Unavailable)?;

        query_ch.send(cookied_request).await?;
        Ok(())
    }

    fn add_pending(&self, registration: Registration) -> Vec<PathBuf> {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.routing_index.insert(registration.glob_set.clone());
        let added_paths = add_physical_prefixes(&mut state, &self.root, &registration.glob_set);
        state.pending.insert(registration.id, registration);
        added_paths
    }

    async fn cancel_registration(&self, registration: &Registration) {
        registration.cancelled.store(true, Ordering::Release);
        let (done, completed) = oneshot::channel();
        if self
            .control_ch
            .send(Control::Cancel {
                id: registration.id,
                done,
            })
            .is_ok()
        {
            let _ = completed.await;
        } else {
            self.remove_registration_direct(registration.id);
        }
    }

    fn remove_registration_direct(&self, id: RegistrationId) {
        let removed_paths = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            remove_registration_state(&mut state, id).is_some_and(|removed| removed.removed_path)
        };
        if removed_paths {
            replace_physical_interest(
                &self.state,
                &self.physical_interest,
                &self.root,
                self.cookie_writer.root(),
            );
        }
    }
}

fn add_physical_prefixes(
    state: &mut GlobState,
    root: &AbsoluteSystemPathBuf,
    glob_set: &GlobSet,
) -> Vec<PathBuf> {
    let mut added = Vec::new();
    for prefix in glob_set.literal_prefixes() {
        let count = state.physical_prefixes.entry(prefix.clone()).or_default();
        if *count == 0 {
            added.push(root.as_std_path().join(&prefix));
        }
        *count += 1;
    }
    added
}

fn remove_physical_prefixes(state: &mut GlobState, glob_set: &GlobSet) -> bool {
    let mut removed = false;
    for prefix in glob_set.literal_prefixes() {
        let Some(count) = state.physical_prefixes.get_mut(&prefix) else {
            continue;
        };
        *count -= 1;
        if *count == 0 {
            state.physical_prefixes.remove(&prefix);
            removed = true;
        }
    }
    removed
}

fn replace_physical_interest(
    state: &SharedGlobState,
    physical_interest: &WatchInterest,
    root: &AbsoluteSystemPathBuf,
    cookie_root: &turbopath::AbsoluteSystemPath,
) {
    let paths = state
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .physical_prefixes
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    physical_interest.replace(
        paths
            .into_iter()
            .map(|prefix| root.as_std_path().join(prefix))
            .chain(std::iter::once(cookie_root.as_std_path().to_owned())),
    );
}

struct RemovedRegistration {
    hash: Option<Hash>,
    glob_set: GlobSet,
    removed_path: bool,
}

fn commit_registration_state(
    state: &mut GlobState,
    registration: &Registration,
) -> Option<(Option<ActiveRegistration>, bool)> {
    state.pending.remove(&registration.id)?;
    let previous = state.active.remove(&registration.hash);
    let removed_path = if let Some(previous) = &previous {
        state.active_ids.remove(&previous.id);
        state.routing_index.remove(&previous.glob_set);
        let removed = remove_physical_prefixes(state, &previous.glob_set);
        if removed {
            state.prune_unwatched_directories();
        }
        removed
    } else {
        false
    };
    state.active.insert(
        registration.hash.clone(),
        ActiveRegistration {
            id: registration.id,
            glob_set: registration.glob_set.clone(),
        },
    );
    state
        .active_ids
        .insert(registration.id, registration.hash.clone());
    Some((previous, removed_path))
}

fn remove_registration_state(
    state: &mut GlobState,
    id: RegistrationId,
) -> Option<RemovedRegistration> {
    let registration = state
        .pending
        .remove(&id)
        .map(|pending| (None, pending.glob_set))
        .or_else(|| {
            let hash = state.active_ids.remove(&id)?;
            state
                .active
                .remove(&hash)
                .map(|active| (Some(hash), active.glob_set))
        });
    let (hash, glob_set) = registration?;
    state.routing_index.remove(&glob_set);
    let removed_path = remove_physical_prefixes(state, &glob_set);
    if removed_path {
        state.prune_unwatched_directories();
    }
    Some(RemovedRegistration {
        hash,
        glob_set,
        removed_path,
    })
}

fn dynamic_watch_scope(
    root: AbsoluteSystemPathBuf,
    cookie_root: AbsoluteSystemPathBuf,
    state: SharedGlobState,
) -> WatchScope {
    WatchScope::event_filter(move |event| {
        let kind = event.kind;
        event.paths.retain(|path| {
            let Ok(path) = AbsoluteSystemPathBuf::try_from(path.to_owned()) else {
                return false;
            };

            if cookie_root.relation_to_path(&path) == PathRelation::Parent {
                return true;
            }

            let Ok(relative_path) = root.anchor(&path) else {
                return false;
            };
            let relative_path = relative_path.to_unix();
            let disk = event_disk_entry_kind(kind, path.as_std_path());
            let (matched, dir_to_record) = {
                let state = state
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let may_be_directory = event_may_be_directory_from_known(
                    kind,
                    disk,
                    &relative_path,
                    &state.known_directories,
                );
                let matched = state
                    .routing_index
                    .matches_event(&relative_path, may_be_directory);
                let dir_to_record = directory_to_record_on_event(
                    kind,
                    disk,
                    &relative_path,
                    &state.known_directories,
                    &state.physical_prefixes,
                );
                (matched, dir_to_record)
            };
            if let Some(dir) = dir_to_record {
                let mut state = state
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if is_under_physical_prefix_str(&dir, &state.physical_prefixes) {
                    state.known_directories.insert_str(&dir);
                }
            }
            matched
        });
    })
}

#[derive(Debug, Error)]
enum WatchError {
    #[error(transparent)]
    Recv(#[from] broadcast::error::RecvError),
    #[error(transparent)]
    Notify(#[from] NotifyError),
}

impl GlobTracker {
    fn new(
        root: AbsoluteSystemPathBuf,
        cookie_root: AbsoluteSystemPathBuf,
        exit_signal: oneshot::Receiver<()>,
        recv: WatchSubscription,
        receivers: (
            mpsc::Receiver<CookiedRequest<Query>>,
            mpsc::UnboundedReceiver<Control>,
        ),
        shared: (SharedGlobState, WatchInterest),
    ) -> Self {
        let (query_recv, control_recv) = receivers;
        let (state, physical_interest) = shared;
        Self {
            root,
            state,
            glob_statuses: HashMap::new(),
            exit_signal,
            recv,
            query_recv,
            control_recv,
            cookie_watcher: CookieWatcher::new(cookie_root),
            physical_interest,
        }
    }

    fn handle_cookied_query(&mut self, cookied_query: CookiedRequest<Query>) {
        if let Some(request) = self.cookie_watcher.check_request(cookied_query) {
            self.handle_query(request);
        }
    }

    fn handle_query(&mut self, query: Query) {
        match query {
            Query::WatchGlobs { registration, resp } => {
                if resp.is_closed() || registration.cancelled.load(Ordering::Acquire) {
                    self.remove_registration(registration.id);
                    return;
                }
                let hash = registration.hash.clone();
                let glob_set = registration.glob_set.clone();
                debug!("watching globs {:?} for hash {}", glob_set, hash);
                let Some((previous, removed_path)) = ({
                    let mut state = self
                        .state
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    commit_registration_state(&mut state, &registration)
                }) else {
                    return;
                };
                if let Some(previous) = previous {
                    for glob_str in previous.glob_set.include.keys() {
                        if let Some((_, hashes)) = self.glob_statuses.get_mut(glob_str) {
                            hashes.remove(&hash);
                        }
                    }
                    self.glob_statuses
                        .retain(|_, (_, hashes)| !hashes.is_empty());
                }
                for (glob_str, glob) in &glob_set.include {
                    let glob_str = glob_str.to_owned();
                    let (_, hashes) = self
                        .glob_statuses
                        .entry(glob_str)
                        .or_insert_with(|| (glob.clone(), HashSet::new()));
                    hashes.insert(hash.clone());
                }
                if removed_path {
                    replace_physical_interest(
                        &self.state,
                        &self.physical_interest,
                        &self.root,
                        self.cookie_watcher.root(),
                    );
                }
                let _ = resp.send(Ok(()));
            }
            Query::GetChangedGlobs {
                hash,
                mut candidates,
                resp,
            } => {
                let state = self
                    .state
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(active) = state.active.get(&hash) {
                    candidates.retain(|glob_str| !active.glob_set.include.contains_key(glob_str));
                }
                let _ = resp.send(Ok(candidates));
            }
        }
    }

    fn handle_control(&mut self, control: Control) {
        match control {
            Control::Cancel { id, done } => {
                self.remove_registration(id);
                let _ = done.send(());
            }
        }
    }

    fn remove_registration(&mut self, id: RegistrationId) {
        let removed = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut state = removed;
        let removed = remove_registration_state(&mut state, id);
        drop(state);
        let Some(removed) = removed else {
            return;
        };
        if let Some(hash) = removed.hash {
            for glob_str in removed.glob_set.include.keys() {
                if let Some((_, hashes)) = self.glob_statuses.get_mut(glob_str) {
                    hashes.remove(&hash);
                }
            }
            self.glob_statuses
                .retain(|_, (_, hashes)| !hashes.is_empty());
        }
        if removed.removed_path {
            replace_physical_interest(
                &self.state,
                &self.physical_interest,
                &self.root,
                self.cookie_watcher.root(),
            );
        }
    }

    fn handle_file_event(
        &mut self,
        file_event: Result<Result<Event, NotifyError>, broadcast::error::RecvError>,
    ) {
        match file_event {
            Err(broadcast::error::RecvError::Closed) => (),
            Err(e @ broadcast::error::RecvError::Lagged(_)) => self.on_error(e.into()),
            Ok(Err(error)) => self.on_error(error.into()),
            Ok(Ok(file_event)) => {
                let kind = file_event.kind;
                for path in file_event.paths {
                    let Ok(path) = AbsoluteSystemPathBuf::try_from(path) else {
                        continue;
                    };
                    if let Some(queries) = self.cookie_watcher.pop_ready_requests(kind, &path) {
                        for query in queries {
                            self.handle_query(query);
                        }
                        return;
                    }
                    let Ok(to_match) = self.root.anchor(&path) else {
                        return;
                    };
                    let relative_path = to_match.to_unix();
                    let disk = event_disk_entry_kind(kind, path.as_std_path());
                    self.handle_path_event(kind, &relative_path, disk);
                }
            }
        }
    }

    async fn watch(mut self) {
        loop {
            tokio::select! {
                biased;
                _ = &mut self.exit_signal => return,
                Some(control) = self.control_recv.recv() => self.handle_control(control),
                Some(query) = self.query_recv.recv().into_future() => self.handle_cookied_query(query),
                file_event = self.recv.recv().into_future() => self.handle_file_event(file_event)
            }
        }
    }

    fn on_error(&mut self, err: WatchError) {
        warn!(
            "encountered filewatching error, flushing all globs: {}",
            err
        );
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let active = std::mem::take(&mut state.active);
            state.active_ids.clear();
            for registration in active.into_values() {
                state.routing_index.remove(&registration.glob_set);
                remove_physical_prefixes(&mut state, &registration.glob_set);
            }
            state.prune_unwatched_directories();
        }
        self.glob_statuses.clear();
        replace_physical_interest(
            &self.state,
            &self.physical_interest,
            &self.root,
            self.cookie_watcher.root(),
        );
    }

    fn handle_path_event(&mut self, kind: EventKind, path: &RelativeUnixPath, disk: DiskEntryKind) {
        let summary = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let may_be_directory =
                event_may_be_directory_from_known(kind, disk, path, &state.known_directories);
            let summary = invalidate_path_candidates_with_dir_hint(
                &mut state,
                &mut self.glob_statuses,
                path,
                &self.root,
                may_be_directory,
            );
            update_known_directories_after_event(&mut state, kind, disk, path);
            summary
        };
        debug!(
            "file change at {} inspected {} candidate globs across {} registration transitions",
            path, summary.inspected, summary.transitions
        );
        if summary.removed_path {
            replace_physical_interest(
                &self.state,
                &self.physical_interest,
                &self.root,
                self.cookie_watcher.root(),
            );
        } else {
            self.physical_interest.extend(summary.added_paths);
        }
    }
}

#[derive(Debug)]
struct InvalidationSummary {
    inspected: usize,
    transitions: usize,
    removed_path: bool,
    added_paths: Vec<PathBuf>,
}

#[cfg(test)]
fn invalidate_path_candidates(
    state: &mut GlobState,
    glob_statuses: &mut HashMap<String, (Matcher, HashSet<Hash>)>,
    path: &RelativeUnixPath,
    root: &AbsoluteSystemPathBuf,
) -> InvalidationSummary {
    invalidate_path_candidates_with_dir_hint(state, glob_statuses, path, root, false)
}

fn invalidate_path_candidates_with_dir_hint(
    state: &mut GlobState,
    glob_statuses: &mut HashMap<String, (Matcher, HashSet<Hash>)>,
    path: &RelativeUnixPath,
    root: &AbsoluteSystemPathBuf,
    may_be_directory: bool,
) -> InvalidationSummary {
    let candidate_globs = state
        .routing_index
        .candidates(path)
        .into_iter()
        .flat_map(|id| {
            state.routing_index.glob_sets[id]
                .iter()
                .flat_map(|glob_set| glob_set.include.keys().cloned())
        })
        .collect::<HashSet<_>>();
    let mut inspected = 0;
    let mut invalidations: HashMap<Hash, Vec<String>> = HashMap::new();

    for glob_str in &candidate_globs {
        let remove_status = {
            let Some((glob, hashes_for_glob)) = glob_statuses.get_mut(glob_str) else {
                continue;
            };
            inspected += 1;
            if !glob.is_match(path) && !glob_affected_by_directory(glob_str, path, may_be_directory)
            {
                continue;
            }

            hashes_for_glob.retain(|hash| {
                let Some(active) = state.active.get(hash) else {
                    debug_assert!(
                        false,
                        "A glob is referencing a hash that we are not tracking. This is most \
                         likely an internal bookkeeping error in globwatcher.rs"
                    );
                    return false;
                };
                if active.glob_set.is_excluded(path) {
                    return true;
                }

                debug!("file change at {} invalidated glob {}", path, glob_str);
                invalidations
                    .entry(hash.clone())
                    .or_default()
                    .push(glob_str.clone());

                false
            });
            hashes_for_glob.is_empty()
        };

        if remove_status {
            glob_statuses.remove(glob_str);
        }
    }

    let mut changes = Vec::new();
    for (hash, glob_strs) in invalidations {
        let Some(active) = state.active.get_mut(&hash) else {
            debug_assert!(
                false,
                "An invalidation is referencing a hash that we are not tracking. This is most \
                 likely an internal bookkeeping error in globwatcher.rs"
            );
            continue;
        };
        let previous = active.glob_set.clone();
        for glob_str in glob_strs {
            active.glob_set.include.remove(&glob_str);
        }
        let next = (!active.glob_set.include.is_empty()).then(|| active.glob_set.clone());
        changes.push((hash, previous, next));
    }

    let transitions = changes.len();
    let mut removed_path = false;
    let mut added_paths = Vec::new();
    for (hash, previous, next) in changes {
        state.routing_index.remove(&previous);
        removed_path |= remove_physical_prefixes(state, &previous);
        if let Some(next) = next {
            state.routing_index.insert(next.clone());
            added_paths.extend(add_physical_prefixes(state, root, &next));
        } else if let Some(active) = state.active.remove(&hash) {
            state.active_ids.remove(&active.id);
        }
    }
    if removed_path {
        state.prune_unwatched_directories();
    }

    InvalidationSummary {
        inspected,
        transitions,
        removed_path,
        added_paths,
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::{HashMap, HashSet},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use globwalk::{Matcher, PatternSet, WalkError};
    use notify::{
        Event, EventKind,
        event::{CreateKind, ModifyKind, RemoveKind, RenameMode},
    };
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, RelativeUnixPath};
    use turborepo_filewatch::{FileSystemWatcher, WatchSource, cookies::CookieWriter};

    use crate::{
        RepositoryIgnore,
        globwatcher::{
            ActiveRegistration, GlobRoutingIndex, GlobSet, GlobState, GlobWatcher, Registration,
            add_physical_prefixes, commit_registration_state, invalidate_path_candidates,
            remove_registration_state,
        },
    };

    fn relative(path: &str) -> &RelativeUnixPath {
        RelativeUnixPath::new(path).unwrap()
    }

    async fn changed_globs_until(
        glob_watcher: &GlobWatcher,
        hash: &str,
        candidates: &HashSet<String>,
        timeout: Duration,
        expected: &HashSet<String>,
    ) -> HashSet<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let changed = glob_watcher
                .get_changed_globs(hash.to_string(), candidates.clone(), timeout)
                .await
                .unwrap();
            if &changed == expected || Instant::now() >= deadline {
                return changed;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn include_matcher(pattern: &str) -> Matcher {
        PatternSet::new(&[pattern], &[] as &[&str])
            .matcher()
            .unwrap()
    }

    fn make_glob_set(
        raw_includes: Vec<String>,
        raw_excludes: Vec<String>,
    ) -> Result<GlobSet, WalkError> {
        GlobSet::new(PatternSet::new(&raw_includes, &raw_excludes))
    }

    async fn fs_watcher(root: &AbsoluteSystemPath) -> FileSystemWatcher {
        let watcher = FileSystemWatcher::new_with_default_cookie_dir(
            root,
            Arc::new(RepositoryIgnore::new(root.as_std_path())),
        )
        .unwrap();
        // Don't spend the cookie timeout on backend startup.
        watcher.source().ready().await.unwrap();
        watcher
    }

    fn strings(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn routing_index_rejects_unrelated_literal_prefixes_without_candidates() {
        let index = GlobRoutingIndex::from_glob_sets([
            make_glob_set(vec!["apps/web/dist/**".to_string()], vec![]).unwrap(),
            make_glob_set(vec!["packages/api/generated/**".to_string()], vec![]).unwrap(),
        ]);

        assert_eq!(index.candidates(relative("docs/unrelated.md")).len(), 0);
        assert!(!index.matches(relative("docs/unrelated.md")));
        assert!(index.matches(relative("apps/web/dist/output.js")));
    }

    #[test]
    fn routing_index_distinguishes_root_only_and_recursive_wildcards() {
        let root_only =
            GlobRoutingIndex::from_glob_sets([
                make_glob_set(vec!["*.js".to_string()], vec![]).unwrap()
            ]);
        assert!(root_only.matches(relative("output.js")));
        assert!(
            root_only
                .candidates(relative("nested/output.js"))
                .is_empty()
        );
        assert!(!root_only.matches(relative("nested/output.js")));

        let recursive = GlobRoutingIndex::from_glob_sets([make_glob_set(
            vec!["**/*.js".to_string()],
            vec!["vendor/**".to_string()],
        )
        .unwrap()]);
        assert!(recursive.matches(relative("nested/output.js")));
        assert!(!recursive.matches(relative("vendor/output.js")));
    }

    fn state_from_globs(hash_globs: HashMap<String, GlobSet>) -> GlobState {
        let mut state = GlobState::default();
        for (id, (hash, glob_set)) in hash_globs.into_iter().enumerate() {
            let id = id as u64;
            state.routing_index.insert(glob_set.clone());
            state.active_ids.insert(id, hash.clone());
            state
                .active
                .insert(hash, ActiveRegistration { id, glob_set });
        }
        state
    }

    #[test]
    fn registration_index_updates_are_linear_at_scale() {
        let mut index = GlobRoutingIndex::default();
        let mut work = 0;
        for registration in 0..5_000 {
            work += index.insert(
                make_glob_set(vec![format!("apps/app-{registration}/dist/**")], vec![]).unwrap(),
            );
        }

        assert_eq!(work, 20_000);
        assert_eq!(index.glob_set_ids.len(), 5_000);
    }

    #[test]
    fn incremental_state_preserves_shared_routes_and_physical_interests() {
        let (root, _tmp) = temp_dir();
        let glob_set = make_glob_set(vec!["shared/dist/**".to_string()], vec![]).unwrap();
        let mut state = GlobState::default();
        for id in [1, 2] {
            let registration = Registration {
                id,
                hash: format!("hash-{id}"),
                glob_set: glob_set.clone(),
                cancelled: Arc::new(AtomicBool::new(false)),
            };
            state.routing_index.insert(glob_set.clone());
            add_physical_prefixes(&mut state, &root, &glob_set);
            state.pending.insert(id, registration);
        }

        assert!(state.routing_index.matches(relative("shared/dist/file")));
        assert_eq!(
            state
                .physical_prefixes
                .values()
                .copied()
                .collect::<Vec<_>>(),
            [2]
        );

        remove_registration_state(&mut state, 1).unwrap();
        assert!(state.routing_index.matches(relative("shared/dist/file")));
        assert_eq!(
            state
                .physical_prefixes
                .values()
                .copied()
                .collect::<Vec<_>>(),
            [1]
        );

        remove_registration_state(&mut state, 2).unwrap();
        assert!(!state.routing_index.matches(relative("shared/dist/file")));
        assert!(state.physical_prefixes.is_empty());
    }

    #[test]
    fn timeout_at_commit_cancels_exact_registration_generation() {
        let glob_set = make_glob_set(vec!["dist/**".to_string()], vec![]).unwrap();
        let registration = Registration {
            id: 41,
            hash: "hash".to_string(),
            glob_set: glob_set.clone(),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let mut state = GlobState::default();
        state.routing_index.insert(glob_set);
        state.pending.insert(registration.id, registration.clone());

        assert!(commit_registration_state(&mut state, &registration).is_some());
        registration.cancelled.store(true, Ordering::Release);
        assert!(remove_registration_state(&mut state, registration.id).is_some());
        assert!(!state.active.contains_key("hash"));

        state.active.insert(
            "hash".to_string(),
            ActiveRegistration {
                id: 42,
                glob_set: registration.glob_set,
            },
        );
        state.active_ids.insert(42, "hash".to_string());
        assert!(remove_registration_state(&mut state, 41).is_none());
        assert_eq!(state.active["hash"].id, 42);
    }

    #[test]
    fn path_invalidation_inspects_only_routing_candidates_at_scale() {
        let mut hash_globs = HashMap::new();
        let mut glob_statuses = HashMap::new();

        for index in 0..1_000 {
            let hash = format!("hash-{index}");
            let raw_glob = format!("apps/app-{index}/dist/**");
            let glob_set = make_glob_set(vec![raw_glob.clone()], vec![]).unwrap();
            hash_globs.insert(hash.clone(), glob_set);
            glob_statuses.insert(
                raw_glob.clone(),
                (include_matcher(&raw_glob), HashSet::from([hash])),
            );
        }

        let (root, _tmp) = temp_dir();
        let mut state = state_from_globs(hash_globs);
        let summary = invalidate_path_candidates(
            &mut state,
            &mut glob_statuses,
            relative("docs/unrelated.md"),
            &root,
        );
        assert_eq!(summary.inspected, 0);
        assert_eq!(state.active.len(), 1_000);
        assert_eq!(glob_statuses.len(), 1_000);

        let summary = invalidate_path_candidates(
            &mut state,
            &mut glob_statuses,
            relative("apps/app-517/dist/output.js"),
            &root,
        );
        assert_eq!(summary.inspected, 1);
        assert!(!state.active.contains_key("hash-517"));
        assert!(!glob_statuses.contains_key("apps/app-517/dist/**"));
        assert_eq!(state.active.len(), 999);
        assert_eq!(glob_statuses.len(), 999);
    }

    #[test]
    fn candidate_invalidation_preserves_shared_glob_exclusions_and_cleanup() {
        let raw_glob = "packages/shared/dist/**".to_string();
        let excluded_hash = "excluded".to_string();
        let invalidated_hash = "invalidated".to_string();
        let excluded_set = make_glob_set(
            vec![raw_glob.clone()],
            vec!["packages/shared/dist/cache/**".to_string()],
        )
        .unwrap();
        let invalidated_set = make_glob_set(vec![raw_glob.clone()], vec![]).unwrap();
        let hash_globs = HashMap::from([
            (excluded_hash.clone(), excluded_set.clone()),
            (invalidated_hash.clone(), invalidated_set.clone()),
        ]);
        let mut glob_statuses = HashMap::from([(
            raw_glob.clone(),
            (
                include_matcher(&raw_glob),
                HashSet::from([excluded_hash.clone(), invalidated_hash.clone()]),
            ),
        )]);
        let (root, _tmp) = temp_dir();
        let mut state = state_from_globs(hash_globs);

        assert_eq!(
            invalidate_path_candidates(
                &mut state,
                &mut glob_statuses,
                relative("packages/shared/dist/cache/item"),
                &root,
            )
            .inspected,
            1
        );
        assert!(state.active.contains_key(&excluded_hash));
        assert!(!state.active.contains_key(&invalidated_hash));
        assert_eq!(
            glob_statuses[&raw_glob].1,
            HashSet::from([excluded_hash.clone()])
        );

        assert_eq!(
            invalidate_path_candidates(
                &mut state,
                &mut glob_statuses,
                relative("packages/shared/dist/output"),
                &root,
            )
            .inspected,
            1
        );
        assert!(state.active.is_empty());
        assert!(glob_statuses.is_empty());
    }

    const OVERLAPPING_EVENT: &str = "dist/output.js";

    fn overlapping_patterns(event: &str, count: usize) -> Vec<String> {
        let (prefix, name) = event
            .rsplit_once('/')
            .expect("event must name a single file");
        let positions: Vec<usize> = (0..name.len()).collect();
        let mut patterns = Vec::with_capacity(count);
        'sizes: for size in 1..=3 {
            for combination in combinations(&positions, size) {
                if patterns.len() == count {
                    break 'sizes;
                }
                let mut characters: Vec<char> = name.chars().collect();
                for &position in &combination {
                    characters[position] = '?';
                }
                patterns.push(format!(
                    "{prefix}/{}",
                    characters.into_iter().collect::<String>()
                ));
            }
        }
        assert_eq!(
            patterns.len(),
            count,
            "not enough distinct overlapping globs for {event}"
        );
        assert_eq!(
            patterns.iter().cloned().collect::<HashSet<_>>().len(),
            count
        );
        for pattern in &patterns {
            assert!(include_matcher(pattern).is_match(event));
        }
        patterns
    }

    fn combinations(items: &[usize], size: usize) -> Vec<Vec<usize>> {
        if size == 0 {
            return vec![Vec::new()];
        }
        let mut result = Vec::new();
        for (index, &first) in items.iter().enumerate() {
            for mut rest in combinations(&items[index + 1..], size - 1) {
                rest.insert(0, first);
                result.push(rest);
            }
        }
        result
    }

    fn watched_state(
        root: &AbsoluteSystemPathBuf,
        registrations: Vec<(String, Vec<String>, Vec<String>)>,
    ) -> (GlobState, HashMap<String, (Matcher, HashSet<String>)>) {
        let mut state = GlobState::default();
        let mut glob_statuses = HashMap::new();
        for (index, (hash, includes, excludes)) in registrations.into_iter().enumerate() {
            let id = index as u64;
            let glob_set = make_glob_set(includes.clone(), excludes).unwrap();
            state.routing_index.insert(glob_set.clone());
            add_physical_prefixes(&mut state, root, &glob_set);
            state.active_ids.insert(id, hash.clone());
            state
                .active
                .insert(hash.clone(), ActiveRegistration { id, glob_set });
            for raw_glob in includes {
                let (_, hashes) = glob_statuses
                    .entry(raw_glob.clone())
                    .or_insert_with(|| (include_matcher(&raw_glob), HashSet::new()));
                hashes.insert(hash.clone());
            }
        }
        (state, glob_statuses)
    }

    #[test]
    fn overlapping_includes_invalidate_with_single_coalesced_transition() {
        let includes = overlapping_patterns(OVERLAPPING_EVENT, 8);
        let (root, _tmp) = temp_dir();
        let (mut state, mut glob_statuses) =
            watched_state(&root, vec![("hash".to_string(), includes, vec![])]);

        let summary = invalidate_path_candidates(
            &mut state,
            &mut glob_statuses,
            relative(OVERLAPPING_EVENT),
            &root,
        );

        assert_eq!(summary.inspected, 8);
        assert!(state.active.is_empty());
        assert!(state.active_ids.is_empty());
        assert!(glob_statuses.is_empty());
        assert!(!state.routing_index.matches(relative(OVERLAPPING_EVENT)));
        assert!(state.physical_prefixes.is_empty());
        assert!(summary.removed_path);
        assert_eq!(summary.transitions, 1);
        assert!(summary.added_paths.is_empty());
    }

    #[test]
    fn partial_overlap_retains_remaining_includes_with_single_transition() {
        let matching = overlapping_patterns(OVERLAPPING_EVENT, 3);
        let unrelated: Vec<String> = (0..5)
            .map(|index| format!("dist/unrel?ted-{index}.js"))
            .collect();
        let mut includes = matching;
        includes.extend(unrelated.iter().cloned());
        let (root, _tmp) = temp_dir();
        let (mut state, mut glob_statuses) =
            watched_state(&root, vec![("hash".to_string(), includes, vec![])]);

        let summary = invalidate_path_candidates(
            &mut state,
            &mut glob_statuses,
            relative(OVERLAPPING_EVENT),
            &root,
        );

        assert_eq!(summary.inspected, 8);
        assert!(summary.removed_path);
        assert_eq!(
            state.active["hash"]
                .glob_set
                .include
                .keys()
                .cloned()
                .collect::<HashSet<_>>(),
            unrelated.iter().cloned().collect::<HashSet<_>>()
        );
        assert_eq!(
            glob_statuses.keys().cloned().collect::<HashSet<_>>(),
            unrelated.iter().cloned().collect::<HashSet<_>>()
        );
        assert!(!state.routing_index.matches(relative(OVERLAPPING_EVENT)));
        assert!(state.routing_index.matches(relative("dist/unrelated-0.js")));
        assert_eq!(
            state
                .physical_prefixes
                .values()
                .copied()
                .collect::<Vec<_>>(),
            [5]
        );
        assert_eq!(summary.transitions, 1);
        assert_eq!(summary.added_paths, vec![root.as_std_path().join("dist")]);
    }

    #[test]
    fn shared_glob_sets_transition_once_per_hash() {
        let includes = overlapping_patterns(OVERLAPPING_EVENT, 4);
        let (root, _tmp) = temp_dir();
        let (mut state, mut glob_statuses) = watched_state(
            &root,
            vec![
                ("hash-a".to_string(), includes.clone(), vec![]),
                ("hash-b".to_string(), includes, vec![]),
            ],
        );

        let summary = invalidate_path_candidates(
            &mut state,
            &mut glob_statuses,
            relative(OVERLAPPING_EVENT),
            &root,
        );

        assert_eq!(summary.inspected, 4);
        assert!(summary.removed_path);
        assert!(summary.added_paths.is_empty());
        assert!(state.active.is_empty());
        assert!(state.active_ids.is_empty());
        assert!(glob_statuses.is_empty());
        assert!(state.routing_index.glob_sets.iter().all(Option::is_none));
        assert!(state.physical_prefixes.is_empty());
        assert_eq!(summary.transitions, 2);
    }

    #[test]
    fn per_registration_exclusions_survive_coalesced_removals() {
        let includes = overlapping_patterns(OVERLAPPING_EVENT, 4);
        let (root, _tmp) = temp_dir();
        let (mut state, mut glob_statuses) = watched_state(
            &root,
            vec![
                (
                    "excluded".to_string(),
                    includes.clone(),
                    vec!["dist/o*.js".to_string()],
                ),
                ("invalidated".to_string(), includes.clone(), vec![]),
            ],
        );

        let summary = invalidate_path_candidates(
            &mut state,
            &mut glob_statuses,
            relative(OVERLAPPING_EVENT),
            &root,
        );

        assert_eq!(summary.inspected, 4);
        assert!(!summary.removed_path);
        assert!(summary.added_paths.is_empty());
        assert_eq!(
            state.active["excluded"]
                .glob_set
                .include
                .keys()
                .cloned()
                .collect::<HashSet<_>>(),
            includes.iter().cloned().collect::<HashSet<_>>()
        );
        assert!(!state.active.contains_key("invalidated"));
        for glob_str in &includes {
            assert_eq!(
                glob_statuses[glob_str].1,
                HashSet::from(["excluded".to_string()])
            );
        }
        assert!(!state.routing_index.matches(relative(OVERLAPPING_EVENT)));
        assert_eq!(
            state
                .physical_prefixes
                .values()
                .copied()
                .collect::<Vec<_>>(),
            [4]
        );
        assert_eq!(summary.transitions, 1);
    }

    #[test]
    fn multi_hash_invalidation_preserves_per_registration_outcomes() {
        let shared_match = "dist/o?tput.js".to_string();
        let second_match = "dist/ou?put.js".to_string();
        let unrelated = "dist/unrel?ted.js".to_string();
        let (root, _tmp) = temp_dir();
        let (mut state, mut glob_statuses) = watched_state(
            &root,
            vec![
                (
                    "partial".to_string(),
                    vec![
                        shared_match.clone(),
                        second_match.clone(),
                        unrelated.clone(),
                    ],
                    vec![],
                ),
                (
                    "full".to_string(),
                    vec![shared_match.clone(), second_match.clone()],
                    vec![],
                ),
                (
                    "excluded".to_string(),
                    vec![shared_match.clone()],
                    vec!["dist/o*.js".to_string()],
                ),
            ],
        );

        let summary = invalidate_path_candidates(
            &mut state,
            &mut glob_statuses,
            relative(OVERLAPPING_EVENT),
            &root,
        );

        assert_eq!(summary.inspected, 3);
        assert!(!summary.removed_path);
        assert!(summary.added_paths.is_empty());
        assert_eq!(
            state.active["partial"]
                .glob_set
                .include
                .keys()
                .cloned()
                .collect::<HashSet<_>>(),
            HashSet::from([unrelated.clone()])
        );
        assert!(!state.active.contains_key("full"));
        assert_eq!(
            state.active["excluded"]
                .glob_set
                .include
                .keys()
                .cloned()
                .collect::<HashSet<_>>(),
            HashSet::from([shared_match.clone()])
        );
        assert_eq!(state.active_ids.len(), 2);
        assert_eq!(
            glob_statuses[&shared_match].1,
            HashSet::from(["excluded".to_string()])
        );
        assert!(!glob_statuses.contains_key(&second_match));
        assert_eq!(
            glob_statuses[&unrelated].1,
            HashSet::from(["partial".to_string()])
        );
        assert!(!state.routing_index.matches(relative(OVERLAPPING_EVENT)));
        assert!(state.routing_index.matches(relative("dist/unrelated.js")));
        assert_eq!(
            state
                .physical_prefixes
                .values()
                .copied()
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(summary.transitions, 2);
    }

    #[test]
    #[ignore = "manual performance harness"]
    fn globwatcher_invalidation_bench() {
        const EVENT: &str = "dist/generated-output-file.js";
        let (root, _tmp) = temp_dir();

        for &include_count in &[64usize, 256, 1024] {
            let includes = overlapping_patterns(EVENT, include_count);
            let mut timings: Vec<Duration> = Vec::new();
            let mut transitions: Vec<usize> = Vec::new();
            for _ in 0..7 {
                let (mut state, mut glob_statuses) =
                    watched_state(&root, vec![("bench".to_string(), includes.clone(), vec![])]);
                let start = Instant::now();
                let summary = invalidate_path_candidates(
                    &mut state,
                    &mut glob_statuses,
                    relative(EVENT),
                    &root,
                );
                timings.push(start.elapsed());
                transitions.push(summary.transitions);
                assert!(state.active.is_empty());
                assert!(glob_statuses.is_empty());
            }
            timings.sort();
            println!(
                "includes={include_count:>4} transitions={} medtime={:?}",
                transitions[0],
                timings[timings.len() / 2]
            );
        }
    }

    fn temp_dir() -> (AbsoluteSystemPathBuf, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        (path, tmp)
    }

    fn setup(repo_root: &AbsoluteSystemPath) {
        repo_root.join_component(".git").create_dir_all().unwrap();
        let pkg_path = repo_root.join_component("my-pkg");
        pkg_path.create_dir_all().unwrap();
        pkg_path
            .join_component("irrelevant")
            .create_with_contents("")
            .unwrap();
        let dist_path = pkg_path.join_component("dist");
        dist_path.create_dir_all().unwrap();
        let dist_child_path = dist_path.join_component("distChild");
        dist_child_path.create_dir_all().unwrap();
        dist_child_path
            .join_component("child-file")
            .create_with_contents("")
            .unwrap();
        dist_path
            .join_component("dist-file")
            .create_with_contents("")
            .unwrap();
        let next_path = pkg_path.join_component(".next");
        next_path.create_dir_all().unwrap();
        next_path
            .join_component("next-file")
            .create_with_contents("")
            .unwrap();
        next_path.join_component("cache").create_dir_all().unwrap();
    }

    #[tokio::test]
    async fn timed_out_registration_removes_pending_interest() {
        let (repo_root, _tmp_dir) = temp_dir();
        let (event_sender, source) = WatchSource::channel();
        let cookie_root = repo_root.join_components(&[".turbo", "cookies"]);
        let cookie_writer = CookieWriter::new(&cookie_root, Duration::from_secs(1), source.clone());
        let watcher = GlobWatcher::new(repo_root, cookie_writer, source);
        let globs = make_glob_set(vec!["dist/**".to_string()], vec![]).unwrap();

        assert!(
            watcher
                .watch_globs("hash".to_string(), globs, Duration::from_millis(20))
                .await
                .is_err()
        );
        assert!(
            watcher
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pending
                .is_empty()
        );
        assert!(
            watcher
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .routing_index
                .glob_sets
                .iter()
                .all(Option::is_none)
        );

        event_sender
            .send(Ok(Event::new(EventKind::Create(CreateKind::File))
                .add_path(
                    cookie_root
                        .join_component("1.cookie")
                        .as_std_path()
                        .to_owned(),
                )))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !watcher
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .active
                .contains_key("hash")
        );
    }

    #[tokio::test]
    async fn unregistered_hash_reports_all_candidates_without_a_cookie() {
        let timeout = Duration::from_secs(2);
        let (repo_root, _tmp_dir) = temp_dir();
        setup(&repo_root);

        let watcher = fs_watcher(&repo_root).await;
        let cookie_dir = watcher.cookie_dir().to_owned();
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(&cookie_dir, Duration::from_secs(2), recv.clone());
        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, watcher.source());

        let raw_includes = &["my-pkg/dist/**", "my-pkg/.next/**"];
        let raw_excludes = ["my-pkg/.next/cache/**"];
        let globs = make_glob_set(strings(raw_includes), strings(&raw_excludes)).unwrap();
        let candidates: HashSet<String> = raw_includes.iter().map(|s| s.to_string()).collect();

        glob_watcher
            .watch_globs("registered".to_string(), globs, timeout)
            .await
            .unwrap();
        let cookies = || std::fs::read_dir(cookie_dir.as_std_path()).unwrap().count();
        let cookies_before = cookies();

        let results = glob_watcher
            .get_changed_globs("unregistered".to_string(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert_eq!(results, candidates);
        assert_eq!(
            cookies(),
            cookies_before,
            "no cookie for an unregistered hash"
        );

        let results = glob_watcher
            .get_changed_globs("registered".to_string(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(results.is_empty());
        assert!(cookies() > cookies_before);
    }

    #[tokio::test]
    async fn test_track_outputs() {
        let timeout = Duration::from_secs(2);
        let (repo_root, _tmp_dir) = temp_dir();
        setup(&repo_root);

        let watcher = fs_watcher(&repo_root).await;
        let cookie_dir = watcher.cookie_dir().to_owned();
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(&cookie_dir, Duration::from_secs(2), recv.clone());
        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, watcher.source());

        let raw_includes = &["my-pkg/dist/**", "my-pkg/.next/**"];
        let raw_excludes = ["my-pkg/.next/cache/**"];
        let globs = make_glob_set(strings(raw_includes), strings(&raw_excludes)).unwrap();

        let hash = "the-hash".to_string();

        glob_watcher
            .watch_globs(hash.clone(), globs, timeout)
            .await
            .unwrap();

        let candidates = HashSet::from_iter(raw_includes.iter().map(|s| s.to_string()));
        let results = glob_watcher
            .get_changed_globs(hash.clone(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(results.is_empty());

        repo_root
            .join_components(&["my-pkg", "irrelevant"])
            .create_with_contents("some bytes")
            .unwrap();
        let results = glob_watcher
            .get_changed_globs(hash.clone(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(results.is_empty());

        repo_root
            .join_components(&["my-pkg", ".next", "cache", "foo"])
            .create_with_contents("some bytes")
            .unwrap();
        let results = glob_watcher
            .get_changed_globs(hash.clone(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(results.is_empty());

        repo_root
            .join_components(&["my-pkg", "dist", "foo"])
            .create_with_contents("some bytes")
            .unwrap();
        let expected = HashSet::from_iter(["my-pkg/dist/**".to_string()]);
        let results =
            changed_globs_until(&glob_watcher, &hash, &candidates, timeout, &expected).await;
        assert_eq!(results, expected);

        repo_root
            .join_components(&["my-pkg", ".next", "foo"])
            .create_with_contents("some bytes")
            .unwrap();
        let expected =
            HashSet::from_iter(["my-pkg/dist/**".to_string(), "my-pkg/.next/**".to_string()]);
        let results =
            changed_globs_until(&glob_watcher, &hash, &candidates, timeout, &expected).await;
        assert_eq!(results, expected);
    }

    #[tokio::test]
    async fn test_track_multiple_hashes() {
        let timeout = Duration::from_secs(2);
        let (repo_root, _tmp_dir) = temp_dir();
        setup(&repo_root);

        let watcher = fs_watcher(&repo_root).await;
        let cookie_dir = watcher.cookie_dir().to_owned();
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(&cookie_dir, Duration::from_secs(2), recv.clone());

        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, watcher.source());

        let raw_includes = &["my-pkg/dist/**", "my-pkg/.next/**"];
        let raw_excludes: [&str; 0] = [];
        let globs = make_glob_set(strings(raw_includes), strings(&raw_excludes)).unwrap();

        let hash = "the-hash".to_string();

        glob_watcher
            .watch_globs(hash.clone(), globs, timeout)
            .await
            .unwrap();

        let candidates = HashSet::from_iter(raw_includes.iter().map(|s| s.to_string()));
        let results = glob_watcher
            .get_changed_globs(hash.clone(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(results.is_empty());

        let second_raw_includes = &["my-pkg/.next/**"];
        let second_raw_excludes = ["my-pkg/.next/cache/**"];
        let second_globs =
            make_glob_set(strings(second_raw_includes), strings(&second_raw_excludes)).unwrap();
        let second_hash = "the-second-hash".to_string();
        glob_watcher
            .watch_globs(second_hash.clone(), second_globs, timeout)
            .await
            .unwrap();

        let second_candidates =
            HashSet::from_iter(second_raw_includes.iter().map(|s| s.to_string()));
        let results = glob_watcher
            .get_changed_globs(hash.clone(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(results.is_empty());

        let results = glob_watcher
            .get_changed_globs(second_hash.clone(), second_candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(results.is_empty());

        repo_root
            .join_components(&["my-pkg", ".next", "cache", "foo"])
            .create_with_contents("hello")
            .unwrap();
        let expected = HashSet::from_iter(["my-pkg/.next/**".to_string()]);
        let results =
            changed_globs_until(&glob_watcher, &hash, &candidates, timeout, &expected).await;
        assert_eq!(results, expected);

        let results = glob_watcher
            .get_changed_globs(second_hash.clone(), second_candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(results.is_empty());

        repo_root
            .join_components(&["my-pkg", ".next", "bar"])
            .create_with_contents("hello")
            .unwrap();
        let results = changed_globs_until(
            &glob_watcher,
            &second_hash,
            &second_candidates,
            timeout,
            &second_candidates,
        )
        .await;
        assert_eq!(results, second_candidates);
    }

    #[tokio::test]
    async fn test_watch_single_file() {
        let timeout = Duration::from_secs(2);
        let (repo_root, _tmp_dir) = temp_dir();
        setup(&repo_root);

        let watcher = fs_watcher(&repo_root).await;
        let cookie_dir = watcher.cookie_dir().to_owned();
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(&cookie_dir, Duration::from_secs(2), recv.clone());

        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, watcher.source());

        // On windows, we expect different sanitization before the
        // globs are passed in, due to alternative data streams in files.
        #[cfg(windows)]
        let raw_includes = &["my-pkg/.next/next-file"];
        #[cfg(not(windows))]
        let raw_includes = &["my-pkg/.next/next-file\\:build"];
        let raw_excludes: [&str; 0] = [];
        let globs = make_glob_set(strings(raw_includes), strings(&raw_excludes)).unwrap();

        let hash = "the-hash".to_string();

        glob_watcher
            .watch_globs(hash.clone(), globs, timeout)
            .await
            .unwrap();

        repo_root
            .join_components(&["my-pkg", ".next", "foo"])
            .create_with_contents("hello")
            .unwrap();

        let candidates = HashSet::from_iter(raw_includes.iter().map(|s| s.to_string()));
        let results = glob_watcher
            .get_changed_globs(hash.clone(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(results.is_empty());

        let watched_file = repo_root.join_components(&["my-pkg", ".next", "next-file:build"]);
        watched_file.create_with_contents("hello").unwrap();
        let results =
            changed_globs_until(&glob_watcher, &hash, &candidates, timeout, &candidates).await;
        assert_eq!(results, candidates);
    }

    #[tokio::test]
    async fn test_output_watcher_delegation_unchanged() {
        let timeout = Duration::from_secs(2);
        let (repo_root, _tmp_dir) = temp_dir();
        setup(&repo_root);

        let watcher = fs_watcher(&repo_root).await;
        let cookie_dir = watcher.cookie_dir().to_owned();
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(&cookie_dir, timeout, recv.clone());
        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, watcher.source());

        let include_globs = vec!["my-pkg/dist/**".to_string()];
        let exclude_globs: Vec<String> = vec![];
        let glob_set = make_glob_set(include_globs.clone(), exclude_globs).unwrap();
        let hash = "test-hash".to_string();

        glob_watcher
            .watch_globs(hash.clone(), glob_set, timeout)
            .await
            .unwrap();

        let candidates: HashSet<String> = include_globs.into_iter().collect();
        let changed = glob_watcher
            .get_changed_globs(hash.clone(), candidates, timeout)
            .await
            .unwrap();

        assert!(
            changed.is_empty(),
            "expected no changed outputs when no files were modified, got: {changed:?}"
        );
    }

    #[tokio::test]
    async fn test_output_watcher_delegation_with_change() {
        let timeout = Duration::from_secs(2);
        let (repo_root, _tmp_dir) = temp_dir();
        setup(&repo_root);

        let watcher = fs_watcher(&repo_root).await;
        let cookie_dir = watcher.cookie_dir().to_owned();
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(&cookie_dir, timeout, recv.clone());
        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, watcher.source());

        let include_globs = vec!["my-pkg/dist/**".to_string()];
        let exclude_globs: Vec<String> = vec![];
        let glob_set = make_glob_set(include_globs.clone(), exclude_globs).unwrap();
        let hash = "test-hash".to_string();

        glob_watcher
            .watch_globs(hash.clone(), glob_set, timeout)
            .await
            .unwrap();

        repo_root
            .join_components(&["my-pkg", "dist", "new-output"])
            .create_with_contents("build output")
            .unwrap();

        let candidates: HashSet<String> = include_globs.into_iter().collect();
        let changed =
            changed_globs_until(&glob_watcher, &hash, &candidates, timeout, &candidates).await;

        assert!(
            changed.contains("my-pkg/dist/**"),
            "expected dist glob to be reported as changed after file write, got: {changed:?}"
        );
    }

    #[tokio::test]
    async fn test_output_watcher_delegation_exclusions() {
        let timeout = Duration::from_secs(2);
        let (repo_root, _tmp_dir) = temp_dir();
        setup(&repo_root);

        let watcher = fs_watcher(&repo_root).await;
        let cookie_dir = watcher.cookie_dir().to_owned();
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(&cookie_dir, timeout, recv.clone());
        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, watcher.source());

        let include_globs = vec!["my-pkg/.next/**".to_string()];
        let exclude_globs = vec!["my-pkg/.next/cache/**".to_string()];
        let glob_set = make_glob_set(include_globs.clone(), exclude_globs).unwrap();
        let hash = "test-hash".to_string();

        glob_watcher
            .watch_globs(hash.clone(), glob_set, timeout)
            .await
            .unwrap();

        repo_root
            .join_components(&["my-pkg", ".next", "cache", "cached-file"])
            .create_with_contents("cached data")
            .unwrap();

        let candidates: HashSet<String> = include_globs.into_iter().collect();
        let changed = glob_watcher
            .get_changed_globs(hash.clone(), candidates, timeout)
            .await
            .unwrap();

        assert!(
            changed.is_empty(),
            "files matching exclusion globs should not trigger changes, got: {changed:?}"
        );
    }

    #[tokio::test]
    async fn literal_output_directory_invalidates_like_globwalk_selection() {
        let timeout = Duration::from_secs(2);
        let (repo_root, _tmp_dir) = temp_dir();
        setup(&repo_root);
        repo_root
            .join_component("my-pkg")
            .join_component("dist-other")
            .create_dir_all()
            .unwrap();

        let watcher = fs_watcher(&repo_root).await;
        let cookie_dir = watcher.cookie_dir().to_owned();
        let recv = watcher.watch();
        let cookie_writer = CookieWriter::new(&cookie_dir, timeout, recv.clone());
        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, watcher.source());

        let patterns = PatternSet::new(&["my-pkg/dist"], &["my-pkg/dist/distChild"]);
        let include_globs = patterns.inclusions().to_vec();
        let glob_set = GlobSet::new(patterns).unwrap();
        assert!(!glob_set.matches(relative("my-pkg/dist/distChild/ignored")));
        assert!(glob_set.is_excluded(relative("my-pkg/dist/distChild/ignored")));
        assert!(glob_set.matches(relative("my-pkg/dist/output.js")));
        let hash = "literal-dir".to_string();
        glob_watcher
            .watch_globs(hash.clone(), glob_set, timeout)
            .await
            .unwrap();

        let candidates: HashSet<String> = include_globs.into_iter().collect();

        repo_root
            .join_components(&["my-pkg", "dist", "distChild", "ignored"])
            .create_with_contents("ignored")
            .unwrap();
        let changed = glob_watcher
            .get_changed_globs(hash.clone(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(
            changed.is_empty(),
            "excluded paths under the literal directory should not change it: {changed:?}"
        );

        repo_root
            .join_components(&["my-pkg", "dist-other", "output.js"])
            .create_with_contents("sibling")
            .unwrap();
        let changed = glob_watcher
            .get_changed_globs(hash.clone(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(
            changed.is_empty(),
            "a sibling sharing the literal prefix should not change the output: {changed:?}"
        );

        repo_root
            .join_components(&["my-pkg", "dist", "output.js"])
            .create_with_contents("output")
            .unwrap();
        let expected = HashSet::from(["my-pkg/dist".to_string()]);
        let changed =
            changed_globs_until(&glob_watcher, &hash, &candidates, timeout, &expected).await;
        assert_eq!(
            changed, expected,
            "a file under the literal directory should invalidate its include"
        );
    }

    #[tokio::test]
    async fn deleting_nonmatching_file_under_globstar_prefix_does_not_invalidate_glob() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tempdir.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let artifact = repo_root.join_components(&["dist", "nested", "artifact.js"]);
        artifact.ensure_dir().unwrap();
        artifact.create_with_contents("artifact").unwrap();
        let readme = repo_root.join_components(&["dist", "README.md"]);
        readme.create_with_contents("notes").unwrap();

        let watcher = fs_watcher(&repo_root).await;
        let timeout = Duration::from_secs(5);
        let cookie_writer = CookieWriter::new(watcher.cookie_dir(), timeout, watcher.source());
        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, watcher.source());

        let hash = "artifact-hash".to_string();
        let include_globs = strings(&["dist/**/artifact.js"]);
        let glob_set = make_glob_set(include_globs.clone(), vec![]).unwrap();
        glob_watcher
            .watch_globs(hash.clone(), glob_set, timeout)
            .await
            .unwrap();
        let candidates: HashSet<String> = include_globs.into_iter().collect();

        readme.remove_file().unwrap();
        let changed = glob_watcher
            .get_changed_globs(hash.clone(), candidates.clone(), timeout)
            .await
            .unwrap();
        assert!(
            changed.is_empty(),
            "deleting a nonmatching file under a globstar prefix must not invalidate the glob: \
             {changed:?}"
        );

        let nested_dir = repo_root.join_components(&["dist", "nested"]);
        nested_dir.remove_dir_all().unwrap();
        let expected = HashSet::from(["dist/**/artifact.js".to_string()]);
        let changed =
            changed_globs_until(&glob_watcher, &hash, &candidates, timeout, &expected).await;
        assert_eq!(
            changed, expected,
            "deleting a directory under a globstar prefix must still invalidate the glob"
        );
    }

    async fn emit_cookie_when_written(
        event_sender: &turborepo_filewatch::WatchEventSender,
        cookie_root: &AbsoluteSystemPath,
        serial: usize,
    ) {
        let cookie_path = cookie_root.join_component(&format!("{serial}.cookie"));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cookie_path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for cookie {cookie_path}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        event_sender
            .send(Ok(Event::new(EventKind::Create(CreateKind::File))
                .add_path(cookie_path.as_std_path().to_owned())))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn untyped_removal_and_rename_preserve_file_vs_directory_invalidation() {
        let (repo_root, _tmp_dir) = temp_dir();
        let artifact = repo_root.join_components(&["dist", "nested", "artifact.js"]);
        artifact.ensure_dir().unwrap();
        artifact.create_with_contents("artifact").unwrap();
        let readme = repo_root.join_components(&["dist", "README.md"]);
        readme.create_with_contents("notes").unwrap();
        let renamed_file = repo_root.join_components(&["dist", "NOTES.md"]);
        renamed_file.create_with_contents("notes").unwrap();
        let renamed_dir = repo_root.join_components(&["dist", "renamed-dir"]);
        renamed_dir.create_dir_all().unwrap();

        let (event_sender, source) = WatchSource::channel();
        let cookie_root = repo_root.join_components(&[".turbo", "cookies"]);
        cookie_root.create_dir_all().unwrap();
        let timeout = Duration::from_secs(2);
        let cookie_writer = CookieWriter::new(&cookie_root, timeout, source.clone());
        let glob_watcher = GlobWatcher::new(repo_root.clone(), cookie_writer, source);

        let hash = "artifact-hash".to_string();
        let include_globs = strings(&["dist/**/artifact.js"]);
        let glob_set = make_glob_set(include_globs.clone(), vec![]).unwrap();
        let candidates: HashSet<String> = include_globs.into_iter().collect();

        let (watch_res, ()) = tokio::join!(
            glob_watcher.watch_globs(hash.clone(), glob_set.clone(), timeout),
            emit_cookie_when_written(&event_sender, &cookie_root, 1),
        );
        watch_res.unwrap();

        readme.remove_file().unwrap();
        event_sender
            .send(Ok(Event::new(EventKind::Remove(RemoveKind::Any))
                .add_path(readme.as_std_path().to_owned())))
            .await
            .unwrap();
        let (changed_res, ()) = tokio::join!(
            glob_watcher.get_changed_globs(hash.clone(), candidates.clone(), timeout),
            emit_cookie_when_written(&event_sender, &cookie_root, 2),
        );
        assert!(
            changed_res.unwrap().is_empty(),
            "untyped removal of a nonmatching file must not invalidate the glob"
        );

        renamed_file.remove_file().unwrap();
        event_sender
            .send(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
                RenameMode::From,
            )))
            .add_path(renamed_file.as_std_path().to_owned())))
            .await
            .unwrap();
        let (changed_res, ()) = tokio::join!(
            glob_watcher.get_changed_globs(hash.clone(), candidates.clone(), timeout),
            emit_cookie_when_written(&event_sender, &cookie_root, 3),
        );
        assert!(
            changed_res.unwrap().is_empty(),
            "untyped rename-from of a nonmatching file must not invalidate the glob"
        );

        let nested_dir = repo_root.join_components(&["dist", "nested"]);
        nested_dir.remove_dir_all().unwrap();
        event_sender
            .send(Ok(Event::new(EventKind::Remove(RemoveKind::Any))
                .add_path(nested_dir.as_std_path().to_owned())))
            .await
            .unwrap();
        let (changed_res, ()) = tokio::join!(
            glob_watcher.get_changed_globs(hash.clone(), candidates.clone(), timeout),
            emit_cookie_when_written(&event_sender, &cookie_root, 4),
        );
        assert_eq!(
            changed_res.unwrap(),
            candidates,
            "untyped removal of a known directory must invalidate the glob"
        );

        let (watch_res, ()) = tokio::join!(
            glob_watcher.watch_globs(hash.clone(), glob_set.clone(), timeout),
            emit_cookie_when_written(&event_sender, &cookie_root, 5),
        );
        watch_res.unwrap();

        renamed_dir.remove_dir_all().unwrap();
        event_sender
            .send(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
                RenameMode::From,
            )))
            .add_path(renamed_dir.as_std_path().to_owned())))
            .await
            .unwrap();
        let (changed_res, ()) = tokio::join!(
            glob_watcher.get_changed_globs(hash.clone(), candidates.clone(), timeout),
            emit_cookie_when_written(&event_sender, &cookie_root, 6),
        );
        assert_eq!(
            changed_res.unwrap(),
            candidates,
            "untyped rename-from of a known directory must invalidate the glob"
        );

        let replaced_with_file = repo_root.join_components(&["dist", "renamed-dir"]);
        replaced_with_file
            .create_with_contents("now a file")
            .unwrap();
        let (watch_res, ()) = tokio::join!(
            glob_watcher.watch_globs(hash.clone(), glob_set, timeout),
            emit_cookie_when_written(&event_sender, &cookie_root, 7),
        );
        watch_res.unwrap();

        replaced_with_file.remove_file().unwrap();
        event_sender
            .send(Ok(Event::new(EventKind::Remove(RemoveKind::Any))
                .add_path(replaced_with_file.as_std_path().to_owned())))
            .await
            .unwrap();
        let (changed_res, ()) = tokio::join!(
            glob_watcher.get_changed_globs(hash, candidates, timeout),
            emit_cookie_when_written(&event_sender, &cookie_root, 8),
        );
        assert!(
            changed_res.unwrap().is_empty(),
            "untyped removal of a file replacing a former directory must not invalidate the glob"
        );
    }
}
