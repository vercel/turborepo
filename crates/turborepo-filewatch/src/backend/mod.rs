use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use notify::{Event, RecursiveMode, Watcher};
use tracing::warn;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, PathRelation};

use crate::WatchError;

pub(crate) mod ancestors;
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) mod recursive;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
pub(crate) mod active;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
pub(crate) mod active;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
pub(crate) mod active;
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
#[path = "fallback.rs"]
pub(crate) mod active;

pub(crate) const READINESS_COOKIE_NAME: &str = ".turbo-cookie";
pub(crate) const READINESS_COOKIE_TIMEOUT: Duration = Duration::from_millis(2000);

pub(crate) trait WatchHandle: Send {
    fn watch_path(&mut self, path: &Path, recursive_mode: RecursiveMode) -> notify::Result<()>;
    fn unwatch_path(&mut self, path: &Path) -> notify::Result<()>;
}

impl<T: Watcher + Send> WatchHandle for T {
    fn watch_path(&mut self, path: &Path, recursive_mode: RecursiveMode) -> notify::Result<()> {
        self.watch(path, recursive_mode)
    }

    fn unwatch_path(&mut self, path: &Path) -> notify::Result<()> {
        self.unwatch(path)
    }
}

pub(crate) fn allow_all_control_parents(
    _repo_root: &Path,
    _control: &Path,
    _parent: &Path,
) -> bool {
    true
}

pub(crate) fn validate_cookie_dir(
    root: &AbsoluteSystemPath,
    cookie_dir: &AbsoluteSystemPath,
) -> Result<(), WatchError> {
    if root == cookie_dir || root.relation_to_path(cookie_dir) != PathRelation::Parent {
        return Err(WatchError::Setup(format!(
            "Invalid cookie directory: {root} does not contain {cookie_dir}"
        )));
    }

    let relative = cookie_dir
        .as_std_path()
        .strip_prefix(root.as_std_path())
        .map_err(|_| {
            WatchError::Setup(format!(
                "Invalid cookie directory: {root} does not contain {cookie_dir}"
            ))
        })?;
    let mut current = root.as_std_path().to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(segment) = component else {
            return Err(WatchError::Setup(format!(
                "Invalid cookie directory: {cookie_dir} must be a descendant of {root}"
            )));
        };
        current.push(segment);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if is_link_like(&metadata) => {
                return Err(WatchError::Setup(format!(
                    "Invalid cookie directory: {cookie_dir} traverses symlink {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                break;
            }
            Err(error) => {
                return Err(WatchError::Setup(format!(
                    "failed to inspect cookie directory {cookie_dir}: {error}"
                )));
            }
        }
    }
    Ok(())
}

fn is_link_like(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn is_cookie_file(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == READINESS_COOKIE_NAME.to_ascii_lowercase()
        || lower
            .strip_suffix(".cookie")
            .is_some_and(|serial| serial.parse::<usize>().is_ok())
}

pub(crate) async fn prepare_cookie_dir(
    root: &AbsoluteSystemPath,
    cookie_dir: &AbsoluteSystemPath,
) -> Result<(), WatchError> {
    let root = root.to_owned();
    let cookie_dir = cookie_dir.to_owned();
    tokio::task::spawn_blocking(move || setup_cookie_dir(&root, &cookie_dir))
        .await
        .map_err(|error| WatchError::Setup(format!("cookie setup task failed: {error}")))?
}

fn setup_cookie_dir(
    root: &AbsoluteSystemPath,
    cookie_dir: &AbsoluteSystemPath,
) -> Result<(), WatchError> {
    tracing::debug!("setting up the cookie dir");
    validate_cookie_dir(root, cookie_dir)?;

    match std::fs::symlink_metadata(cookie_dir.as_std_path()) {
        Ok(metadata) => {
            if is_link_like(&metadata) || !metadata.is_dir() {
                return Err(WatchError::Setup(format!(
                    "failed to setup cookie dir {cookie_dir}: not a directory"
                )));
            }
            let entries = std::fs::read_dir(cookie_dir.as_std_path()).map_err(|e| {
                WatchError::Setup(format!("failed to clear cookie dir {cookie_dir}: {e}"))
            })?;
            for entry in entries {
                let entry = entry.map_err(|e| {
                    WatchError::Setup(format!("failed to clear cookie dir {cookie_dir}: {e}"))
                })?;
                let file_type = entry.file_type().map_err(|e| {
                    WatchError::Setup(format!("failed to clear cookie dir {cookie_dir}: {e}"))
                })?;
                if (file_type.is_file() || file_type.is_symlink())
                    && is_cookie_file(&entry.file_name())
                {
                    std::fs::remove_file(entry.path()).map_err(|e| {
                        WatchError::Setup(format!("failed to clear cookie dir {cookie_dir}: {e}"))
                    })?;
                }
            }
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(error) => {
            return Err(WatchError::Setup(format!(
                "failed to setup cookie dir {cookie_dir}: {error}"
            )));
        }
    }

    cookie_dir
        .create_dir_all()
        .map_err(|e| WatchError::Setup(format!("failed to setup cookie dir {cookie_dir}: {e}")))?;
    Ok(())
}

pub(crate) fn write_readiness_cookie(
    cookie_dir: &AbsoluteSystemPath,
) -> Result<AbsoluteSystemPathBuf, WatchError> {
    let cookie_path = cookie_dir.join_component(READINESS_COOKIE_NAME);
    cookie_path
        .create_with_contents("cookie")
        .map_err(|e| WatchError::Setup(format!("failed to write cookie to {cookie_path}: {e}")))?;
    Ok(cookie_path)
}

pub(crate) fn is_cookie_event(event: &Event, cookie_path: &AbsoluteSystemPath) -> bool {
    event
        .paths
        .iter()
        .any(|path| path.as_path() == cookie_path.as_std_path())
}

pub(crate) fn remove_readiness_cookie(cookie_path: &AbsoluteSystemPath) {
    if let Err(e) = cookie_path.remove_file() {
        warn!("failed to remove cookie file {e}");
    }
}

pub(crate) fn is_not_found(err: &notify::Error) -> bool {
    if let notify::ErrorKind::Io(ref io_err) = err.kind {
        io_err.kind() == std::io::ErrorKind::NotFound
    } else {
        false
    }
}

pub(crate) fn is_missing_watch(err: &notify::Error) -> bool {
    // A backend or another reconciliation pass may already have removed the
    // watch. Only cleanup is idempotent; watch registration must still fail.
    matches!(err.kind, notify::ErrorKind::WatchNotFound) || is_not_found(err)
}

pub(crate) fn add_control_watches<W: WatchHandle>(
    repo_root: &Path,
    controls: &[PathBuf],
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
    include_in_root: bool,
    allow_parent: impl Fn(&Path, &Path, &Path) -> bool,
) -> Result<(), WatchError> {
    for parent in control_watch_parents(repo_root, controls, include_in_root, allow_parent) {
        if parent.is_dir() && watched.insert(parent.to_owned()) {
            watcher.watch_path(&parent, RecursiveMode::NonRecursive)?;
        }
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconcile_control_watches<W: WatchHandle>(
    repo_root: &Path,
    previous_controls: &[PathBuf],
    current_controls: &[PathBuf],
    watcher: &mut W,
    watched: &mut HashSet<PathBuf>,
    include_in_root: bool,
    allow_parent: impl Fn(&Path, &Path, &Path) -> bool,
    is_owned_elsewhere: impl Fn(&Path) -> bool,
) -> Result<(), WatchError> {
    let (additions, removals) = control_watch_changes(
        repo_root,
        previous_controls,
        current_controls,
        watched,
        include_in_root,
        allow_parent,
        is_owned_elsewhere,
    );

    for parent in additions {
        watcher.watch_path(&parent, RecursiveMode::NonRecursive)?;
        watched.insert(parent);
    }
    for stale in removals {
        match watcher.unwatch_path(&stale) {
            Ok(()) => {
                watched.remove(&stale);
            }
            Err(error) if is_missing_watch(&error) => {
                watched.remove(&stale);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn control_watch_changes(
    repo_root: &Path,
    previous_controls: &[PathBuf],
    current_controls: &[PathBuf],
    watched: &HashSet<PathBuf>,
    include_in_root: bool,
    allow_parent: impl Fn(&Path, &Path, &Path) -> bool,
    is_owned_elsewhere: impl Fn(&Path) -> bool,
) -> (HashSet<PathBuf>, HashSet<PathBuf>) {
    let previous =
        control_watch_parents(repo_root, previous_controls, include_in_root, &allow_parent);
    let current =
        control_watch_parents(repo_root, current_controls, include_in_root, &allow_parent);
    let additions = current
        .iter()
        .filter(|parent| parent.is_dir() && !watched.contains(*parent))
        .cloned()
        .collect();
    let removals = previous
        .difference(&current)
        .filter(|stale| watched.contains(*stale) && !is_owned_elsewhere(stale))
        .cloned()
        .collect();
    (additions, removals)
}

pub(crate) fn control_watch_parents(
    repo_root: &Path,
    controls: &[PathBuf],
    include_in_root: bool,
    allow_parent: impl Fn(&Path, &Path, &Path) -> bool,
) -> HashSet<PathBuf> {
    controls
        .iter()
        .filter_map(|control| {
            let parent = control.parent()?;
            if !include_in_root && parent.starts_with(repo_root) {
                return None;
            }
            if !allow_parent(repo_root, control, parent) {
                return None;
            }
            Some(parent.to_owned())
        })
        .collect()
}
