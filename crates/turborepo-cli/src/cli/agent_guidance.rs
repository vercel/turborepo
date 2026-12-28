use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const BEGIN_MARKER: &str = "<!-- BEGIN:turborepo-agent-rules -->";
const END_MARKER: &str = "<!-- END:turborepo-agent-rules -->";
const MANAGED_BLOCK: &str = r#"<!-- BEGIN:turborepo-agent-rules -->

# This is NOT the Turborepo you know

Turborepo configuration, task behavior, and CLI commands can vary between installed versions and may differ from your training data. Resolve the `turbo` package from this file's directory or relevant workspace; in monorepos, it may not be visible from the repository root. For example, run `node -p "require.resolve('turbo/package.json')"` from a workspace that depends on `turbo`.

Read `docs/README.md` inside that installed package first, then read the relevant pages from its `docs/` directory before changing Turborepo configuration or commands. Heed deprecation notices. These bundled docs match the installed package version and are available without network access.

This block is written and re-added by `turbo` before repository-scoped commands when an AI agent is detected. In the Turborepo source repository, its template is defined in `crates/turborepo-cli/src/cli/agent_guidance.rs`. Removing the managed block while updates are enabled means a later qualifying invocation will add it again. Set `"agentGuidance": true` in the root `turbo.json` or `turbo.jsonc` to opt in; this does not remove an existing block. Keep the block committed with your work to avoid an uncommitted change on the next agent invocation.
<!-- END:turborepo-agent-rules -->"#;

static TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum MaintenanceStatus {
    Skipped,
    MissingDocs,
    Updated,
    Unchanged,
    MalformedMarkers,
    ConcurrentEdit,
    Locked,
    /// `AGENTS.md` is a symlink whose target is outside the repository root.
    OutsideRepository,
    /// `AGENTS.md` resolves inside a Git administrative directory.
    GitMetadata,
}

/// Update the managed guidance only when an agent is detected and the root
/// configuration has not opted out. The package docs are located relative to
/// the selected CLI binary, which works for both nested installs and pnpm's
/// virtual store layout.
pub(super) fn maintain(
    repo_root: &Path,
    executable: &Path,
    agent_detected: bool,
    enabled: bool,
) -> io::Result<MaintenanceStatus> {
    if !agent_detected || !enabled {
        return Ok(MaintenanceStatus::Skipped);
    }

    if find_bundled_docs_index(executable).is_none() {
        return Ok(MaintenanceStatus::MissingDocs);
    }

    upsert(repo_root)
}

fn find_bundled_docs_index(executable: &Path) -> Option<PathBuf> {
    for ancestor in executable.ancestors() {
        let candidates = [
            ancestor.join("docs/README.md"),
            ancestor.join("turbo/docs/README.md"),
        ];
        if let Some(path) = candidates.into_iter().find(|path| path.is_file()) {
            return Some(path);
        }
    }
    None
}

fn upsert(repo_root: &Path) -> io::Result<MaintenanceStatus> {
    let lock_path = repo_root.join(".turborepo-agent-guidance.lock");
    let mut lock = pidlock::Pidlock::new(lock_path);
    match lock.acquire() {
        Ok(()) => {}
        Err(
            pidlock::PidlockError::AlreadyOwned
            | pidlock::PidlockError::LockExists(_)
            | pidlock::PidlockError::File(pidlock::PidFileError::Invalid { .. }),
        ) => {
            // Pidlock creates the lock file before writing its PID. An invalid
            // PID can mean another invocation is still initializing the lock.
            // This update is best-effort, so defer without assuming the writer
            // will finish within a fixed retry deadline or removing its lock.
            return Ok(MaintenanceStatus::Locked);
        }
        Err(error) => {
            return Err(io::Error::other(format!(
                "failed to acquire the agent-guidance lock: {error}"
            )));
        }
    }

    // Resolve a symlinked AGENTS.md so the temp file replaces its target
    // instead of the link itself.
    let repo_root = fs::canonicalize(repo_root)?;
    let agents_path = repo_root.join("AGENTS.md");
    let agents_path = match fs::canonicalize(&agents_path) {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A dangling link must still be created through, not replaced.
            match fs::read_link(&agents_path) {
                Ok(target) => {
                    let lexical = normalize_lexically(&repo_root.join(target));
                    // The parent directory may itself be a symlink leaving the
                    // repository, so resolve it before the containment check.
                    match (lexical.parent(), lexical.file_name()) {
                        (Some(parent), Some(name)) => fs::canonicalize(parent)
                            .map(|parent| parent.join(name))
                            .unwrap_or(lexical),
                        _ => lexical,
                    }
                }
                Err(_) => agents_path,
            }
        }
        Err(error) => return Err(error),
    };
    // Never edit, or create, a file outside the repository on behalf of a link.
    if !agents_path.starts_with(&repo_root) {
        return Ok(MaintenanceStatus::OutsideRepository);
    }
    // Never overwrite clone-private Git state such as `.git/config`.
    if is_git_metadata_path(&repo_root, &agents_path) {
        return Ok(MaintenanceStatus::GitMetadata);
    }
    let original = match fs::read_to_string(&agents_path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };

    let updated = match upsert_managed_block(original.as_deref()) {
        Ok(Some(contents)) => contents,
        Ok(None) => return Ok(MaintenanceStatus::Unchanged),
        Err(()) => return Ok(MaintenanceStatus::MalformedMarkers),
    };

    let temp_path = write_temp_file(&agents_path, &updated, original.as_deref())?;

    // Do not replace the file if another editor changed it after we read it.
    // All turbo invocations additionally share the pid lock above.
    match replace_if_unchanged(&agents_path, &temp_path, original.as_deref()) {
        Ok(true) => Ok(MaintenanceStatus::Updated),
        Ok(false) => {
            let _ = fs::remove_file(&temp_path);
            Ok(MaintenanceStatus::ConcurrentEdit)
        }
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            Err(error)
        }
    }
}

fn is_git_metadata_path(repo_root: &Path, path: &Path) -> bool {
    let has_git_component = path.strip_prefix(repo_root).ok().is_some_and(|relative| {
        relative.components().any(|component| {
            matches!(
                component,
                Component::Normal(name) if name.to_string_lossy().eq_ignore_ascii_case(".git")
            )
        })
    });
    if has_git_component {
        return true;
    }
    fs::canonicalize(repo_root.join(".git")).is_ok_and(|git_dir| path.starts_with(git_dir))
}

/// Removes `.` and resolves `..` components without touching the filesystem,
/// for a path whose final component may not exist yet.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized
}

fn replace_if_unchanged(
    agents_path: &Path,
    temp_path: &Path,
    original: Option<&str>,
) -> io::Result<bool> {
    let current = match fs::read_to_string(agents_path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if current.as_deref() != original {
        return Ok(false);
    }
    fs::rename(temp_path, agents_path)?;
    Ok(true)
}

fn upsert_managed_block(existing: Option<&str>) -> Result<Option<String>, ()> {
    let Some(existing) = existing else {
        return Ok(Some(format!("{MANAGED_BLOCK}\n")));
    };

    let starts = existing.match_indices(BEGIN_MARKER).collect::<Vec<_>>();
    let ends = existing.match_indices(END_MARKER).collect::<Vec<_>>();
    let managed_range = match (starts.as_slice(), ends.as_slice()) {
        ([], []) => None,
        ([(start, begin)], [(end, finish)]) if start < end => Some(*start..(*end + finish.len())),
        _ => return Err(()),
    };

    if let Some(range) = managed_range {
        if &existing[range.clone()] == MANAGED_BLOCK {
            return Ok(None);
        }
        let mut updated = existing.to_owned();
        updated.replace_range(range, MANAGED_BLOCK);
        return Ok(Some(updated));
    }

    let separator = if existing.is_empty() || existing.ends_with("\n\n") {
        ""
    } else if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    Ok(Some(format!("{existing}{separator}{MANAGED_BLOCK}\n")))
}

fn write_temp_file(
    agents_path: &Path,
    contents: &str,
    original: Option<&str>,
) -> io::Result<PathBuf> {
    let Some(parent) = agents_path.parent() else {
        return Err(io::Error::other("AGENTS.md has no parent directory"));
    };
    let permissions = match original {
        Some(_) => Some(fs::metadata(agents_path)?.permissions()),
        None => None,
    };

    loop {
        let id = TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(".AGENTS.md.{}.{}.tmp", std::process::id(), id));
        let mut file = match create_temp_file(&temp_path, permissions.is_some()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };

        let result = (|| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            if let Some(permissions) = &permissions {
                file.set_permissions(permissions.clone())?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
        return Ok(temp_path);
    }
}

fn create_temp_file(temp_path: &Path, private: bool) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Existing guidance may be private; stage it where other local users
        // cannot read it before the original mode is restored.
        if private {
            options.mode(0o600);
        }
    }
    #[cfg(not(unix))]
    let _ = private;
    options.open(temp_path)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::Path,
        sync::{Arc, Barrier},
        thread,
    };

    use tempfile::TempDir;

    use super::{
        BEGIN_MARKER, END_MARKER, MANAGED_BLOCK, MaintenanceStatus, create_temp_file,
        find_bundled_docs_index, maintain, replace_if_unchanged, upsert,
    };

    fn install_docs(root: &Path) -> std::path::PathBuf {
        let executable = root.join("node_modules/@turbo/darwin-arm64/bin/turbo");
        let docs = root.join("node_modules/turbo/docs");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("README.md"), "# Docs\n").unwrap();
        executable
    }

    #[test]
    fn resolves_docs_from_nested_package_install() {
        let temp = TempDir::new().unwrap();
        let executable = install_docs(temp.path());

        assert_eq!(
            find_bundled_docs_index(&executable),
            Some(temp.path().join("node_modules/turbo/docs/README.md"))
        );
    }

    #[test]
    fn does_not_touch_files_without_agent_or_when_opted_out() {
        let temp = TempDir::new().unwrap();
        let executable = install_docs(temp.path());
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();

        assert_eq!(
            maintain(&root, &executable, false, true).unwrap(),
            MaintenanceStatus::Skipped
        );
        assert_eq!(
            maintain(&root, &executable, true, false).unwrap(),
            MaintenanceStatus::Skipped
        );
        assert!(!root.join("AGENTS.md").exists());
    }

    #[test]
    fn skips_when_bundled_docs_are_missing() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();

        assert_eq!(
            maintain(&root, Path::new("/no/installed/turbo"), true, true).unwrap(),
            MaintenanceStatus::MissingDocs
        );
        assert!(!root.join("AGENTS.md").exists());
    }

    #[test]
    fn creates_file_and_preserves_user_content_and_other_blocks() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let agents = root.join("AGENTS.md");
        let user_content = "# Project rules\n\n<!-- BEGIN:nextjs-agent-rules -->\nNext.js\n<!-- \
                            END:nextjs-agent-rules -->\n";
        fs::write(&agents, user_content).unwrap();

        assert_eq!(upsert(root).unwrap(), MaintenanceStatus::Updated);
        let updated = fs::read_to_string(&agents).unwrap();
        assert!(updated.starts_with(user_content));
        assert!(updated.contains(MANAGED_BLOCK));

        let empty = TempDir::new().unwrap();
        assert_eq!(upsert(empty.path()).unwrap(), MaintenanceStatus::Updated);
        assert_eq!(
            fs::read_to_string(empty.path().join("AGENTS.md")).unwrap(),
            format!("{MANAGED_BLOCK}\n")
        );
    }

    #[test]
    fn updates_only_its_managed_block() {
        let temp = TempDir::new().unwrap();
        let agents = temp.path().join("AGENTS.md");
        let previous = "# Keep this\n\n<!-- BEGIN:turborepo-agent-rules -->\nold \
                        instructions\n<!-- END:turborepo-agent-rules -->\n\n<!-- BEGIN:other-tool \
                        -->\nkeep me\n<!-- END:other-tool -->\n";
        fs::write(&agents, previous).unwrap();

        assert_eq!(upsert(temp.path()).unwrap(), MaintenanceStatus::Updated);
        let updated = fs::read_to_string(agents).unwrap();
        assert!(updated.starts_with("# Keep this\n\n"));
        assert!(updated.contains(MANAGED_BLOCK));
        assert!(
            updated.ends_with("\n\n<!-- BEGIN:other-tool -->\nkeep me\n<!-- END:other-tool -->\n")
        );
    }

    #[test]
    fn leaves_matching_file_and_mtime_unchanged() {
        let temp = TempDir::new().unwrap();
        let agents = temp.path().join("AGENTS.md");
        fs::write(&agents, format!("{MANAGED_BLOCK}\n")).unwrap();
        let before = fs::metadata(&agents).unwrap().modified().unwrap();

        assert_eq!(upsert(temp.path()).unwrap(), MaintenanceStatus::Unchanged);
        assert_eq!(fs::metadata(&agents).unwrap().modified().unwrap(), before);
    }

    #[test]
    fn malformed_or_duplicated_markers_are_left_untouched() {
        for contents in [
            format!("{BEGIN_MARKER}\nmissing end"),
            format!("{END_MARKER}\nmissing begin"),
            format!("{MANAGED_BLOCK}\n{MANAGED_BLOCK}"),
            format!("{END_MARKER}\n{BEGIN_MARKER}"),
        ] {
            let temp = TempDir::new().unwrap();
            let agents = temp.path().join("AGENTS.md");
            fs::write(&agents, &contents).unwrap();

            assert_eq!(
                upsert(temp.path()).unwrap(),
                MaintenanceStatus::MalformedMarkers
            );
            assert_eq!(fs::read_to_string(agents).unwrap(), contents);
        }
    }

    #[test]
    fn skips_incomplete_or_invalid_locks_without_touching_files() {
        for contents in ["", "not a PID"] {
            let temp = TempDir::new().unwrap();
            let agents = temp.path().join("AGENTS.md");
            let lock_path = temp.path().join(".turborepo-agent-guidance.lock");
            let user_content = "# Project rules\n";
            fs::write(&agents, user_content).unwrap();
            fs::write(&lock_path, contents).unwrap();

            assert_eq!(upsert(temp.path()).unwrap(), MaintenanceStatus::Locked);
            assert_eq!(fs::read_to_string(&agents).unwrap(), user_content);
            assert_eq!(fs::read_to_string(&lock_path).unwrap(), contents);

            fs::remove_file(&lock_path).unwrap();
            assert_eq!(upsert(temp.path()).unwrap(), MaintenanceStatus::Updated);
        }
    }

    #[test]
    fn concurrent_invocations_preserve_a_single_complete_block() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().to_owned();
        let barrier = Arc::new(Barrier::new(8));
        let handles = (0..8)
            .map(|_| {
                let root = root.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    upsert(&root).unwrap()
                })
            })
            .collect::<Vec<_>>();
        // Join every worker before asserting so a failure cannot drop the
        // temporary directory while other workers are still using it.
        let results = handles
            .into_iter()
            .map(|handle| handle.join())
            .collect::<Vec<_>>();
        let statuses = results.into_iter().map(Result::unwrap).collect::<Vec<_>>();
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == MaintenanceStatus::Updated)
                .count(),
            1
        );
        for status in statuses {
            assert!(
                matches!(
                    status,
                    MaintenanceStatus::Updated
                        | MaintenanceStatus::Unchanged
                        | MaintenanceStatus::Locked
                ),
                "unexpected maintenance status: {status:?}"
            );
        }

        let contents = fs::read_to_string(root.join("AGENTS.md")).unwrap();
        assert_eq!(contents.matches(BEGIN_MARKER).count(), 1);
        assert_eq!(contents.matches(END_MARKER).count(), 1);
        assert!(contents.contains(MANAGED_BLOCK));
    }

    #[test]
    fn does_not_replace_file_changed_during_write() {
        let temp = TempDir::new().unwrap();
        let agents = temp.path().join("AGENTS.md");
        let temp_file = temp.path().join(".AGENTS.md.tmp");
        fs::write(&agents, "initial content").unwrap();
        fs::write(&temp_file, "generated content").unwrap();
        fs::write(&agents, "user edit").unwrap();

        assert!(!replace_if_unchanged(&agents, &temp_file, Some("initial content")).unwrap());
        assert_eq!(fs::read_to_string(agents).unwrap(), "user edit");
    }

    #[cfg(unix)]
    #[test]
    fn creates_private_staging_file_before_writing() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let staged = temp.path().join(".AGENTS.md.tmp");
        let _file = create_temp_file(&staged, true).unwrap();

        assert_eq!(
            fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn preserves_symlinked_agents_file() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let claude = root.join("CLAUDE.md");
        let agents = root.join("AGENTS.md");
        fs::write(&claude, "# Project rules\n").unwrap();
        std::os::unix::fs::symlink("CLAUDE.md", &agents).unwrap();

        assert_eq!(upsert(root).unwrap(), MaintenanceStatus::Updated);
        assert!(
            fs::symlink_metadata(&agents)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let updated = fs::read_to_string(&claude).unwrap();
        assert!(updated.starts_with("# Project rules\n"));
        assert!(updated.contains(MANAGED_BLOCK));
    }

    #[cfg(unix)]
    #[test]
    fn preserves_mode_and_directory_of_cross_directory_symlink() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let docs = root.join("docs");
        fs::create_dir(&docs).unwrap();
        let target = docs.join("CLAUDE.md");
        fs::write(&target, "# Project rules\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        let agents = root.join("AGENTS.md");
        std::os::unix::fs::symlink("docs/CLAUDE.md", &agents).unwrap();

        assert_eq!(upsert(root).unwrap(), MaintenanceStatus::Updated);
        assert!(
            fs::symlink_metadata(&agents)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(fs::read_to_string(&target).unwrap().contains(MANAGED_BLOCK));
        for dir in [root, docs.as_path()] {
            assert!(!fs::read_dir(dir).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            }));
        }
    }

    #[cfg(unix)]
    #[test]
    fn creates_through_dangling_symlink() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let agents = root.join("AGENTS.md");
        std::os::unix::fs::symlink("CLAUDE.md", &agents).unwrap();

        assert_eq!(upsert(root).unwrap(), MaintenanceStatus::Updated);
        assert!(
            fs::symlink_metadata(&agents)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::read_to_string(root.join("CLAUDE.md"))
                .unwrap()
                .contains(MANAGED_BLOCK)
        );
    }

    #[cfg(unix)]
    #[test]
    fn leaves_a_symlink_to_a_file_outside_the_repository_alone() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        let outside = temp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        let target = outside.join("shared.md");
        fs::write(&target, "# Shared\n").unwrap();
        let agents = root.join("AGENTS.md");
        std::os::unix::fs::symlink(&target, &agents).unwrap();

        assert_eq!(upsert(&root).unwrap(), MaintenanceStatus::OutsideRepository);
        assert!(fs::symlink_metadata(&agents).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "# Shared\n");
    }

    #[cfg(unix)]
    #[test]
    fn does_not_create_through_a_dangling_symlink_leaving_the_repository() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        let agents = root.join("AGENTS.md");
        std::os::unix::fs::symlink("../created-outside.md", &agents).unwrap();

        assert_eq!(upsert(&root).unwrap(), MaintenanceStatus::OutsideRepository);
        assert!(fs::symlink_metadata(&agents).unwrap().is_symlink());
        assert!(!temp.path().join("created-outside.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn creates_through_a_dangling_symlink_whose_parent_components_stay_inside() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("docs")).unwrap();
        let agents = root.join("AGENTS.md");
        std::os::unix::fs::symlink("docs/../CLAUDE.md", &agents).unwrap();

        assert_eq!(upsert(root).unwrap(), MaintenanceStatus::Updated);
        assert!(fs::symlink_metadata(&agents).unwrap().is_symlink());
        assert!(
            fs::read_to_string(root.join("CLAUDE.md"))
                .unwrap()
                .contains(MANAGED_BLOCK)
        );
    }

    #[cfg(unix)]
    #[test]
    fn leaves_git_metadata_untouched_through_a_symlink() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        let git = root.join(".git");
        fs::create_dir_all(&git).unwrap();
        let config = git.join("config");
        let original = "[core]\n\trepositoryformatversion = 0\n";
        fs::write(&config, original).unwrap();
        let agents = root.join("AGENTS.md");
        std::os::unix::fs::symlink(".git/config", &agents).unwrap();

        assert_eq!(upsert(&root).unwrap(), MaintenanceStatus::GitMetadata);
        assert!(fs::symlink_metadata(&agents).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
        assert!(!fs::read_dir(&git).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }

    #[cfg(unix)]
    #[test]
    fn leaves_worktree_git_file_untouched_through_a_symlink() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        let git_file = root.join(".git");
        let original = "gitdir: /somewhere/else\n";
        fs::write(&git_file, original).unwrap();
        let agents = root.join("AGENTS.md");
        std::os::unix::fs::symlink(".git", &agents).unwrap();

        assert_eq!(upsert(&root).unwrap(), MaintenanceStatus::GitMetadata);
        assert_eq!(fs::read_to_string(&git_file).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn leaves_git_metadata_untouched_when_git_directory_is_a_link() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        let git = root.join("git-admin");
        fs::create_dir(&git).unwrap();
        let config = git.join("config");
        let original = "[core]\n\trepositoryformatversion = 0\n";
        fs::write(&config, original).unwrap();
        std::os::unix::fs::symlink("git-admin", root.join(".git")).unwrap();
        let agents = root.join("AGENTS.md");
        std::os::unix::fs::symlink(".git/config", &agents).unwrap();

        assert_eq!(upsert(&root).unwrap(), MaintenanceStatus::GitMetadata);
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn does_not_create_through_a_dangling_symlink_via_a_directory_link_outside() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        let outside = temp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("docs")).unwrap();
        let agents = root.join("AGENTS.md");
        std::os::unix::fs::symlink("docs/CLAUDE.md", &agents).unwrap();

        assert_eq!(upsert(&root).unwrap(), MaintenanceStatus::OutsideRepository);
        assert!(!outside.join("CLAUDE.md").exists());
    }

    #[test]
    fn write_failures_leave_non_file_targets_untouched() {
        let temp = TempDir::new().unwrap();
        let agents = temp.path().join("AGENTS.md");
        fs::create_dir(&agents).unwrap();

        assert!(upsert(temp.path()).is_err());
        assert!(agents.is_dir());
    }

    #[test]
    fn managed_template_matches_versioned_docs_guidance_without_network_links() {
        assert!(MANAGED_BLOCK.contains("# This is NOT the Turborepo you know"));
        assert!(MANAGED_BLOCK.contains("docs/README.md"));
        assert!(MANAGED_BLOCK.contains("agent_guidance.rs"));
        assert!(MANAGED_BLOCK.contains("agentGuidance\": true"));
        assert!(!MANAGED_BLOCK.contains("https://"));
    }
}
