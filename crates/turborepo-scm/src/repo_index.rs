use tracing::{debug, trace};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, RelativeUnixPathBuf};

use crate::{
    Error, GitHashes, GitRepo, IgnoreSnapshot, OidHash,
    git_path::{UnsupportedGitPath, parse_git_path, parse_path, path_to_git_path_bytes},
    ls_tree::SortedGitHashes,
    status::RepoStatusEntry,
};

/// Pre-computed repo-wide git index that caches file hashes and working-tree
/// status so they can be filtered per-package without spawning additional
/// subprocesses.
///
/// Both collections are sorted by path so that per-package lookups can use
/// `partition_point` (binary search) for range queries. This gives O(log n)
/// lookup cost with good cache locality on contiguous memory.
pub struct RepoGitIndex {
    root: AbsoluteSystemPathBuf,
    ls_tree_hashes: SortedGitHashes,
    status_entries: Vec<RepoStatusEntry>,
    tracked_symlinks: Vec<RelativeUnixPathBuf>,
    untracked_symlinks: Vec<RelativeUnixPathBuf>,
    unsupported_paths: Vec<UnsupportedGitPath>,
    untracked_entries_populated: bool,
    diff_skip_blocked: bool,
    eol_sensitive: bool,
    cache_tree_root: Option<String>,
}

impl RepoGitIndex {
    pub(crate) fn root(&self) -> &AbsoluteSystemPath {
        &self.root
    }

    #[tracing::instrument(skip(git))]
    pub(crate) fn new(git: &GitRepo) -> Result<Self, Error> {
        let mut index = Self::new_tracked(git)?;
        index.populate_all_untracked(git)?;
        Ok(index)
    }

    #[tracing::instrument(skip(git))]
    pub(crate) fn new_tracked(git: &GitRepo) -> Result<Self, Error> {
        Self::new_from_gix_index(git)
    }

    #[tracing::instrument(skip(git))]
    fn new_from_gix_index(git: &GitRepo) -> Result<Self, Error> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let git_dir = crate::worktree::resolve_git_dir(git.root())?;
        let index_path = git_dir.join_component("index");

        if !index_path.exists() {
            return Err(Error::git_error("no git index file found"));
        }

        let index = gix_index::File::at(
            index_path.as_std_path(),
            gix_index::hash::Kind::Sha1,
            true,
            gix_index::decode::Options::default(),
        )
        .map_err(|e| Error::git_error(format!("failed to read git index: {}", e)))?;

        let stat_opts = gix_index::entry::stat::Options {
            trust_ctime: true,
            check_stat: true,
            // Nanosecond precision reduces false racy-git entries on modern
            // filesystems (macOS APFS, Linux ext4/btrfs).
            use_nsec: true,
            use_stdev: false,
        };

        let index_timestamp = index.timestamp();

        let num_entries = index.entries().len();

        let has_special_entries = index.is_sparse()
            || git.git_attrs().is_some()
            || index.entries().iter().any(|e| {
                e.mode.is_submodule()
                    || e.flags.intersects(
                        gix_index::entry::Flags::INTENT_TO_ADD
                            | gix_index::entry::Flags::SKIP_WORKTREE,
                    )
                    || e.path(&index).ends_with(b".gitattributes")
            });

        // A valid cache-tree root covering every entry is exactly the tree
        // `git write-tree` would produce for this index. If it equals
        // HEAD^{tree} there are no staged changes. `git add`/merge conflicts
        // invalidate the extension, so absence is the conservative signal.
        let cache_tree_root = index.tree().and_then(|tree| {
            (tree.name.is_empty() && tree.num_entries == Some(num_entries as u32))
                .then(|| tree.id.to_string())
        });

        let attrs = git.git_attrs();

        // On Windows a per-entry stat opens a handle to every tracked file
        // (CreateFileW, a metadata query, and CloseHandle), which dominates this
        // pass on NTFS. A directory listing returns every field gix's Windows
        // `Stat` uses, so list each parent directory once instead. Entries a
        // listing doesn't cover, or that don't match it, take the per-file path.
        #[cfg(windows)]
        let listed_stats = listed_stats(git.root(), &index);

        let entries = index.entries();
        let num_threads = rayon::current_num_threads().max(1);

        // Phase 1: chunked flat workers for fast stat checks without per-file
        // atomic contention. Small stat-stale entries (<= 64 KiB) are verified
        // inline while their inode/dentry is hot; larger stat-stale files are
        // deferred to Phase 2 for per-file dynamic load balancing.
        let mut ordered_chunks: Vec<StatChunkOutput> = if num_entries == 0 {
            Vec::new()
        } else {
            const MIN_STAT_CHUNK_SIZE: usize = 64;
            const MAX_STAT_CHUNK_SIZE: usize = 512;
            const LARGE_STALE_FILE_BYTES: u64 = 64 * 1024;

            let chunk_size =
                (num_entries / (num_threads * 8)).clamp(MIN_STAT_CHUNK_SIZE, MAX_STAT_CHUNK_SIZE);
            let num_chunks = num_entries.div_ceil(chunk_size);
            let stat_workers = num_threads.min(num_chunks);
            let next_chunk = AtomicUsize::new(0);
            let stat_failed = AtomicBool::new(false);

            let worker_chunks: Vec<Vec<(usize, Result<StatChunkOutput, Error>)>> =
                crate::parallel::run_flat_workers(stat_workers, Vec::new, |local_chunks| {
                    let mut attr_outcome = attrs.map(|a| a.new_outcome());
                    loop {
                        if stat_failed.load(Ordering::Relaxed) {
                            break;
                        }
                        let chunk_idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                        let start = chunk_idx * chunk_size;
                        if start >= num_entries {
                            break;
                        }
                        let end = (start + chunk_size).min(num_entries);
                        let mut out = StatChunkOutput::default();
                        let mut chunk_err = None;

                        for (offset, e) in entries[start..end].iter().enumerate() {
                            let entry_index = start + offset;
                            if e.mode.is_submodule() {
                                continue;
                            }
                            let path_bytes = e.path(&index);
                            let rel_path = match parse_git_path(path_bytes, "git index path") {
                                Ok(Ok(path)) => path,
                                Ok(Err(path)) => {
                                    out.unsupported.push(path);
                                    continue;
                                }
                                Err(err) => {
                                    chunk_err = Some(err);
                                    break;
                                }
                            };

                            #[cfg(windows)]
                            if let Some(fs_stat) = &listed_stats[entry_index]
                                && e.stat.matches(fs_stat, stat_opts)
                                && !e.stat.is_racy(index_timestamp, stat_opts)
                            {
                                match clean_entry_oid(e, &rel_path) {
                                    Ok(oid) => {
                                        if e.mode == gix_index::entry::Mode::SYMLINK {
                                            out.tracked_symlinks.push(rel_path.clone());
                                        }
                                        out.clean.push((entry_index, rel_path, oid));
                                        continue;
                                    }
                                    Err(err) => {
                                        chunk_err = Some(err);
                                        break;
                                    }
                                }
                            }

                            // Git index paths are normalized repo-relative paths, so avoid
                            // per-entry path_clean normalization before stat calls.
                            let abs_path = git.root().join_unix_path_unchecked(&rel_path);

                            match gix_index::fs::Metadata::from_path_no_follow(
                                abs_path.as_std_path(),
                            ) {
                                Ok(fs_meta) => {
                                    if e.mode == gix_index::entry::Mode::SYMLINK
                                        || fs_meta.is_symlink()
                                    {
                                        out.tracked_symlinks.push(rel_path.clone());
                                    }
                                    let fs_stat = match gix_index::entry::Stat::from_fs(&fs_meta) {
                                        Ok(stat) => stat,
                                        Err(err) => {
                                            chunk_err = Some(Error::git_error(format!(
                                                "failed to convert stat for {}: {}",
                                                rel_path, err
                                            )));
                                            break;
                                        }
                                    };

                                    let stat_matches = e.stat.matches(&fs_stat, stat_opts);
                                    let is_racy = e.stat.is_racy(index_timestamp, stat_opts);

                                    if !stat_matches || is_racy {
                                        if fs_meta.is_file()
                                            && !fs_meta.is_symlink()
                                            && fs_meta.len() > LARGE_STALE_FILE_BYTES
                                        {
                                            out.stale.push(StaleCandidate {
                                                entry_index,
                                                rel_path,
                                                abs_path,
                                                fs_meta,
                                            });
                                        } else {
                                            let text_attr = match (attrs, attr_outcome.as_mut()) {
                                                (Some(a), Some(o)) => {
                                                    a.resolve_text_attr_with(rel_path.as_str(), o)
                                                }
                                                _ => crate::crlf::TextAttr::Unspecified,
                                            };
                                            match verify_candidate(
                                                e, &abs_path, &fs_meta, text_attr,
                                            ) {
                                                VerifiedOutcome::Clean { oid, diff_safe } => {
                                                    match diff_safe {
                                                        DiffSafety::Safe => {}
                                                        DiffSafety::SafeIfEolInert => {
                                                            out.eol_sensitive_count += 1;
                                                        }
                                                        DiffSafety::Unsafe => {
                                                            out.diff_unsafe_count += 1;
                                                            if out.diff_unsafe_paths.len() < 5 {
                                                                out.diff_unsafe_paths
                                                                    .push(rel_path.clone());
                                                            }
                                                        }
                                                    }
                                                    out.clean.push((entry_index, rel_path, oid));
                                                }
                                                VerifiedOutcome::Modified => {
                                                    out.modified.push(rel_path);
                                                }
                                            }
                                        }
                                    } else {
                                        match clean_entry_oid(e, &rel_path) {
                                            Ok(oid) => out.clean.push((entry_index, rel_path, oid)),
                                            Err(err) => {
                                                chunk_err = Some(err);
                                                break;
                                            }
                                        }
                                    }
                                }
                                Err(_) => out.deleted.push(rel_path),
                            }
                        }

                        if let Some(err) = chunk_err {
                            stat_failed.store(true, Ordering::Relaxed);
                            local_chunks.push((chunk_idx, Err(err)));
                            break;
                        }
                        local_chunks.push((chunk_idx, Ok(out)));
                    }
                });

            let mut all_chunks: Vec<(usize, Result<StatChunkOutput, Error>)> =
                Vec::with_capacity(num_chunks);
            for chunks in worker_chunks {
                all_chunks.extend(chunks);
            }
            all_chunks.sort_unstable_by_key(|(chunk_idx, _)| *chunk_idx);

            let mut ordered = Vec::with_capacity(all_chunks.len());
            for (_, chunk) in all_chunks {
                ordered.push(chunk?);
            }
            ordered
        };

        let mut ls_tree_hashes = SortedGitHashes::with_capacity(num_entries);
        let mut status_entries = Vec::new();
        let mut tracked_symlinks = Vec::new();
        let mut unsupported_paths = Vec::new();
        let mut diff_skip_blocked = has_special_entries;
        let mut diff_unsafe_count = 0usize;
        let mut eol_sensitive_count = 0usize;

        // Phase 2: dynamically dispatch stat-stale entries one file at a time
        // so large files load-balance across all workers.
        let total_stale: usize = ordered_chunks.iter().map(|c| c.stale.len()).sum();
        let mut stale_candidates = Vec::with_capacity(total_stale);
        let mut stale_outcomes = Vec::new();
        if total_stale > 0 {
            for chunk in &mut ordered_chunks {
                stale_candidates.append(&mut chunk.stale);
            }

            let stale_workers = num_threads.min(stale_candidates.len());
            let next_stale = AtomicUsize::new(0);
            let stale_results: Vec<Vec<(usize, VerifiedOutcome)>> =
                crate::parallel::run_flat_workers(stale_workers, Vec::new, |local_results| {
                    let mut attr_outcome = attrs.map(|a| a.new_outcome());
                    loop {
                        let i = next_stale.fetch_add(1, Ordering::Relaxed);
                        let Some(candidate) = stale_candidates.get(i) else {
                            break;
                        };
                        let e = &entries[candidate.entry_index];
                        let text_attr = match (attrs, attr_outcome.as_mut()) {
                            (Some(a), Some(o)) => {
                                a.resolve_text_attr_with(candidate.rel_path.as_str(), o)
                            }
                            _ => crate::crlf::TextAttr::Unspecified,
                        };
                        let outcome =
                            verify_candidate(e, &candidate.abs_path, &candidate.fs_meta, text_attr);
                        local_results.push((i, outcome));
                    }
                });

            stale_outcomes.resize(stale_candidates.len(), VerifiedOutcome::Modified);
            for batch in stale_results {
                for (i, outcome) in batch {
                    stale_outcomes[i] = outcome;
                }
            }
        }

        // Merge Phase 1 clean entries and Phase 2 verified entries in
        // git-index order so `ls_tree_hashes` stays sorted without string
        // comparisons or extra clones.
        let mut stale_iter = stale_candidates.into_iter().zip(stale_outcomes).peekable();
        for chunk in ordered_chunks {
            eol_sensitive_count += chunk.eol_sensitive_count;
            if chunk.diff_unsafe_count > 0 {
                diff_skip_blocked = true;
                let logged = chunk.diff_unsafe_paths.len();
                for path in chunk.diff_unsafe_paths {
                    if diff_unsafe_count < 5 {
                        debug!("diff-unsafe verified entry: {path}");
                    }
                    diff_unsafe_count += 1;
                }
                diff_unsafe_count += chunk.diff_unsafe_count.saturating_sub(logged);
            }
            for (entry_index, path, oid) in chunk.clean {
                while stale_iter
                    .peek()
                    .is_some_and(|(candidate, _)| candidate.entry_index < entry_index)
                {
                    if let Some((candidate, outcome)) = stale_iter.next() {
                        record_verified_outcome(
                            candidate.rel_path,
                            outcome,
                            &mut ls_tree_hashes,
                            &mut status_entries,
                            &mut diff_skip_blocked,
                            &mut diff_unsafe_count,
                            &mut eol_sensitive_count,
                        );
                    }
                }
                ls_tree_hashes.push((path, oid));
            }
            for path in chunk.modified {
                status_entries.push(RepoStatusEntry {
                    path,
                    is_delete: false,
                    is_untracked: false,
                });
            }
            for path in chunk.deleted {
                status_entries.push(RepoStatusEntry {
                    path,
                    is_delete: true,
                    is_untracked: false,
                });
            }
            tracked_symlinks.extend(chunk.tracked_symlinks);
            unsupported_paths.extend(chunk.unsupported);
        }
        for (candidate, outcome) in stale_iter {
            record_verified_outcome(
                candidate.rel_path,
                outcome,
                &mut ls_tree_hashes,
                &mut status_entries,
                &mut diff_skip_blocked,
                &mut diff_unsafe_count,
                &mut eol_sensitive_count,
            );
        }

        if !unsupported_paths.is_empty() {
            diff_skip_blocked = true;
        }

        status_entries.sort_by(|a, b| a.path.cmp(&b.path));
        tracked_symlinks.sort();
        tracked_symlinks.dedup();
        unsupported_paths.sort();
        unsupported_paths.dedup();

        debug!(
            "built tracked repo git index (gix-index): clean_count={}, status_count={}, \
             diff_skip_blocked={}, diff_unsafe_count={}, eol_sensitive_count={}, special={}, \
             cache_tree_root={:?}",
            ls_tree_hashes.len(),
            status_entries.len(),
            diff_skip_blocked,
            diff_unsafe_count,
            eol_sensitive_count,
            has_special_entries,
            cache_tree_root,
        );

        Ok(Self {
            root: git.root().to_owned(),
            ls_tree_hashes,
            status_entries,
            tracked_symlinks,
            unsupported_paths,
            untracked_symlinks: Vec::new(),
            untracked_entries_populated: false,
            diff_skip_blocked,
            eol_sensitive: eol_sensitive_count > 0,
            cache_tree_root,
        })
    }

    #[tracing::instrument(skip(self, git))]
    pub(crate) fn populate_all_untracked(&mut self, git: &GitRepo) -> Result<(), Error> {
        self.populate_untracked(git, None)
    }

    #[tracing::instrument(skip(self, git, prefixes))]
    pub(crate) fn populate_untracked_for_prefixes(
        &mut self,
        git: &GitRepo,
        prefixes: &[RelativeUnixPathBuf],
    ) -> Result<(), Error> {
        if prefixes.is_empty() {
            return Ok(());
        }

        self.populate_untracked(git, Some(prefixes))
    }

    fn populate_untracked(
        &mut self,
        git: &GitRepo,
        prefixes: Option<&[RelativeUnixPathBuf]>,
    ) -> Result<(), Error> {
        if self.untracked_entries_populated {
            return Ok(());
        }

        let untracked =
            find_untracked_files(git, &self.ls_tree_hashes, &self.status_entries, prefixes)?;
        self.apply_untracked_walk(untracked);
        Ok(())
    }

    fn apply_untracked_walk(&mut self, untracked: WalkedPaths) {
        let before_status_count = self.status_entries.len();
        self.unsupported_paths.extend(untracked.unsupported_paths);
        self.unsupported_paths.sort();
        self.unsupported_paths.dedup();
        for path in untracked.paths {
            self.status_entries.push(RepoStatusEntry {
                path,
                is_delete: false,
                is_untracked: true,
            });
        }
        self.untracked_symlinks = untracked.symlink_paths;
        self.untracked_symlinks.sort();

        self.status_entries.sort_by(|a, b| a.path.cmp(&b.path));
        self.untracked_entries_populated = true;

        debug!(
            "populated repo git index with untracked files: added_count={}, \
             untracked_symlinks={}, status_count={}",
            self.status_entries
                .len()
                .saturating_sub(before_status_count),
            self.untracked_symlinks.len(),
            self.status_entries.len(),
        );
    }

    #[cfg(test)]
    pub(crate) fn from_in_memory_state(
        root: AbsoluteSystemPathBuf,
        mut ls_tree_hashes: SortedGitHashes,
        mut status_entries: Vec<RepoStatusEntry>,
        prefixes: Option<&[RelativeUnixPathBuf]>,
    ) -> Result<Self, Error> {
        ls_tree_hashes.sort_by(|(left, _), (right, _)| left.cmp(right));
        status_entries.sort_by(|left, right| left.path.cmp(&right.path));

        let gitignore_paths = tracked_gitignore_paths(&ls_tree_hashes, &status_entries);
        let snapshot = IgnoreSnapshot::build_without_git(root.as_std_path(), &gitignore_paths);
        let untracked = find_untracked_files_with_snapshot(
            root.as_std_path(),
            &ls_tree_hashes,
            &status_entries,
            prefixes,
            snapshot,
        )?;

        let mut tracked_symlinks: Vec<RelativeUnixPathBuf> = ls_tree_hashes
            .iter()
            .map(|(path, _)| path)
            .chain(
                status_entries
                    .iter()
                    .filter(|entry| !entry.is_untracked && !entry.is_delete)
                    .map(|entry| &entry.path),
            )
            .filter(|path| {
                root.join_unix_path(path)
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.file_type().is_symlink())
            })
            .cloned()
            .collect();
        tracked_symlinks.sort();
        tracked_symlinks.dedup();

        let mut index = Self {
            root,
            ls_tree_hashes,
            status_entries,
            tracked_symlinks,
            untracked_symlinks: Vec::new(),
            unsupported_paths: Vec::new(),
            untracked_entries_populated: false,
            diff_skip_blocked: false,
            eol_sensitive: false,
            cache_tree_root: None,
        };
        index.apply_untracked_walk(untracked);
        Ok(index)
    }

    pub(crate) fn tracked_diff_clean_root(
        &self,
        info_attributes_exists: bool,
    ) -> Option<(&str, EolSensitivity)> {
        if self.diff_skip_blocked || info_attributes_exists {
            return None;
        }
        if self.status_entries.iter().any(|e| !e.is_untracked) {
            return None;
        }
        // Untracked .gitattributes files affect git's conversion right now
        // even though they're not in the index.
        if self
            .status_entries
            .iter()
            .any(|e| e.is_untracked && e.path.as_str().ends_with(".gitattributes"))
        {
            return None;
        }
        let sensitivity = if self.eol_sensitive {
            EolSensitivity::RequiresInertEolConversion
        } else {
            EolSensitivity::ConfigIndependent
        };
        self.cache_tree_root
            .as_deref()
            .map(|root| (root, sensitivity))
    }

    pub(crate) fn append_dirty_status_to_hasher(&self, hasher: &mut sha2::Sha256) -> bool {
        use sha2::Digest;

        let mut has_untracked = false;
        for entry in &self.status_entries {
            if !entry.is_untracked {
                continue;
            }
            has_untracked = true;
            hasher.update(b"?\0");
            hasher.update(entry.path.as_str().as_bytes());
            hasher.update(b"\0");
        }
        for path in &self.untracked_symlinks {
            has_untracked = true;
            hasher.update(b"?\0");
            hasher.update(path.as_str().as_bytes());
            hasher.update(b"\0");
        }

        has_untracked
    }

    pub(crate) fn get_package_hashes(
        &self,
        pkg_prefix: &RelativeUnixPathBuf,
    ) -> Result<(GitHashes, Vec<RelativeUnixPathBuf>), Error> {
        if let Some(path) = self
            .unsupported_paths
            .iter()
            .find(|path| path.is_within_prefix(pkg_prefix))
        {
            return Err(path.clone().into_error());
        }

        let prefix_str = pkg_prefix.as_str();
        let prefix_is_empty = prefix_str.is_empty();

        let (range_start, range_end) = if !prefix_is_empty {
            (format!("{}/", prefix_str), format!("{}0", prefix_str))
        } else {
            (String::new(), String::new())
        };

        let mut hashes = if prefix_is_empty {
            let mut h = GitHashes::with_capacity(self.ls_tree_hashes.len());
            for (path, hash) in &self.ls_tree_hashes {
                h.insert(path.clone(), *hash);
            }
            h
        } else {
            let lo = self
                .ls_tree_hashes
                .partition_point(|(k, _)| k.as_str() < range_start.as_str());
            let hi = self
                .ls_tree_hashes
                .partition_point(|(k, _)| k.as_str() < range_end.as_str());
            let mut h = GitHashes::with_capacity(hi - lo);
            for (path, hash) in &self.ls_tree_hashes[lo..hi] {
                if let Ok(stripped) = path.strip_prefix(pkg_prefix) {
                    h.insert(stripped, *hash);
                }
            }
            h
        };

        let mut to_hash = Vec::new();
        let status_entries = if prefix_is_empty {
            &self.status_entries[..]
        } else {
            let lo = self
                .status_entries
                .partition_point(|e| e.path.as_str() < range_start.as_str());
            let hi = self
                .status_entries
                .partition_point(|e| e.path.as_str() < range_end.as_str());
            &self.status_entries[lo..hi]
        };
        for entry in status_entries {
            if entry.is_delete {
                if let Ok(stripped) = entry.path.strip_prefix(pkg_prefix) {
                    hashes.remove(&stripped);
                }
            } else {
                to_hash.push(entry.path.clone());
            }
        }

        to_hash.extend(
            self.untracked_symlinks
                .iter()
                .filter(|path| prefix_is_empty || path.as_str().starts_with(&range_start))
                .cloned(),
        );

        trace!(
            "filtered repo index for package: pkg_prefix={:?}, ls_tree_matched={}, \
             to_hash_count={}",
            prefix_str,
            hashes.len(),
            to_hash.len(),
        );

        Ok((hashes, to_hash))
    }

    pub(crate) fn is_tracked(&self, path: &RelativeUnixPathBuf) -> bool {
        self.is_tracked_str(path.as_str())
    }

    fn is_tracked_str(&self, path: &str) -> bool {
        if let Ok(idx) = self
            .status_entries
            .binary_search_by(|entry| entry.path.as_str().cmp(path))
        {
            let entry = &self.status_entries[idx];
            return !entry.is_untracked && !entry.is_delete;
        }
        self.ls_tree_hashes
            .binary_search_by(|(entry_path, _)| entry_path.as_str().cmp(path))
            .is_ok()
    }

    fn is_deleted_str(&self, path: &str) -> bool {
        if self.status_entries.is_empty() {
            return false;
        }
        self.status_entries
            .binary_search_by(|entry| entry.path.as_str().cmp(path))
            .is_ok_and(|idx| self.status_entries[idx].is_delete)
    }

    pub(crate) fn has_tracked_symlink_for_prefix(&self, prefix: &str) -> bool {
        // `wax` matches case-insensitively on Windows, so a differently cased
        // prefix can still walk through a tracked symlink.
        self.has_tracked_symlink_for_prefix_with(prefix, cfg!(windows))
    }

    fn has_tracked_symlink_for_prefix_with(&self, prefix: &str, ignore_case: bool) -> bool {
        if self.tracked_symlinks.is_empty() {
            return false;
        }
        if prefix.is_empty() {
            return true;
        }
        if ignore_case {
            return self
                .tracked_symlinks
                .iter()
                .any(|link| may_overlap_ignoring_case(link.as_str(), prefix));
        }
        let mut current = prefix;
        loop {
            if self
                .tracked_symlinks
                .binary_search_by(|path| path.as_str().cmp(current))
                .is_ok()
            {
                return true;
            }
            match current.rsplit_once('/') {
                Some((parent, _)) => current = parent,
                None => break,
            }
        }
        let lo = self
            .tracked_symlinks
            .partition_point(|path| cmp_prefix_slash(path.as_str(), prefix).is_lt());
        self.tracked_symlinks
            .get(lo)
            .is_some_and(|path| has_prefix_slash(path.as_str(), prefix))
    }

    pub(crate) fn has_tracked_entries_for_prefix(&self, prefix: &str) -> bool {
        if prefix.is_empty() {
            return self
                .ls_tree_hashes
                .iter()
                .any(|(path, _)| !self.is_deleted_str(path.as_str()))
                || self
                    .status_entries
                    .iter()
                    .any(|entry| !entry.is_untracked && !entry.is_delete);
        }
        if self.is_tracked_str(prefix) {
            return true;
        }
        let lo = self
            .ls_tree_hashes
            .partition_point(|(path, _)| cmp_prefix_slash(path.as_str(), prefix).is_lt());
        for (path, _) in &self.ls_tree_hashes[lo..] {
            if !has_prefix_slash(path.as_str(), prefix) {
                break;
            }
            if !self.is_deleted_str(path.as_str()) {
                return true;
            }
        }
        let slo = self
            .status_entries
            .partition_point(|entry| cmp_prefix_slash(entry.path.as_str(), prefix).is_lt());
        for entry in &self.status_entries[slo..] {
            if !has_prefix_slash(entry.path.as_str(), prefix) {
                break;
            }
            if !entry.is_untracked && !entry.is_delete {
                return true;
            }
        }
        false
    }

    pub(crate) fn clean_tracked_hash(&self, path: &RelativeUnixPathBuf) -> Option<OidHash> {
        if self
            .status_entries
            .binary_search_by(|entry| entry.path.cmp(path))
            .is_ok()
        {
            return None;
        }
        self.ls_tree_hashes
            .binary_search_by(|(entry_path, _)| entry_path.cmp(path))
            .ok()
            .map(|idx| self.ls_tree_hashes[idx].1)
    }

    pub(crate) fn partition_existing_paths_for_hashing(
        &self,
        paths: impl IntoIterator<Item = RelativeUnixPathBuf>,
    ) -> (
        Vec<(RelativeUnixPathBuf, OidHash)>,
        Vec<RelativeUnixPathBuf>,
    ) {
        let mut known_hashes = Vec::new();
        let mut to_hash = Vec::new();

        for path in paths {
            match self.clean_tracked_hash(&path) {
                Some(hash) => known_hashes.push((path, hash)),
                None => to_hash.push(path),
            }
        }

        (known_hashes, to_hash)
    }
}

struct WalkedPaths {
    paths: Vec<RelativeUnixPathBuf>,
    symlink_paths: Vec<RelativeUnixPathBuf>,
    unsupported_paths: Vec<UnsupportedGitPath>,
}

impl WalkedPaths {
    fn new() -> Self {
        Self {
            paths: Vec::new(),
            symlink_paths: Vec::new(),
            unsupported_paths: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.symlink_paths.is_empty() && self.unsupported_paths.is_empty()
    }
}

fn tracked_gitignore_paths<'a>(
    ls_tree_hashes: &'a SortedGitHashes,
    status_entries: &'a [RepoStatusEntry],
) -> Vec<&'a str> {
    let mut gitignore_paths: Vec<&str> = ls_tree_hashes
        .iter()
        .map(|(p, _)| p.as_str())
        .chain(
            status_entries
                .iter()
                .filter(|e| !e.is_delete)
                .map(|e| e.path.as_str()),
        )
        .filter(|s| is_gitignore_file(s))
        .collect();
    gitignore_paths.sort_unstable();
    gitignore_paths.dedup();
    gitignore_paths
}

#[tracing::instrument(skip(git, ls_tree_hashes, status_entries, prefixes))]
fn find_untracked_files(
    git: &GitRepo,
    ls_tree_hashes: &SortedGitHashes,
    status_entries: &[RepoStatusEntry],
    prefixes: Option<&[RelativeUnixPathBuf]>,
) -> Result<WalkedPaths, Error> {
    let root = git.root().as_std_path();
    let gitignore_paths = tracked_gitignore_paths(ls_tree_hashes, status_entries);
    let snapshot = IgnoreSnapshot::build(git.cli(), root, &gitignore_paths);
    find_untracked_files_with_snapshot(root, ls_tree_hashes, status_entries, prefixes, snapshot)
}

fn find_untracked_files_with_snapshot(
    root: &std::path::Path,
    ls_tree_hashes: &SortedGitHashes,
    status_entries: &[RepoStatusEntry],
    prefixes: Option<&[RelativeUnixPathBuf]>,
    snapshot: IgnoreSnapshot,
) -> Result<WalkedPaths, Error> {
    use std::sync::mpsc;

    use ignore::WalkBuilder;

    let root = std::sync::Arc::new(root.to_path_buf());
    let scope = std::sync::Arc::new(UntrackedScope::new(prefixes));
    let mut snapshot = std::sync::Arc::new(snapshot);
    let mut seen_untracked_gitignores: std::collections::HashSet<RelativeUnixPathBuf> =
        std::collections::HashSet::new();

    loop {
        let walk_generation = UNTRACKED_WALK_GENERATION
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1);
        let (tx, rx) = mpsc::channel::<(WalkedPaths, Vec<RelativeUnixPathBuf>)>();

        let walker = WalkBuilder::new(root.as_path())
            .follow_links(false)
            .git_ignore(false)
            .git_exclude(false)
            .require_git(false)
            .ignore(false)
            .parents(false)
            .hidden(false)
            .filter_entry({
                let snapshot = snapshot.clone();
                let root = root.clone();
                let scope = scope.clone();
                move |entry| {
                    if entry.file_name() == ".git" {
                        return false;
                    }
                    let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
                    let path = entry.path();

                    let rel_path = match path.strip_prefix(root.as_path()) {
                        Ok(rel) => rel,
                        Err(_) => return false,
                    };
                    let rel_path = path_to_git_path_bytes(rel_path);

                    let in_scope = if is_dir {
                        scope.should_visit_dir_bytes(rel_path.as_ref())
                    } else {
                        scope.should_consider_file_bytes(
                            rel_path.as_ref(),
                            entry.file_name() == ".gitignore",
                        )
                    };
                    if !in_scope {
                        return false;
                    }

                    if !is_dir && entry.file_name() == ".gitignore" {
                        return true;
                    }

                    if snapshot.is_empty() {
                        return true;
                    }
                    let parent = path.parent().unwrap_or(root.as_path());
                    let result = CHAIN_MEMO.with(|memo| {
                        let mut memo = memo.borrow_mut();
                        let (memo_generation, memo_dir, chain) = &mut *memo;
                        if *memo_generation != walk_generation || memo_dir.as_path() != parent {
                            *memo_generation = walk_generation;
                            memo_dir.clear();
                            memo_dir.push(parent);
                            snapshot.ancestor_chain(parent, chain);
                        }
                        !snapshot.is_ignored(chain, path, is_dir)
                    });

                    result
                        && !(is_dir
                            && snapshot.matcher_for_dir(path).is_some_and(|own| {
                                own.num_whitelists() == 0 && own.matched(path, true).is_ignore()
                            }))
                }
            })
            .threads(rayon::current_num_threads().min(8))
            .build_parallel();

        struct FlushOnDrop {
            batch: WalkedPaths,
            discovered_gitignores: Vec<RelativeUnixPathBuf>,
            tx: mpsc::Sender<(WalkedPaths, Vec<RelativeUnixPathBuf>)>,
        }

        impl Drop for FlushOnDrop {
            fn drop(&mut self) {
                if !self.batch.is_empty() || !self.discovered_gitignores.is_empty() {
                    let batch = WalkedPaths {
                        paths: std::mem::take(&mut self.batch.paths),
                        symlink_paths: std::mem::take(&mut self.batch.symlink_paths),
                        unsupported_paths: std::mem::take(&mut self.batch.unsupported_paths),
                    };
                    let gitignores = std::mem::take(&mut self.discovered_gitignores);
                    let _ = self.tx.send((batch, gitignores));
                }
            }
        }

        walker.run(|| {
            let root = root.clone();
            let mut guard = FlushOnDrop {
                batch: WalkedPaths::new(),
                discovered_gitignores: Vec::new(),
                tx: tx.clone(),
            };

            Box::new(move |entry| {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => return ignore::WalkState::Continue,
                };

                let file_type = entry.file_type();
                let is_file = file_type.as_ref().is_some_and(|ft| ft.is_file());
                let is_symlink = file_type.is_some_and(|ft| ft.is_symlink());
                if !is_file && !is_symlink {
                    return ignore::WalkState::Continue;
                }

                let abs_path = entry.into_path();
                let rel_path = match abs_path.strip_prefix(root.as_path()) {
                    Ok(rel) => rel,
                    Err(_) => return ignore::WalkState::Continue,
                };

                let path = match parse_path(rel_path, "working tree path") {
                    Ok(Ok(path)) => path,
                    Ok(Err(path)) => {
                        guard.batch.unsupported_paths.push(path);
                        return ignore::WalkState::Continue;
                    }
                    Err(_) => return ignore::WalkState::Continue,
                };

                let unix_str = path.as_str();
                let in_ls_tree = ls_tree_hashes
                    .binary_search_by(|(p, _)| p.as_str().cmp(unix_str))
                    .is_ok();
                let in_status = status_entries
                    .binary_search_by(|e| e.path.as_str().cmp(unix_str))
                    .is_ok();

                if !in_ls_tree && !in_status {
                    if is_file {
                        if is_gitignore_file(unix_str) {
                            guard.discovered_gitignores.push(path.clone());
                        }
                        guard.batch.paths.push(path);
                    } else {
                        guard.batch.symlink_paths.push(path);
                    }
                }

                ignore::WalkState::Continue
            })
        });
        drop(tx);

        let mut untracked = WalkedPaths::new();
        let mut discovered_gitignores = Vec::new();
        for (batch, gitignores) in rx.iter() {
            untracked.paths.extend(batch.paths);
            untracked.symlink_paths.extend(batch.symlink_paths);
            untracked.unsupported_paths.extend(batch.unsupported_paths);
            discovered_gitignores.extend(gitignores);
        }

        let new_gitignores: Vec<RelativeUnixPathBuf> = discovered_gitignores
            .into_iter()
            .filter(|p| !seen_untracked_gitignores.contains(p))
            .collect();

        if new_gitignores.is_empty() {
            untracked.paths.retain(|p| {
                !is_gitignore_file(p.as_str())
                    || !snapshot.is_ignored_path(&root.join(p.as_str()), false)
            });
            return Ok(untracked);
        }

        let new_gitignore_strs: Vec<&str> = new_gitignores.iter().map(|p| p.as_str()).collect();
        let has_whitelists =
            std::sync::Arc::make_mut(&mut snapshot).add_gitignores(&new_gitignore_strs);
        seen_untracked_gitignores.extend(new_gitignores);

        if has_whitelists {
            continue;
        }

        let not_ignored = |p: &RelativeUnixPathBuf| {
            let abs = root.join(p.as_str());
            !snapshot.is_ignored_path(&abs, false)
        };
        untracked.paths.retain(not_ignored);
        untracked.symlink_paths.retain(not_ignored);
        return Ok(untracked);
    }
}

#[derive(Debug, Clone)]
struct UntrackedScope {
    prefixes: Vec<String>,
    is_full_walk: bool,
}

impl UntrackedScope {
    fn new(prefixes: Option<&[RelativeUnixPathBuf]>) -> Self {
        let Some(prefixes) = prefixes else {
            return Self {
                prefixes: Vec::new(),
                is_full_walk: true,
            };
        };

        if prefixes.iter().any(|prefix| prefix.as_str().is_empty()) {
            return Self {
                prefixes: Vec::new(),
                is_full_walk: true,
            };
        }

        let mut normalized = prefixes
            .iter()
            .map(|prefix| prefix.as_str().to_string())
            .collect::<Vec<_>>();
        normalized.sort_unstable();
        normalized.dedup();

        let mut scoped: Vec<String> = Vec::with_capacity(normalized.len());
        for prefix in normalized {
            if scoped
                .iter()
                .any(|existing| prefix == *existing || is_nested_path(&prefix, existing))
            {
                continue;
            }
            scoped.push(prefix);
        }

        Self {
            prefixes: scoped,
            is_full_walk: false,
        }
    }

    #[cfg(test)]
    fn should_visit_dir(&self, rel_path: &str) -> bool {
        self.should_visit_dir_bytes(rel_path.as_bytes())
    }

    fn should_visit_dir_bytes(&self, rel_path: &[u8]) -> bool {
        if self.is_full_walk || rel_path.is_empty() {
            return true;
        }

        self.prefixes.iter().any(|prefix| {
            let prefix = prefix.as_bytes();
            rel_path == prefix
                || is_nested_path_bytes(rel_path, prefix)
                || is_nested_path_bytes(prefix, rel_path)
        })
    }

    #[cfg(test)]
    fn should_consider_file(&self, rel_path: &str, is_gitignore: bool) -> bool {
        self.should_consider_file_bytes(rel_path.as_bytes(), is_gitignore)
    }

    fn should_consider_file_bytes(&self, rel_path: &[u8], is_gitignore: bool) -> bool {
        if self.is_full_walk || self.is_within_selected_prefix_bytes(rel_path) {
            return true;
        }

        is_gitignore && self.should_visit_dir_bytes(parent_path_bytes(rel_path))
    }

    #[cfg(test)]
    fn is_within_selected_prefix(&self, rel_path: &str) -> bool {
        self.is_within_selected_prefix_bytes(rel_path.as_bytes())
    }

    fn is_within_selected_prefix_bytes(&self, rel_path: &[u8]) -> bool {
        if self.is_full_walk {
            return true;
        }

        self.prefixes.iter().any(|prefix| {
            let prefix = prefix.as_bytes();
            rel_path == prefix || is_nested_path_bytes(rel_path, prefix)
        })
    }
}

fn is_gitignore_file(path: &str) -> bool {
    path == ".gitignore" || path.ends_with("/.gitignore")
}

fn is_nested_path(path: &str, prefix: &str) -> bool {
    is_nested_path_bytes(path.as_bytes(), prefix.as_bytes())
}

fn is_nested_path_bytes(path: &[u8], prefix: &[u8]) -> bool {
    path.len() > prefix.len() && path.starts_with(prefix) && path.get(prefix.len()) == Some(&b'/')
}

static UNTRACKED_WALK_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

thread_local! {
    static CHAIN_MEMO: std::cell::RefCell<(
        u64,
        std::path::PathBuf,
        Vec<std::sync::Arc<ignore::gitignore::Gitignore>>,
    )> = const { std::cell::RefCell::new((0, std::path::PathBuf::new(), Vec::new())) };
}

#[cfg(test)]
fn is_ignored_by_indexed_gitignore_matchers(
    matchers: &std::collections::HashMap<std::path::PathBuf, ignore::gitignore::Gitignore>,
    root: &std::path::Path,
    path: &std::path::Path,
    is_dir: bool,
) -> bool {
    let mut matcher_dir = if is_dir {
        path
    } else {
        path.parent().unwrap_or(root)
    };

    loop {
        if let Some(matcher) = matchers.get(matcher_dir)
            && matcher
                .matched_path_or_any_parents(path, is_dir)
                .is_ignore()
        {
            return true;
        }

        if matcher_dir == root {
            break;
        }

        let Some(parent) = matcher_dir.parent() else {
            break;
        };
        matcher_dir = parent;
    }

    false
}

fn parent_path_bytes(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|byte| *byte == b'/')
        .map(|idx| &path[..idx])
        .unwrap_or(b"")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EolSensitivity {
    ConfigIndependent,
    RequiresInertEolConversion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffSafety {
    Safe,
    SafeIfEolInert,
    Unsafe,
}

struct StaleCandidate {
    entry_index: usize,
    rel_path: RelativeUnixPathBuf,
    abs_path: AbsoluteSystemPathBuf,
    fs_meta: gix_index::fs::Metadata,
}

#[derive(Default)]
struct StatChunkOutput {
    clean: Vec<(usize, RelativeUnixPathBuf, OidHash)>,
    modified: Vec<RelativeUnixPathBuf>,
    deleted: Vec<RelativeUnixPathBuf>,
    tracked_symlinks: Vec<RelativeUnixPathBuf>,
    unsupported: Vec<UnsupportedGitPath>,
    stale: Vec<StaleCandidate>,
    eol_sensitive_count: usize,
    diff_unsafe_count: usize,
    diff_unsafe_paths: Vec<RelativeUnixPathBuf>,
}

fn cmp_prefix_slash(path: &str, prefix: &str) -> std::cmp::Ordering {
    match path.as_bytes().get(..prefix.len()) {
        Some(head) => match head.cmp(prefix.as_bytes()) {
            std::cmp::Ordering::Equal => match path.as_bytes().get(prefix.len()) {
                Some(&byte) => byte.cmp(&b'/'),
                None => std::cmp::Ordering::Less,
            },
            ord => ord,
        },
        None => path.as_bytes().cmp(prefix.as_bytes()),
    }
}

/// Whether `link` may be `prefix`, one of its ancestors, or one of its
/// descendants when names compare case-insensitively. `wax` folds Unicode
/// case, which can equate non-ASCII and ASCII letters, so a non-ASCII
/// component on the shared part of the paths counts as a match.
fn may_overlap_ignoring_case(link: &str, prefix: &str) -> bool {
    link.split('/')
        .zip(prefix.split('/'))
        .all(|(a, b)| !a.is_ascii() || !b.is_ascii() || a.eq_ignore_ascii_case(b))
}

fn has_prefix_slash(path: &str, prefix: &str) -> bool {
    path.as_bytes().starts_with(prefix.as_bytes())
        && path.as_bytes().get(prefix.len()) == Some(&b'/')
}

#[derive(Clone, Copy)]
enum VerifiedOutcome {
    Clean { oid: OidHash, diff_safe: DiffSafety },
    Modified,
}

fn record_verified_outcome(
    path: RelativeUnixPathBuf,
    outcome: VerifiedOutcome,
    ls_tree_hashes: &mut SortedGitHashes,
    status_entries: &mut Vec<RepoStatusEntry>,
    diff_skip_blocked: &mut bool,
    diff_unsafe_count: &mut usize,
    eol_sensitive_count: &mut usize,
) {
    match outcome {
        VerifiedOutcome::Clean { oid, diff_safe } => {
            match diff_safe {
                DiffSafety::Safe => {}
                DiffSafety::SafeIfEolInert => *eol_sensitive_count += 1,
                DiffSafety::Unsafe => {
                    *diff_skip_blocked = true;
                    *diff_unsafe_count += 1;
                    if *diff_unsafe_count <= 5 {
                        debug!("diff-unsafe verified entry: {path}");
                    }
                }
            }
            ls_tree_hashes.push((path, oid));
        }
        VerifiedOutcome::Modified => {
            status_entries.push(RepoStatusEntry {
                path,
                is_delete: false,
                is_untracked: false,
            });
        }
    }
}

fn clean_entry_oid(
    entry: &gix_index::Entry,
    rel_path: &RelativeUnixPathBuf,
) -> Result<OidHash, Error> {
    let mut hex_buf = [0u8; 40];
    hex::encode_to_slice(entry.id.as_bytes(), &mut hex_buf).map_err(|err| {
        Error::git_error(format!("failed to encode object id for {rel_path}: {err}"))
    })?;
    Ok(OidHash::from_hex_buf(hex_buf))
}

#[cfg(windows)]
fn listed_stats(
    root: &turbopath::AbsoluteSystemPath,
    index: &gix_index::File,
) -> Vec<Option<gix_index::entry::Stat>> {
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicUsize, Ordering},
    };

    let entries = index.entries();
    let mut by_dir: HashMap<&[u8], Vec<usize>> = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        if entry.mode.is_submodule() {
            continue;
        }
        let path: &[u8] = entry.path(index);
        let dir = path
            .iter()
            .rposition(|&b| b == b'/')
            .map_or(&path[..0], |slash| &path[..slash]);
        by_dir.entry(dir).or_default().push(i);
    }

    let dirs: Vec<(&[u8], Vec<usize>)> = by_dir.into_iter().collect();
    let workers = rayon::current_num_threads().max(1).min(dirs.len());
    let next_dir = AtomicUsize::new(0);
    let worker_results = crate::parallel::run_flat_workers(workers, Vec::new, |found| {
        loop {
            let idx = next_dir.fetch_add(1, Ordering::Relaxed);
            let Some((dir, indices)) = dirs.get(idx) else {
                break;
            };
            let Ok(dir) = std::str::from_utf8(dir) else {
                continue;
            };
            let abs_dir = root.as_std_path().join(dir.replace('/', "\\"));
            let Ok(read_dir) = std::fs::read_dir(&abs_dir) else {
                continue;
            };
            // `DirEntry::metadata` comes from the listing itself on Windows and,
            // like `symlink_metadata`, describes links rather than their targets.
            let listing: HashMap<std::ffi::OsString, gix_index::entry::Stat> = read_dir
                .flatten()
                .filter_map(|dir_entry| {
                    let stat = listed_stat(&dir_entry.metadata().ok()?)?;
                    Some((dir_entry.file_name(), stat))
                })
                .collect();
            for &i in indices {
                let path: &[u8] = entries[i].path(index);
                let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
                if let Ok(name) = std::str::from_utf8(name)
                    && let Some(stat) = listing.get(std::ffi::OsStr::new(name))
                {
                    found.push((i, *stat));
                }
            }
        }
    });

    let mut stats = vec![None; entries.len()];
    for batch in worker_results {
        for (i, stat) in batch {
            stats[i] = Some(stat);
        }
    }
    stats
}

#[cfg(windows)]
fn listed_stat(metadata: &std::fs::Metadata) -> Option<gix_index::entry::Stat> {
    Some(gix_index::entry::Stat {
        mtime: metadata.modified().ok()?.try_into().ok()?,
        ctime: metadata.created().ok()?.try_into().ok()?,
        dev: 0,
        ino: 0,
        uid: 0,
        gid: 0,
        size: metadata.len() as u32,
    })
}

fn verify_candidate(
    entry: &gix_index::Entry,
    abs_path: &turbopath::AbsoluteSystemPath,
    fs_meta: &gix_index::fs::Metadata,
    text_attr: crate::crlf::TextAttr,
) -> VerifiedOutcome {
    use gix_index::entry::Mode;

    let mut hex_buf = [0u8; 40];
    if hex::encode_to_slice(entry.id.as_bytes(), &mut hex_buf).is_err() {
        return VerifiedOutcome::Modified;
    }
    let index_oid = OidHash::from_hex_buf(hex_buf);

    match entry.mode {
        Mode::SYMLINK => {
            if !fs_meta.is_symlink() {
                return VerifiedOutcome::Modified;
            }
            let Ok(target) = std::fs::read_link(abs_path.as_std_path()) else {
                return VerifiedOutcome::Modified;
            };
            #[cfg(unix)]
            let target_bytes = {
                use std::os::unix::ffi::OsStrExt;
                target.as_os_str().as_bytes().to_vec()
            };
            #[cfg(not(unix))]
            let target_bytes = match target.to_str() {
                Some(s) => s.as_bytes().to_vec(),
                None => return VerifiedOutcome::Modified,
            };
            match crate::crlf::hash_bytes_as_blob(&target_bytes) {
                Ok(oid) if oid == index_oid => VerifiedOutcome::Clean {
                    oid,
                    // Symlink blobs are the target string; no filters or
                    // mode bits can diverge once type and target match.
                    diff_safe: DiffSafety::Safe,
                },
                _ => VerifiedOutcome::Modified,
            }
        }
        Mode::FILE | Mode::FILE_EXECUTABLE => {
            if !fs_meta.is_file() || fs_meta.is_symlink() {
                return VerifiedOutcome::Modified;
            }
            let stat_present = entry.stat.mtime.secs != 0;
            if stat_present
                && matches!(
                    text_attr,
                    crate::crlf::TextAttr::Unset | crate::crlf::TextAttr::Unspecified
                )
                && fs_meta.len() % (u32::MAX as u64 + 1) != u64::from(entry.stat.size)
            {
                return VerifiedOutcome::Modified;
            }
            let Ok((oid, outcome)) = crate::hash_object::with_emfile_retry(|| {
                crate::crlf::hash_file_for_verification(abs_path, text_attr)
            }) else {
                return VerifiedOutcome::Modified;
            };
            if oid != index_oid {
                return VerifiedOutcome::Modified;
            }

            #[cfg(unix)]
            let exec_matches = (entry.mode == Mode::FILE_EXECUTABLE) == fs_meta.is_executable();
            // git ignores the executable bit where the filesystem can't
            // represent it (core.fileMode=false, the default on Windows).
            #[cfg(not(unix))]
            let exec_matches = true;

            let diff_safe = if !exec_matches || outcome.normalized {
                DiffSafety::Unsafe
            } else if outcome.crlf_count == 0 {
                DiffSafety::Safe
            } else {
                DiffSafety::SafeIfEolInert
            };

            VerifiedOutcome::Clean { oid, diff_safe }
        }
        _ => VerifiedOutcome::Modified,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use tempfile::TempDir;
    use turbopath::{AbsoluteSystemPathBuf, RelativeUnixPathBuf};

    use super::*;

    fn path(s: &str) -> RelativeUnixPathBuf {
        RelativeUnixPathBuf::new(s).unwrap()
    }

    fn pad_hex(s: &str) -> String {
        format!("{:0<40}", s)
    }

    fn make_index(ls_tree: Vec<(&str, &str)>, status: Vec<(&str, bool)>) -> RepoGitIndex {
        let mut ls_tree_hashes: SortedGitHashes = ls_tree
            .into_iter()
            .map(|(p, h)| (path(p), OidHash::from_hex_str(&pad_hex(h))))
            .collect::<Vec<_>>();
        ls_tree_hashes.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut status_entries: Vec<RepoStatusEntry> = status
            .into_iter()
            .map(|(p, is_delete)| RepoStatusEntry {
                path: path(p),
                is_delete,
                is_untracked: false,
            })
            .collect();
        status_entries.sort_by(|a, b| a.path.cmp(&b.path));
        RepoGitIndex {
            root: AbsoluteSystemPathBuf::try_from(std::env::temp_dir()).unwrap(),
            ls_tree_hashes,
            status_entries,
            tracked_symlinks: Vec::new(),
            unsupported_paths: Vec::new(),
            untracked_symlinks: Vec::new(),
            untracked_entries_populated: true,
            diff_skip_blocked: true,
            eol_sensitive: false,
            cache_tree_root: None,
        }
    }

    fn write_file(root: &std::path::Path, rel_path: &str, contents: &str) {
        let full_path = root.join(rel_path);
        std::fs::create_dir_all(full_path.parent().unwrap()).unwrap();
        std::fs::write(full_path, contents).unwrap();
    }

    fn test_git_repo(root: &std::path::Path) -> GitRepo {
        let root = AbsoluteSystemPathBuf::try_from(root).unwrap();
        GitRepo::with_bin_and_root(GitRepo::find_bin().unwrap(), root)
    }

    fn git(root: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn tracked_symlink_lookup_ignoring_case_covers_folded_aliases() {
        let mut index = make_index(vec![], vec![]);
        index.tracked_symlinks = vec![path("packages/app/alias"), path("vendor/\u{212A}it")];

        for (prefix, expected) in [
            ("packages/app/alias/sub", true),
            ("packages/app/Alias/sub", true),
            ("PACKAGES/APP/ALIAS", true),
            ("Packages/App", true),
            ("packages/app/\u{E9}lias/sub", true),
            // U+212A KELVIN SIGN folds to `k`.
            ("vendor/kit/sub", true),
            ("packages/app/dist", false),
            ("packages/app/aliases/sub", false),
            ("packages/other/\u{E9}lias", false),
        ] {
            assert_eq!(
                index.has_tracked_symlink_for_prefix_with(prefix, true),
                expected,
                "{prefix}"
            );
        }

        assert!(index.has_tracked_symlink_for_prefix_with("packages/app/alias/sub", false));
        assert!(!index.has_tracked_symlink_for_prefix_with("packages/app/Alias/sub", false));
        assert_eq!(
            index.has_tracked_symlink_for_prefix("packages/app/Alias/sub"),
            cfg!(windows)
        );
    }

    #[test]
    fn test_size_changed_tracked_file_is_modified() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        git(root, &["init"]);
        git(root, &["config", "--local", "core.autocrlf", "false"]);

        write_file(root, "big.bin", "aaaaaaaa");
        git(root, &["add", "big.bin"]);

        write_file(root, "big.bin", &"b".repeat(64));

        let git_repo = test_git_repo(root);
        let index = RepoGitIndex::new_tracked(&git_repo).unwrap();
        assert!(
            index
                .status_entries
                .iter()
                .any(|entry| entry.path == path("big.bin") && !entry.is_delete),
            "size-changed file must classify as modified: {:?}",
            index.status_entries.len()
        );
    }

    #[test]
    fn test_size_gate_skipped_when_normalization_forced() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        git(root, &["init"]);
        git(root, &["config", "--local", "core.autocrlf", "false"]);
        write_file(root, ".gitattributes", "crlf.txt text\n");
        git(root, &["add", ".gitattributes"]);

        write_file(root, "crlf.txt", "a\r\nb\r\n");
        git(root, &["add", "crlf.txt"]);

        write_file(root, "crlf.txt", "a\nb\r\n");

        let git_repo = test_git_repo(root);
        let index = RepoGitIndex::new_tracked(&git_repo).unwrap();
        assert!(
            index
                .status_entries
                .iter()
                .all(|entry| entry.path != path("crlf.txt")),
            "normalized-content match must verify clean, not modified: {:?}",
            index.status_entries.len()
        );
    }

    #[test]
    fn test_same_size_content_change_is_modified() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        git(root, &["init"]);
        git(root, &["config", "--local", "core.autocrlf", "false"]);

        write_file(root, "code.ts", "aaaaaaaa");
        git(root, &["add", "code.ts"]);
        write_file(root, "code.ts", "bbbbbbbb");

        let git_repo = test_git_repo(root);
        let index = RepoGitIndex::new_tracked(&git_repo).unwrap();
        assert!(
            index
                .status_entries
                .iter()
                .any(|entry| entry.path == path("code.ts") && !entry.is_delete),
            "same-size content change must classify as modified: {:?}",
            index.status_entries.len()
        );
    }

    #[test]
    fn test_same_size_same_content_is_clean() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        git(root, &["init"]);
        git(root, &["config", "--local", "core.autocrlf", "false"]);

        write_file(root, "code.ts", "aaaaaaaa");
        git(root, &["add", "code.ts"]);
        write_file(root, "code.ts", "aaaaaaaa");

        let git_repo = test_git_repo(root);
        let index = RepoGitIndex::new_tracked(&git_repo).unwrap();
        assert!(
            index
                .status_entries
                .iter()
                .all(|entry| entry.path != path("code.ts")),
            "identical content must verify clean: {:?}",
            index.status_entries.len()
        );
    }

    fn add_gitignore(
        root: &std::path::Path,
        dir: &str,
        patterns: &str,
        matchers: &mut HashMap<std::path::PathBuf, ignore::gitignore::Gitignore>,
    ) {
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gitignore = dir.join(".gitignore");
        std::fs::write(&gitignore, patterns).unwrap();

        let mut builder = ignore::gitignore::GitignoreBuilder::new(&dir);
        builder.add(&gitignore);
        matchers.insert(dir, builder.build().unwrap());
    }

    #[test]
    fn test_empty_prefix_returns_all_files() {
        let index = make_index(
            vec![
                ("apps/web/src/index.ts", "aaa"),
                ("packages/ui/button.tsx", "bbb"),
                ("root-file.json", "ccc"),
            ],
            vec![],
        );
        let (hashes, to_hash) = index.get_package_hashes(&path("")).unwrap();
        assert_eq!(hashes.len(), 3);
        assert!(to_hash.is_empty());
    }

    #[test]
    fn test_prefix_filters_to_package_and_strips_prefix() {
        let index = make_index(
            vec![
                ("apps/web/src/index.ts", "aaa"),
                ("apps/web/package.json", "bbb"),
                ("apps/docs/README.md", "ccc"),
                ("packages/ui/button.tsx", "ddd"),
            ],
            vec![],
        );
        let (hashes, to_hash) = index.get_package_hashes(&path("apps/web")).unwrap();
        assert_eq!(hashes.len(), 2);
        assert_eq!(*hashes.get(&path("src/index.ts")).unwrap(), *pad_hex("aaa"));
        assert_eq!(*hashes.get(&path("package.json")).unwrap(), *pad_hex("bbb"));
        assert!(to_hash.is_empty());
    }

    #[test]
    fn test_prefix_does_not_match_sibling_with_shared_prefix() {
        let index = make_index(
            vec![
                ("apps/web/index.ts", "aaa"),
                ("apps/web-admin/index.ts", "bbb"),
            ],
            vec![],
        );
        let (hashes, _) = index.get_package_hashes(&path("apps/web")).unwrap();
        assert_eq!(hashes.len(), 1);
        assert!(hashes.contains_key(&path("index.ts")));
    }

    #[test]
    fn test_status_modified_file_added_to_to_hash() {
        let index = make_index(
            vec![("my-pkg/file.ts", "aaa")],
            vec![("my-pkg/new-file.ts", false)],
        );
        let (hashes, to_hash) = index.get_package_hashes(&path("my-pkg")).unwrap();
        assert_eq!(hashes.len(), 1);
        assert_eq!(to_hash, vec![path("my-pkg/new-file.ts")]);
    }

    #[test]
    fn test_status_deleted_file_removed_from_hashes() {
        let index = make_index(
            vec![("my-pkg/keep.ts", "aaa"), ("my-pkg/deleted.ts", "bbb")],
            vec![("my-pkg/deleted.ts", true)],
        );
        let (hashes, to_hash) = index.get_package_hashes(&path("my-pkg")).unwrap();
        assert_eq!(hashes.len(), 1);
        assert!(hashes.contains_key(&path("keep.ts")));
        assert!(to_hash.is_empty());
    }

    #[test]
    fn test_status_entries_for_other_packages_ignored() {
        let index = make_index(
            vec![("pkg-a/file.ts", "aaa")],
            vec![("pkg-b/new.ts", false), ("pkg-b/gone.ts", true)],
        );
        let (hashes, to_hash) = index.get_package_hashes(&path("pkg-a")).unwrap();
        assert_eq!(hashes.len(), 1);
        assert!(to_hash.is_empty());
    }

    #[test]
    fn test_empty_prefix_with_status() {
        let index = make_index(
            vec![("file.ts", "aaa")],
            vec![("new.ts", false), ("file.ts", true)],
        );
        let (hashes, to_hash) = index.get_package_hashes(&path("")).unwrap();
        assert!(hashes.is_empty());
        assert_eq!(to_hash, vec![path("new.ts")]);
    }

    #[test]
    fn test_sorted_status_binary_search_matches_linear_scan() {
        let status = vec![
            ("apps/docs/new.ts", false),
            ("apps/web/changed.ts", false),
            ("apps/web-admin/added.ts", false),
            ("apps/web/deleted.ts", true),
            ("packages/ui/modified.ts", false),
            ("root-new.ts", false),
        ];
        let index = make_index(
            vec![
                ("apps/docs/index.ts", "aaa"),
                ("apps/web/index.ts", "bbb"),
                ("apps/web/deleted.ts", "ccc"),
                ("apps/web-admin/index.ts", "ddd"),
                ("packages/ui/button.tsx", "eee"),
            ],
            status,
        );

        let (hashes, to_hash) = index.get_package_hashes(&path("apps/web")).unwrap();
        assert_eq!(hashes.len(), 1);
        assert!(hashes.contains_key(&path("index.ts")));
        assert_eq!(to_hash, vec![path("apps/web/changed.ts")]);

        let (_, to_hash) = index.get_package_hashes(&path("apps/web-admin")).unwrap();
        assert_eq!(to_hash, vec![path("apps/web-admin/added.ts")]);

        let (_, to_hash) = index.get_package_hashes(&path("")).unwrap();
        assert_eq!(to_hash.len(), 5);
    }

    #[test]
    fn test_range_query_equivalence_with_binary_search() {
        let ls_tree_data = vec![
            ("apps/docs/README.md", "aaa"),
            ("apps/docs/package.json", "bbb"),
            ("apps/web-admin/index.ts", "ccc"),
            ("apps/web/package.json", "ddd"),
            ("apps/web/src/index.ts", "eee"),
            ("apps/web/src/utils.ts", "fff"),
            ("packages/ui/button.tsx", "111"),
            ("packages/ui/package.json", "222"),
            ("root.json", "333"),
        ];
        let index = make_index(ls_tree_data.clone(), vec![]);

        let (hashes, _) = index.get_package_hashes(&path("apps/web")).unwrap();
        assert_eq!(hashes.len(), 3);

        let (hashes, _) = index.get_package_hashes(&path("apps/docs")).unwrap();
        assert_eq!(hashes.len(), 2);

        let (hashes, _) = index.get_package_hashes(&path("packages/ui")).unwrap();
        assert_eq!(hashes.len(), 2);

        let (hashes, _) = index.get_package_hashes(&path("nonexistent")).unwrap();
        assert_eq!(hashes.len(), 0);

        let sorted_vec: Vec<(RelativeUnixPathBuf, String)> = ls_tree_data
            .iter()
            .map(|(p, h)| (path(p), h.to_string()))
            .collect();
        assert!(sorted_vec.windows(2).all(|w| w[0].0 < w[1].0));

        let prefix = "apps/web";
        let range_start = path(&format!("{prefix}/"));
        let range_end = path(&format!("{prefix}0"));
        let lo = sorted_vec.partition_point(|(k, _)| *k < range_start);
        let hi = sorted_vec.partition_point(|(k, _)| *k < range_end);
        let vec_results: Vec<_> = sorted_vec[lo..hi]
            .iter()
            .map(|(p, h)| (p.clone(), h.clone()))
            .collect();

        let btree: BTreeMap<RelativeUnixPathBuf, String> = ls_tree_data
            .iter()
            .map(|(p, h)| (path(p), h.to_string()))
            .collect();
        let btree_results: Vec<_> = btree
            .range(range_start..range_end)
            .map(|(p, h)| (p.clone(), h.clone()))
            .collect();
        assert_eq!(vec_results, btree_results);
    }

    #[test]
    fn test_full_copy_preserves_all_entries() {
        let ls_tree_data = vec![("a.ts", "111"), ("b/c.ts", "222"), ("d/e/f.ts", "333")];
        let index = make_index(ls_tree_data, vec![]);
        let (hashes, to_hash) = index.get_package_hashes(&path("")).unwrap();
        assert_eq!(hashes.len(), 3);
        assert_eq!(*hashes.get(&path("a.ts")).unwrap(), *pad_hex("111"));
        assert!(to_hash.is_empty());
    }

    #[test]
    fn test_indexed_gitignore_matchers_consult_ancestors_only() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        let mut matchers = HashMap::new();

        add_gitignore(root, "", "root-ignore\n", &mut matchers);
        add_gitignore(root, "packages/ui", "dist/\n", &mut matchers);
        add_gitignore(root, "apps/web", "dist/\n", &mut matchers);

        assert!(is_ignored_by_indexed_gitignore_matchers(
            &matchers,
            root,
            &root.join("root-ignore"),
            false,
        ));
        assert!(is_ignored_by_indexed_gitignore_matchers(
            &matchers,
            root,
            &root.join("packages/ui/dist/index.js"),
            false,
        ));
        assert!(!is_ignored_by_indexed_gitignore_matchers(
            &matchers,
            root,
            &root.join("packages/core/dist/index.js"),
            false,
        ));
    }

    #[test]
    fn test_find_untracked_files_uses_dirty_gitignore_status_entries() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        let git = test_git_repo(root);

        write_file(root, ".gitignore", "node_modules/\n");
        write_file(root, "pkg-a/.gitignore", "dist/\n");
        write_file(root, "pkg-a/src/index.ts", "tracked");
        write_file(root, "pkg-a/package.json", "{}");
        write_file(root, "pkg-a/keep.ts", "untracked");
        write_file(root, "pkg-a/node_modules/dep/index.js", "ignored by root");
        write_file(root, "pkg-a/dist/out.js", "ignored by nested");

        let index = make_index(
            vec![("pkg-a/package.json", "aaa"), ("pkg-a/src/index.ts", "bbb")],
            vec![(".gitignore", false), ("pkg-a/.gitignore", false)],
        );

        let prefixes = [path("pkg-a")];
        let mut untracked = find_untracked_files(
            &git,
            &index.ls_tree_hashes,
            &index.status_entries,
            Some(&prefixes),
        )
        .unwrap()
        .paths;
        untracked.sort();

        assert_eq!(untracked, vec![path("pkg-a/keep.ts")]);
    }

    #[test]
    fn test_find_untracked_files_nested_whitelist_overrides_parent_ignore() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        let git = test_git_repo(root);

        write_file(root, ".gitignore", "*.log\n");
        write_file(root, "pkg/.gitignore", "!important.log\n");
        write_file(root, "pkg/package.json", "{}");
        write_file(root, "pkg/important.log", "untracked, whitelisted");
        write_file(root, "pkg/debug.log", "ignored by root");
        write_file(root, "other.log", "ignored by root");

        let index = make_index(
            vec![("pkg/package.json", "aaa")],
            vec![(".gitignore", false), ("pkg/.gitignore", false)],
        );

        let mut untracked =
            find_untracked_files(&git, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        untracked.sort();

        assert_eq!(untracked, vec![path("pkg/important.log")]);
    }

    #[test]
    fn test_find_untracked_files_catch_all_gitignore_dir() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        let git = test_git_repo(root);

        write_file(root, "fixtures/.gitignore", "*\n");
        write_file(root, "fixtures/generated.js", "ignored");
        write_file(root, "fixtures/deep/nested.js", "ignored");
        write_file(root, "visible.ts", "untracked");

        let index = make_index(vec![], vec![("fixtures/.gitignore", false)]);

        let mut untracked =
            find_untracked_files(&git, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        untracked.sort();

        assert_eq!(untracked, vec![path("visible.ts")]);
    }

    #[test]
    fn test_find_untracked_files_catch_all_gitignore_with_whitelist() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        let git = test_git_repo(root);

        write_file(root, "fixtures/.gitignore", "*\n!keep.js\n");
        write_file(root, "fixtures/keep.js", "untracked, whitelisted");
        write_file(root, "fixtures/generated.js", "ignored");

        let index = make_index(vec![], vec![("fixtures/.gitignore", false)]);

        let mut untracked =
            find_untracked_files(&git, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        untracked.sort();

        assert_eq!(untracked, vec![path("fixtures/keep.js")]);
    }

    #[test]
    fn test_find_untracked_files_ignores_suffix_named_gitignore_files() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        let git = test_git_repo(root);

        write_file(root, "pkg/template.gitignore", "*.log\n");
        write_file(root, "pkg/debug.log", "untracked");

        let index = make_index(vec![("pkg/template.gitignore", "aaa")], vec![]);

        let mut untracked =
            find_untracked_files(&git, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        untracked.sort();

        assert_eq!(untracked, vec![path("pkg/debug.log")]);
    }

    #[test]
    fn test_find_untracked_files_ignores_untracked_suffix_named_gitignore_files() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        let git = test_git_repo(root);

        write_file(root, "pkg/Node.gitignore", "*.log\n");
        write_file(root, "pkg/debug.log", "untracked");

        let index = make_index(vec![], vec![]);

        let mut untracked =
            find_untracked_files(&git, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        untracked.sort();

        assert_eq!(
            untracked,
            vec![path("pkg/Node.gitignore"), path("pkg/debug.log")]
        );
    }

    #[test]
    fn test_find_untracked_files_uses_core_excludes_file() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        git(root, &["init"]);
        let repo = test_git_repo(root);

        write_file(root, "global-excludes", "generated.js\n");
        let excludes = root.join("global-excludes");
        git(
            root,
            &[
                "config",
                "--local",
                "core.excludesFile",
                excludes.to_str().unwrap(),
            ],
        );

        write_file(root, "lib/generated.js", "ignored by global excludes");
        write_file(root, "lib/kept.js", "untracked, kept");

        let index = make_index(vec![("global-excludes", "bbb")], vec![]);

        let mut untracked =
            find_untracked_files(&repo, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        untracked.sort();

        assert_eq!(untracked, vec![path("lib/kept.js")]);
    }

    #[test]
    fn test_untracked_gitignore_negation_overrides_core_excludes_file() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        let external = TempDir::new().unwrap();
        git(root, &["init"]);
        let repo = test_git_repo(root);

        let excludes = external.path().join("excludes");
        std::fs::write(&excludes, "*.js\n").unwrap();
        git(
            root,
            &[
                "config",
                "--local",
                "core.excludesFile",
                excludes.to_str().unwrap(),
            ],
        );

        write_file(root, ".gitignore", "!keep.js\n");
        write_file(root, "keep.js", "rescued by untracked root .gitignore");
        write_file(root, "drop.js", "ignored by external excludes");
        write_file(root, "pkg/keep.js", "rescued inside scoped package");
        write_file(root, "pkg/drop.js", "ignored inside scoped package");

        let index = make_index(vec![], vec![]);

        let mut full =
            find_untracked_files(&repo, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        full.sort();
        assert_eq!(
            full,
            vec![path(".gitignore"), path("keep.js"), path("pkg/keep.js")]
        );

        let prefixes = [path("pkg")];
        let mut scoped = find_untracked_files(
            &repo,
            &index.ls_tree_hashes,
            &index.status_entries,
            Some(&prefixes),
        )
        .unwrap()
        .paths;
        scoped.sort();
        assert_eq!(scoped, vec![path(".gitignore"), path("pkg/keep.js")]);
    }

    #[test]
    fn test_untracked_gitignore_directory_rule_prunes_descendants_on_post_filter() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        git(root, &["init"]);
        let repo = test_git_repo(root);

        write_file(root, "packages/new/.gitignore", "dist/\n");
        write_file(root, "packages/new/dist/output.js", "ignored build output");
        write_file(
            root,
            "packages/new/dist/nested/bundle.js",
            "ignored nested output",
        );
        write_file(root, "packages/new/src/index.js", "tracked source");

        let index = make_index(vec![], vec![]);

        let mut full =
            find_untracked_files(&repo, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        full.sort();
        assert_eq!(
            full,
            vec![
                path("packages/new/.gitignore"),
                path("packages/new/src/index.js"),
            ]
        );

        let prefixes = [path("packages/new")];
        let mut scoped = find_untracked_files(
            &repo,
            &index.ls_tree_hashes,
            &index.status_entries,
            Some(&prefixes),
        )
        .unwrap()
        .paths;
        scoped.sort();
        assert_eq!(
            scoped,
            vec![
                path("packages/new/.gitignore"),
                path("packages/new/src/index.js"),
            ]
        );
    }

    #[test]
    fn test_ignored_untracked_gitignore_still_applies_its_rules() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        let external = TempDir::new().unwrap();
        git(root, &["init"]);
        let repo = test_git_repo(root);

        let excludes = external.path().join("excludes");
        std::fs::write(&excludes, ".gitignore\n").unwrap();
        git(
            root,
            &[
                "config",
                "--local",
                "core.excludesFile",
                excludes.to_str().unwrap(),
            ],
        );

        write_file(root, ".gitignore", "node_modules/\n");
        write_file(root, "node_modules/dependency.js", "ignored by .gitignore");
        write_file(root, "src/app.js", "untracked source");

        let index = make_index(vec![], vec![]);

        let mut untracked =
            find_untracked_files(&repo, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        untracked.sort();
        assert_eq!(untracked, vec![path("src/app.js")]);
    }

    #[test]
    fn test_find_untracked_files_uses_info_exclude() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        git(root, &["init"]);
        let repo = test_git_repo(root);

        write_file(root, ".git/info/exclude", "secret.txt\n");
        write_file(root, "secret.txt", "ignored by info/exclude");
        write_file(root, "visible.txt", "untracked");

        let index = make_index(vec![], vec![]);

        let mut untracked =
            find_untracked_files(&repo, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        untracked.sort();

        assert_eq!(untracked, vec![path("visible.txt")]);
    }

    #[test]
    fn test_find_untracked_files_reads_info_exclude_from_linked_worktree() {
        let tempdir = TempDir::new().unwrap();
        let main = tempdir.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init"]);
        git(&main, &["config", "--local", "user.name", "test"]);
        git(
            &main,
            &["config", "--local", "user.email", "test@example.com"],
        );
        write_file(&main, "tracked.txt", "tracked\n");
        git(&main, &["add", "tracked.txt"]);
        git(&main, &["commit", "-q", "-m", "init"]);

        let linked = tempdir.path().join("linked");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "side",
                linked.to_str().unwrap(),
            ],
        );

        write_file(&main, ".git/info/exclude", "secret.txt\n");
        write_file(&linked, "secret.txt", "ignored by info/exclude");
        write_file(&linked, "visible.txt", "untracked");

        let repo = test_git_repo(&linked);
        let index = make_index(vec![("tracked.txt", "aaa")], vec![]);

        let mut untracked =
            find_untracked_files(&repo, &index.ls_tree_hashes, &index.status_entries, None)
                .unwrap()
                .paths;
        untracked.sort();

        assert_eq!(untracked, vec![path("visible.txt")]);
    }

    #[test]
    fn test_status_binary_search_matches_linear_scan() {
        let index = make_index(
            vec![
                ("apps/docs/README.md", "aaa"),
                ("apps/web-admin/index.ts", "bbb"),
                ("apps/web/index.ts", "ccc"),
                ("apps/web/lib.ts", "ddd"),
                ("packages/ui/button.tsx", "eee"),
            ],
            vec![
                ("apps/docs/new-doc.md", false),
                ("apps/web-admin/deleted.ts", true),
                ("apps/web/dirty.ts", false),
                ("apps/web/index.ts", true),
                ("packages/ui/new-component.tsx", false),
                ("root-level-file.ts", false),
            ],
        );

        let (hashes, to_hash) = index.get_package_hashes(&path("apps/web")).unwrap();
        assert_eq!(hashes.len(), 1);
        assert_eq!(to_hash, vec![path("apps/web/dirty.ts")]);

        let (hashes, to_hash) = index.get_package_hashes(&path("apps/web-admin")).unwrap();
        assert_eq!(hashes.len(), 1);
        assert!(to_hash.is_empty());

        let (hashes, to_hash) = index.get_package_hashes(&path("apps/docs")).unwrap();
        assert_eq!(hashes.len(), 1);
        assert_eq!(to_hash, vec![path("apps/docs/new-doc.md")]);

        let (hashes, to_hash) = index.get_package_hashes(&path("packages/ui")).unwrap();
        assert_eq!(hashes.len(), 1);
        assert_eq!(to_hash, vec![path("packages/ui/new-component.tsx")]);

        let (hashes, to_hash) = index.get_package_hashes(&path("")).unwrap();
        assert_eq!(hashes.len(), 4);
        assert_eq!(to_hash.len(), 4);
    }

    #[test]
    fn test_status_substring_prefix_not_matched() {
        let index = make_index(
            vec![("pkg/file.ts", "aaa"), ("pkg-extra/file.ts", "bbb")],
            vec![("pkg-extra/dirty.ts", false), ("pkg/dirty.ts", false)],
        );

        let (_, to_hash) = index.get_package_hashes(&path("pkg")).unwrap();
        assert_eq!(to_hash, vec![path("pkg/dirty.ts")]);

        let (_, to_hash) = index.get_package_hashes(&path("pkg-extra")).unwrap();
        assert_eq!(to_hash, vec![path("pkg-extra/dirty.ts")]);
    }

    #[test]
    fn test_status_binary_search_empty_status() {
        let index = make_index(vec![("pkg/a.ts", "aaa"), ("pkg/b.ts", "bbb")], vec![]);
        let (hashes, to_hash) = index.get_package_hashes(&path("pkg")).unwrap();
        assert_eq!(hashes.len(), 2);
        assert!(to_hash.is_empty());
    }

    #[test]
    fn test_status_all_entries_same_package() {
        let index = make_index(
            vec![("pkg/a.ts", "aaa")],
            vec![("pkg/b.ts", false), ("pkg/c.ts", false), ("pkg/a.ts", true)],
        );
        let (hashes, to_hash) = index.get_package_hashes(&path("pkg")).unwrap();
        assert!(hashes.is_empty(), "a.ts was deleted");
        assert_eq!(to_hash, vec![path("pkg/b.ts"), path("pkg/c.ts")]);
    }

    #[test]
    fn test_untracked_scope_none_prefixes_is_full_walk() {
        let scope = UntrackedScope::new(None);
        assert!(scope.is_full_walk);
        assert!(scope.should_visit_dir("anything"));
        assert!(scope.should_consider_file("any/file.ts", false));
        assert!(scope.is_within_selected_prefix("any/path"));
    }

    #[test]
    fn test_untracked_scope_empty_string_prefix_is_full_walk() {
        let prefixes = [path("")];
        let scope = UntrackedScope::new(Some(&prefixes));
        assert!(scope.is_full_walk);
        assert!(scope.should_visit_dir("packages/a"));
        assert!(scope.should_consider_file("packages/a/file.ts", false));
    }

    #[test]
    fn test_untracked_scope_nested_prefixes_deduplicated() {
        let prefixes = [path("packages/a"), path("packages/a/sub")];
        let scope = UntrackedScope::new(Some(&prefixes));
        assert!(!scope.is_full_walk);
        assert_eq!(scope.prefixes.len(), 1);
        assert_eq!(scope.prefixes[0], "packages/a");
    }

    #[test]
    fn test_untracked_scope_duplicate_prefixes_deduplicated() {
        let prefixes = [path("packages/a"), path("packages/b"), path("packages/a")];
        let scope = UntrackedScope::new(Some(&prefixes));
        assert_eq!(scope.prefixes.len(), 2);
    }

    #[test]
    fn test_untracked_scope_should_visit_dir_ancestor_traversal() {
        let prefixes = [path("packages/a")];
        let scope = UntrackedScope::new(Some(&prefixes));

        assert!(scope.should_visit_dir(""), "root dir");
        assert!(scope.should_visit_dir("packages"), "parent of prefix");
        assert!(scope.should_visit_dir("packages/a"), "exact prefix");
        assert!(scope.should_visit_dir("packages/a/src"), "child of prefix");
    }

    #[test]
    fn test_untracked_scope_should_visit_dir_sibling_excluded() {
        let prefixes = [path("packages/a")];
        let scope = UntrackedScope::new(Some(&prefixes));

        assert!(!scope.should_visit_dir("packages/b"), "sibling excluded");
        assert!(!scope.should_visit_dir("apps"), "unrelated dir excluded");
        assert!(
            !scope.should_visit_dir("packages/ab"),
            "substring prefix not matched"
        );
    }

    #[test]
    fn test_untracked_scope_should_consider_file_within_prefix() {
        let prefixes = [path("packages/a")];
        let scope = UntrackedScope::new(Some(&prefixes));

        assert!(scope.should_consider_file("packages/a/file.ts", false));
        assert!(scope.should_consider_file("packages/a/src/deep.ts", false));
    }

    #[test]
    fn test_untracked_scope_should_consider_file_outside_prefix() {
        let prefixes = [path("packages/a")];
        let scope = UntrackedScope::new(Some(&prefixes));

        assert!(!scope.should_consider_file("packages/b/file.ts", false));
        assert!(!scope.should_consider_file("root.json", false));
    }

    #[test]
    fn test_untracked_scope_ancestor_gitignore_considered() {
        let prefixes = [path("packages/a")];
        let scope = UntrackedScope::new(Some(&prefixes));

        assert!(scope.should_consider_file(".gitignore", true));
        assert!(scope.should_consider_file("packages/.gitignore", true));
        assert!(scope.should_consider_file("packages/a/.gitignore", true));
        assert!(!scope.should_consider_file("packages/b/.gitignore", true));
    }

    #[test]
    fn test_untracked_scope_empty_prefixes_slice_considers_nothing() {
        let prefixes: Vec<RelativeUnixPathBuf> = vec![];
        let scope = UntrackedScope::new(Some(&prefixes));
        assert!(!scope.is_full_walk);
        assert!(!scope.should_consider_file("any/file.ts", false));
        assert!(scope.should_visit_dir(""));
    }

    #[test]
    fn test_untracked_scope_multiple_disjoint_prefixes() {
        let prefixes = [path("apps/web"), path("packages/ui")];
        let scope = UntrackedScope::new(Some(&prefixes));

        assert!(scope.should_visit_dir("apps"));
        assert!(scope.should_visit_dir("apps/web"));
        assert!(scope.should_visit_dir("packages"));
        assert!(scope.should_visit_dir("packages/ui"));
        assert!(!scope.should_visit_dir("apps/docs"));
        assert!(!scope.should_visit_dir("packages/utils"));

        assert!(scope.should_consider_file("apps/web/index.ts", false));
        assert!(scope.should_consider_file("packages/ui/button.tsx", false));
        assert!(!scope.should_consider_file("apps/docs/readme.md", false));
    }

    #[test]
    fn test_partition_existing_paths_for_hashing_reuses_clean_tracked_only() {
        let index = make_index(
            vec![
                ("pkg/clean.ts", "aaa"),
                ("pkg/also-clean.ts", "bbb"),
                ("root/config.json", "ccc"),
            ],
            vec![("pkg/dirty.ts", false), ("pkg/deleted.ts", true)],
        );

        let (known_hashes, to_hash) = index.partition_existing_paths_for_hashing(vec![
            path("pkg/clean.ts"),
            path("pkg/dirty.ts"),
            path("pkg/deleted.ts"),
            path("pkg/untracked.ts"),
            path("root/config.json"),
        ]);

        assert_eq!(
            known_hashes,
            vec![
                (path("pkg/clean.ts"), OidHash::from_hex_str(&pad_hex("aaa"))),
                (
                    path("root/config.json"),
                    OidHash::from_hex_str(&pad_hex("ccc"))
                ),
            ]
        );
        assert_eq!(
            to_hash,
            vec![
                path("pkg/dirty.ts"),
                path("pkg/deleted.ts"),
                path("pkg/untracked.ts"),
            ]
        );
    }

    #[test]
    fn test_two_phase_preserves_sorted_ls_tree_order_with_mixed_stale_and_clean() {
        let tempdir = TempDir::new().unwrap();
        let root = tempdir.path();
        git(root, &["init"]);
        git(root, &["config", "--local", "core.autocrlf", "false"]);

        // Create enough files to span multiple stat chunks and interleave
        // clean, small stat-stale-clean (Phase 1 inline), large (> 64 KiB)
        // stat-stale-clean (Phase 2 dynamic), modified, and deleted entries.
        let count = 300usize;
        let large_body = "x".repeat(70 * 1024);
        for i in 0..count {
            let body = if i % 15 == 0 {
                format!("{large_body}-{i}\n")
            } else {
                format!("body-{i}\n")
            };
            write_file(root, &format!("dir/file-{i:04}.txt"), &body);
        }
        git(root, &["add", "."]);

        // Rewrite every 3rd file with identical content (forces stat-stale
        // verification via Phase 2 while remaining clean), modify every 10th,
        // and delete every 17th.
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        let times = std::fs::FileTimes::new().set_modified(future);
        for i in 0..count {
            let p = root.join(format!("dir/file-{i:04}.txt"));
            if i % 17 == 0 {
                std::fs::remove_file(&p).unwrap();
            } else if i % 10 == 0 {
                std::fs::write(&p, format!("modified-{i}\n")).unwrap();
            } else if i % 3 == 0 {
                let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
                f.set_times(times).unwrap();
            }
        }

        let git_repo = test_git_repo(root);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(8)
            .stack_size(128 * 1024)
            .build()
            .unwrap();
        let index = pool
            .install(|| RepoGitIndex::new_tracked(&git_repo))
            .unwrap();

        assert!(
            index.ls_tree_hashes.windows(2).all(|w| w[0].0 < w[1].0),
            "ls_tree_hashes must remain strictly sorted after Phase 1 + Phase 2 merge"
        );

        let expected_clean = (0..count).filter(|i| i % 17 != 0 && i % 10 != 0).count();
        assert_eq!(index.ls_tree_hashes.len(), expected_clean);
        for i in 0..count {
            let rel = path(&format!("dir/file-{i:04}.txt"));
            if i % 17 == 0 {
                assert!(
                    index
                        .status_entries
                        .iter()
                        .any(|e| e.path == rel && e.is_delete)
                );
            } else if i % 10 == 0 {
                assert!(
                    index
                        .status_entries
                        .iter()
                        .any(|e| e.path == rel && !e.is_delete)
                );
            } else {
                assert!(
                    index
                        .ls_tree_hashes
                        .binary_search_by(|(p, _)| p.cmp(&rel))
                        .is_ok()
                );
            }
        }
    }
}

#[cfg(all(test, windows))]
mod listed_stats_tests {
    use super::*;
    use crate::test_utils::{commit_all, init_repo, tmp_dir};

    #[test]
    fn listed_stats_match_per_file_stats() {
        let (_tmp, root) = tmp_dir();
        init_repo(&root);
        root.join_component("root.txt")
            .create_with_contents("root")
            .unwrap();
        root.join_components(&["a", "b"]).create_dir_all().unwrap();
        root.join_components(&["a", "b", "nested.txt"])
            .create_with_contents("nested")
            .unwrap();
        root.join_components(&["a", "sibling.txt"])
            .create_with_contents("sibling")
            .unwrap();
        root.join_component("deleted.txt")
            .create_with_contents("deleted")
            .unwrap();
        commit_all(&root);
        root.join_component("deleted.txt").remove_file().unwrap();

        let index = gix_index::File::at(
            root.join_components(&[".git", "index"]).as_std_path(),
            gix_index::hash::Kind::Sha1,
            true,
            gix_index::decode::Options::default(),
        )
        .unwrap();
        let listed = listed_stats(&root, &index);
        assert_eq!(listed.len(), index.entries().len());
        for (entry, listed) in index.entries().iter().zip(&listed) {
            let rel = std::str::from_utf8(entry.path(&index)).unwrap();
            let abs = root.as_std_path().join(rel.replace('/', "\\"));
            let per_file = gix_index::fs::Metadata::from_path_no_follow(&abs)
                .ok()
                .map(|meta| gix_index::entry::Stat::from_fs(&meta).unwrap());
            assert_eq!(*listed, per_file, "{rel}");
        }
        assert_eq!(listed.iter().filter(|stat| stat.is_none()).count(), 1);
    }
}
