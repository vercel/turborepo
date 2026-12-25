//! Removal of tool store entries no repository uses. Best effort: nothing here
//! can fail `turbo setup`.

use std::{collections::BTreeSet, time::SystemTime};

use turborepo_tool_install::UserStore;

/// Reclaims after a run that installed at least one tree. Warm and offline
/// runs do not grow the store, so neither removes from it.
pub(super) fn after_growth(
    store: &UserStore,
    installed: &BTreeSet<String>,
    offline: bool,
    now: SystemTime,
) {
    if offline || installed.is_empty() {
        return;
    }
    let Some(live) = super::trust::live(store) else {
        tracing::debug!("kept every managed tool: a setup record cannot be read");
        return;
    };
    match store.reclaim(&live, now) {
        Ok(_) => {}
        Err(error) => tracing::debug!("kept every managed tool: {error}"),
    }
}
