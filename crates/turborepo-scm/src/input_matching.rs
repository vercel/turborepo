//! Matching task `inputs` patterns against changed files.
//!
//! Shared by `turbo run --affected` and `turbo query { affectedTasks }`.
//! Every input mode is compiled from the same
//! [`InputSpec`](crate::input_selection::InputSpec) the file hashers select
//! from, so both readings of a task's inputs resolve package-relative patterns,
//! package configuration files, default files and exclusions through one
//! implementation.
//!
//! # Glob precedence
//!
//! Each input mode mirrors how the file hasher resolves it, so pattern order
//! never matters:
//!
//! - Package configuration files join inputs listed without `$TURBO_DEFAULT$`;
//!   they are read with a single `stat`, so exclusions do not remove them.
//! - Otherwise, a file matches when it is a literal inclusion (the walker reads
//!   those with a single `stat`, and exclusions never remove them), or when it
//!   matches a glob inclusion or is inside a literal directory inclusion and no
//!   exclusion matches it or one of its parent directories.
//! - With `$TURBO_DEFAULT$`, every package file matches unless an exclusion
//!   matches it, and files outside the package also need an inclusion.
//! - Authored inputs that can override a derived exclusion
//!   ([`TaskInputs::explicit_override_globs`]) are also matched the way the
//!   exact input hasher selects them: any matching exclusion, or one matching a
//!   parent directory, removes the file, literal inclusions included.
//!
//! Startup, JIT, and authored override inputs are then combined as a union.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsStr,
    path::{Component, Path},
    sync::{Arc, OnceLock},
};

use globwalk::{Matcher, PatternSet};
use turbopath::{
    AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf, RelativeUnixPathBuf,
};
use turborepo_types::{EffectiveTaskInputs, TaskInputs, TaskOutputs};

use crate::input_selection::{InputGlobError, InputSpec, InputSpecKind, ResolvedInput};

type CompiledGlob = Arc<Matcher>;

/// Repository-contained symlinks, keyed by the target each one resolves to.
///
/// Task input hashing follows symlinks whose targets stay inside the
/// repository and outside Git metadata. SCM reports a target edit under the
/// target's path, while the hasher keys the changed bytes under the logical
/// path it reached through the link. This index maps changed target paths back
/// to those logical paths so affected matching checks both spellings.
/// A logical path that reaches a changed target through a repository symlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymlinkAlias {
    pub path: String,
    /// True when the link may point at a directory whose descendant files
    /// cannot be enumerated from the changed path.
    pub descendants: bool,
    /// True when the link lives under a path excluded from default hashing
    /// (such as `node_modules` or a Git-ignored path). Only explicit input
    /// patterns should match such aliases.
    pub ignored: bool,
}

pub struct SymlinkIndex {
    by_target: HashMap<String, Vec<String>>,
    /// Each logical link path mapped to the target it resolves to.
    link_targets: HashMap<String, String>,
    /// Sorted logical link paths so links under a relevant target can be
    /// found without scanning every symlink.
    sorted_links: Vec<String>,
    /// Sorted target paths so changes to an ancestor of a target can be
    /// matched without scanning every symlink.
    targets: Vec<String>,
    /// Targets resolved lexically past a missing or non-directory component.
    /// Aliases through these targets may cover logical descendants that cannot
    /// be enumerated from a changed path.
    lexical_targets: HashSet<String>,
    /// Paths along a target's resolution that were intermediate symlinks, plus
    /// their ancestor directories, mapped to logical links that traverse them.
    conservative_links: HashMap<String, Vec<String>>,
    link_paths: HashSet<String>,
    ignored_links: HashSet<String>,
    visible_targets: HashSet<String>,
    relevance_overflow: bool,
    tracked_links: OnceLock<HashSet<String>>,
    /// Set when a link cannot be represented or read. Callers must then
    /// select tasks conservatively rather than silently drop an alias.
    ambiguous: bool,
}

impl SymlinkIndex {
    /// Scans `root` for symlinks. Links the hasher cannot follow, such as
    /// cycles or targets outside the repository, are skipped rather than
    /// making unrelated tasks look affected. Unrepresentable or unreadable
    /// links mark the index ambiguous so callers fall back conservatively.
    pub fn new(root: &AbsoluteSystemPath, scan_roots: &[String], literal_paths: &[String]) -> Self {
        let canonical_root = std::fs::canonicalize(root.as_std_path())
            .unwrap_or_else(|_| root.as_std_path().to_path_buf());
        let mut index = Self {
            by_target: HashMap::new(),
            link_targets: HashMap::new(),
            sorted_links: Vec::new(),
            targets: Vec::new(),
            lexical_targets: HashSet::new(),
            conservative_links: HashMap::new(),
            link_paths: HashSet::new(),
            ignored_links: HashSet::new(),
            visible_targets: HashSet::new(),
            relevance_overflow: false,
            tracked_links: OnceLock::new(),
            ambiguous: false,
        };
        let mut visible_links = HashSet::new();
        let mut visible_builder = ignore::WalkBuilder::new(root.as_std_path());
        visible_builder
            .hidden(false)
            .ignore(false)
            .git_ignore(true)
            .git_exclude(true)
            .git_global(false)
            .parents(false)
            .require_git(false)
            .follow_links(false);
        visible_builder.filter_entry(|entry| {
            let name = entry.file_name();
            name != OsStr::new(".git") && name != OsStr::new("node_modules")
        });
        for entry in visible_builder.build() {
            let Ok(entry) = entry else {
                continue;
            };
            if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_symlink()) {
                continue;
            }
            if let Ok(relative) = entry.path().strip_prefix(root.as_std_path())
                && let Some(link_rel) = unix_relative(relative)
            {
                visible_links.insert(link_rel);
            }
        }
        let tracked_paths = git_tracked_paths(root);
        let tracked_symlinks: Vec<String> = tracked_paths
            .iter()
            .filter(|tracked_path| {
                std::fs::symlink_metadata(root.as_std_path().join(tracked_path))
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
            })
            .cloned()
            .collect();
        let mut candidate_links = HashSet::new();
        let mut walk_roots = Vec::new();
        let mut seen_roots = HashSet::new();
        let full_root_scan = scan_roots.iter().any(String::is_empty);
        for relative in scan_roots {
            if seen_roots.insert(relative.clone()) {
                let path = root.as_std_path().join(relative);
                if path.is_dir() {
                    walk_roots.push(path);
                }
            }
        }
        for literal in literal_paths {
            let mut pending = vec![literal.clone()];
            let mut visited = HashSet::new();
            let mut hops = 0usize;
            while let Some(candidate) = pending.pop() {
                if candidate.is_empty() || !visited.insert(candidate.clone()) {
                    continue;
                }
                let mut current = root.as_std_path().to_path_buf();
                let parts: Vec<&str> = candidate
                    .split('/')
                    .filter(|part| !part.is_empty() && *part != ".")
                    .collect();
                let mut prefix = String::new();
                let mut hit_symlink = false;
                let mut is_directory = !parts.is_empty();
                for (index, part) in parts.iter().enumerate() {
                    if *part == ".." {
                        is_directory = false;
                        break;
                    }
                    current.push(part);
                    if prefix.is_empty() {
                        prefix.push_str(part);
                    } else {
                        prefix.push('/');
                        prefix.push_str(part);
                    }
                    match std::fs::symlink_metadata(&current) {
                        Ok(metadata) if metadata.file_type().is_symlink() => {
                            hit_symlink = true;
                            candidate_links.insert(prefix.clone());
                            hops += 1;
                            if hops <= MAX_SYMLINK_HOPS
                                && let Ok(Some((target, _))) = resolve_symlink_target(
                                    root.as_std_path(),
                                    &canonical_root,
                                    &prefix,
                                    MAX_SYMLINK_HOPS,
                                    &mut Vec::new(),
                                )
                            {
                                let rest = parts[index + 1..].join("/");
                                let next = match (target.is_empty(), rest.is_empty()) {
                                    (true, true) => String::new(),
                                    (true, false) => rest,
                                    (false, true) => target,
                                    (false, false) => format!("{target}/{rest}"),
                                };
                                pending.push(next);
                            }
                            break;
                        }
                        Ok(metadata) if metadata.is_dir() => {}
                        Ok(_) | Err(_) => {
                            is_directory = false;
                            break;
                        }
                    }
                }
                if !hit_symlink && is_directory && seen_roots.insert(candidate.clone()) {
                    walk_roots.push(root.as_std_path().join(&candidate));
                }
            }
        }
        if !full_root_scan {
            let mut targets = HashSet::new();
            for link in visible_links.iter().chain(tracked_symlinks.iter()) {
                if let Ok(Some((target, _))) = resolve_symlink_target(
                    root.as_std_path(),
                    &canonical_root,
                    link,
                    MAX_SYMLINK_HOPS,
                    &mut Vec::new(),
                ) {
                    targets.insert(target);
                }
            }
            for target in targets {
                if seen_roots.insert(target.clone()) {
                    let target_path = root.as_std_path().join(&target);
                    if std::fs::metadata(&target_path).is_ok_and(|metadata| metadata.is_dir()) {
                        walk_roots.push(target_path);
                    }
                }
            }
        }
        while let Some(walk_root) = walk_roots.pop() {
            let mut builder = ignore::WalkBuilder::new(&walk_root);
            builder
                .hidden(false)
                .ignore(false)
                .git_ignore(false)
                .git_exclude(false)
                .git_global(false)
                .parents(false)
                .require_git(false)
                .follow_links(false);
            builder.filter_entry(|entry| entry.file_name() != OsStr::new(".git"));
            for entry in builder.build() {
                let Ok(entry) = entry else {
                    continue;
                };
                if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_symlink()) {
                    continue;
                }
                let Ok(relative) = entry.path().strip_prefix(root.as_std_path()) else {
                    continue;
                };
                let Some(link_rel) = unix_relative(relative) else {
                    // A non-UTF-8 link path cannot be spelled as a logical change
                    // path; stay conservative rather than drop aliases through it.
                    index.ambiguous = true;
                    continue;
                };
                candidate_links.insert(link_rel.clone());
                if !full_root_scan
                    && let Ok(Some((target, _))) = resolve_symlink_target(
                        root.as_std_path(),
                        &canonical_root,
                        &link_rel,
                        MAX_SYMLINK_HOPS,
                        &mut Vec::new(),
                    )
                    && seen_roots.insert(target.clone())
                {
                    let target_path = root.as_std_path().join(&target);
                    if std::fs::metadata(&target_path).is_ok_and(|metadata| metadata.is_dir()) {
                        walk_roots.push(target_path);
                    }
                }
            }
        }
        candidate_links.extend(visible_links.iter().cloned());
        candidate_links.extend(tracked_symlinks);
        let mut candidates: Vec<String> = candidate_links.into_iter().collect();
        candidates.sort();
        for link_rel in candidates {
            index.link_paths.insert(link_rel.clone());
            let tracked = tracked_paths.contains(&link_rel);
            let under_node_modules = link_rel.split('/').any(|part| part == "node_modules");
            let base_ignored =
                !under_node_modules && !visible_links.contains(&link_rel) && !tracked;
            let mut intermediates = Vec::new();
            let resolved = resolve_symlink_target(
                root.as_std_path(),
                &canonical_root,
                &link_rel,
                MAX_SYMLINK_HOPS,
                &mut intermediates,
            );
            for intermediate in &intermediates {
                let parts: Vec<&str> = intermediate.split('/').collect();
                for split in 1..=parts.len() {
                    index
                        .conservative_links
                        .entry(parts[..split].join("/"))
                        .or_default()
                        .push(link_rel.clone());
                }
            }
            match resolved {
                Ok(Some((target, lexical))) => {
                    let ignored = if under_node_modules {
                        // Tracked links under node_modules participate in
                        // default inputs, including when their target is
                        // missing or changes type. Never follow them to
                        // classify them.
                        !tracked
                    } else {
                        base_ignored
                    };
                    if ignored {
                        index.ignored_links.insert(link_rel.clone());
                    }
                    if lexical {
                        index.lexical_targets.insert(target.clone());
                    }
                    if !ignored {
                        index.visible_targets.insert(target.clone());
                    }
                    index.link_targets.insert(link_rel.clone(), target.clone());
                    index.by_target.entry(target).or_default().push(link_rel);
                }
                Ok(None) => {
                    let ignored = if under_node_modules {
                        !tracked
                    } else {
                        base_ignored
                    };
                    if ignored {
                        index.ignored_links.insert(link_rel.clone());
                    }
                }
                Err(()) => {
                    let ignored = if under_node_modules {
                        !tracked
                    } else {
                        base_ignored
                    };
                    if ignored {
                        index.ignored_links.insert(link_rel.clone());
                    }
                    index.ambiguous = true;
                }
            }
        }
        for links in index.by_target.values_mut() {
            links.sort();
            links.dedup();
        }
        for links in index.conservative_links.values_mut() {
            links.sort();
            links.dedup();
        }
        let mut relevant = std::mem::take(&mut index.visible_targets);
        let mut grew = true;
        while grew {
            grew = false;
            for (target, links) in &index.by_target {
                if relevant.contains(target) {
                    continue;
                }
                if links.iter().any(|link| has_any_prefix(&relevant, link)) {
                    relevant.insert(target.clone());
                    grew = true;
                }
            }
        }
        index.visible_targets = relevant;
        index.targets = index.by_target.keys().cloned().collect();
        index.targets.sort();
        index.sorted_links = index.link_targets.keys().cloned().collect();
        index.sorted_links.sort();
        let tracked_links: HashSet<String> = index
            .link_paths
            .intersection(&tracked_paths)
            .cloned()
            .collect();
        let _ = index.tracked_links.set(tracked_links);
        index
    }

    /// Treat links whose logical paths can match explicit task inputs or
    /// tracked outputs as relevant origins, and close that relevance backward
    /// through link targets using the remaining input suffix. This lets
    /// ignored links be expanded only along paths a declared input actually
    /// needs, including chains of ignored links.
    pub fn mark_relevant_links(
        &mut self,
        is_relevant: &dyn Fn(&str) -> bool,
        link_suffixes: &dyn Fn(&str) -> Vec<String>,
    ) {
        let mut relevant = std::mem::take(&mut self.visible_targets);
        let mut pending: VecDeque<(String, String)> = VecDeque::with_capacity(8);
        for (target, links) in &self.by_target {
            let mut target_relevant = relevant.contains(target);
            for link in links {
                if !is_relevant(link) {
                    continue;
                }
                target_relevant = true;
                let suffixes = link_suffixes(link);
                if suffixes.is_empty() {
                    pending.push_back((target.clone(), "**".to_owned()));
                } else {
                    for suffix in suffixes {
                        pending.push_back((target.clone(), suffix));
                    }
                }
            }
            if target_relevant {
                relevant.insert(target.clone());
            }
        }
        let mut visited: HashSet<(String, String)> = HashSet::new();
        let mut states = 0usize;
        while let Some((target, suffix)) = pending.pop_front() {
            if !visited.insert((target.clone(), suffix.clone())) {
                continue;
            }
            states += 1;
            if states > 8192 {
                self.relevance_overflow = true;
                self.visible_targets = relevant;
                return;
            }
            let prefix = format!("{target}/");
            let start = self
                .sorted_links
                .partition_point(|link| link.as_str() < prefix.as_str());
            for link in &self.sorted_links[start..] {
                if !link.starts_with(&prefix) {
                    break;
                }
                let relative = &link[prefix.len()..];
                let next_suffixes = pattern_suffixes_after_prefix(&suffix, relative);
                if next_suffixes.is_empty() {
                    continue;
                }
                let Some(next_target) = self.link_targets.get(link) else {
                    continue;
                };
                relevant.insert(next_target.clone());
                for next_suffix in next_suffixes {
                    pending.push_back((next_target.clone(), next_suffix));
                }
            }
        }
        self.visible_targets = relevant;
    }

    /// Logical paths a change to `changed` can appear under through
    /// repository-contained symlinks, plus a flag asking callers to select
    /// conservatively when resolution failed or expansion exceeded its state
    /// budget.
    pub fn expand(
        &self,
        changed: &str,
        is_relevant: &dyn Fn(&str) -> bool,
    ) -> (Vec<SymlinkAlias>, bool) {
        if self.ambiguous {
            return (Vec::new(), true);
        }
        const MAX_STATES: usize = 8192;
        let mut aliases = Vec::new();
        let mut seen_aliases = HashSet::new();
        let mut queued = HashSet::from([(changed.to_owned(), false, false)]);
        let mut queue = VecDeque::from([(changed.to_owned(), Vec::<String>::new(), false, false)]);
        if let Some(links) = self.conservative_links.get(changed) {
            for link in links {
                let ignored = self.alias_ignored(link, link, false);
                let alias = SymlinkAlias {
                    path: link.clone(),
                    descendants: true,
                    ignored,
                };
                if seen_aliases.insert((alias.path.clone(), alias.descendants, alias.ignored)) {
                    aliases.push(alias.clone());
                    if queued.insert((alias.path.clone(), alias.descendants, alias.ignored))
                        && (!alias.ignored
                            || self.has_visible_replacement(&alias.path)
                            || is_relevant(&alias.path))
                    {
                        queue.push_back((alias.path, Vec::new(), alias.descendants, alias.ignored));
                    }
                }
            }
        }
        if self.by_target.is_empty() {
            if self.relevance_overflow && !aliases.is_empty() {
                return (Vec::new(), true);
            }
            return (aliases, false);
        }
        let mut states = 0;
        while let Some((path, used, carry_descendants, carry_ignored)) = queue.pop_front() {
            states += 1;
            if states > MAX_STATES {
                return (Vec::new(), true);
            }
            let parts: Vec<&str> = path.split('/').collect();
            for split in 0..=parts.len() {
                let key = parts[..split].join("/");
                if used.iter().any(|encountered| encountered == &key) {
                    continue;
                }
                let Some(links) = self.by_target.get(&key) else {
                    continue;
                };
                let rest = &parts[split..];
                let mut next_used = used.clone();
                next_used.push(key.clone());
                next_used.sort();
                let lexical = self.lexical_targets.contains(&key);
                for link in links {
                    let alias_path = if rest.is_empty() {
                        link.clone()
                    } else {
                        format!("{link}/{}", rest.join("/"))
                    };
                    let ignored = self.alias_ignored(&alias_path, link, carry_ignored);
                    let alias = SymlinkAlias {
                        path: alias_path,
                        descendants: rest.is_empty() || carry_descendants || lexical,
                        ignored,
                    };
                    if seen_aliases.insert((alias.path.clone(), alias.descendants, alias.ignored)) {
                        aliases.push(alias.clone());
                        if queued.insert((alias.path.clone(), alias.descendants, alias.ignored))
                            && (!alias.ignored
                                || self.has_visible_replacement(&alias.path)
                                || is_relevant(&alias.path))
                        {
                            queue.push_back((
                                alias.path,
                                next_used.clone(),
                                alias.descendants,
                                alias.ignored,
                            ));
                        }
                    }
                }
            }
            // A change to an ancestor of a link target (for example, deleting
            // an intermediary symlink the target traversed) still breaks every
            // path reached through that link.
            let descendant_prefix = format!("{path}/");
            let start = self
                .targets
                .partition_point(|target| target.as_str() < descendant_prefix.as_str());
            for target in &self.targets[start..] {
                if !target.starts_with(&descendant_prefix) {
                    break;
                }
                let Some(links) = self.by_target.get(target) else {
                    continue;
                };
                if used.iter().any(|encountered| encountered == target) {
                    continue;
                }
                let mut next_used = used.clone();
                next_used.push(target.clone());
                next_used.sort();
                for link in links {
                    let ignored = self.alias_ignored(link, link, carry_ignored);
                    let alias = SymlinkAlias {
                        path: link.clone(),
                        descendants: true,
                        ignored,
                    };
                    if seen_aliases.insert((alias.path.clone(), true, alias.ignored)) {
                        aliases.push(alias.clone());
                        if queued.insert((alias.path.clone(), true, alias.ignored))
                            && (!alias.ignored
                                || self.has_visible_replacement(&alias.path)
                                || is_relevant(&alias.path))
                        {
                            queue.push_back((alias.path, next_used.clone(), true, alias.ignored));
                        }
                    }
                }
            }
        }
        if self.relevance_overflow && !aliases.is_empty() {
            return (Vec::new(), true);
        }
        (aliases, false)
    }

    fn alias_ignored(&self, path: &str, link: &str, carry_ignored: bool) -> bool {
        self.ignored_links.contains(link)
            || (carry_ignored && path.split('/').any(|part| part == "node_modules"))
    }

    fn has_visible_replacement(&self, path: &str) -> bool {
        has_any_prefix(&self.visible_targets, path)
    }

    /// Whether an alias logical path reaches its target through a tracked
    /// symlink. Matching tracked outputs requires this: the output hasher
    /// ignores a link whose logical path and link ancestors are untracked.
    pub fn alias_is_tracked(&self, alias: &str) -> bool {
        let Some(tracked) = self.tracked_links.get() else {
            return false;
        };
        let mut prefix = String::new();
        for part in alias.split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if self.link_paths.contains(&prefix) && tracked.contains(&prefix) {
                return true;
            }
        }
        false
    }
}

fn git_tracked_paths(root: &AbsoluteSystemPath) -> HashSet<String> {
    let Ok(cli) = crate::GitCli::new(root.as_std_path()) else {
        return HashSet::new();
    };
    let Ok(output) = cli.output_in(root.as_std_path(), ["ls-files", "-z"]) else {
        return HashSet::new();
    };
    output
        .split(|byte| *byte == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
        .map(str::to_owned)
        .collect()
}

const MAX_SYMLINK_HOPS: usize = 64;

/// Shares compiled globs between tasks.
///
/// Inputs resolved for different packages often produce the same
/// repo-root-relative pattern. `global.inputs` entries are prepended to every
/// task as `$TURBO_ROOT$` globs, so each package resolves them to identical
/// patterns. Compiling a glob builds a regex, which dominates affected
/// detection in large repositories when every task recompiles them.
#[derive(Default)]
pub struct GlobCache {
    globs: HashMap<String, CompiledGlob>,
}

impl GlobCache {
    fn compile(&mut self, raw: &str, resolved: &str) -> Result<CompiledGlob, InvalidTaskInputGlob> {
        if let Some(glob) = self.globs.get(resolved) {
            return Ok(glob.clone());
        }
        let glob = Arc::new(compile_glob(raw, resolved)?);
        self.globs.insert(resolved.to_string(), glob.clone());
        Ok(glob)
    }
}

/// Compiled declared inputs and the independent tracked-output selection.
pub struct CompiledEffectiveInputs {
    declared: CompiledGlobs,
    tracked_outputs: ModeGlobs,
}

impl CompiledEffectiveInputs {
    /// Compiles `inputs` for one package, reusing globs already compiled into
    /// `cache` for other tasks.
    pub fn compile(
        inputs: EffectiveTaskInputs<'_>,
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        cache: &mut GlobCache,
    ) -> Result<Self, InvalidTaskInputGlob> {
        Ok(Self {
            declared: compile_globs_with_cache(inputs.declared, turbo_root, package_path, cache)?,
            tracked_outputs: ModeGlobs::outputs(
                inputs.tracked_outputs,
                package_path.to_unix().as_str(),
                cache,
            )?,
        })
    }

    /// `tracked_change` includes tracked deletions, but not generated outputs.
    pub fn matches(
        &self,
        file: &str,
        package: &str,
        package_prefix: &str,
        tracked_change: bool,
    ) -> bool {
        self.matches_declared(file, package, package_prefix)
            || (tracked_change && self.matches_tracked_output(file))
    }

    /// Whether the task's declared inputs could match some path below `dir`.
    /// Directory symlink targets whose descendants cannot be enumerated rely
    /// on this conservative check.
    pub fn matches_descendants_of(&self, dir: &str, package: &str, package_prefix: &str) -> bool {
        self.declared
            .startup
            .may_match_descendants_of(dir, package, package_prefix)
            || self
                .declared
                .jit
                .may_match_descendants_of(dir, package, package_prefix)
            || self
                .declared
                .authored_overrides
                .as_ref()
                .is_some_and(|overrides| overrides.may_match_descendants_of(dir))
    }

    /// Remaining explicit input or tracked output suffixes below `link`, for
    /// propagating relevance through chains of ignored symlinks.
    /// Resolved explicit input patterns, used to decide whether symlink
    /// discovery must descend into ignored directories.
    pub fn explicit_probe_patterns(&self) -> Vec<&str> {
        let mut patterns = Vec::new();
        patterns.extend(
            self.declared
                .startup
                .inclusion_patterns
                .iter()
                .map(String::as_str),
        );
        patterns.extend(
            self.declared
                .jit
                .inclusion_patterns
                .iter()
                .map(String::as_str),
        );
        if let Some(overrides) = self.declared.authored_overrides.as_ref() {
            patterns.extend(overrides.inclusion_patterns.iter().map(String::as_str));
        }
        patterns
    }

    pub fn explicit_link_suffixes(&self, link: &str) -> Vec<String> {
        let mut suffixes = Vec::new();
        self.declared
            .startup
            .collect_link_suffixes(link, &mut suffixes);
        self.declared.jit.collect_link_suffixes(link, &mut suffixes);
        if let Some(overrides) = self.declared.authored_overrides.as_ref() {
            overrides.collect_link_suffixes(link, &mut suffixes);
        }
        self.tracked_outputs
            .collect_link_suffixes(link, &mut suffixes);
        suffixes.sort();
        suffixes.dedup();
        suffixes
    }

    /// Whether explicit declared input patterns could match some path below
    /// `dir`. Package-default inputs are excluded, for links under paths that
    /// default hashing ignores.
    pub fn matches_explicit_descendants_of(&self, dir: &str) -> bool {
        self.declared.startup.patterns_may_match_descendants_of(dir)
            || self.declared.jit.patterns_may_match_descendants_of(dir)
            || self
                .declared
                .authored_overrides
                .as_ref()
                .is_some_and(|overrides| overrides.may_match_descendants_of(dir))
    }

    /// Whether `file` matches the task's declared inputs.
    pub fn matches_declared(&self, file: &str, package: &str, package_prefix: &str) -> bool {
        file_matches_compiled_inputs(file, package, package_prefix, &self.declared)
    }

    /// Whether `file` matches explicit declared input patterns without the
    /// package-default fallback.
    pub fn matches_declared_explicit(
        &self,
        file: &str,
        package: &str,
        package_prefix: &str,
    ) -> bool {
        let location = if package.is_empty() || file.starts_with(package_prefix) {
            Location::InPackage
        } else {
            Location::OutsidePackage
        };
        self.declared.startup.matches_explicit(file, location)
            || self.declared.jit.matches_explicit(file, location)
            || self
                .declared
                .authored_overrides
                .as_ref()
                .is_some_and(|overrides| overrides.matches(file, location))
    }

    /// Whether `file` matches the task's independently tracked outputs.
    pub fn matches_tracked_output(&self, file: &str) -> bool {
        self.tracked_outputs.walk_matches(file)
    }

    /// Whether the task's independently tracked outputs could match some path
    /// below `dir`.
    pub fn matches_tracked_output_descendants_of(&self, dir: &str) -> bool {
        self.tracked_outputs.patterns_may_match_descendants_of(dir)
    }
}

/// Pre-compiled glob patterns for efficient matching against many files.
///
/// Created via [`compile_globs`] for a specific package. Globs are resolved
/// from the package's [`InputSpec`], so they are only valid for matching files
/// on behalf of that package. Each input mode applies exclusions the way the
/// file hasher does (see the module docs for precedence rules). When a mode's
/// default is true, all in-package files match unless excluded.
pub struct CompiledGlobs {
    startup: ModeGlobs,
    jit: ModeGlobs,
    authored_overrides: Option<ExactGlobs>,
}

#[derive(Default)]
struct ModeGlobs {
    stat_inclusions: Vec<CompiledGlob>,
    walked: Vec<CompiledGlob>,
    walk_exclusions: Vec<CompiledGlob>,
    /// Resolved inclusion patterns, kept for deciding whether a symlink
    /// directory's unknown descendants could match this mode.
    inclusion_patterns: Vec<String>,
    /// Literal inclusions matched with a single stat; walk exclusions do not
    /// remove them.
    literal_inclusions: Vec<String>,
    package_files: PackageFiles,
    /// True when any resolved inclusion can reach outside the package
    /// directory (e.g. from `$TURBO_ROOT$` expansion or `../` references).
    reaches_outside_package: bool,
}

/// Which package files a mode hashes regardless of its inclusions.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PackageFiles {
    #[default]
    Selected,
    /// Every package file, minus files matching an exclusion. Set by
    /// `$TURBO_DEFAULT$`, and by eager inputs that compile to no patterns.
    AllUnlessExcluded,
}

#[derive(Default)]
struct ExactGlobs {
    inclusions: Vec<CompiledGlob>,
    exclusions: Vec<CompiledGlob>,
    inclusion_patterns: Vec<String>,
    literal_inclusions: Vec<String>,
    reaches_outside_package: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Location {
    InPackage,
    OutsidePackage,
}

#[derive(Debug)]
pub struct InvalidTaskInputGlob {
    pub glob: String,
    pub error: Box<dyn std::error::Error + Send + Sync + 'static>,
}

impl std::fmt::Display for InvalidTaskInputGlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid glob {:?}: {}", self.glob, self.error)
    }
}

impl std::error::Error for InvalidTaskInputGlob {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

/// Pre-compiles a task's input globs for efficient matching against many files.
///
/// `package_path` is the repo-root-relative path of the task's package (empty
/// for the root package). Every input is resolved into an [`InputSpec`]
/// against `turbo_root` and `package_path`, the same specification the task
/// hashers select from. This keeps package-relative globs like `**/*.ts`
/// scoped to the package even when the task also references files outside it
/// via `$TURBO_ROOT$`.
///
/// When `inputs` has no globs and `default` is false (representing either
/// `inputs: []` or a missing `inputs` key), the compiled result matches all
/// files in the package unless the task is JIT-only.
pub fn compile_globs(
    inputs: &TaskInputs,
    turbo_root: &AbsoluteSystemPath,
    package_path: &AnchoredSystemPath,
) -> Result<CompiledGlobs, InvalidTaskInputGlob> {
    compile_globs_with_cache(inputs, turbo_root, package_path, &mut GlobCache::default())
}

fn compile_globs_with_cache(
    inputs: &TaskInputs,
    turbo_root: &AbsoluteSystemPath,
    package_path: &AnchoredSystemPath,
    cache: &mut GlobCache,
) -> Result<CompiledGlobs, InvalidTaskInputGlob> {
    let startup = if inputs.eager {
        let globs: Vec<&str> = inputs.all_globs().collect();
        let spec = InputSpec::for_package_checked(turbo_root, package_path, &globs, inputs.default)
            .map_err(invalid_task_input_glob)?;
        ModeGlobs::from_spec(&spec, cache)?
    } else {
        ModeGlobs::default()
    };
    let jit = if inputs.has_jit_inputs() {
        let spec = InputSpec::for_package_checked(
            turbo_root,
            package_path,
            &inputs.jit_globs,
            inputs.jit_default,
        )
        .map_err(invalid_task_input_glob)?;
        ModeGlobs::from_spec(&spec, cache)?
    } else {
        ModeGlobs::default()
    };
    let authored_overrides = inputs
        .explicit_override_globs()
        .map(|globs| {
            let spec = InputSpec::exact_checked(turbo_root, package_path, globs)
                .map_err(invalid_task_input_glob)?;
            ExactGlobs::from_spec(&spec, cache)
        })
        .transpose()?;

    Ok(CompiledGlobs {
        startup,
        jit,
        authored_overrides,
    })
}

fn invalid_task_input_glob(error: InputGlobError) -> InvalidTaskInputGlob {
    InvalidTaskInputGlob {
        glob: error.glob,
        error: Box::new(error.source),
    }
}

fn compile_glob(raw: &str, resolved: &str) -> Result<Matcher, InvalidTaskInputGlob> {
    PatternSet::new(&[resolved], &[] as &[&str])
        .exact_matcher()
        .map_err(|error| InvalidTaskInputGlob {
            glob: raw.to_string(),
            error: Box::new(error),
        })
}

impl ModeGlobs {
    fn from_spec(spec: &InputSpec, cache: &mut GlobCache) -> Result<Self, InvalidTaskInputGlob> {
        match spec.kind() {
            InputSpecKind::DefaultFiles => Ok(Self {
                package_files: PackageFiles::AllUnlessExcluded,
                ..Default::default()
            }),
            InputSpecKind::InputsAndDefaults {
                inclusions,
                exclusions,
            } => {
                let mut mode = Self {
                    package_files: PackageFiles::AllUnlessExcluded,
                    ..Default::default()
                };
                for exclusion in exclusions {
                    add_walk_exclusions(&mut mode, exclusion, cache)?;
                }
                for inclusion in inclusions {
                    if inclusion.escapes_repo_root() {
                        continue;
                    }
                    mode.reaches_outside_package |= inclusion.reaches_outside_package();
                    mode.inclusion_patterns.push(inclusion.as_str().to_string());
                    if let Some(directory) = globwalk::directory_inclusion_tree(inclusion.as_str())
                    {
                        mode.inclusion_patterns.push(directory.clone());
                        mode.walked
                            .push(cache.compile(inclusion.raw(), &directory)?);
                    }
                    mode.walked
                        .push(cache.compile(inclusion.raw(), inclusion.as_str())?);
                }
                Ok(mode)
            }
            InputSpecKind::Listed {
                inclusions,
                exclusions,
            } => {
                let mut mode = Self::default();
                for exclusion in exclusions {
                    add_walk_exclusions(&mut mode, exclusion, cache)?;
                }
                for inclusion in inclusions {
                    if inclusion.escapes_repo_root() {
                        continue;
                    }
                    mode.reaches_outside_package |= inclusion.reaches_outside_package();
                    mode.inclusion_patterns.push(inclusion.as_str().to_string());
                    // The walker expands a literal inclusion that names a
                    // directory to everything inside it. Match both forms,
                    // since the path may be a directory in only one of the
                    // compared revisions.
                    if let Some(directory) = globwalk::directory_inclusion_tree(inclusion.as_str())
                    {
                        mode.inclusion_patterns.push(directory.clone());
                        mode.walked
                            .push(cache.compile(inclusion.raw(), &directory)?);
                    }
                    let glob = cache.compile(inclusion.raw(), inclusion.as_str())?;
                    if glob.is_invariant() {
                        mode.literal_inclusions
                            .push(unescape_literal(inclusion.as_str()));
                        mode.stat_inclusions.push(glob);
                    } else {
                        mode.walked.push(glob);
                    }
                }
                Ok(mode)
            }
            InputSpecKind::Exact { .. } => Ok(Self::default()),
        }
    }

    fn outputs(
        outputs: &TaskOutputs,
        package_unix_path: &str,
        cache: &mut GlobCache,
    ) -> Result<Self, InvalidTaskInputGlob> {
        let mut mode = Self::default();
        if outputs.inclusions.is_empty() {
            return Ok(mode);
        }
        for (patterns, exclusion) in [(&outputs.inclusions, false), (&outputs.exclusions, true)] {
            for raw in patterns {
                let resolved = if package_unix_path.is_empty() {
                    raw.clone()
                } else {
                    format!("{package_unix_path}/{raw}")
                };
                let resolved = resolved
                    .parse::<globwalk::ValidatedGlob>()
                    .map_err(|error| InvalidTaskInputGlob {
                        glob: raw.clone(),
                        error: Box::new(error),
                    })?;
                let resolved = globwalk::fix_glob_pattern(resolved.as_str());
                let glob = cache.compile(raw, &resolved)?;
                if exclusion {
                    for pattern in globwalk::walk_exclusion_patterns(&resolved) {
                        mode.walk_exclusions.push(cache.compile(raw, &pattern)?);
                    }
                } else {
                    mode.inclusion_patterns.push(resolved.to_string());
                    if let Some(tree) = globwalk::directory_inclusion_tree(&resolved) {
                        mode.walked.push(cache.compile(raw, &tree)?);
                    }
                    if glob.is_invariant() {
                        mode.literal_inclusions.push(unescape_literal(&resolved));
                        mode.stat_inclusions.push(glob);
                    } else {
                        mode.walked.push(glob);
                    }
                }
            }
        }
        Ok(mode)
    }

    fn matches(&self, file_path: &str, location: Location) -> bool {
        if location == Location::OutsidePackage && !self.reaches_outside_package {
            return false;
        }
        match self.package_files {
            PackageFiles::AllUnlessExcluded => {
                !any_match(&self.walk_exclusions, file_path)
                    && (location == Location::InPackage || any_match(&self.walked, file_path))
            }
            PackageFiles::Selected => self.walk_matches(file_path),
        }
    }

    fn walk_matches(&self, file_path: &str) -> bool {
        any_match(&self.stat_inclusions, file_path)
            || (any_match(&self.walked, file_path) && !any_match(&self.walk_exclusions, file_path))
    }

    fn matches_explicit(&self, file_path: &str, location: Location) -> bool {
        if location == Location::OutsidePackage && !self.reaches_outside_package {
            return false;
        }
        self.walk_matches(file_path)
    }

    fn excluded_at(&self, dir: &str) -> bool {
        any_match(&self.walk_exclusions, dir)
            || any_match(&self.walk_exclusions, &format!("{dir}/"))
    }

    fn literal_matches_under(&self, dir: &str) -> bool {
        let dir_prefix = format!("{dir}/");
        self.literal_inclusions
            .iter()
            .any(|pattern| pattern == dir || pattern.starts_with(&dir_prefix))
    }

    fn may_match_descendants_of(&self, dir: &str, package: &str, package_prefix: &str) -> bool {
        if self.literal_matches_under(dir) {
            return true;
        }
        if self.excluded_at(dir) {
            return false;
        }
        let dir_covers_package = package.is_empty()
            || dir == package
            || dir.starts_with(package_prefix)
            || package.starts_with(&format!("{dir}/"));
        if self.package_files == PackageFiles::AllUnlessExcluded && dir_covers_package {
            return true;
        }
        self.patterns_may_match_descendants_of(dir)
    }

    fn patterns_may_match_descendants_of(&self, dir: &str) -> bool {
        if self.literal_matches_under(dir) {
            return true;
        }
        if self.excluded_at(dir) {
            return false;
        }
        self.inclusion_patterns
            .iter()
            .any(|pattern| pattern_may_match_under(pattern, dir))
    }

    fn collect_link_suffixes(&self, link: &str, out: &mut Vec<String>) {
        for literal in &self.literal_inclusions {
            out.extend(pattern_suffixes_after_prefix(literal, link));
        }
        if self.excluded_at(link) {
            return;
        }
        for pattern in &self.inclusion_patterns {
            out.extend(pattern_suffixes_after_prefix(pattern, link));
        }
    }
}

fn component_matches(pattern: &str, text: &str) -> bool {
    if pattern.contains('[') || pattern.contains('{') {
        return true;
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pattern_idx, mut text_idx) = (0, 0);
    let mut star = None;
    let mut star_text = 0;
    while text_idx < text.len() {
        if pattern_idx < pattern.len()
            && (pattern[pattern_idx] == '?' || pattern[pattern_idx] == text[text_idx])
        {
            pattern_idx += 1;
            text_idx += 1;
        } else if pattern_idx < pattern.len() && pattern[pattern_idx] == '*' {
            star = Some(pattern_idx);
            star_text = text_idx;
            pattern_idx += 1;
        } else if let Some(star_idx) = star {
            pattern_idx = star_idx + 1;
            star_text += 1;
            text_idx = star_text;
        } else {
            return false;
        }
    }
    while pattern_idx < pattern.len() && pattern[pattern_idx] == '*' {
        pattern_idx += 1;
    }
    pattern_idx == pattern.len()
}

fn has_any_prefix(prefixes: &HashSet<String>, path: &str) -> bool {
    if prefixes.contains("") {
        return true;
    }
    let mut end = path.len();
    loop {
        if prefixes.contains(&path[..end]) {
            return true;
        }
        match path[..end].rfind('/') {
            Some(index) => end = index,
            None => return false,
        }
    }
}

pub fn unescape_literal_path(pattern: &str) -> String {
    unescape_literal(pattern)
}

fn unescape_literal(pattern: &str) -> String {
    let mut unescaped = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                unescaped.push(next);
            }
        } else {
            unescaped.push(ch);
        }
    }
    unescaped
}

/// The remaining pattern suffix after matching `prefix` against `pattern`.
/// Returns an empty list when `pattern` cannot match any path starting with
/// `prefix`; `"**"` means every descendant of the matched path is relevant.
fn pattern_suffixes_after_prefix(pattern: &str, prefix: &str) -> Vec<String> {
    let normalized = globwalk::fix_glob_pattern(pattern);
    let pattern = normalized.as_ref();
    if pattern.is_empty() {
        return Vec::new();
    }
    if pattern == prefix {
        return vec!["**".to_owned()];
    }
    if let Some(rest) = pattern
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('/'))
        && !pattern.contains('{')
        && !pattern.contains('[')
        && !pattern.contains('\\')
    {
        return vec![rest.to_owned()];
    }
    if pattern.contains('{') || pattern.contains('[') || pattern.contains('\\') {
        return if pattern_may_match_under(pattern, prefix) {
            vec!["**".to_owned()]
        } else {
            Vec::new()
        };
    }
    let pattern_parts: Vec<&str> = pattern.split('/').filter(|part| !part.is_empty()).collect();
    let prefix_parts: Vec<&str> = prefix.split('/').filter(|part| !part.is_empty()).collect();
    let add_globstar_closure = |states: &mut HashSet<usize>| {
        loop {
            let before = states.len();
            for index in states.clone() {
                if index < pattern_parts.len() && pattern_parts[index] == "**" {
                    states.insert(index + 1);
                }
            }
            if states.len() == before {
                break;
            }
        }
    };
    let mut states = HashSet::from([0]);
    add_globstar_closure(&mut states);
    for prefix_part in &prefix_parts {
        let mut next = HashSet::new();
        for &index in &states {
            if index == pattern_parts.len() {
                continue;
            }
            let part = pattern_parts[index];
            if part == "**" {
                next.insert(index);
            } else if component_matches(part, prefix_part) {
                next.insert(index + 1);
            }
        }
        add_globstar_closure(&mut next);
        if next.is_empty() {
            return Vec::new();
        }
        states = next;
    }
    let mut suffixes = Vec::new();
    for &index in &states {
        if index == pattern_parts.len() {
            suffixes.push("**".to_owned());
        } else {
            suffixes.push(pattern_parts[index..].join("/"));
        }
    }
    suffixes.sort();
    suffixes.dedup();
    suffixes
}

/// Whether a resolved inclusion glob could match some path below `dir`.
fn pattern_may_match_under(pattern: &str, dir: &str) -> bool {
    if pattern.contains('[') || pattern.contains(']') || pattern.contains('\\') {
        return true;
    }
    let normalized = globwalk::fix_glob_pattern(pattern);
    if normalized.contains('[') || normalized.contains(']') || normalized.contains('\\') {
        return true;
    }
    let mut budget = 256usize;
    brace_may_match_under(&normalized, dir, &mut budget).unwrap_or(true)
}

fn brace_may_match_under(pattern: &str, dir: &str, budget: &mut usize) -> Option<bool> {
    if *budget == 0 {
        return None;
    }
    *budget -= 1;
    match split_brace_group(pattern) {
        Err(()) => None,
        Ok(None) => Some(pattern_components_may_match_under(pattern, dir)),
        Ok(Some((prefix, alternatives, suffix))) => {
            for alternative in alternatives {
                let combined = format!("{prefix}{alternative}{suffix}");
                match brace_may_match_under(&combined, dir, budget) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => return None,
                }
            }
            Some(false)
        }
    }
}

fn split_brace_group(pattern: &str) -> Result<Option<(String, Vec<String>, String)>, ()> {
    let mut open = None;
    let mut depth = 0usize;
    let mut alternatives = Vec::new();
    let mut start = 0usize;
    for (index, ch) in pattern.char_indices() {
        match ch {
            '{' => {
                if open.is_none() {
                    open = Some(index);
                    depth = 0;
                    start = index + 1;
                    alternatives.clear();
                } else {
                    depth += 1;
                }
            }
            ',' if open.is_some() && depth == 0 => {
                alternatives.push(pattern[start..index].to_owned());
                start = index + 1;
            }
            '}' if open.is_some() => {
                if depth == 0 {
                    if alternatives.is_empty() {
                        return Err(());
                    }
                    alternatives.push(pattern[start..index].to_owned());
                    let open = open.ok_or(())?;
                    return Ok(Some((
                        pattern[..open].to_owned(),
                        alternatives,
                        pattern[index + 1..].to_owned(),
                    )));
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    if open.is_some() {
        return Err(());
    }
    Ok(None)
}

fn pattern_components_may_match_under(pattern: &str, dir: &str) -> bool {
    let pattern_parts: Vec<&str> = pattern.split('/').filter(|part| !part.is_empty()).collect();
    let dir_parts: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
    let add_globstar_closure = |states: &mut HashSet<usize>| {
        loop {
            let before = states.len();
            for index in states.clone() {
                if index < pattern_parts.len() && pattern_parts[index] == "**" {
                    states.insert(index + 1);
                }
            }
            if states.len() == before {
                break;
            }
        }
    };
    let mut states = HashSet::from([0]);
    add_globstar_closure(&mut states);
    for dir_part in &dir_parts {
        let mut next = HashSet::new();
        for &index in &states {
            if index == pattern_parts.len() {
                continue;
            }
            let part = pattern_parts[index];
            if part == "**" {
                next.insert(index);
            } else if component_matches(part, dir_part) {
                next.insert(index + 1);
            }
        }
        add_globstar_closure(&mut next);
        if next.is_empty() {
            return false;
        }
        states = next;
    }
    states.iter().any(|&index| index < pattern_parts.len())
}

fn add_walk_exclusions(
    mode: &mut ModeGlobs,
    exclusion: &ResolvedInput,
    cache: &mut GlobCache,
) -> Result<(), InvalidTaskInputGlob> {
    if exclusion.escapes_repo_root() {
        return Ok(());
    }
    for pattern in globwalk::walk_exclusion_patterns(exclusion.as_str()) {
        mode.walk_exclusions
            .push(cache.compile(exclusion.raw(), &pattern)?);
    }
    Ok(())
}

impl ExactGlobs {
    fn collect_link_suffixes(&self, link: &str, out: &mut Vec<String>) {
        for literal in &self.literal_inclusions {
            out.extend(pattern_suffixes_after_prefix(literal, link));
        }
        for pattern in &self.inclusion_patterns {
            out.extend(pattern_suffixes_after_prefix(pattern, link));
        }
    }

    fn from_spec(spec: &InputSpec, cache: &mut GlobCache) -> Result<Self, InvalidTaskInputGlob> {
        let InputSpecKind::Exact {
            inclusions,
            exclusions,
        } = spec.kind()
        else {
            return Ok(Self::default());
        };
        let mut exact = Self::default();
        for inclusion in inclusions {
            if inclusion.escapes_repo_root() {
                continue;
            }
            let glob = cache.compile(inclusion.raw(), inclusion.as_str())?;
            exact.reaches_outside_package |= inclusion.reaches_outside_package();
            exact
                .inclusion_patterns
                .push(inclusion.as_str().to_string());
            if inclusion.is_literal() {
                exact
                    .literal_inclusions
                    .push(unescape_literal(inclusion.as_str()));
            }
            exact.inclusions.push(glob);
            if inclusion.is_literal()
                && let Some(tree) = globwalk::exact_input_tree(inclusion.as_str())
            {
                exact.inclusion_patterns.push(tree.clone());
                exact
                    .inclusions
                    .push(cache.compile(inclusion.raw(), &tree)?);
            }
        }
        for exclusion in exclusions {
            if exclusion.escapes_repo_root() {
                continue;
            }
            let glob = cache.compile(exclusion.raw(), exclusion.as_str())?;
            exact.exclusions.push(glob);
            if let Some(tree) = globwalk::exact_input_tree(exclusion.as_str()) {
                exact
                    .exclusions
                    .push(cache.compile(exclusion.raw(), &tree)?);
            }
        }
        Ok(exact)
    }

    fn matches(&self, file_path: &str, location: Location) -> bool {
        (location == Location::InPackage || self.reaches_outside_package)
            && !any_match(&self.exclusions, file_path)
            && any_match(&self.inclusions, file_path)
    }

    fn may_match_descendants_of(&self, dir: &str) -> bool {
        if any_match(&self.exclusions, dir) || any_match(&self.exclusions, &format!("{dir}/")) {
            return false;
        }
        self.inclusion_patterns
            .iter()
            .any(|pattern| pattern_may_match_under(pattern, dir))
    }
}

/// Checks whether a changed file matches pre-compiled task input globs.
///
/// Convenience wrapper over [`file_matches_compiled_inputs`] that converts
/// path types to strings. Prefer the `&str` overload in hot loops to avoid
/// repeated allocation.
pub fn file_matches_compiled_inputs_path(
    file: &AnchoredSystemPathBuf,
    package_unix_path: &RelativeUnixPathBuf,
    compiled: &CompiledGlobs,
) -> bool {
    let file_unix = file.to_unix().to_string();
    let pkg_str = package_unix_path.to_string();
    let pkg_prefix_slash = if pkg_str.is_empty() {
        String::new()
    } else {
        format!("{pkg_str}/")
    };
    file_matches_compiled_inputs(&file_unix, &pkg_str, &pkg_prefix_slash, compiled)
}

/// Checks whether a changed file matches pre-compiled task input globs.
///
/// The file path must be repo-root-relative and Unix-style; `compiled` must
/// have been created for the same package. Files outside the package match
/// only through globs that reach outside the package directory (e.g. from
/// `$TURBO_ROOT$` expansion), and never through `$TURBO_DEFAULT$` or the
/// empty-inputs fallback. For the root package (empty prefix), all files are
/// considered in-package.
///
/// `pkg_prefix_slash` should be `"{pkg_str}/"` (or empty for the root
/// package) — pre-computed by the caller to avoid per-file allocation.
pub fn file_matches_compiled_inputs(
    file_unix: &str,
    pkg_str: &str,
    pkg_prefix_slash: &str,
    compiled: &CompiledGlobs,
) -> bool {
    let location = if pkg_str.is_empty() || file_unix.starts_with(pkg_prefix_slash) {
        Location::InPackage
    } else {
        Location::OutsidePackage
    };

    // Keep each mode separate so exclusions in one do not affect the others.
    compiled.startup.matches(file_unix, location)
        || compiled.jit.matches(file_unix, location)
        || compiled
            .authored_overrides
            .as_ref()
            .is_some_and(|overrides| overrides.matches(file_unix, location))
}

fn any_match(globs: &[CompiledGlob], file_path: &str) -> bool {
    globs.iter().any(|glob| glob.is_match(file_path))
}

fn unix_relative(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?.to_owned()),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn prepend_components(pending: &mut VecDeque<String>, path: &Path) -> Result<(), ()> {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => components.push("..".to_owned()),
            Component::Normal(part) => components.push(part.to_str().ok_or(())?.to_owned()),
            Component::RootDir | Component::Prefix(_) => return Err(()),
        }
    }
    for component in components.into_iter().rev() {
        pending.push_front(component);
    }
    Ok(())
}

fn resolve_symlink_target(
    root: &Path,
    canonical_root: &Path,
    link_rel: &str,
    max_hops: usize,
    intermediates: &mut Vec<String>,
) -> Result<Option<(String, bool)>, ()> {
    let link = root.join(link_rel);
    let target = std::fs::read_link(&link).map_err(|_| ())?;
    let mut lexical = false;
    let mut resolved: Vec<String> = Vec::new();
    let mut pending: VecDeque<String> = VecDeque::with_capacity(8);
    if target.is_absolute() {
        let Some(relative) = target
            .strip_prefix(canonical_root)
            .ok()
            .or_else(|| target.strip_prefix(root).ok())
        else {
            return Ok(None);
        };
        prepend_components(&mut pending, relative)?;
    } else {
        let parent = link_rel.rsplit_once('/').map_or("", |(parent, _)| parent);
        for part in parent.split('/').filter(|part| !part.is_empty()) {
            resolved.push(part.to_owned());
        }
        prepend_components(&mut pending, &target)?;
    }

    let mut hops = 0;
    while let Some(part) = pending.pop_front() {
        match part.as_str() {
            "" | "." => continue,
            ".." => {
                if resolved.pop().is_none() {
                    return Ok(None);
                }
            }
            _ => {
                let candidate = resolved
                    .iter()
                    .fold(canonical_root.to_path_buf(), |path, segment| {
                        path.join(segment)
                    })
                    .join(&part);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        hops += 1;
                        if hops > max_hops {
                            return Ok(None);
                        }
                        let mut intermediate = resolved.clone();
                        intermediate.push(part.clone());
                        intermediates.push(intermediate.join("/"));
                        let next = std::fs::read_link(&candidate).map_err(|_| ())?;
                        if next.is_absolute() {
                            let Some(relative) = next
                                .strip_prefix(canonical_root)
                                .ok()
                                .or_else(|| next.strip_prefix(root).ok())
                            else {
                                return Ok(None);
                            };
                            resolved.clear();
                            prepend_components(&mut pending, relative)?;
                        } else {
                            prepend_components(&mut pending, &next)?;
                        }
                    }
                    Ok(_) => resolved.push(part),
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        // Missing components and components below a regular
                        // file cannot be symlinks; keep resolving lexically so
                        // deleted target paths still map back to the link.
                        lexical = true;
                        resolved.push(part);
                    }
                    Err(_) => return Err(()),
                }
            }
        }
    }
    if resolved
        .iter()
        .any(|part| turbopath::is_git_metadata_component(part))
    {
        return Ok(None);
    }
    Ok(Some((resolved.join("/"), lexical)))
}

#[cfg(test)]
mod tests {
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf};
    use turborepo_types::{DependencyOutputsInput, TaskInputs};

    use super::*;
    use crate::{
        input_selection::{InputSpec, select},
        source_view::DirectoryWalkView,
        test_utils,
    };

    fn test_root() -> AbsoluteSystemPathBuf {
        AbsoluteSystemPathBuf::try_from(std::env::temp_dir().as_path()).unwrap()
    }

    fn compile_for_package(
        inputs: &TaskInputs,
        pkg: &str,
    ) -> Result<CompiledGlobs, InvalidTaskInputGlob> {
        let package = AnchoredSystemPathBuf::try_from(pkg).unwrap();
        compile_globs(inputs, &test_root(), &package)
    }

    fn assert_match(file: &str, pkg: &str, inputs: &TaskInputs, expected: bool) {
        let compiled = compile_for_package(inputs, pkg).unwrap();
        let f = AnchoredSystemPathBuf::try_from(file).unwrap();
        let p = RelativeUnixPathBuf::new(pkg.to_string()).unwrap();
        assert_eq!(
            file_matches_compiled_inputs_path(&f, &p, &compiled),
            expected,
            "file={file}, pkg={pkg}, expected={expected}, inputs={inputs:?}"
        );
    }

    #[test]
    fn effective_inputs_preserve_selection_provenance() {
        let inputs = TaskInputs {
            globs: vec!["src/**".into(), "node_modules/data/schema.json".into()],
            derived_globs: vec!["!node_modules/**".into(), "!dist/**".into()],
            ..Default::default()
        };
        for output in ["dist/**", "dist", "dist/**/**"] {
            let outputs = TaskOutputs {
                inclusions: vec![output.into()],
                exclusions: vec!["dist/excluded".into()],
            };
            let package = AnchoredSystemPathBuf::try_from("packages/app").unwrap();
            let compiled = CompiledEffectiveInputs::compile(
                EffectiveTaskInputs {
                    declared: &inputs,
                    tracked_outputs: &outputs,
                },
                &test_root(),
                &package,
                &mut GlobCache::default(),
            )
            .unwrap();
            for (file, tracked, expected) in [
                ("src/index.ts", false, true),
                ("node_modules/data/schema.json", true, true),
                ("node_modules/data/unrelated.json", true, false),
                ("dist/LICENSE", true, true),
                ("dist/generated.js", false, false),
                ("dist/excluded/nested.txt", true, false),
                ("dist/excluded", true, false),
            ] {
                assert_eq!(
                    compiled.matches(
                        &format!("packages/app/{file}"),
                        "packages/app",
                        "packages/app/",
                        tracked
                    ),
                    expected,
                    "{file}, outputs={output}"
                );
            }
        }
    }

    #[test]
    fn authored_overrides_derived_exclusions_without_admitting_siblings() {
        for (pattern, matching_file) in [
            (
                "../lib/node_modules/data/schema.json",
                "packages/lib/node_modules/data/schema.json",
            ),
            (
                "../../packages/lib/node_modules/data/*.json",
                "packages/lib/node_modules/data/schema.json",
            ),
            (
                "../lib/node_modules/data",
                "packages/lib/node_modules/data/nested/schema.json",
            ),
            (
                "./node_modules/data",
                "packages/app/node_modules/data/nested/schema.json",
            ),
        ] {
            let mut inputs = TaskInputs {
                globs: vec![pattern.to_owned()],
                derived_globs: vec![
                    "../lib/**".into(),
                    "!../lib/**/node_modules/**".into(),
                    "!**/node_modules/**".into(),
                ],
                default: true,
                ..TaskInputs::default()
            };
            assert_match(matching_file, "packages/app", &inputs, true);
            assert_match(
                "packages/lib/node_modules/database/junk.json",
                "packages/app",
                &inputs,
                false,
            );
            assert_match(
                "packages/app/node_modules/database/junk.json",
                "packages/app",
                &inputs,
                false,
            );
            assert_match("packages/lib/src/lib.rs", "packages/app", &inputs, true);
            assert_match("packages/app/src/main.rs", "packages/app", &inputs, true);
            for exclusion in [format!("!{pattern}"), "!../../**/schema.json".into()] {
                inputs.globs.insert(0, exclusion);
                assert_match(matching_file, "packages/app", &inputs, false);
                inputs.globs.remove(0);
            }
        }
    }

    #[test]
    fn derived_inclusions_do_not_override_authored_exclusions() {
        let inputs = TaskInputs {
            globs: vec!["!../lib/private/**".into()],
            derived_globs: vec!["../lib/**".into(), "!../lib/node_modules/**".into()],
            ..TaskInputs::default()
        };
        assert_match(
            "packages/lib/private/data.json",
            "packages/app",
            &inputs,
            false,
        );
        assert_match("packages/lib/src/lib.rs", "packages/app", &inputs, true);
    }

    #[test]
    fn glob_cache_shares_identical_patterns_across_packages() {
        let inputs = TaskInputs {
            globs: vec!["!../../**/dist/**".into(), "src/**".into()],
            ..Default::default()
        };
        let mut cache = GlobCache::default();
        let root = test_root();
        let a_package = AnchoredSystemPathBuf::try_from("packages/a").unwrap();
        let b_package = AnchoredSystemPathBuf::try_from("packages/b").unwrap();
        let a = compile_globs_with_cache(&inputs, &root, &a_package, &mut cache).unwrap();
        let b = compile_globs_with_cache(&inputs, &root, &b_package, &mut cache).unwrap();

        assert!(Arc::ptr_eq(
            &a.startup.walk_exclusions[0],
            &b.startup.walk_exclusions[0]
        ));
        for (compiled, own, other) in [
            (&a, "packages/a", "packages/b"),
            (&b, "packages/b", "packages/a"),
        ] {
            let prefix = format!("{own}/");
            assert!(file_matches_compiled_inputs(
                &format!("{own}/src/index.ts"),
                own,
                &prefix,
                compiled
            ));
            assert!(!file_matches_compiled_inputs(
                &format!("{other}/src/index.ts"),
                own,
                &prefix,
                compiled
            ));
            assert!(!file_matches_compiled_inputs(
                &format!("{own}/src/dist/index.js"),
                own,
                &prefix,
                compiled
            ));
        }
    }

    #[test]
    fn default_inputs_match_file_in_package() {
        assert_match(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            &TaskInputs {
                globs: vec![],
                default: true,
                ..Default::default()
            },
            true,
        );
    }

    #[test]
    fn default_inputs_do_not_match_file_outside_package() {
        assert_match(
            "packages/lib-b/src/index.ts",
            "packages/lib-a",
            &TaskInputs {
                globs: vec![],
                default: true,
                ..Default::default()
            },
            false,
        );
    }

    #[test]
    fn explicit_glob_matches() {
        assert_match(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["src/**/*.ts".to_string()],
                default: false,
                ..Default::default()
            },
            true,
        );
    }

    #[test]
    fn explicit_glob_does_not_match_other_files() {
        assert_match(
            "packages/lib-a/README.md",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["src/**/*.ts".to_string()],
                default: false,
                ..Default::default()
            },
            false,
        );
    }

    #[test]
    fn dot_slash_glob_matches_package_file() {
        assert_match(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["./src/**/*.ts".to_string()],
                default: false,
                ..Default::default()
            },
            true,
        );
    }

    #[test]
    fn dot_slash_glob_matches_root_package_file() {
        assert_match(
            "infra/config.txt",
            "",
            &TaskInputs {
                globs: vec!["./infra/**".to_string()],
                default: false,
                ..Default::default()
            },
            true,
        );
    }

    #[test]
    fn dot_slash_exclusion_glob_is_respected() {
        assert_match(
            "packages/lib-a/src/generated.ts",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["src/**/*.ts".to_string(), "!./src/generated.ts".to_string()],
                default: false,
                ..Default::default()
            },
            false,
        );
    }

    #[test]
    fn exclusion_glob_overrides_default() {
        assert_match(
            "packages/lib-a/README.md",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["!**/*.md".to_string()],
                default: true,
                ..Default::default()
            },
            false,
        );
    }

    #[test]
    fn exclusion_overrides_explicit_inclusion() {
        assert_match(
            "packages/lib-a/src/generated.ts",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["**/*.ts".to_string(), "!src/generated.ts".to_string()],
                default: false,
                ..Default::default()
            },
            false,
        );
    }

    #[test]
    fn exclusion_ordering_is_irrelevant() {
        // Same as exclusion_overrides_explicit_inclusion but with reversed
        // glob ordering. Result should be identical: exclusions always win.
        assert_match(
            "packages/lib-a/src/generated.ts",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["!src/generated.ts".to_string(), "**/*.ts".to_string()],
                default: false,
                ..Default::default()
            },
            false,
        );
    }

    #[test]
    fn multiple_exclusions_all_respected() {
        let inputs = TaskInputs {
            globs: vec!["!**/*.md".to_string(), "!**/*.test.ts".to_string()],
            default: true,
            ..Default::default()
        };
        assert_match("packages/lib-a/README.md", "packages/lib-a", &inputs, false);
        assert_match(
            "packages/lib-a/foo.test.ts",
            "packages/lib-a",
            &inputs,
            false,
        );
        assert_match(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            &inputs,
            true,
        );
    }

    #[test]
    fn turbo_root_glob_matches_root_file() {
        assert_match(
            "jest.config.js",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["../../jest.config.js".to_string()],
                default: true,
                ..Default::default()
            },
            true,
        );
    }

    #[test]
    fn traversal_with_exclusion() {
        // Traversal globs with an exclusion: ../../* matches all root files,
        // but ../../jest.setup.js is excluded.
        let inputs = TaskInputs {
            globs: vec!["../../*".to_string(), "!../../jest.setup.js".to_string()],
            default: true,
            ..Default::default()
        };
        assert_match("jest.config.js", "packages/lib-a", &inputs, true);
        assert_match("jest.setup.js", "packages/lib-a", &inputs, false);
    }

    #[test]
    fn no_inputs_config_matches_file_in_package() {
        assert_match(
            "packages/lib-a/anything.txt",
            "packages/lib-a",
            &TaskInputs::default(),
            true,
        );
    }

    #[test]
    fn explicit_empty_inputs_matches_all_in_package() {
        // inputs: [] → { globs: [], default: false }. Intentionally matches
        // all files to align with turbo's hashing behavior.
        let inputs = TaskInputs {
            globs: vec![],
            default: false,
            ..Default::default()
        };
        assert_match(
            "packages/lib-a/anything.txt",
            "packages/lib-a",
            &inputs,
            true,
        );
        // But not files outside the package.
        assert_match(
            "packages/lib-b/anything.txt",
            "packages/lib-a",
            &inputs,
            false,
        );
    }

    #[test]
    fn root_package_matches() {
        assert_match(
            "scripts/check.sh",
            "",
            &TaskInputs {
                globs: vec![],
                default: true,
                ..Default::default()
            },
            true,
        );
    }

    #[test]
    fn deeply_nested_traversal_glob() {
        assert_match(
            "jest.config.js",
            "apps/nested/deep/pkg",
            &TaskInputs {
                globs: vec!["../../../../jest.config.js".to_string()],
                default: true,
                ..Default::default()
            },
            true,
        );
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/12338
    ///
    /// When two tasks both use $TURBO_DEFAULT$ but have different $TURBO_ROOT$
    /// inputs, changing a root file that only one task references should NOT
    /// mark the other task as affected. The `default` flag from $TURBO_DEFAULT$
    /// must not apply to files outside the package directory.
    #[test]
    fn turbo_root_default_does_not_match_unrelated_root_file() {
        // Task "test" declares $TURBO_DEFAULT$ + $TURBO_ROOT$/test-config.txt
        // (resolved to ../../test-config.txt for packages/lib-a).
        // Changing build-config.txt at the root should NOT match this task.
        assert_match(
            "build-config.txt",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["../../test-config.txt".to_string()],
                default: true,
                ..Default::default()
            },
            false,
        );
    }

    #[test]
    fn turbo_root_default_matches_declared_root_file() {
        // Same task shape, but this time the changed file IS the declared input.
        assert_match(
            "test-config.txt",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["../../test-config.txt".to_string()],
                default: true,
                ..Default::default()
            },
            true,
        );
    }

    /// Task matching compiles input globs through the same shared policy as
    /// the walker, so a repeated globstar is normalized instead of failing.
    #[test]
    fn repeated_globstars_follow_the_shared_pattern_policy() {
        let inputs = explicit(&["src/**/**"]);
        assert_match(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            &inputs,
            true,
        );
        assert_match(
            "packages/lib-b/src/index.ts",
            "packages/lib-a",
            &inputs,
            false,
        );
        assert!(
            compile_for_package(
                &TaskInputs {
                    globs: vec!["**/**".to_string()],
                    ..Default::default()
                },
                "packages/lib-a"
            )
            .is_ok()
        );
    }

    #[test]
    fn literal_inputs_follow_the_platform_case_rules() {
        let inputs = explicit(&["src/Index.ts"]);
        let compiled = compile_for_package(&inputs, "packages/lib-a").unwrap();
        let lowercase_matches = file_matches_compiled_inputs(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            "packages/lib-a/",
            &compiled,
        );
        assert_eq!(
            lowercase_matches,
            cfg!(windows),
            "literal paths match case-insensitively through the platform rule"
        );
    }

    #[test]
    fn invalid_glob_returns_error() {
        let inputs = TaskInputs {
            globs: vec!["[invalid".to_string(), "src/**/*.ts".to_string()],
            default: false,
            ..Default::default()
        };
        let error = match compile_for_package(&inputs, "packages/lib-a") {
            Ok(_) => panic!("invalid glob compiled successfully"),
            Err(error) => error,
        };
        assert_eq!(error.glob, "[invalid");
    }

    #[test]
    fn jit_inputs_can_match_files_excluded_from_startup_inputs() {
        let inputs = TaskInputs {
            globs: vec!["!src/generated/**".to_string()],
            jit_globs: vec!["src/generated/**".to_string()],
            ..Default::default()
        };

        assert_match(
            "packages/lib-a/src/generated/client.ts",
            "packages/lib-a",
            &inputs,
            true,
        );
    }

    #[test]
    fn dot_slash_jit_glob_matches_package_file() {
        assert_match(
            "packages/lib-a/src/generated/client.ts",
            "packages/lib-a",
            &TaskInputs {
                jit_globs: vec!["./src/generated/**".to_string()],
                ..Default::default()
            },
            true,
        );
    }

    #[test]
    fn jit_inputs_respect_startup_exclusions_and_package_boundaries() {
        let inputs = TaskInputs {
            globs: vec!["!**/*.md".to_string()],
            default: true,
            jit_globs: vec!["src/gen/**".to_string()],
            ..Default::default()
        };

        assert_match("packages/lib-a/README.md", "packages/lib-a", &inputs, false);
        assert_match(
            "packages/lib-b/src/index.ts",
            "packages/lib-a",
            &inputs,
            false,
        );
    }

    #[test]
    fn jit_traversal_only_matches_declared_files() {
        let inputs = TaskInputs {
            jit_globs: vec!["../../schema.json".to_string()],
            eager: false,
            ..Default::default()
        };

        assert_match("other.json", "packages/lib-a", &inputs, false);
        assert_match("schema.json", "packages/lib-a", &inputs, true);
    }

    #[test]
    fn dependency_outputs_do_not_match_unrelated_files_like_jit() {
        let inputs = TaskInputs {
            globs: vec!["src/**/*.ts".to_string()],
            dependency_outputs: Some(DependencyOutputsInput {
                from: None,
                globs: vec![],
            }),
            ..Default::default()
        };

        assert_match("packages/lib-a/README.md", "packages/lib-a", &inputs, false);
        assert_match(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            &inputs,
            true,
        );
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/14340
    ///
    /// A package-relative `**/` glob must stay scoped to its package even
    /// when a `$TURBO_ROOT$` input makes the task consider files outside it.
    #[test]
    fn doublestar_glob_with_turbo_root_does_not_match_other_packages() {
        let inputs = TaskInputs {
            globs: vec!["**/*.ts".to_string(), "../../tsconfig.json".to_string()],
            default: false,
            ..Default::default()
        };
        assert_match("packages/b/src/index.ts", "packages/a", &inputs, false);
        assert_match("packages/a/src/index.ts", "packages/a", &inputs, true);
        assert_match("tsconfig.json", "packages/a", &inputs, true);
        assert_match("other.json", "packages/a", &inputs, false);
    }

    #[test]
    fn doublestar_jit_glob_with_turbo_root_does_not_match_other_packages() {
        let inputs = TaskInputs {
            jit_globs: vec!["**/*.ts".to_string(), "../../tsconfig.json".to_string()],
            ..Default::default()
        };
        assert_match("packages/b/src/index.ts", "packages/a", &inputs, false);
        assert_match("tsconfig.json", "packages/a", &inputs, true);
    }

    #[test]
    fn sibling_package_traversal_glob_is_normalized() {
        let inputs = TaskInputs {
            globs: vec![
                "../lib-b/src/**".to_string(),
                "!../../packages/lib-b/src/generated/**".to_string(),
            ],
            default: true,
            ..Default::default()
        };
        assert_match(
            "packages/lib-b/src/index.ts",
            "packages/lib-a",
            &inputs,
            true,
        );
        assert_match(
            "packages/lib-b/src/generated/client.ts",
            "packages/lib-a",
            &inputs,
            false,
        );
        assert_match(
            "packages/lib-c/src/index.ts",
            "packages/lib-a",
            &inputs,
            false,
        );
    }

    #[test]
    fn traversal_into_own_package_is_normalized() {
        assert_match(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["../lib-a/./src/*.ts".to_string()],
                default: false,
                ..Default::default()
            },
            true,
        );
    }

    #[test]
    fn prefix_sharing_sibling_package_is_outside_package() {
        // `packages/lib-ab` shares a string prefix with `packages/lib-a` but
        // is a different package.
        let inputs = TaskInputs {
            globs: vec!["**".to_string(), "../../tsconfig.json".to_string()],
            default: true,
            ..Default::default()
        };
        assert_match("packages/lib-ab/index.ts", "packages/lib-a", &inputs, false);
    }

    #[test]
    fn glob_escaping_repo_root_matches_nothing() {
        assert_match(
            "tsconfig.json",
            "packages/lib-a",
            &TaskInputs {
                globs: vec!["../../../tsconfig.json".to_string()],
                default: false,
                ..Default::default()
            },
            false,
        );
    }

    fn explicit(globs: &[&str]) -> TaskInputs {
        TaskInputs {
            globs: globs.iter().map(|glob| glob.to_string()).collect(),
            ..Default::default()
        }
    }

    /// The hashers add `package.json`, `turbo.json` and `turbo.jsonc` to
    /// explicit inputs, so changing them changes the task hash.
    #[test]
    fn explicit_inputs_match_package_config_files() {
        let inputs = explicit(&["src/**"]);
        for file in globwalk::PACKAGE_CONFIG_INPUTS {
            assert_match(
                &format!("packages/lib-a/{file}"),
                "packages/lib-a",
                &inputs,
                true,
            );
            assert_match(
                &format!("packages/lib-b/{file}"),
                "packages/lib-a",
                &inputs,
                false,
            );
        }
        assert_match(
            "packages/lib-a/src/package.json",
            "packages/lib-a",
            &inputs,
            true,
        );
        assert_match(
            "packages/lib-a/tsconfig.json",
            "packages/lib-a",
            &inputs,
            false,
        );
        assert_match("package.json", "", &explicit(&["scripts/**"]), true);
    }

    #[test]
    fn exclusions_do_not_remove_config_files_from_explicit_inputs() {
        let inputs = explicit(&["src/**", "!package.json", "!**/*.json"]);
        assert_match(
            "packages/lib-a/package.json",
            "packages/lib-a",
            &inputs,
            true,
        );
        assert_match("packages/lib-a/turbo.json", "packages/lib-a", &inputs, true);
        assert_match(
            "packages/lib-a/src/data.json",
            "packages/lib-a",
            &inputs,
            false,
        );
    }

    /// With `$TURBO_DEFAULT$`, an exclusion removes `package.json` from the
    /// hash, so it must not make the task affected either.
    #[test]
    fn default_inputs_respect_config_file_exclusions() {
        let inputs = TaskInputs {
            globs: vec!["!package.json".to_string()],
            default: true,
            ..Default::default()
        };
        assert_match(
            "packages/lib-a/package.json",
            "packages/lib-a",
            &inputs,
            false,
        );
        assert_match("packages/lib-a/turbo.json", "packages/lib-a", &inputs, true);
    }

    #[test]
    fn jit_inputs_match_package_config_files() {
        let inputs = TaskInputs {
            jit_globs: vec!["src/**".to_string()],
            eager: false,
            ..Default::default()
        };
        assert_match(
            "packages/lib-a/package.json",
            "packages/lib-a",
            &inputs,
            true,
        );
        assert_match("packages/lib-a/README.md", "packages/lib-a", &inputs, false);
    }

    #[test]
    fn literal_directory_inputs_match_files_inside() {
        for raw in ["src", "src/", "./src"] {
            let inputs = explicit(&[raw]);
            assert_match(
                "packages/lib-a/src/index.ts",
                "packages/lib-a",
                &inputs,
                true,
            );
            assert_match("packages/lib-a/src/a/b.ts", "packages/lib-a", &inputs, true);
            assert_match(
                "packages/lib-a/srcx/index.ts",
                "packages/lib-a",
                &inputs,
                false,
            );
        }
        let inputs = explicit(&["../../config"]);
        assert_match("config/app.json", "packages/lib-a", &inputs, true);
        assert_match("configs/app.json", "packages/lib-a", &inputs, false);
        assert_match("tools/x.ts", "", &explicit(&["tools"]), true);
        let jit = TaskInputs {
            jit_globs: vec!["generated".to_string()],
            eager: false,
            ..Default::default()
        };
        assert_match(
            "packages/lib-a/generated/a.ts",
            "packages/lib-a",
            &jit,
            true,
        );
    }

    /// With `$TURBO_DEFAULT$`, an exclusion removes the directory's contents
    /// from the selection, matching the hasher.
    #[test]
    fn default_inputs_expand_exclusions() {
        let inputs = TaskInputs {
            globs: vec!["!src".to_string()],
            default: true,
            ..Default::default()
        };
        assert_match(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            &inputs,
            false,
        );
        assert_match("packages/lib-a/README.md", "packages/lib-a", &inputs, true);
    }

    /// Without `$TURBO_DEFAULT$`, the walker excludes `X` and `X/**`.
    #[test]
    fn explicit_exclusions_cover_directory_contents() {
        for globs in [
            ["src", "!src/gen"],
            ["src/**", "!src/gen"],
            ["src/**", "!**/gen"],
        ] {
            let inputs = explicit(&globs);
            assert_match(
                "packages/lib-a/src/gen/a.ts",
                "packages/lib-a",
                &inputs,
                false,
            );
            assert_match(
                "packages/lib-a/src/index.ts",
                "packages/lib-a",
                &inputs,
                true,
            );
        }
        assert_match(
            "packages/lib-a/src/index.ts",
            "packages/lib-a",
            &explicit(&["src", "!src"]),
            false,
        );
        let jit = TaskInputs {
            jit_globs: vec!["src".to_string(), "!src/gen".to_string()],
            eager: false,
            ..Default::default()
        };
        assert_match("packages/lib-a/src/gen/a.ts", "packages/lib-a", &jit, false);
    }

    /// The hashers walk inclusions outside the package with `X` and `X/**`
    /// exclusions even under `$TURBO_DEFAULT$`.
    #[test]
    fn default_inputs_expand_exclusions_for_walked_files_outside_package() {
        let inputs = TaskInputs {
            globs: vec!["../../shared".to_string(), "!../../shared/skip".to_string()],
            default: true,
            ..Default::default()
        };
        assert_match("shared/skip/a.txt", "packages/lib-a", &inputs, false);
        assert_match("shared/a.txt", "packages/lib-a", &inputs, true);
    }

    /// Literal file inclusions are resolved with a single `stat`, so walk
    /// exclusions never remove them. With `$TURBO_DEFAULT$`, exclusions as
    /// written still do.
    #[test]
    fn literal_file_inclusions_ignore_walk_exclusions() {
        for exclusion in ["!src", "!src/**", "!src/index.ts"] {
            assert_match(
                "packages/lib-a/src/index.ts",
                "packages/lib-a",
                &explicit(&["src/index.ts", exclusion]),
                true,
            );
        }
        // `wax` reads `$` as a wildcard, so the walker walks this input and
        // applies exclusions to it.
        assert_match(
            "packages/lib-a/src/$gen.ts",
            "packages/lib-a",
            &explicit(&["src/$gen.ts", "!src/$gen.ts"]),
            false,
        );
        let default = |exclusion: &str| TaskInputs {
            globs: vec!["../../shared/a.txt".to_string(), exclusion.to_string()],
            default: true,
            ..Default::default()
        };
        assert_match(
            "shared/a.txt",
            "packages/lib-a",
            &default("!../../shared"),
            false,
        );
        assert_match(
            "shared/a.txt",
            "packages/lib-a",
            &default("!../../shared/a.txt"),
            false,
        );
    }

    /// The walker excludes `<root>/**` for exclusions that resolve to the
    /// repository root or everything under it. Literal file inclusions and
    /// package configuration files bypass walk exclusions.
    #[test]
    fn exclusions_of_the_whole_repository() {
        for exclusion in ["!../../**", "!../..", "!../../"] {
            assert_match(
                "packages/lib-a/src/index.ts",
                "packages/lib-a",
                &explicit(&["src/index.ts", exclusion]),
                true,
            );
            let walked = explicit(&["src/**", exclusion]);
            assert_match("packages/lib-a/src/a.ts", "packages/lib-a", &walked, false);
            assert_match(
                "packages/lib-a/package.json",
                "packages/lib-a",
                &walked,
                true,
            );
        }
        for exclusion in ["!**", "!.", "!./", "!./**"] {
            let inputs = explicit(&["scripts/**", exclusion]);
            assert_match("scripts/a.sh", "", &inputs, false);
            assert_match("package.json", "", &inputs, true);
            assert_match("tools/a.sh", "", &explicit(&["tools", exclusion]), false);
        }
    }

    /// With `$TURBO_DEFAULT$`, a literal inclusion outside the package still
    /// matches its path, and an exclusion removes the tree it names.
    #[test]
    fn default_inputs_apply_exclusions_to_literal_inclusions_with_wax_syntax() {
        let inputs = TaskInputs {
            globs: vec![
                "../../shared/$a.txt".to_string(),
                "!../../shared".to_string(),
            ],
            default: true,
            ..Default::default()
        };
        assert_match("shared/$a.txt", "packages/lib-a", &inputs, false);
        assert_match("shared/b.txt", "packages/lib-a", &inputs, false);

        let included = TaskInputs {
            globs: vec!["../../shared/$a.txt".to_string()],
            default: true,
            ..Default::default()
        };
        assert_match("shared/$a.txt", "packages/lib-a", &included, true);
    }

    /// The walker never expands an inclusion containing a character `wax`
    /// may treat as syntax, even when it names a directory.
    #[test]
    fn inclusions_with_glob_syntax_are_not_expanded_as_directories() {
        for raw in [
            "$gen",
            // Colons are invalid in Windows filenames.
            #[cfg(not(windows))]
            "gen:x",
        ] {
            let inputs = explicit(&[raw]);
            assert_match(
                &format!("packages/lib-a/{raw}/a.ts"),
                "packages/lib-a",
                &inputs,
                false,
            );
            assert_match(
                &format!("packages/lib-a/{raw}"),
                "packages/lib-a",
                &inputs,
                true,
            );
        }
        assert_match(
            "packages/$lib/src/a.ts",
            "packages/$lib",
            &explicit(&["src"]),
            false,
        );
    }

    /// The hasher adds config files to every eager glob list without
    /// `$TURBO_DEFAULT$`, including one made only of derived globs.
    #[test]
    fn derived_inputs_match_package_config_files() {
        let inputs = TaskInputs {
            derived_globs: vec!["src/**".into()],
            ..TaskInputs::default()
        };
        assert_match("packages/app/package.json", "packages/app", &inputs, true);
        assert_match("packages/app/src/main.rs", "packages/app", &inputs, true);
        assert_match("packages/app/README.md", "packages/app", &inputs, false);
    }

    /// The exact input hasher reads `!**/` as already covering its subtree.
    /// An in-package descendant of an authored literal directory must be
    /// excluded. The outside inclusion is not reached by `!**/`.
    #[test]
    fn authored_override_exclusions_with_trailing_slash_compile() {
        let inputs = TaskInputs {
            globs: vec![
                "../lib/node_modules/data".into(),
                "data".into(),
                "!**/".into(),
            ],
            derived_globs: vec!["../lib/**".into(), "!../lib/**/node_modules/**".into()],
            ..TaskInputs::default()
        };
        assert!(inputs.explicit_override_globs().is_some());
        assert_match(
            "packages/lib/node_modules/data/schema.json",
            "packages/app",
            &inputs,
            true,
        );
        assert_match("packages/app/src/main.rs", "packages/app", &inputs, false);
        assert_match(
            "packages/app/data/schema.json",
            "packages/app",
            &inputs,
            false,
        );
    }

    const PACKAGE: &str = "packages/a";

    fn write(root: &AbsoluteSystemPathBuf, path: &str, body: &str) {
        let path = root.join_unix_path(RelativeUnixPathBuf::new(path).unwrap());
        path.ensure_dir().unwrap();
        path.create_with_contents(body).unwrap();
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: AbsoluteSystemPathBuf,
    }

    fn fixture() -> Fixture {
        let (tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo(&root);
        write(
            &root,
            ".gitignore",
            "packages/a/ignored.log\npackages/a/tracked-ignored.txt\n",
        );
        for (path, body) in [
            ("packages/a/package.json", "{}"),
            ("packages/a/tracked-ignored.txt", "tracked ignored"),
            ("packages/a/src/index.ts", "index"),
            ("packages/a/src/skip.ts", "skip"),
            ("packages/a/README.md", "readme"),
            ("packages/b/other.ts", "other"),
            ("shared/a.txt", "shared"),
        ] {
            write(&root, path, body);
        }
        test_utils::require_git_cmd(&root, &["add", "-f", "packages/a/tracked-ignored.txt"]);
        test_utils::commit_all(&root);
        write(&root, "packages/a/ignored.log", "ignored");
        Fixture { _tmp: tmp, root }
    }

    const FIXTURE_FILES: [(&str, bool); 8] = [
        ("packages/a/package.json", false),
        ("packages/a/tracked-ignored.txt", true),
        ("packages/a/src/index.ts", false),
        ("packages/a/src/skip.ts", false),
        ("packages/a/README.md", false),
        ("packages/a/ignored.log", true),
        ("packages/b/other.ts", false),
        ("shared/a.txt", false),
    ];

    fn selected_repo_paths(spec: &InputSpec, root: &AbsoluteSystemPathBuf) -> Vec<String> {
        let view = DirectoryWalkView::new(root, Some(root));
        let selected = select(spec, &view).unwrap();
        let mut paths: Vec<String> = selected
            .iter()
            .map(|file| root.anchor(file.absolute()).unwrap().to_unix().to_string())
            .collect();
        paths.sort();
        paths
    }

    fn matches(compiled: &CompiledGlobs, file: &str) -> bool {
        file_matches_compiled_inputs(file, PACKAGE, "packages/a/", compiled)
    }

    #[test]
    fn explicit_inputs_match_the_selected_files_on_disk() {
        let fixture = fixture();
        let package = AnchoredSystemPathBuf::try_from(PACKAGE).unwrap();
        let inputs = ["src/**", "ignored.log", "!src/skip.ts"];
        let spec = InputSpec::inputs_only(&fixture.root, &package, &inputs).unwrap();
        let selected = selected_repo_paths(&spec, &fixture.root);
        assert_eq!(
            selected,
            vec![
                "packages/a/ignored.log",
                "packages/a/package.json",
                "packages/a/src/index.ts",
            ]
        );

        let task_inputs = TaskInputs {
            globs: inputs.iter().map(|glob| glob.to_string()).collect(),
            ..Default::default()
        };
        let compiled = compile_globs(&task_inputs, &fixture.root, &package).unwrap();
        for (path, _) in FIXTURE_FILES {
            assert_eq!(
                matches(&compiled, path),
                selected.iter().any(|selected| selected == path),
                "{path}"
            );
        }
        assert!(!matches(&compiled, "packages/a/src/skip.ts"));
        assert!(!matches(&compiled, "packages/a/README.md"));
        assert!(!matches(&compiled, "packages/b/other.ts"));
        assert!(!matches(&compiled, "shared/a.txt"));
    }

    #[test]
    fn inputs_and_defaults_match_the_selected_files_on_disk() {
        let fixture = fixture();
        let package = AnchoredSystemPathBuf::try_from(PACKAGE).unwrap();
        let inputs = ["src/**", "!src/skip.ts"];
        let spec = InputSpec::inputs_and_default_files(&fixture.root, &package, &inputs).unwrap();
        let selected = selected_repo_paths(&spec, &fixture.root);

        let task_inputs = TaskInputs {
            globs: inputs.iter().map(|glob| glob.to_string()).collect(),
            default: true,
            ..Default::default()
        };
        let compiled = compile_globs(&task_inputs, &fixture.root, &package).unwrap();
        for (path, ignored) in FIXTURE_FILES {
            if ignored {
                continue;
            }
            assert_eq!(
                matches(&compiled, path),
                selected.iter().any(|selected| selected == path),
                "{path}"
            );
        }
        assert!(!matches(&compiled, "packages/a/src/skip.ts"));
        assert!(!matches(&compiled, "packages/b/other.ts"));
        assert!(!matches(&compiled, "shared/a.txt"));
    }

    /// `$TURBO_DEFAULT$` exclusions remove directory contents and literal
    /// inclusions the same way input selection does.
    #[test]
    fn default_inputs_follow_the_selected_exclusions_on_disk() {
        let fixture = fixture();
        let package = AnchoredSystemPathBuf::try_from(PACKAGE).unwrap();

        let inputs = ["!src"];
        let spec = InputSpec::inputs_and_default_files(&fixture.root, &package, &inputs).unwrap();
        let selected = selected_repo_paths(&spec, &fixture.root);
        let task_inputs = TaskInputs {
            globs: inputs.iter().map(|glob| glob.to_string()).collect(),
            default: true,
            ..Default::default()
        };
        let compiled = compile_globs(&task_inputs, &fixture.root, &package).unwrap();
        assert!(
            !selected
                .iter()
                .any(|path| path == "packages/a/src/index.ts")
        );
        assert!(!matches(&compiled, "packages/a/src/index.ts"));
        assert!(matches(&compiled, "packages/a/README.md"));

        let inputs = ["../../shared/a.txt", "!../../shared"];
        let spec = InputSpec::inputs_and_default_files(&fixture.root, &package, &inputs).unwrap();
        let selected = selected_repo_paths(&spec, &fixture.root);
        let task_inputs = TaskInputs {
            globs: inputs.iter().map(|glob| glob.to_string()).collect(),
            default: true,
            ..Default::default()
        };
        let compiled = compile_globs(&task_inputs, &fixture.root, &package).unwrap();
        assert!(!selected.iter().any(|path| path == "shared/a.txt"));
        assert!(!matches(&compiled, "shared/a.txt"));
    }

    #[test]
    fn descendant_overlap_handles_partial_unnormalized_and_braced_globs() {
        assert!(pattern_may_match_under(
            "packages/app/vendor*/**/*.ts",
            "packages/app/vendor-a"
        ));
        assert!(pattern_may_match_under(
            "packages/app/vendor/**.ts",
            "packages/app/vendor/nested"
        ));
        assert!(pattern_may_match_under(
            "{packages/app/vendor/nested,other/path}/**/*.ts",
            "packages/app/vendor/nested"
        ));
        assert!(!pattern_may_match_under(
            "packages/app/src/**/*.ts",
            "packages/app/vendor"
        ));
        assert!(pattern_may_match_under(
            r"packages/app/\{vendor,other\}/**/*.ts",
            "packages/app/{vendor,other}"
        ));
        let many_groups = format!("{}/**/*.ts", "{a,b}/".repeat(30));
        assert!(pattern_may_match_under(&many_groups, "a/a/a"));
    }
}
