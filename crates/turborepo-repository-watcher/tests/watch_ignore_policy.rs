#![allow(clippy::unwrap_used, clippy::expect_used)]
#![allow(clippy::disallowed_methods)]

use std::{path::Path, sync::Arc, time::Duration};

use notify::{Event, EventKind, event::ModifyKind};
use turbopath::AbsoluteSystemPathBuf;
use turborepo_filewatch::{WatchScope, WatchSource};
use turborepo_repository_watcher::RepositoryIgnore;

fn temp_repo() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path())
        .unwrap()
        .to_realpath()
        .unwrap();
    (tmp, root)
}

fn git_init(root: &Path) {
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success(), "git init failed");
}

fn modify_event(path: &Path) -> Event {
    Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.to_path_buf())
}

#[tokio::test]
async fn inherited_gitignore_refreshes_snapshot_before_invalidating_consumers() {
    let (_tmp, worktree) = temp_repo();
    let repo_root = worktree.join_components(&["nested", "turbo"]);
    repo_root.create_dir_all().unwrap();
    git_init(worktree.as_std_path());
    let inherited = worktree.join_components(&["nested", ".gitignore"]);
    inherited.create_with_contents("before.txt\n").unwrap();
    let before = repo_root.join_component("before.txt");
    before.create_with_contents("before").unwrap();
    let after = repo_root.join_component("after.txt");
    after.create_with_contents("after").unwrap();

    let repository_ignore = Arc::new(RepositoryIgnore::new(repo_root.as_std_path()));
    let (sender, source) = WatchSource::channel_with_ignore(repository_ignore.clone());
    assert!(source.repository_ignore::<RepositoryIgnore>().is_some());
    assert!(!repository_ignore.is_relevant(before.as_std_path(), false));
    assert!(repository_ignore.is_relevant(after.as_std_path(), false));

    let mut subscription = source.subscribe(WatchScope::all()).await.unwrap();
    inherited.create_with_contents("after.txt\n").unwrap();
    sender
        .send(Ok(modify_event(inherited.as_std_path())))
        .await
        .unwrap();

    let invalidation = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(invalidation.is_invalidation());
    assert!(
        repository_ignore.is_relevant(before.as_std_path(), false),
        "the refreshed snapshot must drop the removed inherited rule"
    );
    assert!(
        !repository_ignore.is_relevant(after.as_std_path(), false),
        "the refreshed snapshot must apply the new inherited rule"
    );
}

#[tokio::test]
async fn in_root_gitignore_refreshes_snapshot_without_invalidating_consumers() {
    let (_tmp, repo_root) = temp_repo();
    git_init(repo_root.as_std_path());
    let root_ignore = repo_root.join_component(".gitignore");
    root_ignore.create_with_contents("ignored.txt\n").unwrap();
    let ignored = repo_root.join_component("ignored.txt");
    ignored.create_with_contents("ignored").unwrap();
    let kept = repo_root.join_component("kept.txt");
    kept.create_with_contents("kept").unwrap();

    let repository_ignore = Arc::new(RepositoryIgnore::new(repo_root.as_std_path()));
    let (sender, source) = WatchSource::channel_with_ignore(repository_ignore.clone());
    assert!(!repository_ignore.is_relevant(ignored.as_std_path(), false));
    assert!(repository_ignore.is_relevant(kept.as_std_path(), false));

    let mut subscription = source.subscribe(WatchScope::all()).await.unwrap();
    root_ignore.create_with_contents("kept.txt\n").unwrap();
    sender
        .send(Ok(modify_event(root_ignore.as_std_path())))
        .await
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(event.paths, vec![root_ignore.as_std_path().to_path_buf()]);
    assert!(repository_ignore.is_relevant(ignored.as_std_path(), false));
    assert!(!repository_ignore.is_relevant(kept.as_std_path(), false));
}
