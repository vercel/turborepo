use std::{
    collections::{HashMap, HashSet},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use globwalk::{PackageInput, fix_glob_pattern};
use ignore::WalkBuilder;
use tracing::info;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf, IntoUnix,
};
use wax::{Glob, Program, any};

use crate::{Error, GitHashes, OidHash, package_deps::InputSelection};

fn to_glob(input: &str) -> Result<Glob<'static>, Error> {
    let glob = fix_glob_pattern(input).into_unix();
    // Walked paths are package-relative and never start with `./`. Native
    // workspace contracts and authored inputs may include that prefix.
    let g = Glob::new(glob.as_str().trim_start_matches("./")).map(|g| g.into_owned())?;

    Ok(g)
}

/// Hash a set of files as git blob objects, applying CRLF→LF normalization
/// when `.gitattributes` requires it.
///
/// `attrs_root` overrides where `.gitattributes` is loaded from (e.g. the
/// git root when falling back from the git path). When `None`, uses
/// `root_path`.
///
/// `cached_attrs` reuses a pre-loaded `GitAttrs` (e.g. from `GitRepo`'s
/// `OnceLock`). When `None`, attrs are loaded from `attrs_root`.
pub(crate) fn hash_files(
    root_path: &AbsoluteSystemPath,
    files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    allow_missing: bool,
    attrs_root: Option<&AbsoluteSystemPath>,
    cached_attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<GitHashes, Error> {
    let effective_attrs_root = attrs_root.unwrap_or(root_path);
    let mut owned_attrs = None;
    let attrs = crate::crlf::resolve_or_load(cached_attrs, effective_attrs_root, &mut owned_attrs);
    let mut hashes = GitHashes::new();
    for file in files.into_iter() {
        let anchored = file.as_ref();
        let path = root_path.resolve(anchored);
        let root_relative = anchored.to_unix();
        let attr_path = effective_attrs_root.anchor(&path)?.to_unix();
        match hash_file_with_attrs(&path, attr_path.as_str(), attrs) {
            Ok(hash) => hashes.insert(root_relative, hash),
            Err(Error::Io(ref io_error, _))
                if allow_missing && io_error.kind() == ErrorKind::NotFound =>
            {
                continue;
            }
            Err(Error::Io(io_error, _)) => {
                return Err(Error::hash_file(path, io_error));
            }
            Err(e) => return Err(e),
        };
    }
    Ok(hashes)
}

/// Hash a file as a git blob, applying CRLF→LF normalization when
/// `.gitattributes` requires it.
///
/// `attr_path` must be relative to the root where `GitAttrs` was loaded
/// (typically turbo_root or git_root). This is NOT necessarily the same as
/// the package-relative path used for hash map insertion — callers must
/// compute the correct root-relative path.
fn hash_file_with_attrs(
    path: &AbsoluteSystemPath,
    attr_path: &str,
    attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<OidHash, Error> {
    let text_attr = attrs
        .map(|a| a.resolve_text_attr(attr_path))
        .unwrap_or(crate::crlf::TextAttr::Unspecified);

    crate::crlf::manual_hash_file_maybe_normalized(path, text_attr)
}

pub(crate) fn hash_discovered_file(
    root: &AbsoluteSystemPath,
    path: &AbsoluteSystemPath,
    attr_path: &str,
    attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<Option<OidHash>, Error> {
    let text_attr = attrs
        .map(|attrs| attrs.resolve_text_attr(attr_path))
        .unwrap_or(crate::crlf::TextAttr::Unspecified);
    match crate::crlf::hash_file_as_git_blob(root, path, text_attr) {
        Ok(Some(hash)) => Ok(Some(hash)),
        Ok(None) => {
            info!(%path, "skipping non-regular hash candidate");
            Ok(None)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            info!(%path, "discovered hash candidate disappeared");
            Ok(None)
        }
        Err(error) => Err(Error::hash_file(path.to_owned(), error)),
    }
}

pub(crate) fn hash_discovered_files(
    root_path: &AbsoluteSystemPath,
    files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    attrs_root: Option<&AbsoluteSystemPath>,
    cached_attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<GitHashes, Error> {
    let effective_attrs_root = attrs_root.unwrap_or(root_path);
    let mut owned_attrs = None;
    let attrs = crate::crlf::resolve_or_load(cached_attrs, effective_attrs_root, &mut owned_attrs);
    let mut hashes = GitHashes::new();
    for file in files {
        let anchored = file.as_ref();
        let path = root_path.resolve(anchored);
        let attr_path = effective_attrs_root.anchor(&path)?.to_unix();
        if let Some(hash) = hash_discovered_file(root_path, &path, attr_path.as_str(), attrs)? {
            hashes.insert(anchored.to_unix(), hash);
        }
    }
    Ok(hashes)
}

/// The canonical form of `path`, or the path itself when it cannot be resolved.
fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The directories a walk of one package enters, and how often.
///
/// A directory link below the walk root is entered only when its logical path
/// has no `node_modules` component (package managers own those links, and the
/// lockfile and package graph already capture them), when it resolves inside
/// the repository and outside Git metadata, and when the walk hasn't already
/// entered the directory it resolves to. Without this, pnpm's workspace links
/// make the walk revisit each dependency once per path through the package
/// graph.
///
/// The directory a link resolves to is compared against every directory the
/// walk entered, ordinary ones included. Links to nested ancestors of one
/// subtree resolve to different targets, so counting link targets alone still
/// walks that subtree once per link and keeps a copy of its files under each
/// alias.
///
/// A directory reached without a link is walked whatever the walk entered
/// before it. It is the path the repository holds, `.gitignore` and the cache
/// key are stated in terms of it, and a link that sorts ahead of it must not
/// stand in for it.
///
/// Pruning a link costs the alias's copy of the tree, which is the point, but
/// an exclusion names one path rather than every route to a file. A file the
/// walk dropped because an exclusion matched its own path is still an input
/// while a pruned link reaches the directory that holds it and no ignore rule
/// hides the file under that link, so the walk hands the alias back for the
/// file to be read through. Ignore rules still decide which files a package
/// has at all, the same way they hide the alias's own spelling.
///
/// `skipped_dir` is pruned along with its contents.
struct BoundedWalk {
    walk_root: PathBuf,
    repo_root: PathBuf,
    skipped_dir: Option<PathBuf>,
    /// The directory each entered path physically is, so that a directory
    /// reached without a link costs no resolution.
    canonical: HashMap<PathBuf, PathBuf>,
    /// The physical directories those entries were, so that a second route to
    /// one costs no walk.
    entered: HashSet<PathBuf>,
    /// Directory links pruned because the walk had already entered what they
    /// name. Their own entry is still an input: it says which directory the
    /// link points at.
    pruned: Vec<PathBuf>,
    /// Every link pruned for each directory the walk had already entered, so a
    /// file an exclusion dropped at its own path can be read through any route
    /// whose spelling the ignore rules allow.
    pruned_aliases: HashMap<PathBuf, Vec<PathBuf>>,
}

impl BoundedWalk {
    fn new(
        walk_root: &AbsoluteSystemPath,
        repo_root: &AbsoluteSystemPath,
        skipped_dir: Option<AbsoluteSystemPathBuf>,
    ) -> Self {
        let walk_root = walk_root.as_std_path().to_owned();
        let canonical = canonical_or_self(&walk_root);
        Self {
            repo_root: canonical_or_self(repo_root.as_std_path()),
            skipped_dir: skipped_dir.map(|dir| dir.as_std_path().to_owned()),
            canonical: HashMap::from([(walk_root.clone(), canonical.clone())]),
            entered: HashSet::from([canonical]),
            pruned: Vec::new(),
            pruned_aliases: HashMap::new(),
            walk_root,
        }
    }

    /// Whether the walk may yield `entry`, descending into it when it is a
    /// directory.
    fn allows(&mut self, entry: &ignore::DirEntry) -> bool {
        let path = entry.path();
        if self.skipped_dir.as_deref() == Some(path) {
            return false;
        }
        let is_dir = entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir());
        if entry.depth() == 0 || !is_dir {
            return true;
        }
        if !entry.path_is_symlink() {
            let canonical = self.canonical_of(path);
            self.enter(path, canonical);
            return true;
        }
        self.allows_link(path)
    }

    /// Whether the walk may enter the directory link `path`.
    fn allows_link(&mut self, path: &Path) -> bool {
        let in_node_modules = path.strip_prefix(&self.walk_root).is_ok_and(|relative| {
            relative
                .components()
                .any(|component| component.as_os_str() == "node_modules")
        });
        if in_node_modules {
            return false;
        }
        let Ok(target) = std::fs::canonicalize(path) else {
            return false;
        };
        let inside_repo = target.strip_prefix(&self.repo_root).is_ok_and(|relative| {
            !relative.components().any(|component| {
                component
                    .as_os_str()
                    .to_str()
                    .is_some_and(turbopath::is_git_metadata_component)
            })
        });
        if !inside_repo {
            return false;
        }
        if self.enter(path, target.clone()) {
            return true;
        }
        self.pruned_aliases
            .entry(target)
            .or_default()
            .push(path.to_owned());
        self.pruned.push(path.to_owned());
        false
    }

    /// Record that the walk entered `path`, which physically is `canonical`,
    /// and say whether this is the first time it entered that directory.
    fn enter(&mut self, path: &Path, canonical: PathBuf) -> bool {
        self.canonical.insert(path.to_owned(), canonical.clone());
        self.entered.insert(canonical)
    }

    /// The directory `path` physically is. A directory the walk reaches without
    /// a link is its parent's directory plus its own name, so only a link pays
    /// for resolution.
    fn canonical_of(&self, path: &Path) -> PathBuf {
        path.parent()
            .zip(path.file_name())
            .and_then(|(parent, name)| Some(self.canonical.get(parent)?.join(name)))
            .unwrap_or_else(|| canonical_or_self(path))
    }

    /// Where the walk reads `path` through links it pruned, when those links
    /// reach the directory that holds it. Nearest aliases come first; every
    /// alias is returned because an ignore rule can hide the file under one
    /// spelling and not another.
    fn aliased_paths(&self, path: &Path) -> Vec<PathBuf> {
        let mut current = path;
        let mut names = Vec::new();
        let mut aliased_paths = Vec::new();
        while let Some((parent, name)) = current.parent().zip(current.file_name()) {
            names.push(name);
            if let Some(physical) = self.canonical.get(parent)
                && let Some(aliases) = self.pruned_aliases.get(physical)
            {
                for alias in aliases {
                    let mut aliased = alias.clone();
                    for name in names.iter().rev() {
                        aliased.push(*name);
                    }
                    if !aliased_paths.contains(&aliased) {
                        aliased_paths.push(aliased);
                    }
                }
            }
            current = parent;
        }
        aliased_paths
    }
}

/// The entry filter for one manual `ignore` walk, holding its [`BoundedWalk`]
/// across the walk's entries.
struct BoundedEntryFilter {
    walk: Arc<Mutex<BoundedWalk>>,
}

impl BoundedEntryFilter {
    fn new(
        walk_root: &AbsoluteSystemPath,
        repo_root: &AbsoluteSystemPath,
        skipped_dir: Option<AbsoluteSystemPathBuf>,
    ) -> Self {
        Self {
            walk: Arc::new(Mutex::new(BoundedWalk::new(
                walk_root,
                repo_root,
                skipped_dir,
            ))),
        }
    }

    /// The predicate to hand to `ignore::WalkBuilder::filter_entry`.
    fn predicate(&self) -> impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static {
        let walk = Arc::clone(&self.walk);
        move |entry| {
            walk.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .allows(entry)
        }
    }

    /// Where the walk reads a file it dropped at its own path, through every
    /// link it pruned for a directory that holds the file.
    fn dropped_aliases(&self, path: &Path) -> Vec<PathBuf> {
        self.walk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .aliased_paths(path)
    }

    /// The directory links the walk pruned, in the order it met them.
    fn pruned_links(&self) -> Vec<PathBuf> {
        let mut walk = self
            .walk
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut walk.pruned)
    }
}

/// Whether a walk error is a directory link back to one of its ancestors.
/// The bounded walk skips those links instead of failing.
fn is_link_cycle(error: &ignore::Error) -> bool {
    match error {
        ignore::Error::Loop { .. } => true,
        ignore::Error::WithPath { err, .. }
        | ignore::Error::WithDepth { err, .. }
        | ignore::Error::WithLineNumber { err, .. } => is_link_cycle(err),
        _ => false,
    }
}

/// Whether a walk error is an entry with nothing to hash. The walker follows
/// links, so a dangling symlink is reported as a `NotFound` error instead of
/// an entry, and a file deleted mid-walk surfaces the same way. Neither is a
/// reason to fail the run.
fn is_missing_entry(error: &ignore::Error) -> bool {
    error
        .io_error()
        .is_some_and(|error| error.kind() == ErrorKind::NotFound)
}

/// Whether the ignore walk yields `path`, walking only the directories from
/// `root` down to `path`.
///
/// The walk starts at `root` rather than at the directory that holds `path`:
/// rooted at a symlink, the ignore matcher compares the physical target's name
/// and misses a `.gitignore` rule stated in terms of the link. Walking from
/// `root` keeps the spelling of every component, and the filter prunes every
/// sibling so the walk stays proportional to the depth of `path`.
fn walk_yields(root: &Path, path: &Path, entries: &mut HashMap<PathBuf, HashSet<PathBuf>>) -> bool {
    let Some(directory) = path.parent() else {
        return false;
    };
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let target = path.to_owned();
    let yielded = entries.entry(directory.to_owned()).or_insert_with(|| {
        let mut builder = WalkBuilder::new(root);
        builder
            .max_depth(Some(relative.components().count().max(1)))
            .follow_links(true)
            .git_ignore(true)
            .require_git(false)
            .hidden(false)
            .filter_entry(move |entry| entry.depth() == 0 || target.starts_with(entry.path()));
        builder
            .build()
            .flatten()
            .map(|entry| entry.path().to_owned())
            .collect()
    });
    yielded.contains(path)
}

#[cfg(test)]
pub(crate) fn get_package_file_hashes_without_git<S: AsRef<str>>(
    turbo_root: &AbsoluteSystemPath,
    package_path: &AnchoredSystemPath,
    inputs: &[S],
    include_default_files: bool,
    git_root: Option<&AbsoluteSystemPath>,
    cached_attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<GitHashes, Error> {
    get_input_file_hashes_without_git(
        turbo_root,
        package_path,
        inputs,
        InputSelection::Package {
            include_default_files,
        },
        git_root,
        cached_attrs,
    )
}

pub(crate) fn get_input_file_hashes_without_git<S: AsRef<str>>(
    turbo_root: &AbsoluteSystemPath,
    package_path: &AnchoredSystemPath,
    inputs: &[S],
    selection: InputSelection,
    git_root: Option<&AbsoluteSystemPath>,
    cached_attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<GitHashes, Error> {
    let include_configs = matches!(selection, InputSelection::Package { .. });
    // An empty input list selects the package's default files, the same way an
    // explicit `$TURBO_DEFAULT$` does. The git hasher treats the two alike.
    let include_default_files = match selection {
        InputSelection::Package {
            include_default_files,
        } => include_default_files || inputs.is_empty(),
        InputSelection::Exact => false,
    };
    let full_package_path = turbo_root.resolve(package_path);
    let package_unix_path = package_path.to_unix();
    let mut hashes = GitHashes::new();
    let exact_exclusions = if include_configs {
        Vec::new()
    } else {
        crate::package_deps::exact_input_exclusions(package_unix_path.as_str(), inputs)?
    };

    let effective_attrs_root = git_root.unwrap_or(turbo_root);
    let git_metadata_path = effective_attrs_root.join_component(".git");
    let mut owned_attrs = None;
    let attrs = crate::crlf::resolve_or_load(cached_attrs, effective_attrs_root, &mut owned_attrs);

    let mut local_inclusions: Vec<String> = Vec::new();
    let mut local_exclusions: Vec<String> = Vec::new();
    let mut external_inclusions = Vec::new();
    let mut external_exclusions = Vec::new();
    for pattern in inputs {
        let input = PackageInput::resolve(package_unix_path.as_str(), pattern.as_ref())?;
        match (input.package_relative(), input.is_exclusion()) {
            (Some(relative), true) => local_exclusions.push(relative.to_owned()),
            (Some(relative), false) => local_inclusions.push(relative.to_owned()),
            (None, true) => external_exclusions.push(input.into_glob()),
            (None, false) => external_inclusions.push(input.into_glob()),
        }
    }
    for inclusion in &local_inclusions {
        external_inclusions
            .push(PackageInput::resolve(package_unix_path.as_str(), inclusion)?.into_glob());
    }
    for exclusion in &local_exclusions {
        external_exclusions.push(
            PackageInput::resolve(package_unix_path.as_str(), &format!("!{exclusion}"))?
                .into_glob(),
        );
    }
    // Config files join an explicit input walk. They are the whole input set
    // when the list is exclusion-only and no default files are selected.
    let has_explicit_inclusions = !external_inclusions.is_empty();
    if include_configs && (has_explicit_inclusions || !include_default_files) {
        for name in globwalk::PACKAGE_CONFIG_INPUTS {
            external_inclusions
                .push(PackageInput::resolve(package_unix_path.as_str(), name)?.into_glob());
        }
    }
    if !external_inclusions.is_empty() {
        let files = globwalk::globwalk_with_settings(
            turbo_root,
            &external_inclusions,
            &external_exclusions,
            globwalk::WalkType::Files,
            globwalk::Settings::default().follow_links_within_base(),
        )?;
        for file_path in &files {
            if !exact_exclusions.is_empty() {
                let repo_relative =
                    AnchoredSystemPathBuf::relative_path_between(turbo_root, file_path).to_unix();
                if exact_exclusions
                    .iter()
                    .any(|glob| glob.is_match(repo_relative.as_str()))
                {
                    continue;
                }
            }
            let relative_path =
                AnchoredSystemPathBuf::relative_path_between(&full_package_path, file_path)
                    .to_unix();
            // Use attrs-root-relative path for .gitattributes pattern matching.
            let attr_path =
                AnchoredSystemPathBuf::relative_path_between(effective_attrs_root, file_path)
                    .to_unix();
            if let Some(hash) =
                hash_discovered_file(turbo_root, file_path, attr_path.as_str(), attrs)?
            {
                hashes.insert(relative_path, hash);
            }
        }
    }

    if !include_default_files {
        return Ok(hashes);
    }

    let mut excludes = Vec::new();
    for exclusion in &local_exclusions {
        for pattern in globwalk::walk_exclusion_patterns(exclusion) {
            excludes.push(to_glob(&pattern)?);
        }
    }

    let exclude_pattern = if excludes.is_empty() {
        None
    } else {
        Some(any(excludes)?)
    };

    // Exclusions apply to the union of default files and explicit inputs, the
    // way the git hasher filters that union in memory: the glob walk never
    // drops a literal include that an exclusion matches.
    if let Some(exclude_pattern) = exclude_pattern.as_ref() {
        hashes.retain(|key, _| !exclude_pattern.is_match(key.as_str()));
    }

    // Files an exclusion dropped at their own path, in case a link the walk
    // pruned reads the same content under a name the exclusion doesn't match.
    let mut dropped: Vec<PathBuf> = Vec::new();

    // Hash one discovered entry unless an exclusion drops it or an earlier walk
    // hashed it already, and say whether it is an input now.
    let insert_discovered =
        |hashes: &mut GitHashes, path: &AbsoluteSystemPath| -> Result<bool, Error> {
            if !exact_exclusions.is_empty() {
                let repo_relative =
                    AnchoredSystemPathBuf::relative_path_between(turbo_root, path).to_unix();
                if exact_exclusions
                    .iter()
                    .any(|glob| glob.is_match(repo_relative.as_str()))
                {
                    return Ok(false);
                }
            }
            let relative_path = full_package_path.anchor(path)?.to_unix();
            if let Some(exclude_pattern) = exclude_pattern.as_ref()
                && exclude_pattern.is_match(relative_path.as_str())
            {
                return Ok(false);
            }
            if hashes.contains_key(&relative_path) {
                return Ok(true);
            }
            let attr_path = effective_attrs_root.anchor(path)?.to_unix();
            if let Some(hash) = hash_discovered_file(turbo_root, path, attr_path.as_str(), attrs)? {
                hashes.insert(relative_path, hash);
            }
            Ok(true)
        };

    // Default files are the package's files that `.gitignore` doesn't hide, so
    // this walk honors ignore files even when the task has inputs of its own:
    // an exclusion is still an input. Files an explicit inclusion pulled out
    // of an ignored path are already in `hashes` from the glob walk above.
    let bounded = BoundedEntryFilter::new(&full_package_path, turbo_root, Some(git_metadata_path));
    let walker = WalkBuilder::new(&full_package_path)
        .filter_entry(bounded.predicate())
        .follow_links(true)
        .sort_by_file_name(|a, b| a.cmp(b))
        .git_ignore(true)
        .require_git(false)
        .hidden(false) // this results in yielding hidden files (e.g. .gitignore)
        .build();

    for dirent in walker {
        let dirent = match dirent {
            Err(error) if is_link_cycle(&error) => continue,
            Err(error) if is_missing_entry(&error) => {
                info!(error = %error, "skipping missing hash candidate");
                continue;
            }
            dirent => dirent?,
        };
        let metadata = match dirent.metadata() {
            Ok(metadata) => metadata,
            Err(error)
                if error
                    .io_error()
                    .is_some_and(|error| error.kind() == ErrorKind::NotFound) =>
            {
                info!(path = %dirent.path().display(), "discovered hash candidate disappeared");
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        // Skip anything that isn't a regular file (directories, symlinks,
        // sockets, FIFOs, device nodes). This must be here rather than as a
        // walker filter because the root directory is always yielded.
        if !metadata.is_file() {
            continue;
        }

        let discovered = AbsoluteSystemPath::from_std_path(dirent.path())?;
        if !insert_discovered(&mut hashes, discovered)? {
            dropped.push(dirent.path().to_path_buf());
        }
    }

    // A directory link whose target the walk had already entered is still an
    // input: hash the link's own entry, the way the git hasher hashes a symlink,
    // so pointing the link at another tree changes the package's hashes.
    for link in bounded.pruned_links() {
        insert_discovered(&mut hashes, AbsoluteSystemPath::from_std_path(&link)?)?;
    }

    // A file an exclusion dropped at its own path is still an input while a link
    // the walk pruned reads it under a name no exclusion and no ignore rule
    // covers: the exclusion names one path, not every alias of it. Reading it
    // through that link keeps the package's hashes moving with its contents
    // without hashing the tree once per alias.
    let mut walked = HashMap::new();
    for path in dropped {
        for aliased in bounded.dropped_aliases(&path) {
            if !walk_yields(full_package_path.as_std_path(), &aliased, &mut walked) {
                continue;
            }
            let Ok(aliased) = AbsoluteSystemPath::from_std_path(&aliased) else {
                continue;
            };
            // The alias may itself be named by an input exclusion; that route is
            // not an input, so keep looking for one that is.
            if insert_discovered(&mut hashes, aliased)? {
                break;
            }
        }
    }

    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use test_case::test_case;
    use turbopath::{
        AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPath, RelativeUnixPathBuf,
    };

    use super::*;

    fn tmp_dir() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp_dir = tempfile::tempdir().unwrap();
        let dir = AbsoluteSystemPathBuf::try_from(tmp_dir.path().to_path_buf())
            .unwrap()
            .to_realpath()
            .unwrap();
        (tmp_dir, dir)
    }

    #[test_case(&["non-existent-file.txt"], true, false ; "allow_missing, all missing")]
    #[test_case(&["non-existent-file.txt", "existing-file.txt"], true, false ; "allow_missing, some missing, some not")]
    #[test_case(&["existing-file.txt"], true, false ; "allow_missing, none missing")]
    #[test_case(&["non-existent-file.txt"], false, true ; "don't allow_missing, all missing")]
    #[test_case(&["non-existent-file.txt", "existing-file.txt"], false, true ; "don't allow_missing, some missing, some not")]
    #[test_case(&["existing-file.txt"], false, false ; "don't allow_missing, none missing")]
    fn test_hash_files(files: &[&str], allow_missing: bool, want_err: bool) {
        let (_tmp, turbo_root) = tmp_dir();
        let test_file = turbo_root.join_component("existing-file.txt");
        test_file.create_with_contents("").unwrap();

        let expected = {
            let mut expected = GitHashes::new();
            if files.contains(&"existing-file.txt") {
                expected.insert(
                    RelativeUnixPathBuf::new("existing-file.txt").unwrap(),
                    OidHash::from_hex_str("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"),
                );
            }
            expected
        };

        let files = files
            .iter()
            .map(|s| AnchoredSystemPathBuf::from_raw(s).unwrap());
        match hash_files(&turbo_root, files, allow_missing, None, None) {
            Err(e) => assert!(want_err, "unexpected error {e}"),
            Ok(hashes) => assert_eq!(hashes, expected),
        }
    }

    #[test_case("./src/**"; "glob")]
    #[test_case("./src/"; "directory")]
    #[test_case("././src/**"; "repeated current directory")]
    fn test_current_directory_inputs_without_git(source_input: &str) {
        let (_tmp, root) = tmp_dir();
        root.join_component("src").create_dir_all().unwrap();
        root.join_components(&["src", "main.py"])
            .create_with_contents("VALUE = 1\n")
            .unwrap();
        root.join_components(&["src", "ignored.py"])
            .create_with_contents("ignored\n")
            .unwrap();
        root.join_component("pyproject.toml")
            .create_with_contents("[project]\n")
            .unwrap();
        let hash = |inputs: &[&str]| {
            get_package_file_hashes_without_git(
                &root,
                AnchoredSystemPath::new("").unwrap(),
                inputs,
                false,
                None,
                None,
            )
            .unwrap()
        };
        let expected = hash(&["src/**", "pyproject.toml", "!src/ignored.py"]);
        assert_eq!(expected.len(), 2);
        assert_eq!(
            hash(&[source_input, "./pyproject.toml", "!./src/ignored.py"]),
            expected
        );
    }

    #[test]
    fn test_hash_symlink() {
        let (_tmp, turbo_root) = tmp_dir();
        let from_to_file = turbo_root.join_component("symlink-from-to-file");
        let from_to_dir = turbo_root.join_component("symlink-from-to-dir");
        let broken = turbo_root.join_component("symlink-broken");

        let to_file = turbo_root.join_component("the-file-target");
        to_file.create_with_contents("contents").unwrap();

        let to_dir = turbo_root.join_component("the-dir-target");
        to_dir.create_dir_all().unwrap();

        from_to_file.symlink_to_file(to_file.to_string()).unwrap();
        from_to_dir.symlink_to_dir(to_dir.to_string()).unwrap();
        broken.symlink_to_file("does-not-exist").unwrap();

        // Symlink to file.
        let out = hash_files(
            &turbo_root,
            [AnchoredSystemPathBuf::from_raw("symlink-from-to-file").unwrap()].iter(),
            true,
            None,
            None,
        )
        .unwrap();
        let from_to_file_hash = out
            .get(&RelativeUnixPathBuf::new("symlink-from-to-file").unwrap())
            .unwrap();
        assert_eq!(
            from_to_file_hash,
            "0839b2e9412b314cb8bb9a20f587aa13752ae310"
        );

        // Symlink to dir, allow_missing = true.
        #[cfg(not(windows))]
        {
            let out = hash_files(
                &turbo_root,
                [AnchoredSystemPathBuf::from_raw("symlink-from-to-dir").unwrap()].iter(),
                true,
                None,
                None,
            );
            match out.err().unwrap() {
                Error::HashFile { path, source, .. } => {
                    assert_eq!(path, from_to_dir);
                    assert_eq!(source.kind(), ErrorKind::IsADirectory);
                }
                _ => panic!("wrong error"),
            };
        }

        // Symlink to dir, allow_missing = false.
        let out = hash_files(
            &turbo_root,
            [AnchoredSystemPathBuf::from_raw("symlink-from-to-dir").unwrap()].iter(),
            false,
            None,
            None,
        );
        #[cfg(windows)]
        let expected_err_kind = ErrorKind::PermissionDenied;
        #[cfg(not(windows))]
        let expected_err_kind = ErrorKind::IsADirectory;
        assert_matches!(
            out.unwrap_err(),
            Error::HashFile { path, source, .. }
                if path == from_to_dir && source.kind() == expected_err_kind
        );

        // Broken symlink with allow_missing = true.
        let out = hash_files(
            &turbo_root,
            [AnchoredSystemPathBuf::from_raw("symlink-broken").unwrap()].iter(),
            true,
            None,
            None,
        )
        .unwrap();
        let broken_hash = out.get(&RelativeUnixPathBuf::new("symlink-broken").unwrap());
        assert_eq!(broken_hash, None);

        // Broken symlink with allow_missing = false.
        let out = hash_files(
            &turbo_root,
            [AnchoredSystemPathBuf::from_raw("symlink-broken").unwrap()].iter(),
            false,
            None,
            None,
        );
        match out.err().unwrap() {
            Error::HashFile { path, source, .. } => {
                assert_eq!(path, broken);
                assert_eq!(source.kind(), ErrorKind::NotFound);
            }
            _ => panic!("wrong error"),
        };
    }

    #[cfg(unix)]
    #[test]
    fn test_external_recursive_input_skips_directory_symlink() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("packages/app").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();

        let store_dir = turbo_root.join_components(&[".pnpm", "dep"]);
        store_dir.create_dir_all().unwrap();
        store_dir
            .join_component("index.js")
            .create_with_contents("module.exports = 1")
            .unwrap();
        let node_modules = turbo_root.join_component("node_modules");
        node_modules.create_dir_all().unwrap();
        node_modules
            .join_component("dep")
            .symlink_to_dir(store_dir.to_string())
            .unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["../../**/*"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(!hashes.contains_key(&RelativeUnixPathBuf::new("../../node_modules/dep").unwrap()));
        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("package.json").unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn test_dangling_symlink_is_skipped_without_git() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("packages/app").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();
        pkg_dir
            .join_component("index.js")
            .create_with_contents("1")
            .unwrap();
        pkg_dir
            .join_component("node_modules")
            .create_dir_all()
            .unwrap();
        pkg_dir
            .join_component("node_modules")
            .join_component(".bin")
            .create_dir_all()
            .unwrap();
        pkg_dir
            .join_components(&["node_modules", ".bin", "some-cli"])
            .symlink_to_file("../some-cli/dist/bin.js")
            .unwrap();

        let hashes = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &pkg_path,
            &[],
            true,
            None,
            None,
        )
        .unwrap();

        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("index.js").unwrap()));
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("node_modules/.bin/some-cli").unwrap())
        );
    }

    #[test]
    fn test_parent_input_includes_configured_ancestor_git_metadata() {
        let (_tmp, repo_root) = tmp_dir();
        let git_dir = repo_root.join_component(".git");
        git_dir.create_dir_all().unwrap();
        git_dir
            .join_component("index.lock")
            .create_with_contents("lock")
            .unwrap();
        let turbo_root = repo_root.join_component("workspace");
        let pkg_path = AnchoredSystemPathBuf::from_raw("app").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["../../**/*"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("../../.git/index.lock").unwrap()));
    }

    #[test]
    fn test_get_package_file_hashes_from_processing_gitignore() {
        let root_ignore_contents = ["ignoreme", "ignorethisdir/"].join("\n");
        let pkg_ignore_contents = ["pkgignoreme", "pkgignorethisdir/"].join("\n");

        let (_tmp, turbo_root) = tmp_dir();

        let pkg_path = AnchoredSystemPathBuf::from_raw("child-dir/libA").unwrap();
        let unix_pkg_path = pkg_path.to_unix();
        let mut file_hash: Vec<(&str, &str, Option<&str>)> = vec![
            ("turbo.json", "turbo.json-file-contents", None),
            ("package.json", "root-package.json-file-contents", None),
            ("top-level-file", "top-level-file-contents", None),
            ("other-dir/other-dir-file", "other-dir-file-contents", None),
            ("ignoreme", "anything", None),
            (
                "child-dir/libA/turbo.json",
                "lib-turbo.json-content",
                Some("ca4dbb95c0829676756c6decae728252d4aa4911"),
            ),
            (
                "child-dir/libA/package.json",
                "lib-package.json-content",
                Some("55d57df9acc1b37d0cfc2c1c70379dab48f3f7e1"),
            ),
            (
                "child-dir/libA/some-file",
                "some-file-contents",
                Some("7e59c6a6ea9098c6d3beb00e753e2c54ea502311"),
            ),
            (
                "child-dir/libA/some-dir/other-file",
                "some-file-contents",
                Some("7e59c6a6ea9098c6d3beb00e753e2c54ea502311"),
            ),
            (
                "child-dir/libA/some-dir/another-one",
                "some-file-contents",
                Some("7e59c6a6ea9098c6d3beb00e753e2c54ea502311"),
            ),
            (
                "child-dir/libA/some-dir/excluded-file",
                "some-file-contents",
                Some("7e59c6a6ea9098c6d3beb00e753e2c54ea502311"),
            ),
            ("child-dir/libA/ignoreme", "anything", None),
            ("child-dir/libA/ignorethisdir/anything", "anything", None),
            ("child-dir/libA/pkgignoreme", "anything", None),
            ("child-dir/libA/pkgignorethisdir/file", "anything", None),
        ];

        let root_ignore_file = turbo_root.join_component(".gitignore");
        root_ignore_file
            .create_with_contents(root_ignore_contents)
            .unwrap();
        let pkg_ignore_file = turbo_root.resolve(&pkg_path).join_component(".gitignore");
        pkg_ignore_file.ensure_dir().unwrap();
        pkg_ignore_file
            .create_with_contents(pkg_ignore_contents)
            .unwrap();

        let mut expected = GitHashes::new();
        for (raw_unix_path, contents, expected_hash) in file_hash.iter() {
            let unix_path = RelativeUnixPath::new(raw_unix_path).unwrap();
            let file_path = turbo_root.join_unix_path(unix_path);
            file_path.ensure_dir().unwrap();
            file_path.create_with_contents(contents).unwrap();
            if let Some(hash) = expected_hash {
                println!("unix_path: {unix_path}");
                println!("unix_pkg_path: {unix_pkg_path}");
                let unix_pkg_file_path = unix_path.strip_prefix(&unix_pkg_path).unwrap();
                println!("unix_pkg_file_path: {unix_pkg_file_path}");
                expected.insert(unix_pkg_file_path.to_owned(), OidHash::from_hex_str(hash));
            }
        }
        expected.insert(
            RelativeUnixPathBuf::new(".gitignore").unwrap(),
            OidHash::from_hex_str("3237694bc3312ded18386964a855074af7b066af"),
        );

        let hashes = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &pkg_path,
            &[],
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(hashes, expected);

        // set a hash for an ignored file
        for (raw_unix_path, _, expected_hash) in file_hash.iter_mut() {
            if *raw_unix_path == "child-dir/libA/pkgignorethisdir/file" {
                *expected_hash = Some("67aed78ea231bdee3de45b6d47d8f32a0a792f6d");
                break;
            }
        }

        expected = GitHashes::new();
        for (raw_unix_path, contents, expected_hash) in file_hash.iter() {
            let unix_path = RelativeUnixPath::new(raw_unix_path).unwrap();
            let file_path = turbo_root.join_unix_path(unix_path);
            file_path.ensure_dir().unwrap();
            file_path.create_with_contents(contents).unwrap();
            if let Some(hash) = expected_hash {
                let unix_pkg_file_path = unix_path.strip_prefix(&unix_pkg_path).unwrap();
                if (unix_pkg_file_path.ends_with("file")
                    || unix_pkg_file_path.ends_with("package.json")
                    || unix_pkg_file_path.ends_with("turbo.json"))
                    && !unix_pkg_file_path.ends_with("excluded-file")
                {
                    expected.insert(unix_pkg_file_path.to_owned(), OidHash::from_hex_str(hash));
                }
            }
        }

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["**/*file", "!some-dir/excluded-file"],
            false,
            None,
            None,
        )
        .unwrap();

        assert_eq!(hashes, expected);
    }

    #[test]
    fn test_nested_package_paths_in_parent_gitignore_are_applied() {
        // A root .gitignore can ignore a path nested more than one level inside
        // a package (e.g. "child-dir/libA/logs/exec"). Git-based hashing applies
        // such patterns, and the manual walk must match: with ignore 0.4.22 they
        // were silently dropped when the walk was rooted at the package
        // directory, so per-run files under the "ignored" path leaked into the
        // package's hashes and the affected tasks missed the cache on every run.
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("child-dir/libA").unwrap();

        turbo_root
            .join_component(".gitignore")
            .create_with_contents("child-dir/libA/logs/exec\nchild-dir/libA/shallow\n")
            .unwrap();

        for raw_unix_path in [
            "child-dir/libA/keep.txt",
            "child-dir/libA/shallow/run.log",
            "child-dir/libA/logs/exec/run.log",
        ] {
            let file_path =
                turbo_root.join_unix_path(RelativeUnixPath::new(raw_unix_path).unwrap());
            file_path.ensure_dir().unwrap();
            file_path.create_with_contents("contents").unwrap();
        }

        let hashes = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &pkg_path,
            &[],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("keep.txt").unwrap()));
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("shallow/run.log").unwrap()),
            "one-level-deep parent gitignore pattern must be applied"
        );
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("logs/exec/run.log").unwrap()),
            "nested parent gitignore pattern must be applied"
        );
    }

    #[test]
    fn test_include_default_files_deduplicates_with_explicit_includes() {
        // When include_default_files=true AND explicit includes are provided,
        // the first walk collects files matching the includes, and the second
        // walk collects gitignore-respecting defaults. Files appearing in both
        // walks should not be hashed twice — verify that the result is correct
        // and contains each file exactly once.
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("my-pkg").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        // Create files: one matched by the explicit include, one only in defaults
        let shared_file = pkg_dir.join_component("shared.ts");
        shared_file.create_with_contents("shared content").unwrap();

        let default_only = pkg_dir.join_component("default-only.ts");
        default_only
            .create_with_contents("default only content")
            .unwrap();

        let package_json = pkg_dir.join_component("package.json");
        package_json.create_with_contents("{}").unwrap();

        let turbo_json = pkg_dir.join_component("turbo.json");
        turbo_json.create_with_contents("{}").unwrap();

        // "*.ts" matches both shared.ts and default-only.ts in the first walk
        // (since git_ignore=false for explicit inputs). The second walk with
        // git_ignore=true should not re-hash files already found.
        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["*.ts"],
            true,
            None,
            None,
        )
        .unwrap();

        // All four files should appear exactly once
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("shared.ts").unwrap()),
            "shared.ts should be present"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("default-only.ts").unwrap()),
            "default-only.ts should be present"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("package.json").unwrap()),
            "package.json should be present (added by include pattern augmentation)"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("turbo.json").unwrap()),
            "turbo.json should be present (added by include pattern augmentation)"
        );

        // Verify the hash values are deterministic (same content = same hash)
        let hashes2 = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["*.ts"],
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(hashes, hashes2, "hashes should be deterministic");
    }

    #[test]
    fn test_include_default_files_with_exclusion() {
        // Verify that exclusions work correctly when include_default_files=true:
        // excluded files should not appear even if the default walk finds them.
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("lib").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        let keep = pkg_dir.join_component("keep.ts");
        keep.create_with_contents("keep").unwrap();

        let excluded = pkg_dir.join_component("excluded.ts");
        excluded.create_with_contents("excluded").unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["*.ts", "!excluded.ts"],
            true,
            None,
            None,
        )
        .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("keep.ts").unwrap()),
            "keep.ts should be present"
        );
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("excluded.ts").unwrap()),
            "excluded.ts should NOT be present"
        );
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/15059
    ///
    /// An exclusion is the only input in these task definitions, so the walk
    /// has no inclusions to drive it. Without `.git` the manual walk is the
    /// only hasher, and hashing the ignored files it used to visit makes a
    /// task's own outputs inputs: the hash after a build differs from the one
    /// before it.
    #[test]
    fn test_exclusion_only_inputs_respect_gitignore() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("apps/web").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        for (path, contents) in [
            ("package.json", "{}"),
            ("src/index.ts", "export {}"),
            ("src/index.test.ts", "test"),
            ("dist/out.js", "output"),
            ("node_modules/dep/index.js", "dependency"),
        ] {
            let file = pkg_dir.join_unix_path(RelativeUnixPathBuf::new(path).unwrap());
            file.ensure_dir().unwrap();
            file.create_with_contents(contents).unwrap();
        }
        turbo_root
            .join_component(".gitignore")
            .create_with_contents("node_modules\ndist\n")
            .unwrap();

        fn keys(hashes: &GitHashes) -> Vec<&str> {
            let mut keys: Vec<_> = hashes.keys().map(|key| key.as_str()).collect();
            keys.sort_unstable();
            keys
        }

        // `$TURBO_DEFAULT$` with an exclusion: the default files minus the
        // exclusion, which leaves the ignored outputs out.
        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["!**/*.test.ts"],
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(keys(&hashes), ["package.json", "src/index.ts"]);

        // The same exclusion without `$TURBO_DEFAULT$` selects no package files
        // beyond the config inputs, matching the git hasher.
        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["!**/*.test.ts"],
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(keys(&hashes), ["package.json"]);
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/9574
    /// Directory names as inputs (e.g. "src") should match all files inside.
    #[test]
    fn test_directory_input_matches_all_files_inside() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("my-pkg").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        let src_dir = pkg_dir.join_component("src");
        src_dir.create_dir_all().unwrap();
        src_dir
            .join_component("index.ts")
            .create_with_contents("export const x = 1")
            .unwrap();
        let nested = src_dir.join_component("utils");
        nested.create_dir_all().unwrap();
        nested
            .join_component("helper.ts")
            .create_with_contents("export const h = 2")
            .unwrap();

        // A file outside "src" that should NOT be included
        pkg_dir
            .join_component("readme.md")
            .create_with_contents("readme")
            .unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["src"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("src/index.ts").unwrap()),
            "src/index.ts should be present"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("src/utils/helper.ts").unwrap()),
            "src/utils/helper.ts should be present"
        );
        // package.json and turbo.json are auto-added when includes are specified
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("readme.md").unwrap()),
            "readme.md should NOT be present"
        );
    }

    /// Directory input combined with include_default_files should include
    /// both the directory contents and default (gitignore-respecting) files.
    #[test]
    fn test_directory_input_with_default_files() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("my-pkg").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        let src_dir = pkg_dir.join_component("src");
        src_dir.create_dir_all().unwrap();
        src_dir
            .join_component("index.ts")
            .create_with_contents("code")
            .unwrap();

        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();
        pkg_dir
            .join_component("other.ts")
            .create_with_contents("other")
            .unwrap();

        let hashes =
            get_package_file_hashes_without_git(&turbo_root, &pkg_path, &["src"], true, None, None)
                .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("src/index.ts").unwrap()),
            "src/index.ts should be in explicit includes"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("other.ts").unwrap()),
            "other.ts should be in default files"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("package.json").unwrap()),
            "package.json should be present"
        );
    }

    /// Verify that the manual (non-git) hashing path produces OIDs identical
    /// to `git hash-object`. This is the manual-path counterpart of
    /// `hash_object::test::test_blob_hash_matches_git_hash_object` and
    /// covers the streaming I/O boundary conditions.
    #[test]
    fn test_manual_hash_matches_git_hash_object() {
        let (_tmp, turbo_root) = tmp_dir();

        // 128KB: spans multiple 64KB read buffers
        let multi_buf_content = vec![b'A'; 128 * 1024];
        // Exactly 64KB: boundary where one read fills the buffer and the next returns 0
        let exact_buf_content = vec![b'B'; 64 * 1024];

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty.txt", b"".to_vec()),
            ("hello.txt", b"hello world\n".to_vec()),
            ("binary.bin", vec![0u8, 1, 2, 255, 254, 253]),
            ("small.txt", vec![b'x'; 10_000]),
            ("multi_buf.bin", multi_buf_content),
            ("exact_buf.bin", exact_buf_content),
            // CRLF edge cases: without --filters, git hash-object hashes raw
            // bytes. These must remain stable after CRLF normalization is added
            // to ensure we only normalize when .gitattributes says to.
            ("lone-cr.txt", b"hello\rworld\n".to_vec()),
            ("mixed-eol.txt", b"line1\nline2\r\nline3\n".to_vec()),
            ("trailing-cr.bin", b"data\r".to_vec()),
            ("crlf-in-binary.bin", vec![0x00, b'\r', b'\n', 0xFF, 0xFE]),
            ("pure-crlf.txt", b"a\r\nb\r\nc\r\n".to_vec()),
        ];

        for (name, content) in &cases {
            std::fs::write(turbo_root.as_path().join(name), content).unwrap();
        }

        // Use a temp git repo so we can call `git hash-object`
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(turbo_root.as_path())
            .output()
            .unwrap();

        for (name, _) in &cases {
            let output = std::process::Command::new("git")
                .args(["hash-object", name])
                .current_dir(turbo_root.as_path())
                .output()
                .unwrap();
            assert!(output.status.success(), "git hash-object failed for {name}");
            let expected_hash = String::from_utf8(output.stdout).unwrap();
            let expected_hash = expected_hash.trim();

            let path = turbo_root.join_component(name);
            let actual = crate::crlf::manual_hash_file_maybe_normalized(
                &path,
                crate::crlf::TextAttr::Unspecified,
            )
            .unwrap();
            assert_eq!(
                &*actual, expected_hash,
                "manual hash for {name} must match git hash-object"
            );
        }
    }

    // Regression test for https://github.com/vercel/turborepo/issues/10485
    //
    // Inputs referencing parent directories (e.g. "../../root-file") should be
    // included in the hash output, matching the behavior of the git path.
    #[test]
    fn test_parent_dir_inputs_are_hashed() {
        let (_tmp, turbo_root) = tmp_dir();

        // turbo_root/
        //   root-file
        //   packages/
        //     my-app/
        //       package.json
        let root_file = turbo_root.join_component("root-file");
        root_file
            .create_with_contents("root file contents")
            .unwrap();

        let pkg_path = AnchoredSystemPathBuf::from_raw("packages/my-app").unwrap();
        let full_pkg_path = turbo_root.resolve(&pkg_path);
        full_pkg_path.create_dir_all().unwrap();

        let pkg_json = full_pkg_path.join_component("package.json");
        pkg_json.create_with_contents("{}").unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["../../root-file"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("../../root-file").unwrap()),
            "input referencing a parent directory should be hashed, got keys: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/15025
    ///
    /// A package-manager link must not be followed. A workspace where every
    /// package links to all of its dependencies is a DAG of links, so following
    /// them revisits each dependency once per path through the graph, which is
    /// exponential in the number of packages.
    #[cfg(unix)]
    #[test]
    fn test_package_manager_links_are_not_walked() {
        let (_tmp, turbo_root) = tmp_dir();
        let package_count = 10;
        for i in 0..package_count {
            let package = turbo_root.join_components(&["packages", &format!("p{i}")]);
            let index = package.join_components(&["src", "index.js"]);
            index.ensure_dir().unwrap();
            index
                .create_with_contents(format!("export const x = {i};"))
                .unwrap();
            package
                .join_component("package.json")
                .create_with_contents("{}")
                .unwrap();
            package
                .join_component("node_modules")
                .create_dir_all()
                .unwrap();
        }
        for i in 1..package_count {
            for j in 0..i {
                std::os::unix::fs::symlink(
                    format!("../../p{j}"),
                    turbo_root
                        .join_components(&["packages", &format!("p{i}"), "node_modules"])
                        .join_component(&format!("p{j}")),
                )
                .unwrap();
            }
        }
        turbo_root
            .join_component(".gitignore")
            .create_with_contents("node_modules\n")
            .unwrap();

        let last =
            AnchoredSystemPathBuf::from_raw(format!("packages/p{}", package_count - 1)).unwrap();
        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &last,
            &["!**/*.md"],
            true,
            None,
            None,
        )
        .unwrap();

        let mut keys = hashes.keys().collect::<Vec<_>>();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                &RelativeUnixPathBuf::new("package.json").unwrap(),
                &RelativeUnixPathBuf::new("src/index.js").unwrap(),
            ],
            "only the package's own files are inputs"
        );
    }

    /// Directory links inside the repository are still followed (the behavior
    /// #14825 introduced), but each target is entered at most once per walk,
    /// and links that leave the repository are pruned.
    #[cfg(unix)]
    #[test]
    fn test_in_repo_directory_links_are_followed_once() {
        let (_tmp, turbo_root) = tmp_dir();
        let (_outside, outside_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        for (file, contents) in [
            (package.join_component("package.json"), "{}"),
            (
                turbo_root.join_components(&["shared", "file.txt"]),
                "shared",
            ),
            (
                outside_root.join_components(&["outside", "file.txt"]),
                "outside",
            ),
        ] {
            file.ensure_dir().unwrap();
            file.create_with_contents(contents).unwrap();
        }
        let src = package.join_component("src");
        src.create_dir_all().unwrap();
        std::os::unix::fs::symlink("../../../shared", src.join_component("first")).unwrap();
        std::os::unix::fs::symlink("../../../shared", src.join_component("second")).unwrap();
        std::os::unix::fs::symlink(outside_root.as_std_path(), src.join_component("outside"))
            .unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &["!**/*.md"],
            true,
            None,
            None,
        )
        .unwrap();

        let followed: Vec<_> = ["src/first/file.txt", "src/second/file.txt"]
            .into_iter()
            .filter(|key| hashes.keys().any(|hashed| hashed.as_str() == *key))
            .collect();
        assert_eq!(
            followed.len(),
            1,
            "a link target is entered once per walk, got keys: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
        assert!(
            hashes
                .keys()
                .all(|key| !key.as_str().starts_with("src/outside")),
            "links that leave the repository are pruned, got keys: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
    }

    /// A link the walk pruned because it had already reached the directory the
    /// link names still shapes the package's inputs: retargeting it at another
    /// tree the walk also reached must change the hashes, or a cached task
    /// result would be reused for the new source.
    #[cfg(unix)]
    #[test]
    fn test_retargeting_a_shared_directory_link_changes_hashes() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        for (tree, contents) in [("first", "one"), ("second", "two")] {
            let file = package.join_components(&[tree, "file.txt"]);
            file.ensure_dir().unwrap();
            file.create_with_contents(contents).unwrap();
        }
        let link = package.join_component("zalias");
        std::os::unix::fs::symlink("first", &link).unwrap();
        let hashes = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!**/*.md"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashes();
        link.remove().unwrap();
        std::os::unix::fs::symlink("second", &link).unwrap();
        let after = hashes();

        assert_ne!(
            before, after,
            "retargeting the link must change the package's hashes"
        );
    }

    /// Links to overlapping ancestors of one subtree are still one traversal of
    /// it. Every link to a distinct ancestor resolves to a distinct target, so
    /// deduplicating link targets alone still copies the subtree's files into
    /// the input set once per link, and a handful of links over a small
    /// tree retains as many hashes as the tree times the links.
    #[cfg(unix)]
    #[test]
    fn test_overlapping_directory_links_are_entered_once() {
        let (_tmp, turbo_root) = tmp_dir();
        // A tree of seven files per package, with six links naming overlapping
        // ancestors of it: the tree itself, then one level further down per
        // link. `alias*` sorts before the tree it names and `zalias*` after it,
        // so one package meets the links first and the other meets the tree
        // first.
        let build = |name: &str, tree: &str, link_prefix: &str| {
            let package = turbo_root.join_components(&["packages", name]);
            let mut dir = package.join_component(tree);
            dir.create_dir_all().unwrap();
            package
                .join_component("package.json")
                .create_with_contents("{}")
                .unwrap();
            dir.join_component("file0.txt")
                .create_with_contents("0")
                .unwrap();
            for level in 1..=6 {
                dir = dir.join_component(&format!("level{level}"));
                dir.create_dir_all().unwrap();
                dir.join_component(&format!("file{level}.txt"))
                    .create_with_contents(format!("{level}"))
                    .unwrap();
            }
            let mut target = PathBuf::from(tree);
            for alias in 0..6 {
                std::os::unix::fs::symlink(
                    &target,
                    package.join_component(&format!("{link_prefix}{alias}")),
                )
                .unwrap();
                target.push(format!("level{}", alias + 1));
            }
        };
        // The paths a package hashes under each tree it walks.
        let tree_paths = |root: &str| {
            let mut paths = Vec::new();
            let mut suffix = String::new();
            for level in 0..=6 {
                if level > 0 {
                    suffix.push_str(&format!("level{level}/"));
                }
                paths.push(format!("{root}/{suffix}file{level}.txt"));
            }
            paths
        };
        let hashed = |name: &str| {
            let mut keys = get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw(format!("packages/{name}")).unwrap(),
                &["!**/*.md"],
                true,
                None,
                None,
            )
            .unwrap()
            .keys()
            .map(|key| key.as_str().to_owned())
            .collect::<Vec<_>>();
            keys.sort();
            keys
        };

        build("links-first", "zdata", "alias");
        build("tree-first", "adata", "zalias");

        let mut links_first = vec!["package.json".to_owned()];
        links_first.extend(tree_paths("zdata"));
        links_first.extend(tree_paths("alias0"));
        // Every link past the first names a directory the walk already entered,
        // so it contributes its own entry and no copy of the tree.
        links_first.extend((1..6).map(|alias| format!("alias{alias}")));
        links_first.sort();
        assert_eq!(hashed("links-first"), links_first);

        let mut tree_first = vec!["package.json".to_owned()];
        tree_first.extend(tree_paths("adata"));
        tree_first.extend((0..6).map(|alias| format!("zalias{alias}")));
        tree_first.sort();
        assert_eq!(hashed("tree-first"), tree_first);
    }

    /// An exclusion names one path, not every route to a file. A file dropped
    /// at its own path is still an input while a link the walk pruned reads it,
    /// so changing it keeps changing the package's hashes.
    #[cfg(unix)]
    #[test]
    fn test_file_excluded_at_its_own_path_is_still_read_through_a_pruned_link() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/file.txt"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["zalias", "zalias/file.txt"],
            "the excluded file is read through the link the walk pruned"
        );

        file.create_with_contents("v2").unwrap();
        assert_ne!(before, hashed(), "changing the file changes the hashes");
    }

    /// A `.gitignore` rule hides the alias a dropped file would be read
    /// through, so the file stays out of the input set and changing it leaves
    /// the package's hashes alone.
    #[cfg(unix)]
    #[test]
    fn test_recovered_alias_honors_gitignore() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/zalias/file.txt\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/file.txt"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [".gitignore", "zalias"],
            "the ignored alias is not read"
        );

        file.create_with_contents("v2").unwrap();
        assert_eq!(before, hashed(), "an ignored alias leaves the hashes alone");
    }

    /// A `.gitignore` rule hiding a directory on the alias route hides the file
    /// the exclusion dropped inside it, so a change to the file leaves the
    /// package's hashes alone.
    #[cfg(unix)]
    #[test]
    fn test_recovered_alias_honors_an_ignored_directory() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_components(&["adata", "sub"]);
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/zalias/sub/\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/sub/file.txt"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [".gitignore", "zalias"],
            "a file inside an ignored directory is not read"
        );

        file.create_with_contents("v2").unwrap();
        assert_eq!(
            before,
            hashed(),
            "an ignored directory leaves the hashes alone"
        );
    }

    /// Two links to the same directory are both pruned. When `.gitignore` hides
    /// the dropped file under the first alias, the walk must still read it
    /// through the second, or an edit to the file would leave the hashes alone.
    #[cfg(unix)]
    #[test]
    fn test_recovered_alias_tries_every_pruned_link() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias1")).unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias2")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/zalias1/file.txt\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/file.txt"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [".gitignore", "zalias1", "zalias2", "zalias2/file.txt"],
            "the first alias is ignored, so the second reads the excluded file"
        );

        file.create_with_contents("v2").unwrap();
        assert_ne!(
            before,
            hashed(),
            "an edit to the excluded file must change the hashes"
        );
    }

    /// A directory link back to an ancestor is skipped instead of failing the
    /// walk.
    #[cfg(unix)]
    #[test]
    fn test_directory_link_cycles_are_skipped() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let index = package.join_components(&["src", "index.js"]);
        index.ensure_dir().unwrap();
        index.create_with_contents("export {};").unwrap();
        std::os::unix::fs::symlink("..", package.join_components(&["src", "parent"])).unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &["!**/*.md"],
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hashes.keys().collect::<Vec<_>>(),
            vec![&RelativeUnixPathBuf::new("src/index.js").unwrap()],
        );
    }

    // Regression test for https://github.com/vercel/turborepo/issues/10485
    //
    // Same as above but with a glob pattern that traverses parent directories.
    #[test]
    fn test_parent_dir_glob_inputs_are_hashed() {
        let (_tmp, turbo_root) = tmp_dir();

        // turbo_root/
        //   root-file
        //   packages/
        //     my-app/
        //       package.json
        let root_file = turbo_root.join_component("root-file");
        root_file
            .create_with_contents("root file contents")
            .unwrap();

        let pkg_path = AnchoredSystemPathBuf::from_raw("packages/my-app").unwrap();
        let full_pkg_path = turbo_root.resolve(&pkg_path);
        full_pkg_path.create_dir_all().unwrap();

        let pkg_json = full_pkg_path.join_component("package.json");
        pkg_json.create_with_contents("{}").unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["../../*-file"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("../../root-file").unwrap()),
            "glob input traversing parent directories should find files, got keys: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
    }
}
