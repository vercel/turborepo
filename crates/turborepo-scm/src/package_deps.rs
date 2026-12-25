use globwalk::{Matcher, PackageInput, PatternSet, ValidatedGlob};
use tracing::{debug, warn};
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf, PathError,
};

use crate::{
    Error, GitHashes, GitRepo, RepoGitIndex, SCM,
    hash_object::{hash_discovered_objects, hash_objects},
};

/// The strategy used to hash a package's input files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileHashMethod {
    Git,
    Manual,
}

fn excluded_link(
    root: &AbsoluteSystemPath,
    path: &AbsoluteSystemPath,
    exclude_matcher: Option<&Matcher>,
) -> bool {
    let Some(exclude_matcher) = exclude_matcher else {
        return false;
    };
    if !crate::hash_object::has_symlink(root, path) {
        return false;
    }
    let Ok(relative) = root.anchor(path) else {
        return false;
    };
    exclude_matcher.is_excluded(&relative)
}

fn exclusion_matcher(excludes: &[PackageInput]) -> Result<Option<Matcher>, Error> {
    let patterns: Vec<&str> = excludes.iter().map(PackageInput::as_str).collect();
    if patterns.is_empty() {
        return Ok(None);
    }
    let matcher = PatternSet::new(&[] as &[&str], &patterns).exact_matcher()?;
    Ok(Some(matcher))
}

#[derive(Clone, Copy)]
pub(crate) enum InputSelection {
    Package { include_default_files: bool },
    Exact,
}

pub(crate) fn exact_input_exclusions<S: AsRef<str>>(
    package_path: &str,
    inputs: &[S],
) -> Result<Option<Matcher>, Error> {
    let exclusions: Vec<PackageInput> = inputs
        .iter()
        .filter(|input| input.as_ref().starts_with('!'))
        .map(|input| PackageInput::resolve(package_path, input.as_ref()))
        .collect::<Result<_, _>>()?;
    exclusion_matcher(&exclusions)
}

impl SCM {
    pub fn get_hashes_for_files(
        &self,
        turbo_root: &AbsoluteSystemPath,
        files: &[impl AsRef<AnchoredSystemPath>],
        allow_missing: bool,
    ) -> Result<GitHashes, Error> {
        if allow_missing {
            self.hash_existing_of(turbo_root, files.iter())
        } else {
            self.hash_files(turbo_root, files.iter())
        }
    }

    #[tracing::instrument(skip(self, turbo_root, package_path, inputs, on_method, repo_index))]
    pub fn get_package_file_hashes<S: AsRef<str>>(
        &self,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
        include_default_files: bool,
        on_method: Option<&mut dyn FnMut(FileHashMethod)>,
        repo_index: Option<&RepoGitIndex>,
    ) -> Result<GitHashes, Error> {
        self.get_input_file_hashes(
            turbo_root,
            package_path,
            inputs,
            InputSelection::Package {
                include_default_files,
            },
            on_method,
            repo_index,
        )
    }

    /// Hash only the selected inputs, without package defaults or mandatory
    /// config files.
    pub fn get_explicit_input_file_hashes<S: AsRef<str>>(
        &self,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
        repo_index: Option<&RepoGitIndex>,
    ) -> Result<GitHashes, Error> {
        self.get_input_file_hashes(
            turbo_root,
            package_path,
            inputs,
            InputSelection::Exact,
            None,
            repo_index,
        )
    }

    fn get_input_file_hashes<S: AsRef<str>>(
        &self,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
        selection: InputSelection,
        on_method: Option<&mut dyn FnMut(FileHashMethod)>,
        repo_index: Option<&RepoGitIndex>,
    ) -> Result<GitHashes, Error> {
        let hashes = match self {
            SCM::Manual(_) => {
                if let Some(on_method) = on_method {
                    on_method(FileHashMethod::Manual);
                }
                crate::manual::get_input_file_hashes_without_git(
                    turbo_root,
                    package_path,
                    inputs,
                    selection,
                    None,
                    None,
                )
            }
            SCM::Git(git) => {
                let result = match selection {
                    InputSelection::Package {
                        include_default_files,
                    } => git.get_package_file_hashes(
                        turbo_root,
                        package_path,
                        inputs,
                        include_default_files,
                        repo_index,
                    ),
                    InputSelection::Exact => git.get_package_file_hashes_from_inputs(
                        turbo_root,
                        package_path,
                        inputs,
                        false,
                        repo_index,
                    ),
                };
                match result {
                    Ok(hashes) => {
                        if let Some(on_method) = on_method {
                            on_method(FileHashMethod::Git);
                        }
                        Ok(hashes)
                    }
                    Err(err) => {
                        // If the error is a resource exhaustion (e.g. too many
                        // open files), falling back to manual hashing will fail
                        // too. Propagate directly.
                        if err.is_resource_exhaustion() {
                            warn!(
                                "git hashing failed for {:?} with resource error: {}",
                                package_path, err,
                            );
                            return Err(err);
                        }

                        if err.is_unsupported_git_path() {
                            return Err(err);
                        }

                        debug!(
                            "git hashing failed for {:?}: {}. Falling back to manual",
                            package_path, err,
                        );
                        if let Some(on_method) = on_method {
                            on_method(FileHashMethod::Manual);
                        }
                        crate::manual::get_input_file_hashes_without_git(
                            turbo_root,
                            package_path,
                            inputs,
                            selection,
                            Some(git.root()),
                            git.git_attrs(),
                        )
                    }
                }
            }
        }?;
        self.file_hash_mode()
            .apply(&turbo_root.resolve(package_path), hashes, true)
    }

    /// Hash tracked files selected by task outputs, without feeding generated
    /// (untracked) outputs back into the task's cache key. Paths are returned
    /// relative to the package, just like `get_package_file_hashes`.
    pub fn get_tracked_output_hashes(
        &self,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inclusions: &[String],
        exclusions: &[String],
        repo_index: Option<&RepoGitIndex>,
    ) -> Result<GitHashes, Error> {
        let SCM::Git(git) = self else {
            return Ok(GitHashes::new());
        };
        if inclusions.is_empty() {
            return Ok(GitHashes::new());
        }
        let package_unix_path = package_path.to_unix();
        let resolve = |glob: &String| {
            let glob = if package_unix_path.as_str().is_empty() {
                glob.clone()
            } else {
                format!("{package_unix_path}/{glob}")
            };
            glob.parse::<ValidatedGlob>()
        };
        let inclusions = inclusions
            .iter()
            .map(resolve)
            .collect::<Result<Vec<_>, _>>()?;
        let exclusions = exclusions
            .iter()
            .map(resolve)
            .collect::<Result<Vec<_>, _>>()?;
        let files = globwalk::globwalk_with_settings(
            turbo_root,
            &inclusions,
            &exclusions,
            globwalk::WalkType::Files,
            globwalk::Settings::default().follow_links_within_base(),
        )?;
        if files.is_empty() {
            return Ok(GitHashes::new());
        }
        let tracked = if repo_index.is_none() {
            // The output walk already validated selected paths. Unsupported
            // tracked paths elsewhere in the repository must not fail this query.
            match git.git_ls_files_cached_with_unsupported() {
                Ok(list) => list.paths.into_iter().collect(),
                Err(err) if git.has_no_index_file() => {
                    debug!(
                        "git ls-files failed for {:?}: {}. The repository has no index file, so \
                         no outputs are tracked",
                        package_path, err,
                    );
                    return Ok(GitHashes::new());
                }
                Err(err) => return Err(err),
            }
        } else {
            std::collections::HashSet::new()
        };
        let mut candidates = Vec::new();
        for file in files {
            let path = git.root().anchor(&file)?.to_unix();
            let mut logical: Option<&AbsoluteSystemPath> = Some(&file);
            let mut is_tracked = false;
            while let Some(current) = logical.filter(|current| *current != git.root()) {
                let relative = git.root().anchor(current)?.to_unix();
                let tracked_entry = match repo_index {
                    Some(index) => index.is_tracked(&relative),
                    None => tracked.contains(&relative),
                };
                if tracked_entry {
                    if relative == path {
                        is_tracked = true;
                        break;
                    }
                    if current
                        .symlink_metadata()
                        .is_ok_and(|meta| meta.file_type().is_symlink())
                    {
                        let target = file.to_realpath()?;
                        let real_root = git.root().to_realpath()?;
                        if let Ok(relative) = real_root.anchor(&target) {
                            let relative = relative.to_unix();
                            is_tracked = match repo_index {
                                Some(index) => index.is_tracked(&relative),
                                None => tracked.contains(&relative),
                            };
                        }
                        break;
                    }
                }
                logical = current.parent();
            }
            if is_tracked {
                candidates.push(path);
            }
        }
        let full_pkg_path = turbo_root.resolve(package_path);
        let pkg_prefix = git.root().anchor(&full_pkg_path)?.to_unix();
        let mut hashes = GitHashes::new();
        git.extend_hashes_from_candidates(
            turbo_root,
            &full_pkg_path,
            &pkg_prefix,
            repo_index,
            candidates,
            &mut hashes,
        )?;
        self.file_hash_mode().apply(&full_pkg_path, hashes, true)
    }

    pub fn hash_files(
        &self,
        turbo_root: &AbsoluteSystemPath,
        files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    ) -> Result<GitHashes, Error> {
        let hashes = match self {
            SCM::Manual(_) => crate::manual::hash_files(turbo_root, files, false, None, None),
            SCM::Git(git) => git.hash_files(turbo_root, files),
        }?;
        self.file_hash_mode().apply(turbo_root, hashes, false)
    }

    // hash_existing_of takes a list of files to hash and returns the hashes for the
    // files in that list that exist. Files in the list that do not exist are
    // skipped.
    pub fn hash_existing_of(
        &self,
        turbo_root: &AbsoluteSystemPath,
        files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    ) -> Result<GitHashes, Error> {
        self.hash_discovered_files(turbo_root, files)
    }

    pub fn hash_discovered_files(
        &self,
        turbo_root: &AbsoluteSystemPath,
        files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    ) -> Result<GitHashes, Error> {
        let hashes = match self {
            SCM::Manual(_) => crate::manual::hash_discovered_files(turbo_root, files, None, None),
            SCM::Git(git) => git.hash_discovered_files(turbo_root, files),
        }?;
        self.file_hash_mode().apply(turbo_root, hashes, true)
    }
}

impl GitRepo {
    fn has_no_index_file(&self) -> bool {
        crate::worktree::resolve_git_dir(self.root()).is_ok_and(|git_dir| {
            matches!(
                git_dir.join_component("index").as_std_path().try_exists(),
                Ok(false)
            )
        })
    }

    fn get_package_file_hashes<S: AsRef<str>>(
        &self,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
        include_default_files: bool,
        repo_index: Option<&RepoGitIndex>,
    ) -> Result<GitHashes, Error> {
        if inputs.is_empty() {
            return self.get_package_file_hashes_from_index(
                turbo_root,
                package_path,
                repo_index,
                &[],
            );
        }

        if !include_default_files {
            return self.get_package_file_hashes_from_inputs(
                turbo_root,
                package_path,
                inputs,
                true,
                repo_index,
            );
        }

        self.get_package_file_hashes_from_inputs_and_index(
            turbo_root,
            package_path,
            inputs,
            repo_index,
        )
    }

    #[tracing::instrument(skip(self, turbo_root, repo_index))]
    fn get_package_file_hashes_from_index(
        &self,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        repo_index: Option<&RepoGitIndex>,
        excludes: &[PackageInput],
    ) -> Result<GitHashes, Error> {
        let full_pkg_path = turbo_root.resolve(package_path);
        let git_to_pkg_path = self.root().anchor(&full_pkg_path)?;
        let pkg_prefix = git_to_pkg_path.to_unix();

        let (mut hashes, mut to_hash) = if let Some(index) = repo_index {
            index.get_package_hashes(&pkg_prefix)?
        } else {
            let mut hashes = self.git_ls_tree(&full_pkg_path)?;
            let to_hash = self.append_git_status(&full_pkg_path, &pkg_prefix, &mut hashes)?;
            (hashes, to_hash)
        };

        let linked = hashes
            .keys()
            .filter(|path| {
                crate::hash_object::has_symlink(turbo_root, &full_pkg_path.join_unix_path(path))
            })
            .cloned()
            .collect::<Vec<_>>();
        for path in linked {
            hashes.remove(&path);
            let repo_relative = self
                .root()
                .anchor(&full_pkg_path.join_unix_path(&path))?
                .to_unix();
            if !to_hash.contains(&repo_relative) {
                to_hash.push(repo_relative);
            }
        }
        let exclude_matcher = exclusion_matcher(excludes)?;
        to_hash.retain(|path| {
            !excluded_link(
                turbo_root,
                &self.root().join_unix_path(path),
                exclude_matcher.as_ref(),
            )
        });
        let linked_directories = to_hash
            .iter()
            .filter(|path| {
                std::fs::metadata(self.root().join_unix_path(path))
                    .is_ok_and(|metadata| metadata.is_dir())
            })
            .map(|path| {
                let absolute = self.root().join_unix_path(path);
                let relative = turbo_root.anchor(&absolute)?.to_unix();
                relative
                    .as_str()
                    .parse::<ValidatedGlob>()
                    .map_err(Error::from)
            })
            .collect::<Result<Vec<_>, Error>>()?;
        if !linked_directories.is_empty() {
            let exclusions = excludes
                .iter()
                .map(|input| input.glob().clone())
                .collect::<Vec<_>>();
            for file in globwalk::globwalk_with_settings(
                turbo_root,
                &linked_directories,
                &exclusions,
                globwalk::WalkType::Files,
                globwalk::Settings::default().follow_links_within_base(),
            )? {
                to_hash.push(self.root().anchor(&file)?.to_unix());
            }
        }

        // Git blob IDs cannot represent the cache-only OIDC normalization.
        // Re-read matching tracked files, even when Git considers them clean.
        let env_files = hashes
            .keys()
            .filter(|path| crate::crlf::is_env_local(path.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        for path in env_files {
            hashes.remove(&path);
            let repo_relative = self
                .root()
                .anchor(&full_pkg_path.join_unix_path(&path))?
                .to_unix();
            if !to_hash.contains(&repo_relative) {
                to_hash.push(repo_relative);
            }
        }

        // Note: to_hash is *git repo relative*
        hash_discovered_objects(
            turbo_root,
            self.root(),
            &full_pkg_path,
            to_hash,
            &mut hashes,
            self.git_attrs(),
            self.slowest_files.as_ref(),
        )?;
        Ok(hashes)
    }

    fn hash_files(
        &self,
        process_relative_to: &AbsoluteSystemPath,
        files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    ) -> Result<GitHashes, Error> {
        let mut hashes = GitHashes::new();
        let to_hash = self.repo_relative_paths(process_relative_to, files)?;
        // Note: to_hash is *git repo relative*
        hash_objects(
            self.root(),
            process_relative_to,
            to_hash,
            &mut hashes,
            self.git_attrs(),
            self.slowest_files.as_ref(),
        )?;
        Ok(hashes)
    }

    fn hash_discovered_files(
        &self,
        process_relative_to: &AbsoluteSystemPath,
        files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    ) -> Result<GitHashes, Error> {
        let mut hashes = GitHashes::new();
        let to_hash = self.repo_relative_paths(process_relative_to, files)?;
        hash_discovered_objects(
            process_relative_to,
            self.root(),
            process_relative_to,
            to_hash,
            &mut hashes,
            self.git_attrs(),
            self.slowest_files.as_ref(),
        )?;
        Ok(hashes)
    }

    fn repo_relative_paths(
        &self,
        process_relative_to: &AbsoluteSystemPath,
        files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    ) -> Result<Vec<turbopath::RelativeUnixPathBuf>, PathError> {
        files
            .map(|file| {
                Ok(self
                    .root()
                    .anchor(&process_relative_to.resolve(file.as_ref()))?
                    .to_unix())
            })
            .collect()
    }

    fn git_relative_to_package_relative(
        &self,
        full_pkg_path: &AbsoluteSystemPath,
        pkg_prefix: &turbopath::RelativeUnixPathBuf,
        git_relative: &turbopath::RelativeUnixPathBuf,
    ) -> turbopath::RelativeUnixPathBuf {
        turbopath::RelativeUnixPath::strip_prefix(git_relative, pkg_prefix)
            .ok()
            .map(|stripped| stripped.to_owned())
            .unwrap_or_else(|| {
                let full_file_path = self.root().join_unix_path(git_relative);
                AnchoredSystemPathBuf::relative_path_between(full_pkg_path, &full_file_path)
                    .to_unix()
            })
    }

    fn extend_hashes_from_candidates(
        &self,
        turbo_root: &AbsoluteSystemPath,
        full_pkg_path: &AbsoluteSystemPath,
        pkg_prefix: &turbopath::RelativeUnixPathBuf,
        repo_index: Option<&RepoGitIndex>,
        candidate_paths: Vec<turbopath::RelativeUnixPathBuf>,
        hashes: &mut GitHashes,
    ) -> Result<(), Error> {
        if candidate_paths.is_empty() {
            return Ok(());
        }

        let (known_hashes, mut to_hash) = if let Some(index) = repo_index {
            index.partition_existing_paths_for_hashing(candidate_paths)
        } else {
            (Vec::new(), candidate_paths)
        };

        hashes.reserve(known_hashes.len() + to_hash.len());
        for (git_relative, oid) in known_hashes {
            if crate::crlf::is_env_local(git_relative.as_str())
                || crate::hash_object::has_symlink(
                    turbo_root,
                    &self.root().join_unix_path(&git_relative),
                )
            {
                to_hash.push(git_relative);
                continue;
            }
            let package_relative =
                self.git_relative_to_package_relative(full_pkg_path, pkg_prefix, &git_relative);
            hashes.insert(package_relative, oid);
        }

        if !to_hash.is_empty() {
            let mut new_hashes = GitHashes::with_capacity(to_hash.len());
            hash_discovered_objects(
                turbo_root,
                self.root(),
                full_pkg_path,
                to_hash,
                &mut new_hashes,
                self.git_attrs(),
                self.slowest_files.as_ref(),
            )?;
            hashes.extend(new_hashes);
        }

        Ok(())
    }

    /// Hash input files outside the git root (e.g. `$TURBO_ROOT$/../file`).
    /// Git can't address them, so read them from disk and key them relative
    /// to the package, the same way manual hashing does, instead of failing
    /// the whole package over to manual hashing.
    fn hash_files_outside_root(
        &self,
        turbo_root: &AbsoluteSystemPath,
        full_pkg_path: &AbsoluteSystemPath,
        files: &[AbsoluteSystemPathBuf],
        hashes: &mut GitHashes,
    ) -> Result<(), Error> {
        for file in files {
            let attr_path =
                AnchoredSystemPathBuf::relative_path_between(self.root(), file).to_unix();
            if let Some(hash) = crate::manual::hash_discovered_file(
                turbo_root,
                file,
                attr_path.as_str(),
                self.git_attrs(),
            )? {
                let package_relative =
                    AnchoredSystemPathBuf::relative_path_between(full_pkg_path, file).to_unix();
                hashes.insert(package_relative, hash);
            }
        }
        Ok(())
    }

    #[tracing::instrument(skip(self, turbo_root, inputs, repo_index))]
    fn get_package_file_hashes_from_inputs<S: AsRef<str>>(
        &self,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
        include_configs: bool,
        repo_index: Option<&RepoGitIndex>,
    ) -> Result<GitHashes, Error> {
        let full_pkg_path = turbo_root.resolve(package_path);
        let package_unix_path_buf = package_path.to_unix();
        let pkg_prefix = self.root().anchor(&full_pkg_path)?.to_unix();
        let package_unix_path = package_unix_path_buf.as_str();

        let extra_inputs: &[&str] = if include_configs {
            &globwalk::PACKAGE_CONFIG_INPUTS
        } else {
            &[]
        };
        let total_inputs = inputs.len() + extra_inputs.len();

        let mut inclusions = Vec::with_capacity(total_inputs);
        let mut exclusions = Vec::with_capacity(total_inputs);

        let all_inputs = inputs
            .iter()
            .map(|s| s.as_ref())
            .chain(extra_inputs.iter().copied());
        for raw_glob in all_inputs {
            let input = PackageInput::resolve(package_unix_path, raw_glob)?;
            if input.is_exclusion() {
                exclusions.push(input.into_glob());
            } else {
                inclusions.push(input.into_glob());
            }
        }
        let files = globwalk::globwalk_with_settings(
            turbo_root,
            &inclusions,
            &exclusions,
            globwalk::WalkType::Files,
            globwalk::Settings::default().follow_links_within_base(),
        )?;
        let exact_exclusions = if include_configs {
            None
        } else {
            exact_input_exclusions(package_unix_path, inputs)?
        };
        let mut candidate_paths = Vec::with_capacity(files.len());
        let mut outside_root = Vec::new();
        for entry in &files {
            if let Some(exact_exclusions) = exact_exclusions.as_ref() {
                let repo_relative = AnchoredSystemPathBuf::relative_path_between(turbo_root, entry);
                if exact_exclusions.is_excluded(&repo_relative) {
                    continue;
                }
            }
            match self.root().anchor(entry) {
                Ok(git_relative) => candidate_paths.push(git_relative.to_unix()),
                Err(PathError::NotParent(..)) => outside_root.push(entry.clone()),
                Err(err) => return Err(err.into()),
            }
        }
        let mut hashes = GitHashes::with_capacity(files.len());
        self.extend_hashes_from_candidates(
            turbo_root,
            &full_pkg_path,
            &pkg_prefix,
            repo_index,
            candidate_paths,
            &mut hashes,
        )?;
        self.hash_files_outside_root(turbo_root, &full_pkg_path, &outside_root, &mut hashes)?;
        Ok(hashes)
    }

    #[tracing::instrument(skip(self, turbo_root, inputs, repo_index))]
    fn get_package_file_hashes_from_inputs_and_index<S: AsRef<str>>(
        &self,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
        repo_index: Option<&RepoGitIndex>,
    ) -> Result<GitHashes, Error> {
        let package_unix_path_buf = package_path.to_unix();
        let package_unix_path = package_unix_path_buf.as_str();
        let full_pkg_path = turbo_root.resolve(package_path);
        let pkg_prefix = self.root().anchor(&full_pkg_path)?.to_unix();

        let mut includes = Vec::new();
        let mut excludes = Vec::new();
        for input in inputs {
            let input_str = input.as_ref();
            if input_str.starts_with('!') {
                excludes.push(PackageInput::resolve(package_unix_path, input_str)?);
            } else {
                includes.push(input_str);
            }
        }

        let mut hashes = self.get_package_file_hashes_from_index(
            turbo_root,
            package_path,
            repo_index,
            &excludes,
        )?;

        // Include globs can find files not in the git index (e.g. gitignored files
        // that a user explicitly wants to track). Walk the filesystem for these
        // files but skip re-hashing any already known from the index.
        //
        // Optimization: separate literal file paths from actual glob patterns.
        // Literal paths (e.g. "$TURBO_ROOT$/tsconfig.json") are resolved with a
        // single stat syscall instead of compiling a glob regex and walking a
        // directory tree.
        if !includes.is_empty() {
            let mut glob_inclusions = Vec::new();
            let mut literal_to_hash = Vec::new();
            let mut outside_root = Vec::new();

            // Exclusions apply to the filesystem walk as well as to the
            // in-memory filter below, so walked files outside the index are
            // excluded too.
            let glob_exclusions: Vec<ValidatedGlob> =
                excludes.iter().map(|input| input.glob().clone()).collect();

            let all = includes
                .iter()
                .copied()
                .chain(globwalk::PACKAGE_CONFIG_INPUTS);
            let link_exclusions = exclusion_matcher(&excludes)?;
            for raw_glob in all {
                if !globwalk::is_glob_pattern(raw_glob) {
                    // Literal file path — resolve directly via stat instead of
                    // compiling a glob and walking directories.
                    let resolved =
                        full_pkg_path.join_unix_path(turbopath::RelativeUnixPath::new(raw_glob)?);
                    match std::fs::metadata(&resolved) {
                        Ok(meta) if meta.is_dir() => {
                            // Directory literal — fall through to the glob
                            // walker which will expand it via
                            // add_doublestar_to_dir (e.g. "src" -> "src/**").
                            glob_inclusions.push(
                                PackageInput::resolve(package_unix_path, raw_glob)?.into_glob(),
                            );
                        }
                        Ok(_) => {
                            let git_relative = match self.root().anchor(&resolved) {
                                Ok(git_relative) => git_relative.to_unix(),
                                Err(PathError::NotParent(..)) => {
                                    // The in-memory exclusion filter below can't
                                    // see files outside the repository, so let
                                    // the walker apply exclusions, as manual
                                    // hashing does.
                                    glob_inclusions.push(
                                        PackageInput::resolve(package_unix_path, raw_glob)?
                                            .into_glob(),
                                    );
                                    continue;
                                }
                                Err(err) => return Err(err.into()),
                            };
                            let pkg_relative = turbopath::RelativeUnixPath::strip_prefix(
                                &git_relative,
                                &pkg_prefix,
                            )
                            .ok()
                            .map(|s| s.to_owned());
                            let already_known = pkg_relative
                                .as_ref()
                                .is_some_and(|rel| hashes.contains_key(rel));
                            if !already_known
                                && !excluded_link(turbo_root, &resolved, link_exclusions.as_ref())
                            {
                                literal_to_hash.push(git_relative);
                            }
                        }
                        Err(_) => {}
                    }
                } else {
                    glob_inclusions
                        .push(PackageInput::resolve(package_unix_path, raw_glob)?.into_glob());
                }
            }

            // Hash any literal files discovered via direct stat.
            if !literal_to_hash.is_empty() {
                self.extend_hashes_from_candidates(
                    turbo_root,
                    &full_pkg_path,
                    &pkg_prefix,
                    repo_index,
                    literal_to_hash,
                    &mut hashes,
                )?;
            }

            // Only do the expensive glob walk for patterns that are actual globs.
            if !glob_inclusions.is_empty() {
                let files = globwalk::globwalk_with_settings(
                    turbo_root,
                    &glob_inclusions,
                    &glob_exclusions,
                    globwalk::WalkType::Files,
                    globwalk::Settings::default().follow_links_within_base(),
                )?;

                let mut to_hash = Vec::new();
                for entry in files {
                    let git_relative = match self.root().anchor(&entry) {
                        Ok(git_relative) => git_relative.to_unix(),
                        Err(PathError::NotParent(..)) => {
                            outside_root.push(entry);
                            continue;
                        }
                        Err(err) => return Err(err.into()),
                    };
                    let pkg_relative =
                        turbopath::RelativeUnixPath::strip_prefix(&git_relative, &pkg_prefix)
                            .ok()
                            .map(|s| s.to_owned());
                    let already_known = pkg_relative
                        .as_ref()
                        .is_some_and(|rel| hashes.contains_key(rel));
                    if !already_known {
                        to_hash.push(git_relative);
                    }
                }

                if !to_hash.is_empty() {
                    self.extend_hashes_from_candidates(
                        turbo_root,
                        &full_pkg_path,
                        &pkg_prefix,
                        repo_index,
                        to_hash,
                        &mut hashes,
                    )?;
                }
            }

            self.hash_files_outside_root(turbo_root, &full_pkg_path, &outside_root, &mut hashes)?;
        }

        // Apply excludes via in-memory matching — no filesystem walk needed since
        // we already know all the paths from the combined index + includes.
        // Hash keys are package-relative, so resolve them into the same
        // repo-root-relative space as the exclusion globs before matching.
        if let Some(exclude_matcher) = exclusion_matcher(&excludes)? {
            hashes.retain(|key, _| {
                let Some(repo_path) =
                    globwalk::resolve_package_path(package_unix_path, key.as_str())
                else {
                    return true;
                };
                !exclude_matcher.is_excluded(&*repo_path)
            });
        }

        Ok(hashes)
    }
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, collections::HashMap, process::Command};

    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf};

    use super::*;
    use crate::{OidHash, manual::get_package_file_hashes_without_git};

    fn tmp_dir() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp_dir = tempfile::tempdir().unwrap();
        let dir = AbsoluteSystemPathBuf::try_from(tmp_dir.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        (tmp_dir, dir)
    }

    fn require_git_cmd(repo_root: &AbsoluteSystemPathBuf, args: &[&str]) {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(repo_root);
        assert!(cmd.output().unwrap().status.success());
    }

    fn setup_repository(repo_root: &AbsoluteSystemPathBuf) {
        let cmds: &[&[&str]] = &[
            &["init", "."],
            &["config", "--local", "user.name", "test"],
            &["config", "--local", "user.email", "test@example.com"],
        ];
        for cmd in cmds {
            require_git_cmd(repo_root, cmd);
        }
    }

    fn commit_all(repo_root: &AbsoluteSystemPathBuf) {
        let cmds: &[&[&str]] = &[&["add", "."], &["commit", "-m", "foo"]];
        for cmd in cmds {
            require_git_cmd(repo_root, cmd);
        }
    }

    #[test]
    fn test_tracked_outputs_with_nested_turbo_root_and_no_git_index() {
        let (_tmp, root) = tmp_dir();
        setup_repository(&root);
        let turbo_root = root.join_component("project");
        let package_path = AnchoredSystemPath::new("packages/app").unwrap();
        let license = turbo_root.join_components(&["packages", "app", "dist", "LICENSE"]);
        license.ensure_dir().unwrap();
        license.create_with_contents("license v1").unwrap();
        let inclusions = vec!["dist/**".to_owned()];
        let scm = SCM::new(&turbo_root);
        // An unborn repository may have no index yet; generated outputs are not inputs.
        assert!(
            scm.get_tracked_output_hashes(&turbo_root, package_path, &inclusions, &[], None)
                .unwrap()
                .is_empty()
        );
        assert!(
            SCM::Manual(crate::FileHashMode::ContentOnly)
                .get_tracked_output_hashes(&turbo_root, package_path, &inclusions, &[], None)
                .unwrap()
                .is_empty()
        );
        require_git_cmd(&root, &["add", "."]);
        for indexed in [false, true] {
            let index = indexed.then(|| scm.build_repo_index(16).unwrap());
            let hashes = scm
                .get_tracked_output_hashes(
                    &turbo_root,
                    package_path,
                    &inclusions,
                    &[],
                    index.as_ref(),
                )
                .unwrap();
            assert_eq!(hashes.len(), 1);
            assert!(hashes.contains_key(&RelativeUnixPathBuf::new("dist/LICENSE").unwrap()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_tracked_outputs_ignore_unrelated_non_utf8_paths() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let (_tmp, root) = tmp_dir();
        setup_repository(&root);
        let license = root.join_components(&["dist", "LICENSE"]);
        license.ensure_dir().unwrap();
        license.create_with_contents("license").unwrap();
        commit_all(&root);
        let blob = Command::new("git")
            .args(["rev-parse", "HEAD:dist/LICENSE"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(blob.status.success());
        let blob = String::from_utf8(blob.stdout).unwrap();
        let output = Command::new("git")
            .args([
                "update-index",
                "--add",
                "--cacheinfo",
                "100644",
                blob.trim(),
            ])
            .arg(OsString::from_vec(b"unrelated-\xff".to_vec()))
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(output.status.success());
        require_git_cmd(&root, &["commit", "-m", "track non-UTF-8 path"]);
        let scm = SCM::new(&root);
        let index = scm.build_repo_index(16).unwrap();
        let package = AnchoredSystemPath::new("").unwrap();
        let outputs = vec!["dist/**".to_owned()];
        let fallback = scm
            .get_tracked_output_hashes(&root, package, &outputs, &[], None)
            .unwrap();
        let indexed = scm
            .get_tracked_output_hashes(&root, package, &outputs, &[], Some(&index))
            .unwrap();
        assert_eq!(fallback, indexed);
        assert_eq!(fallback.len(), 1);
    }

    #[test]
    fn test_tracked_outputs_are_empty_when_git_fails_without_an_index_file() {
        let (_tmp, root) = tmp_dir();
        root.join_component(".git").create_dir_all().unwrap();
        let stale = root.join_components(&["packages", "app", "dist", "stale.js"]);
        stale.ensure_dir().unwrap();
        stale.create_with_contents("stale output").unwrap();
        let scm = SCM::new_with_git_root(&root, root.clone());
        assert!(!scm.is_manual());
        assert!(
            scm.get_tracked_output_hashes(
                &root,
                AnchoredSystemPath::new("packages/app").unwrap(),
                &["dist/**".to_owned()],
                &[],
                None,
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn test_tracked_outputs_fail_when_git_fails_with_an_index_file() {
        let (_tmp, root) = tmp_dir();
        setup_repository(&root);
        let tracked = root.join_components(&["packages", "app", "dist", "LICENSE"]);
        tracked.ensure_dir().unwrap();
        tracked.create_with_contents("license").unwrap();
        require_git_cmd(&root, &["add", "."]);
        let scm = SCM::new(&root);
        let read = || {
            scm.get_tracked_output_hashes(
                &root,
                AnchoredSystemPath::new("packages/app").unwrap(),
                &["dist/**".to_owned()],
                &[],
                None,
            )
        };
        assert_eq!(read().unwrap().len(), 1);
        root.join_components(&[".git", "HEAD"]).remove().unwrap();
        assert!(root.join_components(&[".git", "index"]).exists());
        assert!(read().is_err());
    }

    #[test]
    fn exact_inputs_do_not_inject_configs_or_defaults() {
        let (_tmp, root) = tmp_dir();
        setup_repository(&root);
        for path in [
            "pkg/package.json",
            "pkg/turbo.json",
            "pkg/turbo.jsonc",
            "pkg/source.rs",
            "pkg/node_modules/data/schema.json",
            "pkg/node_modules/data/nested/other.json",
            "pkg/node_modules/data/skip.json",
            "pkg/node_modules/database/junk.json",
            "shared/schema.json",
        ] {
            let file = root.join_unix_path(turbopath::RelativeUnixPath::new(path).unwrap());
            file.ensure_dir().unwrap();
            file.create_with_contents("{}\n").unwrap();
        }
        root.join_component(".gitignore")
            .create_with_contents("node_modules/\n")
            .unwrap();
        commit_all(&root);
        let package = AnchoredSystemPathBuf::try_from("pkg").unwrap();
        let git = SCM::new(&root);
        assert!(!git.is_manual());
        for scm in [git, SCM::Manual(crate::FileHashMode::ContentOnly)] {
            for (patterns, expected) in [
                (vec![], vec![]),
                (vec!["!source.rs"], vec![]),
                (
                    vec!["node_modules/data/schema.json"],
                    vec!["node_modules/data/schema.json"],
                ),
                (
                    vec!["node_modules/data", "!**/skip.json"],
                    vec![
                        "node_modules/data/schema.json",
                        "node_modules/data/nested/other.json",
                    ],
                ),
                (
                    vec![
                        "node_modules/**/*.json",
                        "!node_modules/database/**",
                        "!**/skip.json",
                        "!**/nested",
                    ],
                    vec!["node_modules/data/schema.json"],
                ),
                (vec!["../shared"], vec!["../shared/schema.json"]),
                (vec!["../shared/*.json", "!../shared/schema.json"], vec![]),
                (vec!["package.json", "!package.json"], vec![]),
                (vec!["turbo.jsonc"], vec!["turbo.jsonc"]),
            ] {
                let hashes = scm
                    .get_explicit_input_file_hashes(&root, &package, &patterns, None)
                    .unwrap();
                let mut actual: Vec<_> = hashes.keys().map(|path| path.as_str()).collect();
                let mut expected = expected;
                actual.sort();
                expected.sort();
                assert_eq!(actual, expected, "scm={scm:?}, inputs={patterns:?}");
            }
        }
    }

    #[test]
    fn test_hash_symlink() {
        let (_, tmp_root) = tmp_dir();
        let git_root = tmp_root.join_component("actual_repo");
        git_root.create_dir_all().unwrap();
        setup_repository(&git_root);
        git_root.join_component("inside").create_dir_all().unwrap();
        let link = git_root.join_component("link");
        link.symlink_to_dir("inside").unwrap();
        git_root
            .join_components(&["inside", "input.txt"])
            .create_with_contents("input")
            .unwrap();
        let pkg_path = git_root.anchor(&git_root).unwrap();
        let scm = SCM::new(&git_root);
        let hashes = scm
            .get_package_file_hashes(&git_root, &pkg_path, &["link"], false, None, None)
            .unwrap();
        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("link/input.txt").unwrap()));

        let manual_hashes =
            get_package_file_hashes_without_git(&git_root, &pkg_path, &["link"], false, None, None)
                .unwrap();
        assert_eq!(hashes, manual_hashes);
    }

    #[test]
    fn test_missing_explicit_file_errors_with_git() {
        let (_tmp, repo_root) = tmp_dir();
        setup_repository(&repo_root);
        let scm = SCM::new(&repo_root);
        let missing = AnchoredSystemPathBuf::try_from("missing-global-dependency.txt").unwrap();

        let error = scm
            .get_hashes_for_files(&repo_root, std::slice::from_ref(&missing), false)
            .unwrap_err();

        assert!(
            error.to_string().contains("missing-global-dependency.txt"),
            "missing explicit dependency should fail with path context: {error}"
        );

        let hashes = scm
            .hash_discovered_files(&repo_root, std::slice::from_ref(&missing).iter())
            .unwrap();
        assert!(hashes.is_empty());

        let directory = AnchoredSystemPathBuf::try_from("directory").unwrap();
        repo_root.resolve(&directory).create_dir_all().unwrap();
        let hashes = SCM::Manual(crate::FileHashMode::ContentOnly)
            .hash_discovered_files(&repo_root, [missing, directory].iter())
            .unwrap();
        assert!(hashes.is_empty());
    }

    #[test]
    fn test_repo_wide_inputs_include_configured_git_metadata() -> Result<(), Error> {
        let (_tmp, repo_root) = tmp_dir();
        repo_root
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_repo_wide_inputs_include_configured_git_metadata",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        repo_root
            .join_component("source.js")
            .create_with_contents("export {}")
            .map_err(|source| crate::Error::Io {
                operation: "test_repo_wide_inputs_include_configured_git_metadata",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        setup_repository(&repo_root);
        commit_all(&repo_root);

        let SCM::Git(git) = SCM::new(&repo_root) else {
            panic!("expected git SCM");
        };
        let root_package = AnchoredSystemPathBuf::try_from("")?;
        let inputs = ["**/*", ".git/config"];

        let git_hashes =
            git.get_package_file_hashes(&repo_root, &root_package, &inputs, true, None)?;
        let fallback_hashes = get_package_file_hashes_without_git(
            &repo_root,
            &root_package,
            &inputs,
            true,
            Some(&repo_root),
            None,
        )?;
        let manual_hashes = get_package_file_hashes_without_git(
            &repo_root,
            &root_package,
            &inputs,
            true,
            None,
            None,
        )?;
        let default_manual_hashes = get_package_file_hashes_without_git::<&str>(
            &repo_root,
            &root_package,
            &[],
            false,
            Some(&repo_root),
            None,
        )?;
        let exclusion_only_hashes = get_package_file_hashes_without_git(
            &repo_root,
            &root_package,
            &["!source.js"],
            true,
            Some(&repo_root),
            None,
        )?;

        for hashes in [&git_hashes, &fallback_hashes, &manual_hashes] {
            assert!(hashes.contains_key(&RelativeUnixPathBuf::new("source.js").unwrap()));
            assert!(
                hashes.contains_key(&RelativeUnixPathBuf::new(".git/config").unwrap()),
                "configured Git metadata must be hashed: {hashes:?}"
            );
        }
        assert!(
            default_manual_hashes
                .keys()
                .all(|path| !path.as_str().starts_with(".git")),
            "default inputs must not hash Git metadata: {default_manual_hashes:?}"
        );
        assert!(
            exclusion_only_hashes
                .keys()
                .all(|path| !path.as_str().starts_with(".git")),
            "exclusions must not opt into Git metadata: {exclusion_only_hashes:?}"
        );
        Ok(())
    }

    #[test]
    fn test_repo_wide_inputs_include_configured_worktree_metadata() -> Result<(), Error> {
        let (_tmp_main, main_root) = tmp_dir();
        let (_tmp_worktree, worktree_parent) = tmp_dir();
        main_root
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_repo_wide_inputs_include_configured_worktree_metadata",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        main_root
            .join_component("source.js")
            .create_with_contents("export {}")
            .map_err(|source| crate::Error::Io {
                operation: "test_repo_wide_inputs_include_configured_worktree_metadata",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        setup_repository(&main_root);
        commit_all(&main_root);

        let worktree_root = worktree_parent.join_component("linked");
        require_git_cmd(
            &main_root,
            &[
                "worktree",
                "add",
                worktree_root.as_str(),
                "-b",
                "repo-wide-input-test",
            ],
        );

        let SCM::Git(git) = SCM::new(&worktree_root) else {
            panic!("expected git SCM");
        };
        let root_package = AnchoredSystemPathBuf::try_from("")?;
        let inputs = ["**/*", ".git"];

        let git_hashes =
            git.get_package_file_hashes(&worktree_root, &root_package, &inputs, true, None)?;
        let fallback_hashes = get_package_file_hashes_without_git(
            &worktree_root,
            &root_package,
            &inputs,
            true,
            Some(&worktree_root),
            None,
        )?;
        let manual_hashes = get_package_file_hashes_without_git(
            &worktree_root,
            &root_package,
            &inputs,
            true,
            None,
            None,
        )?;

        for hashes in [&git_hashes, &fallback_hashes, &manual_hashes] {
            assert!(hashes.contains_key(&RelativeUnixPathBuf::new("source.js").unwrap()));
            assert!(
                hashes.contains_key(&RelativeUnixPathBuf::new(".git").unwrap()),
                "configured linked-worktree .git pointer must be hashed: {hashes:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_get_package_deps_fallback() {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let my_pkg_dir = repo_root.join_component("my-pkg");
        my_pkg_dir.create_dir_all().unwrap();

        // create file 1
        let committed_file_path = my_pkg_dir.join_component("committed-file");
        committed_file_path
            .create_with_contents("committed bytes")
            .unwrap();

        setup_repository(&repo_root);
        commit_all(&repo_root);
        let git = SCM::new(&repo_root);
        assert_matches!(git, SCM::Git(_));
        // Remove the .git directory to trigger an error in git hashing
        repo_root.join_component(".git").remove_dir_all().unwrap();
        let pkg_path = repo_root.anchor(&my_pkg_dir).unwrap();
        let mut reported = Vec::new();
        let hashes = git
            .get_package_file_hashes::<&str>(
                &repo_root,
                &pkg_path,
                &[],
                false,
                Some(&mut |method| reported.push(method)),
                None,
            )
            .unwrap();
        let mut expected = GitHashes::new();
        expected.insert(
            RelativeUnixPathBuf::new("committed-file").unwrap(),
            OidHash::from_hex_str("3a29e62ea9ba15c4a4009d1f605d391cdd262033"),
        );
        assert_eq!(hashes, expected);
        assert_eq!(reported, vec![FileHashMethod::Manual]);
    }

    #[test]
    fn test_file_hash_method_callback_reports_git_and_manual() {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let my_pkg_dir = repo_root.join_component("my-pkg");
        my_pkg_dir.create_dir_all().unwrap();
        my_pkg_dir
            .join_component("file.txt")
            .create_with_contents("hello")
            .unwrap();

        let pkg_path = repo_root.anchor(&my_pkg_dir).unwrap();

        let manual = SCM::new(&repo_root);
        assert_matches!(manual, SCM::Manual(_));
        let mut manual_reported = Vec::new();
        let manual_hashes = manual
            .get_package_file_hashes::<&str>(
                &repo_root,
                &pkg_path,
                &[],
                false,
                Some(&mut |method| manual_reported.push(method)),
                None,
            )
            .unwrap();
        assert_eq!(manual_reported, vec![FileHashMethod::Manual]);

        setup_repository(&repo_root);
        commit_all(&repo_root);

        let git = SCM::new(&repo_root);
        assert_matches!(git, SCM::Git(_));
        let mut git_reported = Vec::new();
        let git_hashes = git
            .get_package_file_hashes::<&str>(
                &repo_root,
                &pkg_path,
                &[],
                false,
                Some(&mut |method| git_reported.push(method)),
                None,
            )
            .unwrap();
        assert_eq!(git_reported, vec![FileHashMethod::Git]);
        assert_eq!(git_hashes, manual_hashes);
    }

    #[test]
    fn test_get_package_deps() -> Result<(), Error> {
        // Directory structure:
        // <root>/
        //   package.json
        //   turbo.json
        //   .gitignore
        //   new-root-file <- new file not added to git
        //   my-pkg/
        //     package.json
        //     turbo.json
        //     $TURBO_DEFAULT$ <- ignored by git
        //     committed-file
        //     deleted-file
        //     uncommitted-file <- new file not added to git
        //     dir/
        //       nested-file
        //       ignored-file    <- ignored by git
        let (_repo_root_tmp, repo_root) = tmp_dir();

        // create a root package.json
        let root_pkg_json_path = repo_root.join_component("package.json");
        root_pkg_json_path
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create a root turbo.json
        let root_turbo_json_path = repo_root.join_component("turbo.json");
        root_turbo_json_path
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create the package directory
        let my_pkg_dir = repo_root.join_component("my-pkg");
        my_pkg_dir
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create a gitignore file
        let gitignore_path = repo_root.join_component(".gitignore");
        gitignore_path
            .create_with_contents("my-pkg/dir/ignored-file\nmy-pkg/$TURBO_DEFAULT$")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create file 1
        let committed_file_path = my_pkg_dir.join_component("committed-file");
        committed_file_path
            .create_with_contents("committed bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create file 2
        let deleted_file_path = my_pkg_dir.join_component("deleted-file");
        deleted_file_path
            .create_with_contents("delete-me")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create file 3
        let nested_file_path = my_pkg_dir.join_components(&["dir", "nested-file"]);
        nested_file_path
            .ensure_dir()
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        nested_file_path
            .create_with_contents("nested")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create a package package.json
        let pkg_json_path = my_pkg_dir.join_component("package.json");
        pkg_json_path
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create a package turbo.json
        let turbo_json_path = my_pkg_dir.join_component("turbo.json");
        turbo_json_path
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        setup_repository(&repo_root);
        commit_all(&repo_root);
        let git = SCM::new(&repo_root);
        let SCM::Git(git) = git else {
            panic!("expected git, found {git:?}");
        };

        // remove a file
        deleted_file_path
            .remove()
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create another untracked file in git
        let uncommitted_file_path = my_pkg_dir.join_component("uncommitted-file");
        uncommitted_file_path
            .create_with_contents("uncommitted bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create an untracked file in git up a level
        let root_file_path = repo_root.join_component("new-root-file");
        root_file_path
            .create_with_contents("new-root bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create a file that will be ignored
        let ignored_file_path = my_pkg_dir.join_components(&["dir", "ignored-file"]);
        ignored_file_path
            .ensure_dir()
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        ignored_file_path
            .create_with_contents("ignored")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // create a file that matches the $TURBO_DEFAULT$ token to test the edge case
        let token_file_path = my_pkg_dir.join_components(&["$TURBO_DEFAULT$"]);
        token_file_path
            .ensure_dir()
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        token_file_path
            .create_with_contents("maybe-rename?")
            .map_err(|source| crate::Error::Io {
                operation: "test_get_package_deps",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        let package_path = AnchoredSystemPathBuf::try_from("my-pkg")?;

        let all_expected = to_hash_map(&[
            ("committed-file", "3a29e62ea9ba15c4a4009d1f605d391cdd262033"),
            (
                "uncommitted-file",
                "4e56ad89387e6379e4e91ddfe9872cf6a72c9976",
            ),
            ("package.json", "9e26dfeeb6e641a33dae4961196235bdb965b21b"),
            ("turbo.json", "9e26dfeeb6e641a33dae4961196235bdb965b21b"),
            (
                "dir/nested-file",
                "bfe53d766e64d78f80050b73cd1c88095bc70abb",
            ),
        ]);
        let hashes =
            git.get_package_file_hashes::<&str>(&repo_root, &package_path, &[], false, None)?;
        assert_eq!(hashes, all_expected);

        // add the new root file as an option
        let mut all_expected = all_expected.clone();
        all_expected.insert(
            RelativeUnixPathBuf::new("../new-root-file").unwrap(),
            OidHash::from_hex_str("8906ddcdd634706188bd8ef1c98ac07b9be3425e"),
        );
        all_expected.insert(
            RelativeUnixPathBuf::new("dir/ignored-file").unwrap(),
            OidHash::from_hex_str("5537770d04ec8aaf7bae2d9ff78866de86df415c"),
        );
        all_expected.insert(
            RelativeUnixPathBuf::new("$TURBO_DEFAULT$").unwrap(),
            OidHash::from_hex_str("2f26c7b914476b3c519e4f0fbc0d16c52a60d178"),
        );

        let input_tests: &[(&[&str], bool, &[&str])] = &[
            (
                &["uncommitted-file"],
                false,
                &["package.json", "turbo.json", "uncommitted-file"],
            ),
            (
                &["**/*-file"],
                false,
                &[
                    "committed-file",
                    "uncommitted-file",
                    "package.json",
                    "turbo.json",
                    "dir/nested-file",
                    "dir/ignored-file",
                ],
            ),
            (
                &["../**/*-file"],
                false,
                &[
                    "committed-file",
                    "uncommitted-file",
                    "package.json",
                    "turbo.json",
                    "dir/nested-file",
                    "dir/ignored-file",
                    "../new-root-file",
                ],
            ),
            (
                &["**/{uncommitted,committed}-file"],
                false,
                &[
                    "committed-file",
                    "uncommitted-file",
                    "package.json",
                    "turbo.json",
                ],
            ),
            (
                &["../**/{new-root,uncommitted,committed}-file"],
                false,
                &[
                    "committed-file",
                    "uncommitted-file",
                    "package.json",
                    "turbo.json",
                    "../new-root-file",
                ],
            ),
            (
                &["$TURBO_DEFAULT$"],
                true,
                &[
                    "committed-file",
                    "uncommitted-file",
                    "package.json",
                    "turbo.json",
                    "$TURBO_DEFAULT$",
                    "dir/nested-file",
                ],
            ),
            (
                &["$TURBO_DEFAULT$", "!dir/*"],
                true,
                &[
                    "committed-file",
                    "uncommitted-file",
                    "package.json",
                    "turbo.json",
                    "$TURBO_DEFAULT$",
                ],
            ),
            (
                &["$TURBO_DEFAULT$", "!committed-file", "dir/ignored-file"],
                true,
                &[
                    "uncommitted-file",
                    "package.json",
                    "turbo.json",
                    "dir/ignored-file",
                    "dir/nested-file",
                    "$TURBO_DEFAULT$",
                ],
            ),
            (
                &["!committed-file", "$TURBO_DEFAULT$", "dir/ignored-file"],
                true,
                &[
                    "uncommitted-file",
                    "package.json",
                    "turbo.json",
                    "dir/ignored-file",
                    "dir/nested-file",
                    "$TURBO_DEFAULT$",
                ],
            ),
        ];
        for (inputs, include_default_files, expected_files) in input_tests {
            let expected: GitHashes = HashMap::from_iter(expected_files.iter().map(|key| {
                let key = RelativeUnixPathBuf::new(*key).unwrap();
                let value = *all_expected.get(&key).unwrap();
                (key, value)
            }));

            let hashes = git
                .get_package_file_hashes(
                    &repo_root,
                    &package_path,
                    inputs,
                    *include_default_files,
                    None,
                )
                .unwrap();
            assert_eq!(hashes, expected);
        }
        Ok(())
    }

    /// Regression test for worktrees that live outside the main repo directory.
    ///
    /// Reproduces the real-world layout where:
    ///   ~/project/front           <- main repo
    ///   ~/project/front-worktree/ <- linked worktrees (sibling, NOT a child)
    ///
    /// Before the fix, `git_root` was set to the main worktree root, causing
    /// `self.root.anchor(turbo_root)` to fail with "Path X is not parent of Y"
    /// because the worktree path cannot be strip-prefixed by a sibling path.
    #[test]
    fn test_package_hashes_in_external_worktree() -> Result<(), Error> {
        use crate::worktree::WorktreeInfo;

        // Two separate temp dirs to simulate sibling directories
        let (_tmp_main, main_root) = tmp_dir();
        let (_tmp_wt, worktree_parent) = tmp_dir();

        // Set up the main repo with a package
        let pkg_dir = main_root.join_component("my-pkg");
        pkg_dir
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_package_hashes_in_external_worktree",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        main_root
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_package_hashes_in_external_worktree",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_package_hashes_in_external_worktree",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        pkg_dir
            .join_component("index.js")
            .create_with_contents("console.log('hello')")
            .map_err(|source| crate::Error::Io {
                operation: "test_package_hashes_in_external_worktree",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        setup_repository(&main_root);
        commit_all(&main_root);

        // Create a linked worktree at a sibling path (not inside main_root)
        let worktree_path = worktree_parent.join_component("my-branch");
        require_git_cmd(
            &main_root,
            &[
                "worktree",
                "add",
                worktree_path.as_str(),
                "-b",
                "test-external-worktree",
            ],
        );

        // Detect worktree info from within the linked worktree
        let info = WorktreeInfo::detect(&worktree_path).unwrap();
        assert!(info.is_linked_worktree());
        assert_eq!(info.git_root, worktree_path);

        // Construct SCM the same way the run builder does: using the pre-resolved
        // git_root from worktree detection
        let scm = crate::SCM::new_with_git_root(&worktree_path, info.git_root);
        let crate::SCM::Git(git) = scm else {
            panic!("expected git SCM");
        };

        // This is the call that previously failed with "is not parent of"
        let package_path = AnchoredSystemPathBuf::try_from("my-pkg")?;
        let hashes =
            git.get_package_file_hashes::<&str>(&worktree_path, &package_path, &[], false, None)?;

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("index.js").unwrap()),
            "should hash files in the worktree package"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("package.json").unwrap()),
            "should hash package.json in the worktree package"
        );

        Ok(())
    }

    // Regression test for https://github.com/vercel/turborepo/issues/15442
    #[test]
    fn test_uncommitted_change_hashes_with_empty_nested_git_directory() -> Result<(), Error> {
        let (_tmp, repo_root) = tmp_dir();
        let turbo_root = repo_root.join_component("workspace");
        let pkg_dir = turbo_root.join_component("my-pkg");
        pkg_dir
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_uncommitted_change_hashes_with_empty_nested_git_directory",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_uncommitted_change_hashes_with_empty_nested_git_directory",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        let input = pkg_dir.join_component("input.txt");
        input
            .create_with_contents("committed bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_uncommitted_change_hashes_with_empty_nested_git_directory",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        setup_repository(&repo_root);
        commit_all(&repo_root);

        turbo_root
            .join_component(".git")
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_uncommitted_change_hashes_with_empty_nested_git_directory",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        let git_root = crate::WorktreeInfo::detect(&turbo_root)?.git_root;

        let scm = SCM::new_with_git_root(&turbo_root, git_root);
        let package_path = AnchoredSystemPath::new("my-pkg")?;
        let hashes = |scm: &SCM| {
            scm.get_package_file_hashes::<&str>(&turbo_root, package_path, &[], false, None, None)
        };

        let before = hashes(&scm)?;
        input
            .create_with_contents("uncommitted bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_uncommitted_change_hashes_with_empty_nested_git_directory",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        let after = hashes(&scm)?;

        assert_ne!(
            before, after,
            "an uncommitted edit must change the package hash"
        );
        Ok(())
    }

    #[test]
    fn test_inputs_in_nested_turbo_root() -> Result<(), Error> {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let turbo_root = repo_root.join_component("subdir");
        let my_pkg_dir = turbo_root.join_component("my-pkg");
        my_pkg_dir
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_in_nested_turbo_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        my_pkg_dir
            .join_component("committed-file")
            .create_with_contents("committed bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_in_nested_turbo_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        my_pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_in_nested_turbo_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        setup_repository(&repo_root);
        commit_all(&repo_root);

        my_pkg_dir
            .join_component("uncommitted-file")
            .create_with_contents("uncommitted bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_in_nested_turbo_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        let scm = crate::SCM::new_with_git_root(&turbo_root, repo_root.clone());
        let crate::SCM::Git(git) = scm else {
            panic!("expected git SCM");
        };
        let package_path = AnchoredSystemPathBuf::try_from("my-pkg")?;

        let hashes =
            git.get_package_file_hashes(&turbo_root, &package_path, &["**/*-file"], false, None)?;

        let expected = to_hash_map(&[
            ("committed-file", "3a29e62ea9ba15c4a4009d1f605d391cdd262033"),
            (
                "uncommitted-file",
                "4e56ad89387e6379e4e91ddfe9872cf6a72c9976",
            ),
            ("package.json", "9e26dfeeb6e641a33dae4961196235bdb965b21b"),
        ]);

        assert_eq!(hashes, expected);
        Ok(())
    }

    // Regression test for https://github.com/vercel/turborepo/issues/14975
    //
    // An input outside the git root (e.g. `$TURBO_ROOT$/../outside.txt`) made
    // git hashing fail with "is not parent of", so the whole package fell back
    // to manual hashing, which walks gitignored directories like `dist/`.
    #[test]
    fn test_inputs_outside_git_root() -> Result<(), Error> {
        let (_tmp, parent) = tmp_dir();
        parent
            .join_component("outside.txt")
            .create_with_contents("outside bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_outside_git_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        // parent/
        //   outside.txt
        //   repo/
        //     .gitignore    (dist/)
        //     packages/app/
        //       package.json
        //       src/a.js
        //       dist/out.js (ignored)
        let repo_root = parent.join_component("repo");
        let pkg_dir = repo_root.join_components(&["packages", "app"]);
        pkg_dir
            .join_component("src")
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_outside_git_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        repo_root
            .join_component(".gitignore")
            .create_with_contents("dist/\n")
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_outside_git_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_outside_git_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        pkg_dir
            .join_components(&["src", "a.js"])
            .create_with_contents("a")
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_outside_git_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        setup_repository(&repo_root);
        commit_all(&repo_root);
        pkg_dir
            .join_component("dist")
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_outside_git_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        pkg_dir
            .join_components(&["dist", "out.js"])
            .create_with_contents("built")
            .map_err(|source| crate::Error::Io {
                operation: "test_inputs_outside_git_root",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        let scm = crate::SCM::new_with_git_root(&repo_root, repo_root.clone());
        let crate::SCM::Git(git) = &scm else {
            panic!("expected git SCM");
        };
        let package_path = AnchoredSystemPathBuf::try_from("packages/app")?;
        let outside = RelativeUnixPathBuf::new("../../../outside.txt").unwrap();

        // (inputs, include_default_files, whether the outside file is hashed).
        // `None` only checks agreement with manual hashing: the walker doesn't
        // drop a literal include for an exclusion of the same path, with or
        // without git.
        let cases: &[(&[&str], bool, Option<bool>)] = &[
            (&["../../../outside.txt"], true, Some(true)),
            (&["../../../outside*.txt"], true, Some(true)),
            (&["src/**", "../../../outside.txt"], false, Some(true)),
            (&["src/**", "../../../outside*.txt"], false, Some(true)),
            (
                &["../../../outside*.txt", "!../../../outside.txt"],
                true,
                Some(false),
            ),
            (
                &["../../../outside.txt", "!../../../outside.txt"],
                true,
                None,
            ),
            (
                &["src/**", "../../../outside.txt", "!../../../outside.txt"],
                false,
                None,
            ),
        ];
        for (inputs, include_default_files, expect_outside) in cases {
            let git_hashes = git.get_package_file_hashes(
                &repo_root,
                &package_path,
                inputs,
                *include_default_files,
                None,
            )?;
            if let Some(expect_outside) = expect_outside {
                assert_eq!(
                    git_hashes.contains_key(&outside),
                    *expect_outside,
                    "{inputs:?}: unexpected outside input hashing, got keys: {:?}",
                    git_hashes.keys().collect::<Vec<_>>()
                );
            }
            assert!(
                git_hashes.contains_key(&RelativeUnixPathBuf::new("src/a.js").unwrap()),
                "{inputs:?}: package files should be hashed"
            );
            assert!(
                !git_hashes
                    .keys()
                    .any(|key| key.as_str().starts_with("dist/")),
                "{inputs:?}: gitignored files should not be hashed"
            );

            // Git hashing must produce the same keys and hashes as the manual
            // fallback it replaces, so existing cache entries stay valid.
            let manual_hashes = get_package_file_hashes_without_git(
                &repo_root,
                &package_path,
                inputs,
                *include_default_files,
                Some(git.root()),
                git.git_attrs(),
            )?;
            assert_eq!(git_hashes, manual_hashes, "{inputs:?}");
        }
        Ok(())
    }

    fn to_hash_map(pairs: &[(&str, &str)]) -> GitHashes {
        HashMap::from_iter(pairs.iter().map(|(path, hash)| {
            (
                RelativeUnixPathBuf::new(*path).unwrap(),
                OidHash::from_hex_str(hash),
            )
        }))
    }

    /// Regression test for cross-package input globs with exclusions, as
    /// generated for Cargo entrypoint tasks: a crate task hashes a sibling
    /// dependency crate's sources via `../../crates/<dep>/**` but must not
    /// hash the gitignored `.turbo` log directory, which is excluded via
    /// `!../../crates/<dep>/.turbo/**`. Without the exclusion taking effect,
    /// every run's log write would invalidate the next run's hash.
    #[test]
    fn test_cross_package_input_glob_exclusions() -> Result<(), Error> {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let app_dir = repo_root.join_components(&["crates", "app"]);
        let lib_dir = repo_root.join_components(&["crates", "lib"]);
        app_dir
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_cross_package_input_glob_exclusions",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        lib_dir
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_cross_package_input_glob_exclusions",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        repo_root
            .join_component(".gitignore")
            .create_with_contents(".turbo\n")
            .map_err(|source| crate::Error::Io {
                operation: "test_cross_package_input_glob_exclusions",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        app_dir
            .join_component("committed-file")
            .create_with_contents("committed bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_cross_package_input_glob_exclusions",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        let lib_src = lib_dir.join_components(&["src", "lib.rs"]);
        lib_src.ensure_dir().map_err(|source| crate::Error::Io {
            operation: "test_cross_package_input_glob_exclusions",
            source,
            backtrace: std::backtrace::Backtrace::capture(),
        })?;
        lib_src
            .create_with_contents("committed bytes")
            .map_err(|source| crate::Error::Io {
                operation: "test_cross_package_input_glob_exclusions",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        setup_repository(&repo_root);
        commit_all(&repo_root);

        // Simulate a prior run's task log in the dependency crate.
        let lib_log = lib_dir.join_components(&[".turbo", "turbo-build.log"]);
        lib_log.ensure_dir().map_err(|source| crate::Error::Io {
            operation: "test_cross_package_input_glob_exclusions",
            source,
            backtrace: std::backtrace::Backtrace::capture(),
        })?;
        lib_log
            .create_with_contents("cache miss, executing abc123")
            .map_err(|source| crate::Error::Io {
                operation: "test_cross_package_input_glob_exclusions",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        let SCM::Git(git) = SCM::new(&repo_root) else {
            panic!("expected git SCM");
        };
        let package_path =
            AnchoredSystemPathBuf::try_from(["crates", "app"].join(std::path::MAIN_SEPARATOR_STR))?;

        let hashes = git.get_package_file_hashes(
            &repo_root,
            &package_path,
            &["../../crates/lib/**", "!../../crates/lib/.turbo/**"],
            true,
            None,
        )?;

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("committed-file").unwrap()),
            "default hashing should cover the package's own files, got {hashes:?}"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("../lib/src/lib.rs").unwrap()),
            "dependency crate sources should be hashed, got {hashes:?}"
        );
        assert!(
            !hashes
                .keys()
                .any(|key| key.as_str().contains("turbo-build.log")),
            "excluded .turbo logs must not be hashed, got {hashes:?}"
        );
        Ok(())
    }

    /// Exclusions are resolved against the package directory the same way
    /// inclusions are, so equivalent spellings (`./x`, `dir/../x`,
    /// `../<package>/x`) exclude the same files from default inputs in both
    /// the git and manual hashers.
    #[test]
    fn test_default_input_exclusions_are_normalized() -> Result<(), Error> {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let app_dir = repo_root.join_components(&["packages", "app"]);
        app_dir
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "test_default_input_exclusions_are_normalized",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        for file in ["kept.ts", "dot-slash.ts", "dot-dot.ts", "sibling.ts"] {
            app_dir
                .join_component(file)
                .create_with_contents("committed bytes")
                .map_err(|source| crate::Error::Io {
                    operation: "test_default_input_exclusions_are_normalized",
                    source,
                    backtrace: std::backtrace::Backtrace::capture(),
                })?;
        }
        app_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "test_default_input_exclusions_are_normalized",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        setup_repository(&repo_root);
        commit_all(&repo_root);

        let package_path = AnchoredSystemPathBuf::try_from(
            ["packages", "app"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let inputs = [
            "!./dot-slash.ts",
            "!src/../dot-dot.ts",
            "!../app/sibling.ts",
        ];

        let SCM::Git(git) = SCM::new(&repo_root) else {
            panic!("expected git SCM");
        };
        let git_hashes =
            git.get_package_file_hashes(&repo_root, &package_path, &inputs, true, None)?;
        let manual_hashes = get_package_file_hashes_without_git(
            &repo_root,
            &package_path,
            &inputs,
            true,
            None,
            None,
        )?;

        for (hasher, hashes) in [("git", &git_hashes), ("manual", &manual_hashes)] {
            let mut keys: Vec<_> = hashes.keys().map(|key| key.as_str()).collect();
            keys.sort_unstable();
            assert_eq!(keys, ["kept.ts", "package.json"], "{hasher} hasher");
        }
        Ok(())
    }

    /// Every exclusion reading in `turborepo-scm` goes through the shared
    /// `PatternSet`/`Matcher` policy: repeated globstars are normalized, a
    /// bare directory excludes its subtree without touching a sibling that
    /// shares its prefix, and an explicit input still selects a gitignored
    /// path.
    #[test]
    fn exclusion_matching_follows_shared_policy() -> Result<(), Error> {
        let (_tmp, repo_root) = tmp_dir();
        let pkg_dir = repo_root.join_components(&["packages", "app"]);
        pkg_dir
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "exclusion_matching_follows_shared_policy",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        let write = |parts: &[&str], contents: &str| {
            let path = pkg_dir.join_components(parts);
            path.ensure_dir().unwrap();
            path.create_with_contents(contents).unwrap();
        };
        write(&["package.json"], "{}\n");
        write(&["src", "index.ts"], "index\n");
        write(&["src", "skip.ts"], "skip\n");
        write(&["src", "nested", "skip.ts"], "nested skip\n");
        write(&["src", "not-skip.ts"], "not skip\n");
        write(&["dist", "bundle.js"], "dist\n");
        write(&["dist-other", "bundle.js"], "dist-other\n");
        write(&["ignored", "secret.txt"], "secret\n");
        repo_root
            .join_component(".gitignore")
            .create_with_contents("ignored/\n")
            .map_err(|source| crate::Error::Io {
                operation: "exclusion_matching_follows_shared_policy",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        setup_repository(&repo_root);
        commit_all(&repo_root);

        let package_path = AnchoredSystemPathBuf::try_from(
            ["packages", "app"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let git = SCM::new(&repo_root);
        let index = git.build_repo_index(usize::MAX);
        let manual = SCM::Manual(crate::FileHashMode::ContentOnly);
        fn keys(hashes: &GitHashes) -> Vec<&str> {
            let mut keys: Vec<&str> = hashes.keys().map(|key| key.as_str()).collect();
            keys.sort_unstable();
            keys
        }

        let exact_inputs = [
            "src/**",
            "dist",
            "dist-other",
            "ignored/secret.txt",
            "!src/**/**/skip.ts",
            "!dist",
        ];
        let expected_exact = [
            "dist-other/bundle.js",
            "ignored/secret.txt",
            "src/index.ts",
            "src/not-skip.ts",
        ];
        for (label, scm, repo_index) in [
            ("git", &git, None),
            ("git-index", &git, index.as_ref()),
            ("manual", &manual, None),
        ] {
            let hashes = scm.get_explicit_input_file_hashes(
                &repo_root,
                &package_path,
                &exact_inputs,
                repo_index,
            )?;
            assert_eq!(keys(&hashes), expected_exact, "exact {label}");
        }

        let default_inputs = ["ignored/secret.txt", "!src/**/**/skip.ts", "!dist"];
        let expected_default = [
            "dist-other/bundle.js",
            "ignored/secret.txt",
            "package.json",
            "src/index.ts",
            "src/not-skip.ts",
        ];
        for (label, scm, repo_index) in [
            ("git", &git, None),
            ("git-index", &git, index.as_ref()),
            ("manual", &manual, None),
        ] {
            let hashes = scm.get_package_file_hashes(
                &repo_root,
                &package_path,
                &default_inputs,
                true,
                None,
                repo_index,
            )?;
            assert_eq!(keys(&hashes), expected_default, "defaults {label}");
        }

        Ok(())
    }

    /// Exclusion selection keeps paths that escape the repository root so an
    /// exact input and its exclusion compare in the same package-relative
    /// space. The exact matcher compiles `../outside.txt` without the walker's
    /// normalization, while a local pattern still widens a bare directory and
    /// normalizes repeated globstars.
    #[test]
    fn exclusion_matcher_preserves_external_paths_and_local_policy() -> Result<(), Error> {
        let resolve = |raw: &str| PackageInput::resolve("packages/app", raw);
        let external = [resolve("!../../../outside.txt")?];
        let matcher = exclusion_matcher(&external)?.expect("external exclusion compiles");
        assert!(matcher.is_excluded("../outside.txt"));
        assert!(!matcher.is_excluded("packages/app/outside.txt"));

        let external_tree = [resolve("!../../../**")?];
        let matcher = exclusion_matcher(&external_tree)?.expect("external tree compiles");
        assert!(!matcher.is_excluded("packages/app/src/index.ts"));

        let local = [resolve("!src/**/**/skip.ts")?, resolve("!dist")?];
        let matcher = exclusion_matcher(&local)?.expect("in-repo exclusions compile");
        assert!(matcher.is_excluded("packages/app/src/skip.ts"));
        assert!(matcher.is_excluded("packages/app/src/nested/skip.ts"));
        assert!(!matcher.is_excluded("packages/app/src/not-skip.ts"));
        assert!(matcher.is_excluded("packages/app/dist/bundle.js"));
        assert!(!matcher.is_excluded("packages/app/dist-other/bundle.js"));
        Ok(())
    }

    /// Regression: an exact input outside the repository still respects its
    /// exclusion in both the git and manual hashers.
    #[test]
    fn exact_selection_excludes_external_file() -> Result<(), Error> {
        let (_tmp, parent) = tmp_dir();
        parent
            .join_component("outside.txt")
            .create_with_contents("outside bytes")
            .map_err(|source| crate::Error::Io {
                operation: "exact_selection_excludes_external_file",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        let repo_root = parent.join_component("repo");
        let pkg_dir = repo_root.join_components(&["packages", "app"]);
        pkg_dir
            .create_dir_all()
            .map_err(|source| crate::Error::Io {
                operation: "exact_selection_excludes_external_file",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .map_err(|source| crate::Error::Io {
                operation: "exact_selection_excludes_external_file",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;
        setup_repository(&repo_root);
        commit_all(&repo_root);

        let package_path = AnchoredSystemPathBuf::try_from(
            ["packages", "app"].join(std::path::MAIN_SEPARATOR_STR),
        )?;
        let git = SCM::new(&repo_root);
        let manual = SCM::Manual(crate::FileHashMode::ContentOnly);
        for (label, scm) in [("git", &git), ("manual", &manual)] {
            let included = scm.get_explicit_input_file_hashes(
                &repo_root,
                &package_path,
                &["../../../outside.txt"],
                None,
            )?;
            assert_eq!(
                included.len(),
                1,
                "{label}: the literal external include is hashed"
            );

            let excluded = scm.get_explicit_input_file_hashes(
                &repo_root,
                &package_path,
                &["../../../outside.txt", "!../../../outside.txt"],
                None,
            )?;
            assert!(
                excluded.is_empty(),
                "{label}: the excluded external file must not be hashed, got {excluded:?}"
            );
        }
        Ok(())
    }

    /// Regression test: for LF-only files, the git path and manual path must
    /// produce identical hashes. With `text=auto` in `.gitattributes`, the
    /// normalization scan runs but should produce the same result as raw
    /// hashing since there are no CRLF pairs.
    #[test]
    fn test_git_and_manual_paths_agree_for_lf_files() {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let pkg_dir = repo_root.join_component("my-pkg");
        pkg_dir.create_dir_all().unwrap();

        // Add .gitattributes to exercise the normalization decision path
        std::fs::write(
            repo_root.as_std_path().join(".gitattributes"),
            "* text=auto\n",
        )
        .unwrap();

        let files: &[(&str, &[u8])] = &[
            ("my-pkg/package.json", b"{\"name\": \"my-pkg\"}\n"),
            ("my-pkg/index.ts", b"export const x = 1;\n"),
            ("my-pkg/data.json", b"{\"key\": \"value\"}\n"),
            (
                "my-pkg/binary.bin",
                &[0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02],
            ),
        ];

        for (path, content) in files {
            let file_path =
                repo_root.join_unix_path(turbopath::RelativeUnixPath::new(path).unwrap());
            file_path.ensure_dir().unwrap();
            std::fs::write(file_path.as_std_path(), content).unwrap();
        }

        setup_repository(&repo_root);
        require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "false"]);
        commit_all(&repo_root);

        let pkg_path = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();

        // Hash via git path
        let git = SCM::new(&repo_root);
        let git_hashes = git
            .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None, None)
            .unwrap();

        // Hash via manual path
        let manual_hashes = get_package_file_hashes_without_git::<&str>(
            &repo_root,
            &pkg_path,
            &[],
            false,
            None,
            None,
        )
        .unwrap();

        // Filter to the same set of keys (manual path may pick up .gitignore etc.)
        for (path, git_hash) in &git_hashes {
            let manual_hash = manual_hashes.get(path);
            assert_eq!(
                Some(git_hash),
                manual_hash,
                "hash mismatch for {path}: git={git_hash}, manual={manual_hash:?}"
            );
        }
    }

    /// Regression test: binary files must never be normalized, even when
    /// .gitattributes says `text=auto`. The NUL-byte heuristic must detect
    /// them and hash raw bytes.
    #[test]
    fn test_binary_files_hash_raw_with_text_auto() {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let pkg_dir = repo_root.join_component("my-pkg");
        pkg_dir.create_dir_all().unwrap();

        // .gitattributes with text=auto
        std::fs::write(
            repo_root.as_std_path().join(".gitattributes"),
            "* text=auto\n",
        )
        .unwrap();

        // Binary files with CRLF bytes that must NOT be normalized
        let binary_cases: &[(&str, &[u8])] = &[
            // PNG-like header with NUL byte + CRLF
            (
                "my-pkg/image.png",
                &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00],
            ),
            // Arbitrary binary with NUL + CRLF in the middle
            ("my-pkg/data.bin", &[0xFF, 0x00, 0x0D, 0x0A, 0xFE, 0xFD]),
        ];

        std::fs::write(
            pkg_dir.as_std_path().join("package.json"),
            "{\"name\": \"my-pkg\"}\n",
        )
        .unwrap();
        for (path, content) in binary_cases {
            let full_path = repo_root.as_std_path().join(path);
            std::fs::create_dir_all(full_path.parent().unwrap()).unwrap();
            std::fs::write(&full_path, content).unwrap();
        }

        setup_repository(&repo_root);
        // Disable autocrlf to ensure git stores raw bytes
        require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "false"]);
        commit_all(&repo_root);

        let pkg_path = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();

        // Hash via git path
        let git = SCM::new(&repo_root);
        let git_hashes = git
            .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None, None)
            .unwrap();

        // Hash via manual path (no .git/) to verify both paths agree
        let (_prune_tmp, prune_root) = tmp_dir();
        let prune_pkg = prune_root.join_component("my-pkg");
        prune_pkg.create_dir_all().unwrap();
        std::fs::copy(
            repo_root.as_std_path().join(".gitattributes"),
            prune_root.as_std_path().join(".gitattributes"),
        )
        .unwrap();
        std::fs::copy(
            pkg_dir.as_std_path().join("package.json"),
            prune_pkg.as_std_path().join("package.json"),
        )
        .unwrap();
        for (rel_path, content) in binary_cases {
            let pkg_relative = rel_path.strip_prefix("my-pkg/").unwrap();
            std::fs::write(prune_pkg.as_std_path().join(pkg_relative), content).unwrap();
        }

        let prune_pkg_path = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();
        let manual_hashes = get_package_file_hashes_without_git::<&str>(
            &prune_root,
            &prune_pkg_path,
            &[],
            false,
            None,
            None,
        )
        .unwrap();

        // Verify git and manual paths agree, and both match `git hash-object`
        for (rel_path, _content) in binary_cases {
            let pkg_relative = rel_path.strip_prefix("my-pkg/").unwrap();
            let full_path = repo_root.as_std_path().join(rel_path);

            let output = Command::new("git")
                .args(["hash-object", "--no-filters", full_path.to_str().unwrap()])
                .current_dir(repo_root.as_std_path())
                .output()
                .unwrap();
            let expected_hash = String::from_utf8(output.stdout).unwrap();
            let expected_hash = expected_hash.trim();

            let key = RelativeUnixPathBuf::new(pkg_relative).unwrap();
            let git_actual = git_hashes
                .get(&key)
                .expect("binary file should be in git hashes");
            assert_eq!(
                &**git_actual, expected_hash,
                "binary file {rel_path} should be hashed raw (no normalization) via git path"
            );

            let manual_actual = manual_hashes
                .get(&key)
                .expect("binary file should be in manual hashes");
            assert_eq!(
                &**manual_actual, expected_hash,
                "binary file {rel_path} should be hashed raw (no normalization) via manual path"
            );
        }
    }

    /// Bug reproduction for https://github.com/vercel/turborepo/issues/9616
    ///
    /// When .gitattributes has `text=auto`, git normalizes CRLF→LF in blobs.
    /// After `turbo prune`, the pruned output has no .git/ directory, so turbo
    /// falls back to manual hashing which hashes raw bytes (with CRLF). This
    /// produces a different hash than the git path.
    #[test]
    fn test_crlf_hash_matches_after_simulated_prune() {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let pkg_dir = repo_root.join_component("my-pkg");
        pkg_dir.create_dir_all().unwrap();

        // .gitattributes with text=auto (the common setup)
        std::fs::write(
            repo_root.as_std_path().join(".gitattributes"),
            "* text=auto\n",
        )
        .unwrap();

        let test_files: &[(&str, &[u8])] = &[
            // Text file with CRLF (the primary case)
            ("readme.md", b"Hello\r\nWorld\r\n"),
            // LF-only text file (should match trivially)
            ("lf-only.txt", b"line1\nline2\n"),
            // Binary file with CRLF bytes + NUL (must NOT be normalized)
            ("image.bin", &[0x89, 0x50, 0x0D, 0x0A, 0x00, 0x01]),
            // Mixed CRLF/LF
            ("mixed.txt", b"first\nsecond\r\nthird\n"),
        ];

        std::fs::write(
            pkg_dir.as_std_path().join("package.json"),
            "{\"name\": \"my-pkg\"}\n",
        )
        .unwrap();
        for (name, content) in test_files {
            std::fs::write(pkg_dir.as_std_path().join(name), content).unwrap();
        }

        setup_repository(&repo_root);
        require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "false"]);
        commit_all(&repo_root);

        let pkg_path = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();

        // Hash via git path (uses git ls-tree OIDs which are LF-normalized)
        let git = SCM::new(&repo_root);
        let git_hashes = git
            .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None, None)
            .unwrap();

        // Simulate turbo prune: copy files to a non-git directory
        let (_prune_tmp, prune_root) = tmp_dir();
        let prune_pkg = prune_root.join_component("my-pkg");
        prune_pkg.create_dir_all().unwrap();

        // Copy .gitattributes (our fix adds this to ADDITIONAL_FILES)
        std::fs::copy(
            repo_root.as_std_path().join(".gitattributes"),
            prune_root.as_std_path().join(".gitattributes"),
        )
        .unwrap();
        // Copy all package files byte-for-byte (like turbo prune does)
        std::fs::copy(
            pkg_dir.as_std_path().join("package.json"),
            prune_pkg.as_std_path().join("package.json"),
        )
        .unwrap();
        for (name, _) in test_files {
            std::fs::copy(
                pkg_dir.as_std_path().join(name),
                prune_pkg.as_std_path().join(name),
            )
            .unwrap();
        }

        let prune_pkg_path = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();

        // Hash via manual path (no .git/ in pruned output)
        let manual_hashes = get_package_file_hashes_without_git::<&str>(
            &prune_root,
            &prune_pkg_path,
            &[],
            false,
            None,
            None,
        )
        .unwrap();

        for (name, _) in test_files {
            let key = RelativeUnixPathBuf::new(*name).unwrap();
            let git_hash = git_hashes
                .get(&key)
                .unwrap_or_else(|| panic!("{name} in git hashes"));
            let manual_hash = manual_hashes
                .get(&key)
                .unwrap_or_else(|| panic!("{name} in manual hashes"));

            assert_eq!(
                git_hash, manual_hash,
                "{name}: hash should match between git path and manual path (simulating turbo \
                 prune). git={git_hash}, manual={manual_hash}"
            );
        }
    }

    /// Bug reproduction for https://github.com/vercel/turborepo/issues/5081
    ///
    /// When a file with `text=auto` in .gitattributes is committed (git
    /// normalizes CRLF→LF in the blob), then touched (making it dirty but
    /// content-identical), the dirty-file hash should match the committed
    /// blob hash. Currently it doesn't because hash_objects() hashes raw
    /// bytes without applying .gitattributes filters.
    #[test]
    fn test_dirty_crlf_file_matches_committed_hash() {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let pkg_dir = repo_root.join_component("my-pkg");
        pkg_dir.create_dir_all().unwrap();

        std::fs::write(
            repo_root.as_std_path().join(".gitattributes"),
            "* text=auto\n",
        )
        .unwrap();

        std::fs::write(
            pkg_dir.as_std_path().join("readme.md"),
            b"Hello\r\nWorld\r\n",
        )
        .unwrap();
        std::fs::write(
            pkg_dir.as_std_path().join("package.json"),
            "{\"name\": \"my-pkg\"}\n",
        )
        .unwrap();

        setup_repository(&repo_root);
        require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "false"]);
        commit_all(&repo_root);

        let pkg_path = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();

        // Get committed hash (from git ls-tree — uses normalized blob OID)
        let git = SCM::new(&repo_root);
        let committed_hashes = git
            .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None, None)
            .unwrap();

        // Touch the file to make it dirty (content unchanged, mtime updated)
        let readme_path = pkg_dir.join_component("readme.md");
        let content = std::fs::read(readme_path.as_std_path()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::fs::write(readme_path.as_std_path(), &content).unwrap();

        // Re-hash — now readme.md is dirty, goes through hash_objects()
        let dirty_hashes = git
            .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None, None)
            .unwrap();

        let key = RelativeUnixPathBuf::new("readme.md").unwrap();
        let committed = committed_hashes.get(&key).expect("readme.md committed");
        let dirty = dirty_hashes.get(&key).expect("readme.md dirty");

        assert_eq!(
            committed, dirty,
            "dirty CRLF file hash should match committed hash when content is identical. \
             committed={committed}, dirty={dirty}"
        );
    }

    /// Under `text=auto`, git stores content it classifies as binary (here: a
    /// lone CR) without eol conversion. Hashing must agree, through the
    /// repo-index path that verifies stat-stale entries:
    /// - an edit that only adds CRs before LFs is a different blob to git, so
    ///   it must not reuse the committed hash (that would be a stale cache
    ///   hit);
    /// - rewriting committed bytes without changing them must keep the index
    ///   hash.
    #[test]
    fn test_text_auto_binary_content_hashes_like_git() {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let pkg_dir = repo_root.join_component("my-pkg");
        pkg_dir.create_dir_all().unwrap();
        std::fs::write(
            repo_root.as_std_path().join(".gitattributes"),
            "* text=auto\n",
        )
        .unwrap();
        std::fs::write(
            pkg_dir.as_std_path().join("package.json"),
            "{\"name\": \"my-pkg\"}\n",
        )
        .unwrap();
        let data_path = pkg_dir.join_component("data.txt");
        std::fs::write(data_path.as_std_path(), b"a\nb\rc\n").unwrap();

        setup_repository(&repo_root);
        require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "false"]);
        commit_all(&repo_root);

        let pkg_path = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();
        let key = RelativeUnixPathBuf::new("data.txt").unwrap();
        let scm = SCM::new(&repo_root);
        let SCM::Git(git) = &scm else {
            panic!("expected a git SCM");
        };
        let turbo_hash = || {
            let repo_index = RepoGitIndex::new(git).unwrap();
            scm.get_package_file_hashes::<&str>(
                &repo_root,
                &pkg_path,
                &[],
                false,
                None,
                Some(&repo_index),
            )
            .unwrap()
            .remove(&key)
            .expect("data.txt hashed")
        };
        let git_blob = || {
            let output = Command::new("git")
                .args([
                    "hash-object",
                    "--path",
                    "my-pkg/data.txt",
                    "my-pkg/data.txt",
                ])
                .current_dir(&repo_root)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };

        let committed = turbo_hash();
        assert_eq!(&*committed, git_blob());

        std::fs::write(data_path.as_std_path(), b"a\r\nb\rc\r\n").unwrap();
        let edited = turbo_hash();
        assert_eq!(&*edited, git_blob(), "edited hash must match git's blob");
        assert_ne!(
            edited, committed,
            "a CRLF edit of binary-classified content must not reuse the committed hash"
        );

        commit_all(&repo_root);
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(data_path.as_std_path(), b"a\r\nb\rc\r\n").unwrap();
        assert_eq!(
            turbo_hash(),
            edited,
            "rewriting committed bytes must keep the index hash"
        );
    }

    /// Verify that package-scoped .gitattributes patterns resolve correctly
    /// through both git and manual hashing paths.
    ///
    /// Regression test for path relativity mismatch: hash_objects() uses
    /// git-root-relative paths while the manual path previously used
    /// package-relative paths for attribute resolution. A pattern like
    /// `my-pkg/*.md text` must match in both paths.
    #[test]
    fn test_package_scoped_gitattributes_pattern() {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let pkg_dir = repo_root.join_component("my-pkg");
        pkg_dir.create_dir_all().unwrap();

        // Pattern that references the package directory explicitly.
        // If the manual path passes only "readme.md" (package-relative) instead
        // of "my-pkg/readme.md" (root-relative), this pattern won't match.
        std::fs::write(
            repo_root.as_std_path().join(".gitattributes"),
            "my-pkg/*.md text\n",
        )
        .unwrap();

        std::fs::write(
            pkg_dir.as_std_path().join("readme.md"),
            b"Hello\r\nWorld\r\n",
        )
        .unwrap();
        std::fs::write(
            pkg_dir.as_std_path().join("package.json"),
            "{\"name\": \"my-pkg\"}\n",
        )
        .unwrap();

        setup_repository(&repo_root);
        require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "false"]);
        commit_all(&repo_root);

        let pkg_path = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();

        // Hash via git path
        let git = SCM::new(&repo_root);
        let git_hashes = git
            .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None, None)
            .unwrap();

        // Simulate prune: copy to a non-git directory
        let (_prune_tmp, prune_root) = tmp_dir();
        let prune_pkg = prune_root.join_component("my-pkg");
        prune_pkg.create_dir_all().unwrap();
        std::fs::copy(
            repo_root.as_std_path().join(".gitattributes"),
            prune_root.as_std_path().join(".gitattributes"),
        )
        .unwrap();
        std::fs::copy(
            pkg_dir.as_std_path().join("package.json"),
            prune_pkg.as_std_path().join("package.json"),
        )
        .unwrap();
        std::fs::copy(
            pkg_dir.as_std_path().join("readme.md"),
            prune_pkg.as_std_path().join("readme.md"),
        )
        .unwrap();

        let manual_hashes = get_package_file_hashes_without_git::<&str>(
            &prune_root,
            &pkg_path,
            &[],
            false,
            None,
            None,
        )
        .unwrap();

        let key = RelativeUnixPathBuf::new("readme.md").unwrap();
        let git_hash = git_hashes.get(&key).expect("readme.md in git hashes");
        let manual_hash = manual_hashes.get(&key).expect("readme.md in manual hashes");

        assert_eq!(
            git_hash, manual_hash,
            "package-scoped .gitattributes pattern must produce matching hashes. git={git_hash}, \
             manual={manual_hash}"
        );
    }

    /// Verify that hash_files (used for global dependencies) respects
    /// .gitattributes CRLF normalization.
    #[test]
    fn test_hash_files_respects_gitattributes() {
        let (_tmp, root) = tmp_dir();

        std::fs::write(root.as_std_path().join(".gitattributes"), "* text=auto\n").unwrap();

        let crlf_file = root.join_component("global-dep.env");
        std::fs::write(crlf_file.as_std_path(), b"KEY=value\r\nOTHER=val\r\n").unwrap();

        let lf_file = root.join_component("lockfile.lock");
        std::fs::write(lf_file.as_std_path(), b"dep=1.0\n").unwrap();

        // Initialize a git repo to get the expected normalized hashes
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "--local", "core.autocrlf", "false"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();

        // git hash-object --path applies .gitattributes filters (normalizes CRLF)
        for name in &["global-dep.env", "lockfile.lock"] {
            let git_output = Command::new("git")
                .args(["hash-object", "--path", name, "--stdin"])
                .stdin(std::process::Stdio::from(
                    std::fs::File::open(root.as_std_path().join(name)).unwrap(),
                ))
                .current_dir(root.as_std_path())
                .output()
                .unwrap();
            assert!(git_output.status.success());
            let expected = String::from_utf8(git_output.stdout).unwrap();
            let expected = expected.trim();

            let files = [AnchoredSystemPathBuf::try_from(*name).unwrap()];
            let hashes = crate::manual::hash_files(&root, files.iter(), false, None, None).unwrap();
            let key = RelativeUnixPathBuf::new(*name).unwrap();
            let actual = hashes.get(&key).expect("file should be in hashes");

            assert_eq!(
                &**actual, expected,
                "hash_files for {name} must match git hash-object --path (with filters)"
            );
        }
    }

    /// Verify CRLF normalization works correctly when core.autocrlf=true,
    /// which is the default Windows configuration. Git normalizes CRLF→LF
    /// in blobs when autocrlf is enabled, even without .gitattributes. Our
    /// normalization relies on .gitattributes, so this test validates the
    /// combined scenario (autocrlf=true + text=auto).
    #[test]
    fn test_crlf_hash_with_autocrlf_true() {
        let (_repo_root_tmp, repo_root) = tmp_dir();
        let pkg_dir = repo_root.join_component("my-pkg");
        pkg_dir.create_dir_all().unwrap();

        std::fs::write(
            repo_root.as_std_path().join(".gitattributes"),
            "* text=auto\n",
        )
        .unwrap();

        std::fs::write(
            pkg_dir.as_std_path().join("readme.md"),
            b"Hello\r\nWorld\r\n",
        )
        .unwrap();
        std::fs::write(
            pkg_dir.as_std_path().join("package.json"),
            "{\"name\": \"my-pkg\"}\n",
        )
        .unwrap();

        setup_repository(&repo_root);
        // Enable autocrlf — the real Windows scenario
        require_git_cmd(&repo_root, &["config", "--local", "core.autocrlf", "true"]);
        commit_all(&repo_root);

        let pkg_path = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();

        // Hash via git path (with autocrlf=true)
        let git = SCM::new(&repo_root);
        let git_hashes = git
            .get_package_file_hashes::<&str>(&repo_root, &pkg_path, &[], false, None, None)
            .unwrap();

        // Hash via manual path
        let (_prune_tmp, prune_root) = tmp_dir();
        let prune_pkg = prune_root.join_component("my-pkg");
        prune_pkg.create_dir_all().unwrap();
        std::fs::copy(
            repo_root.as_std_path().join(".gitattributes"),
            prune_root.as_std_path().join(".gitattributes"),
        )
        .unwrap();
        std::fs::copy(
            pkg_dir.as_std_path().join("package.json"),
            prune_pkg.as_std_path().join("package.json"),
        )
        .unwrap();
        std::fs::copy(
            pkg_dir.as_std_path().join("readme.md"),
            prune_pkg.as_std_path().join("readme.md"),
        )
        .unwrap();

        let manual_hashes = get_package_file_hashes_without_git::<&str>(
            &prune_root,
            &pkg_path,
            &[],
            false,
            None,
            None,
        )
        .unwrap();

        let key = RelativeUnixPathBuf::new("readme.md").unwrap();
        let git_hash = git_hashes.get(&key).expect("readme.md in git");
        let manual_hash = manual_hashes.get(&key).expect("readme.md in manual");

        assert_eq!(
            git_hash, manual_hash,
            "hashes must match with core.autocrlf=true + text=auto. git={git_hash}, \
             manual={manual_hash}"
        );
    }
}
