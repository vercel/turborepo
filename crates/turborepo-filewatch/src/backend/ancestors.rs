use notify::{Event, EventKind, RecursiveMode};
use turbopath::{AbsoluteSystemPath, PathRelation};

use crate::{WatchError, backend::WatchHandle};

pub(crate) fn filter_relevant(root: &AbsoluteSystemPath, event: &mut Event) {
    let is_modify_existing = matches!(event.kind, EventKind::Remove(_) | EventKind::Modify(_));

    event.paths.retain_mut(|path| {
        let Ok(abs_path) = <&AbsoluteSystemPath>::try_from(path.as_path()) else {
            return false;
        };
        match root.relation_to_path(abs_path) {
            PathRelation::Divergent => false,
            PathRelation::Parent => true,
            PathRelation::Child => {
                if is_modify_existing {
                    root.as_std_path().clone_into(path);
                }
                true
            }
        }
    })
}

fn is_permission_denied(result: &Result<(), notify::Error>) -> bool {
    if let Err(err) = result {
        if let notify::ErrorKind::Io(io_err) = &err.kind {
            matches!(io_err.kind(), std::io::ErrorKind::PermissionDenied)
        } else {
            false
        }
    } else {
        false
    }
}

pub(crate) fn watch_parents<W: WatchHandle>(
    root: &AbsoluteSystemPath,
    watcher: &mut W,
) -> Result<(), WatchError> {
    let mut current = root;
    while let Some(parent) = current.parent() {
        current = parent;
        let watch_result = watcher.watch_path(current.as_std_path(), RecursiveMode::NonRecursive);
        if is_permission_denied(&watch_result) {
            // Hitting permission denied near filesystem roots is expected.
            break;
        }
        watch_result?;
    }
    Ok(())
}
