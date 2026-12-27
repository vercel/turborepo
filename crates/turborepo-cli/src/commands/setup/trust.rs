//! CLI-facing trust helpers. Unit tests in this crate must name a fixture tool
//! store; a normal binary resolves the user's store as usual.

use std::path::Path;

pub(crate) use turborepo_setup_engine::trust::TrustStore;
#[cfg(test)]
pub(crate) use turborepo_setup_engine::trust::live;
use turborepo_tool_install::UserStore;

pub(crate) fn user_store(
    fixture: Option<&Path>,
    root: &Path,
) -> Result<UserStore, turborepo_tool_install::Error> {
    match fixture {
        Some(path) => UserStore::at(path, root),
        #[cfg(test)]
        None => Err(turborepo_tool_install::Error::NoStore),
        #[cfg(not(test))]
        None => turborepo_setup_engine::trust::user_store(None, root),
    }
}

pub(crate) fn existing_user_store(
    fixture: Option<&Path>,
    root: &Path,
) -> Result<Option<UserStore>, turborepo_tool_install::Error> {
    match fixture {
        Some(path) => UserStore::existing(path, root),
        #[cfg(test)]
        None => Err(turborepo_tool_install::Error::NoStore),
        #[cfg(not(test))]
        None => turborepo_setup_engine::trust::existing_user_store(None, root),
    }
}

/// Whether `root` has a `turbo setup --no-lock` record in the tool store
/// (`store`, else the user's): a routing hint, never authorization.
pub(crate) fn records_clone_local(root: &Path, store: Option<&Path>) -> std::io::Result<bool> {
    let root = root.canonicalize()?;
    let Some(store) = existing_user_store(store, &root).map_err(std::io::Error::other)? else {
        return Ok(false);
    };
    Ok(TrustStore::new(&store, &root)?
        .clone_local_selection()?
        .is_some())
}
