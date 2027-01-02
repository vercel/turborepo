//! Glob pattern matching and directory walking
//! This is a layer on top of `wax` that performs some corrections to user
//! provided globs as well as escaping characters that `wax` considers special,
//! but we do not support.

#![deny(clippy::all)]
#![cfg_attr(test, allow(clippy::expect_used))]

use std::{
    borrow::Cow,
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
    str::FromStr,
};

use itertools::Itertools;
use path_clean::PathClean;
use path_slash::PathExt;
use rayon::prelude::*;
use regex::regex;
use tracing::debug;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
    PathError, RelativeUnixPath, RelativeUnixPathBuf,
};
use wax::{
    BuildError, Glob, Program,
    walk::{FileIterator, FilterAny, LinkBehavior, WalkBehavior},
};

#[cfg(test)]
mod glob_properties_test;
mod package_input;

pub use package_input::{PACKAGE_CONFIG_INPUTS, PackageInput, resolve_package_path};

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum WalkType {
    Files,
    Folders,
    All,
}

pub use walkdir::Error as WalkDirError;
use wax::walk::{Entry, EntryResidue};

#[derive(Debug, thiserror::Error)]
pub enum WalkError {
    #[error("bad pattern {0}: {1}")]
    BadPattern(String, Box<BuildError>),
    #[error("invalid path")]
    InvalidPath,
    #[error("walk error: {0}")]
    WalkError(#[from] walkdir::Error),
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    WaxWalk(#[from] wax::walk::WalkError),
    #[error("Internal error on glob {glob}: {error}")]
    InternalError { glob: String, error: String },
    #[error("IO Error: {source}")]
    IO {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
}

fn join_unix_like_paths(a: &str, b: &str) -> String {
    [a.trim_end_matches('/'), "/", b.trim_start_matches('/')].concat()
}

fn escape_glob_literals(literal_glob: &str) -> Cow<'_, str> {
    regex!(r"(?<literal>[\?\*\$:<>\(\)\[\]{},])").replace_all(literal_glob, "\\$literal")
}

#[tracing::instrument(skip(include, exclude))]
fn preprocess_paths_and_globs<S: AsRef<str>>(
    base_path: &AbsoluteSystemPath,
    include: &[S],
    exclude: &[S],
    follow_links: bool,
) -> Result<(PathBuf, Vec<String>, Vec<String>), WalkError> {
    let raw_slash = base_path
        .as_std_path()
        .to_slash()
        .ok_or(WalkError::InvalidPath)?;
    let base_path_slash = escape_glob_literals(&raw_slash);

    let (include_paths, lowest_segment) = {
        let mut paths = Vec::with_capacity(include.len());
        let mut lowest = usize::MAX;
        for s in include {
            let mut fixed = fix_glob_pattern(s.as_ref()).into_owned();
            add_doublestar_to_dir(base_path, &mut fixed, follow_links);
            let joined = join_unix_like_paths(&base_path_slash, &fixed);
            if let Some((collapsed, segment)) = collapse_path(&joined) {
                lowest = std::cmp::min(lowest, segment);
                paths.push(collapsed.into_owned());
            }
        }
        (paths, lowest)
    };

    let base_path = base_path
        .components()
        .take(lowest_segment.saturating_add(1))
        .collect::<PathBuf>();

    let mut exclude_paths = Vec::with_capacity(exclude.len() * 2);
    for s in exclude {
        let fixed = fix_glob_pattern(s.as_ref());
        let joined = join_unix_like_paths(&base_path_slash, fixed.as_ref());
        if let Some((collapsed, _)) = collapse_path(&joined) {
            add_trailing_double_star(&mut exclude_paths, &collapsed);
        }
    }

    Ok((base_path, include_paths, exclude_paths))
}

pub fn fix_glob_pattern(pattern: &str) -> Cow<'_, str> {
    #[cfg(not(windows))]
    let p0: Cow<'_, str> = Cow::Borrowed(pattern);

    #[cfg(windows)]
    let p0: Cow<'_, str> = {
        // path-slash strips trailing slashes from Windows paths, so we need to restore
        // them.
        let needs_trailing_slash = pattern.ends_with('/') || pattern.ends_with('\\');
        let Some(converted) = Path::new(pattern).to_slash() else {
            return Cow::Borrowed(pattern);
        };
        if needs_trailing_slash && !converted.ends_with('/') {
            Cow::Owned(format!("{converted}/"))
        } else {
            converted
        }
    };

    let mut previous_globstar = false;
    let needs_rewrite = p0.split('/').any(|component| {
        let globstar = component == "**";
        let needs_rewrite =
            (globstar && previous_globstar) || (!globstar && component.contains("**"));
        previous_globstar = globstar;
        needs_rewrite
    });
    if !needs_rewrite {
        return p0;
    }

    let p1 = regex!(r"\*\*(?:/\*\*)+").replace(&p0, "**");
    let p2 = regex!(r"\*\*(?P<suffix>[^*/]+)").replace(&p1, "**/*$suffix");
    let p3 = regex!(r"(?P<prefix>[^*/]+)\*\*").replace(&p2, "$prefix*/**");

    match p3 {
        Cow::Borrowed(s) if std::ptr::eq(s, pattern) => Cow::Borrowed(pattern),
        Cow::Borrowed(s) => Cow::Owned(s.to_string()),
        Cow::Owned(s) => Cow::Owned(s),
    }
}

fn collapse_path(path: &str) -> Option<(Cow<'_, str>, usize)> {
    let mut stack: Vec<&str> = vec![];
    let mut changed = false;
    let is_root = path.starts_with('/');

    let mut lowest_index = None;

    for segment in path.trim_start_matches('/').split('/') {
        match segment {
            ".." => {
                stack.pop()?;
                lowest_index.get_or_insert(stack.len());
                changed = true;
            }
            "." => {
                lowest_index.get_or_insert(stack.len());
                changed = true;
            }
            _ => stack.push(segment),
        }
        if let Some(lowest_index) = lowest_index.as_mut() {
            *lowest_index = (*lowest_index).min(stack.len());
        }
    }

    let lowest_index = lowest_index.unwrap_or(stack.len());
    if !changed {
        Some((Cow::Borrowed(path), lowest_index))
    } else {
        let string = if is_root {
            std::iter::once("").chain(stack).join("/")
        } else {
            stack.join("/")
        };

        Some((Cow::Owned(string), lowest_index))
    }
}

fn add_trailing_double_star(exclude_paths: &mut Vec<String>, glob: &str) {
    if let Some(stripped) = glob.strip_suffix('/') {
        if stripped.ends_with("**") {
            exclude_paths.push(stripped.to_string());
        } else {
            exclude_paths.push(format!("{glob}**"));
        }
    } else if glob.ends_with("/**") {
        exclude_paths.push(glob.to_string());
    } else {
        exclude_paths.push(format!("{glob}/**"));
        exclude_paths.push(glob.to_string());
    }
}

/// The repo-relative patterns the walker excludes for the resolved exclusion
/// `glob`: the paths it matches and everything under them. The walker applies
/// exclusions to absolute paths, so the repository root (`""` or `"."`) and
/// `**` both exclude `**`. Expanding a relative `**` would produce `**/**`,
/// which `wax` rejects.
pub fn walk_exclusion_patterns(glob: &str) -> Vec<String> {
    let mut patterns = Vec::with_capacity(2);
    match glob {
        "" | "." | "**" => patterns.push("**".to_owned()),
        _ => add_trailing_double_star(&mut patterns, glob),
    }
    patterns
}

/// The pattern the walker uses in place of the inclusion `glob` when `glob`
/// names a directory. `None` when `glob` contains a character `wax` may treat
/// as syntax, since the walker never reads those as a file path. The
/// repository root (`""` or `"."`) becomes `**`.
pub fn directory_inclusion_tree(glob: &str) -> Option<String> {
    if regex!(r"(?<literal>[\?\*\$:<>\(\)\[\]{},])").is_match(glob) {
        return None;
    }
    Some(match glob.strip_suffix('/').unwrap_or(glob) {
        "" | "." => "**".to_owned(),
        directory => format!("{directory}/**"),
    })
}

/// The subtree that an exact input selection also removes for the resolved
/// exclusion `glob`, or covers for a literal inclusion: `X/**` for `X`.
/// `None` when `glob` already ends in `**`. Unlike the walker, the repository
/// root `"."` keeps its dot, which matches nothing in `wax`.
pub fn exact_input_tree(glob: &str) -> Option<String> {
    let path = glob.trim_end_matches('/');
    if path == "**" || path.ends_with("/**") {
        return None;
    }
    Some(if path.is_empty() {
        "**".to_owned()
    } else {
        format!("{path}/**")
    })
}

fn add_doublestar_to_dir(base: &AbsoluteSystemPath, glob: &mut String, follow_links: bool) {
    let Some(tree) = directory_inclusion_tree(glob) else {
        return;
    };

    let Ok(glob_path) = RelativeUnixPath::new(&*glob) else {
        debug!("'{glob}' isn't valid path");
        return;
    };

    let path = base.join_unix_path(glob_path);

    let metadata = if follow_links {
        std::fs::metadata(&path)
    } else {
        std::fs::symlink_metadata(&path)
    };
    let Ok(metadata) = metadata else {
        debug!("'{path}' doesn't have metadata");
        return;
    };

    if !metadata.is_dir() {
        return;
    }

    debug!("'{path}' is a directory");

    *glob = tree;
}

fn glob_with_contextual_error<S: AsRef<str>>(raw: S) -> Result<Glob<'static>, WalkError> {
    let raw = raw.as_ref();
    Glob::new(raw)
        .map(|g| g.into_owned())
        .map_err(|e| WalkError::BadPattern(raw.to_string(), Box::new(e)))
}

#[derive(Debug, thiserror::Error)]
#[error("Invalid globwalking input {raw_input}: {reason}")]
pub struct GlobError {
    raw_input: String,
    reason: String,
}

#[derive(Debug, Default, Copy, Clone)]
pub struct Settings {
    ignore_nested_packages: bool,
    links: LinkMode,
}

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
enum LinkMode {
    #[default]
    NoFollow,
    Follow,
    FollowWithinBase,
}

impl Settings {
    pub fn ignore_nested_packages(mut self) -> Self {
        self.ignore_nested_packages = true;
        self
    }

    /// Follow a directory link to any target, wherever it resolves. For
    /// route-independent recursive patterns and exclusions, enter each
    /// canonical target once and yield further aliases without walking them.
    pub fn follow_links(mut self) -> Self {
        self.links = LinkMode::Follow;
        self
    }

    /// Follow a directory link only when it resolves inside the base path and
    /// outside Git metadata, and only the first time the walk reaches its
    /// target. Other directory links are yielded as entries.
    ///
    /// A directory link under `node_modules` is not part of a walk at all
    /// unless the pattern names it: package managers own those links, and the
    /// lockfile and the package graph already capture those dependencies.
    pub fn follow_links_within_base(mut self) -> Self {
        self.links = LinkMode::FollowWithinBase;
        self
    }

    fn follows_links(&self) -> bool {
        self.links != LinkMode::NoFollow
    }
}

/// Represents an input string that we have either validated or
/// modified to fit our constraints. It does not _yet_ validate that the glob is
/// a valid glob pattern, just that we have checked for unix format, ':'s, clean
/// paths, etc.
#[derive(Clone, Debug)]
pub struct ValidatedGlob {
    inner: String,
}

impl ValidatedGlob {
    pub fn as_str(&self) -> &str {
        self.inner.as_str()
    }
}

impl AsRef<str> for ValidatedGlob {
    fn as_ref(&self) -> &str {
        self.inner.as_str()
    }
}

impl FromStr for ValidatedGlob {
    type Err = GlobError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        #[cfg(not(windows))]
        {
            let needs_cleaning = needs_path_cleaning(s);

            let cleaned: Cow<'_, str> = if needs_cleaning {
                let path = Path::new(s);
                let cleaned_path = path.clean();
                let Some(cleaned_str) = cleaned_path.to_str() else {
                    return Err(GlobError {
                        raw_input: s.to_owned(),
                        reason: "Path contains invalid UTF-8".to_owned(),
                    });
                };
                Cow::Owned(cleaned_str.to_owned())
            } else {
                Cow::Borrowed(s)
            };

            let without_leading_slash = cleaned.trim_start_matches('/');

            let result = if without_leading_slash.contains(':') {
                without_leading_slash.replace(':', "\\:")
            } else {
                without_leading_slash.to_owned()
            };

            Ok(Self { inner: result })
        }

        #[cfg(windows)]
        {
            let needs_slash_conversion = s.contains('\\');
            let needs_cleaning = needs_path_cleaning(s);

            let processed: Cow<'_, str> = if needs_slash_conversion || needs_cleaning {
                let path = Path::new(s);
                let cleaned_path = path.clean();
                let Some(cleaned_str) = cleaned_path.to_str() else {
                    return Err(GlobError {
                        raw_input: s.to_owned(),
                        reason: "Path contains invalid UTF-8".to_owned(),
                    });
                };
                if needs_slash_conversion || cleaned_str.contains('\\') {
                    Cow::Owned(cleaned_str.replace('\\', "/"))
                } else {
                    Cow::Owned(cleaned_str.to_owned())
                }
            } else {
                Cow::Borrowed(s)
            };

            if let Some(index) = processed.find(':') {
                return Err(GlobError {
                    raw_input: s.to_owned(),
                    reason: format!(
                        "Found invalid windows relative path character ':' at position {index}"
                    ),
                });
            }

            Ok(Self {
                inner: processed.into_owned(),
            })
        }
    }
}

#[inline]
fn needs_path_cleaning(s: &str) -> bool {
    let bytes = s.as_bytes();
    let len = bytes.len();

    let mut i = 0;
    while i < len {
        let at_segment_start = i == 0 || bytes[i - 1] == b'/';

        if at_segment_start && bytes[i] == b'.' {
            if i + 1 == len || bytes[i + 1] == b'/' {
                return true;
            }
            if i + 1 < len && bytes[i + 1] == b'.' && (i + 2 == len || bytes[i + 2] == b'/') {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// The literal path prefix of `pattern` after [`fix_glob_pattern`], the path
/// up to the first token that can match more than one path.
pub fn literal_prefix(pattern: &str) -> Result<PathBuf, WalkError> {
    let fixed = fix_glob_pattern(pattern);
    let glob = glob_with_contextual_error(fixed.as_ref())?;
    Ok(glob.partition().0)
}

/// Returns true if the pattern contains glob metacharacters (*, ?, [, {).
/// Literal file paths return false.
pub fn is_glob_pattern(pattern: &str) -> bool {
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            chars.next();
            continue;
        }
        if matches!(c, '*' | '?' | '[' | '{') {
            return true;
        }
    }
    false
}

/// Returns the literal prefix of a relative glob of the shape
/// `<plain-segment>/.../<plain-segment>/**`, e.g. `crates/foo/.turbo` for
/// `crates/foo/.turbo/**`. Such a glob matches exactly the paths accepted by
/// [`matches_literal_tree`], so callers can skip compiling it with wax.
///
/// Deliberately conservative: every segment must consist of bytes wax treats
/// literally, and `.`/`..` segments are rejected. Always `None` on Windows,
/// where wax matches literals case-insensitively.
pub fn literal_tree_prefix(pattern: &str) -> Option<&str> {
    if !PLAIN_EXCLUSIONS_SUPPORTED {
        return None;
    }
    let prefix = pattern.strip_suffix("/**")?;
    prefix
        .split('/')
        .all(|segment| plain_segment(segment) && segment != "." && segment != "..")
        .then_some(prefix)
}

/// Whether `path` is matched by the glob `<prefix>/**`, where `prefix` came
/// from [`literal_tree_prefix`]. Mirrors wax's encoding of a trailing tree
/// wildcard (`(?:/?|/.*)$`, where `.` does not match a newline).
pub fn matches_literal_tree(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || (rest.starts_with('/') && !rest.contains('\n')))
}

/// A relative glob of the shape `[<prefix>/]**/<segment>` or
/// `[<prefix>/]**/<segment>/**` made only of plain segments, such as
/// `**/node_modules/**` or `packages/a/**/dist`.
/// [`LiteralSegmentGlob::is_match`] matches exactly the paths wax would,
/// without compiling a regex.
#[derive(Clone, Copy, Debug)]
pub struct LiteralSegmentGlob<'a> {
    prefix: Option<&'a str>,
    segment: &'a str,
    tree: bool,
}

/// Classifies a relative glob as a [`LiteralSegmentGlob`]. Deliberately
/// conservative, like [`literal_tree_prefix`]. Always `None` on Windows.
pub fn literal_segment_glob(pattern: &str) -> Option<LiteralSegmentGlob<'_>> {
    if !PLAIN_EXCLUSIONS_SUPPORTED {
        return None;
    }
    let (body, tree) = match pattern.strip_suffix("/**") {
        Some(body) => (body, true),
        None => (pattern, false),
    };
    let (prefix, segment) = match body.strip_prefix("**/") {
        Some(segment) => (None, segment),
        None => {
            let (prefix, segment) = body.rsplit_once("/**/")?;
            (Some(prefix), segment)
        }
    };
    let plain = |segment: &str| plain_segment(segment) && segment != "." && segment != "..";
    if !plain(segment) || !prefix.is_none_or(|prefix| prefix.split('/').all(plain)) {
        return None;
    }
    Some(LiteralSegmentGlob {
        prefix,
        segment,
        tree,
    })
}

impl LiteralSegmentGlob<'_> {
    /// Mirrors wax's encoding: a leading tree wildcard is `(?:/?|(.*/))`, an
    /// inner one `(?:/|/(.*/))`, and a trailing one `(?:/?|/(.*))`.
    pub fn is_match(&self, path: &str) -> bool {
        let rest = match self.prefix {
            None => Some(path.strip_prefix('/').unwrap_or(path)),
            Some(prefix) => path
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix('/')),
        };
        rest.is_some_and(|rest| {
            segment_exclusion_matches(rest.as_bytes(), self.segment.as_bytes(), self.tree)
        })
    }
}

pub fn globwalk_with_settings(
    base_path: &AbsoluteSystemPath,
    include: &[ValidatedGlob],
    exclude: &[ValidatedGlob],
    walk_type: WalkType,
    settings: Settings,
) -> Result<HashSet<AbsoluteSystemPathBuf>, WalkError> {
    walk_patterns(base_path, include, exclude, walk_type, settings)
}

fn walk_patterns<S: AsRef<str>>(
    base_path: &AbsoluteSystemPath,
    include: &[S],
    exclude: &[S],
    walk_type: WalkType,
    settings: Settings,
) -> Result<HashSet<AbsoluteSystemPathBuf>, WalkError> {
    let compiled = {
        let _span = tracing::info_span!("globwalk_compile").entered();
        compile_globs(base_path, include, exclude, settings)?
    };
    let _span = tracing::info_span!("globwalk_walk").entered();
    retry_on_emfile(|| walk_compiled_globs(&compiled, walk_type, settings))
}

/// A selection's include and exclude globs, as written for a task's `inputs`
/// or `outputs` or for a filter, after [`fix_glob_pattern`].
///
/// One set feeds both readings of the same policy: [`PatternSet::walk`] selects
/// paths from the disk, and [`PatternSet::matcher`] tests a path the caller
/// already holds.
#[derive(Clone, Debug, Default)]
pub struct PatternSet {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl PatternSet {
    pub fn new<S: AsRef<str>>(include: &[S], exclude: &[S]) -> Self {
        let fix = |globs: &[S]| {
            globs
                .iter()
                .map(|glob| fix_glob_pattern(glob.as_ref()).into_owned())
                .collect()
        };
        Self {
            include: fix(include),
            exclude: fix(exclude),
        }
    }

    /// Every path under `base_path` the set selects, through the walk
    /// [`globwalk_with_settings`] performs.
    pub fn walk(
        &self,
        base_path: &AbsoluteSystemPath,
        walk_type: WalkType,
        settings: Settings,
    ) -> Result<HashSet<AbsoluteSystemPathBuf>, WalkError> {
        walk_patterns(base_path, &self.include, &self.exclude, walk_type, settings)
    }

    /// The disk-free reading of the set, for paths the caller already has.
    pub fn matcher(&self) -> Result<Matcher, WalkError> {
        Matcher::compile(&self.include, &self.exclude, IncludeLiteral::Tree)
    }

    /// The reading for a pattern set whose inclusions name individual paths,
    /// such as a workspace glob naming a package directory. A literal
    /// inclusion matches only the spelling it has after [`fix_glob_pattern`],
    /// without the walker's normalization or directory-tree widening that
    /// [`PatternSet::matcher`] applies. Exclusions keep the walker's rule that
    /// `X` also excludes `X/**`.
    pub fn exact_matcher(&self) -> Result<Matcher, WalkError> {
        Matcher::compile(&self.include, &self.exclude, IncludeLiteral::Path)
    }

    /// The include patterns, after [`fix_glob_pattern`].
    pub fn inclusions(&self) -> &[String] {
        &self.include
    }

    /// The exclude patterns, after [`fix_glob_pattern`].
    pub fn exclusions(&self) -> &[String] {
        &self.exclude
    }
}

fn normalize_matcher_pattern(pattern: &str) -> Cow<'_, str> {
    let trimmed = pattern.trim_start_matches('/');
    if trimmed.len() == pattern.len() && !needs_path_cleaning(pattern) {
        return Cow::Borrowed(pattern);
    }
    if let Some((collapsed, _)) = collapse_path(&format!("/{trimmed}")) {
        return Cow::Owned(collapsed.trim_start_matches('/').to_owned());
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    match segments.iter().position(|segment| *segment != "..") {
        Some(index) if segments[index] == "**" => Cow::Owned(segments[index..].join("/")),
        _ => Cow::Owned("..".to_owned()),
    }
}

/// A path a [`Matcher`] tests, normalized to the repo-root-relative,
/// Unix-separated spelling the matcher compiles its patterns for.
///
/// Text is read as that spelling already. The `turbopath` types are normalized
/// here, so callers pass the typed path they hold instead of converting it.
/// Absolute paths are not accepted: a matcher tests a path relative to the
/// selection's root and has no root with which to make an absolute path
/// relative.
pub trait MatchPath {
    fn match_path(&self) -> Cow<'_, str>;
}

impl MatchPath for str {
    fn match_path(&self) -> Cow<'_, str> {
        Cow::Borrowed(self)
    }
}

impl MatchPath for String {
    fn match_path(&self) -> Cow<'_, str> {
        Cow::Borrowed(self.as_str())
    }
}

impl MatchPath for RelativeUnixPath {
    fn match_path(&self) -> Cow<'_, str> {
        Cow::Borrowed(self.as_str())
    }
}

impl MatchPath for RelativeUnixPathBuf {
    fn match_path(&self) -> Cow<'_, str> {
        MatchPath::match_path(&**self)
    }
}

impl MatchPath for AnchoredSystemPath {
    fn match_path(&self) -> Cow<'_, str> {
        #[cfg(windows)]
        {
            Cow::Owned(self.to_unix().into_inner())
        }
        #[cfg(not(windows))]
        {
            Cow::Borrowed(self.as_str())
        }
    }
}

impl MatchPath for AnchoredSystemPathBuf {
    fn match_path(&self) -> Cow<'_, str> {
        MatchPath::match_path(&**self)
    }
}

/// Tests whether a repo-root-relative, Unix-separated path is selected by a
/// [`PatternSet`], without reading the disk. A path [`PatternSet::walk`]
/// yields is always matched.
///
/// The one reading a matcher cannot make is the walker's look at the disk: an
/// include that is a literal naming a directory there is widened to the
/// directory's whole tree, while a matcher accepts the literal and its tree.
/// That is the reading a caller comparing two revisions wants, since the path
/// is a directory in only one of them.
#[derive(Clone)]
pub struct Matcher {
    include: Vec<MatcherPattern>,
    exclude: Vec<MatcherPattern>,
    single_inclusion_invariant: bool,
}

#[derive(Clone, Copy)]
enum IncludeLiteral {
    Tree,
    Path,
}

impl Matcher {
    fn compile(
        include: &[String],
        exclude: &[String],
        include_literal: IncludeLiteral,
    ) -> Result<Self, WalkError> {
        let mut include_patterns = Vec::with_capacity(include.len() * 2);
        let mut single_inclusion_invariant = include.len() == 1;
        let mut tree_widened = false;
        for pattern in include {
            let fixed = fix_glob_pattern(pattern);
            let normalized = match include_literal {
                IncludeLiteral::Tree => normalize_matcher_pattern(&fixed),
                IncludeLiteral::Path => Cow::Borrowed(pattern.as_str()),
            };
            let compiled = MatcherPattern::compile(&normalized)?;
            single_inclusion_invariant &= compiled.is_invariant();
            include_patterns.push(compiled);
            if matches!(include_literal, IncludeLiteral::Tree)
                && let Some(tree) = directory_inclusion_tree(&normalized)
            {
                tree_widened = true;
                include_patterns.push(MatcherPattern::compile(&tree)?);
            }
        }
        let single_inclusion_invariant = single_inclusion_invariant && !tree_widened;

        let mut exclude_patterns = Vec::with_capacity(exclude.len() * 2);
        for pattern in exclude {
            let fixed = fix_glob_pattern(pattern);
            let normalized = match include_literal {
                IncludeLiteral::Tree => normalize_matcher_pattern(&fixed),
                IncludeLiteral::Path => Cow::Borrowed(pattern.as_str()),
            };
            for variant in walk_exclusion_patterns(&normalized) {
                exclude_patterns.push(MatcherPattern::compile(&variant)?);
            }
        }

        Ok(Self {
            include: include_patterns,
            exclude: exclude_patterns,
            single_inclusion_invariant,
        })
    }

    /// Whether the set has exactly one inclusion, and that inclusion names a
    /// single path that the walker reads with one `stat` instead of walking.
    /// Only [`PatternSet::exact_matcher`] keeps a literal inclusion from being
    /// widened to its directory tree, so the path stays a single path.
    pub fn is_invariant(&self) -> bool {
        self.single_inclusion_invariant
    }

    /// Whether the set excludes `path`, regardless of its inclusions.
    pub fn is_excluded(&self, path: &(impl MatchPath + ?Sized)) -> bool {
        let path = path.match_path();
        self.exclude.iter().any(|pattern| pattern.is_match(&path))
    }

    /// Whether the set selects `path`.
    pub fn is_match(&self, path: &(impl MatchPath + ?Sized)) -> bool {
        let path = path.match_path();
        !self.exclude.iter().any(|pattern| pattern.is_match(&path))
            && self.include.iter().any(|pattern| pattern.is_match(&path))
    }
}

#[derive(Clone)]
enum MatcherPattern {
    Tree(String),
    Segment {
        prefix: Option<String>,
        segment: String,
        tree: bool,
    },
    Glob(Glob<'static>),
}

impl MatcherPattern {
    fn compile(pattern: &str) -> Result<Self, WalkError> {
        if let Some(prefix) = literal_tree_prefix(pattern) {
            return Ok(Self::Tree(prefix.to_owned()));
        }
        if let Some(glob) = literal_segment_glob(pattern) {
            return Ok(Self::Segment {
                prefix: glob.prefix.map(str::to_owned),
                segment: glob.segment.to_owned(),
                tree: glob.tree,
            });
        }
        glob_with_contextual_error(pattern).map(Self::Glob)
    }

    fn is_invariant(&self) -> bool {
        match self {
            Self::Glob(glob) => glob.variance().is_invariant(),
            Self::Tree(_) | Self::Segment { .. } => false,
        }
    }

    fn is_match(&self, path: &str) -> bool {
        match self {
            Self::Tree(prefix) => matches_literal_tree(path, prefix),
            Self::Segment {
                prefix,
                segment,
                tree,
            } => LiteralSegmentGlob {
                prefix: prefix.as_deref(),
                segment,
                tree: *tree,
            }
            .is_match(path),
            Self::Glob(glob) => glob.is_match(path),
        }
    }
}

pub fn globwalk(
    base_path: &AbsoluteSystemPath,
    include: &[ValidatedGlob],
    exclude: &[ValidatedGlob],
    walk_type: WalkType,
) -> Result<HashSet<AbsoluteSystemPathBuf>, WalkError> {
    let settings = Settings::default();
    let compiled = compile_globs(base_path, include, exclude, settings)?;
    retry_on_emfile(|| walk_compiled_globs(&compiled, walk_type, settings))
}

fn is_too_many_open_files(err: &WalkError) -> bool {
    let WalkError::IO { source: e, .. } = err else {
        return false;
    };

    #[cfg(unix)]
    {
        e.raw_os_error() == Some(24)
    }
    #[cfg(windows)]
    {
        e.raw_os_error() == Some(4)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

fn retry_on_emfile<F>(mut f: F) -> Result<HashSet<AbsoluteSystemPathBuf>, WalkError>
where
    F: FnMut() -> Result<HashSet<AbsoluteSystemPathBuf>, WalkError>,
{
    const MAX_RETRIES: u32 = 10;
    const BASE_DELAY_MS: u64 = 10;
    const MAX_DELAY_MS: u64 = 1000;

    for attempt in 0..MAX_RETRIES {
        match f() {
            Ok(result) => return Ok(result),
            Err(err) if is_too_many_open_files(&err) => {
                let delay = std::cmp::min(BASE_DELAY_MS * 2u64.pow(attempt), MAX_DELAY_MS);
                debug!(
                    attempt = attempt + 1,
                    delay_ms = delay,
                    "too many open files, retrying globwalk"
                );
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            Err(err) => return Err(err),
        }
    }

    f()
}

struct CompiledGlobs {
    base_path: PathBuf,
    link_bound: Option<LinkBound>,
    include_patterns: Vec<Glob<'static>>,
    include_tree_prefixes: Vec<Option<PathBuf>>,
    recursive_children: Vec<(PathBuf, String)>,
    literal_paths: Vec<PathBuf>,
    shallow_wildcards: Vec<(PathBuf, PathBuf)>,
    recursive_all: Vec<PathBuf>,
    plain_exclusions: Vec<PlainExclusion>,
    ex_patterns: Vec<Glob<'static>>,
    ex_filter: FilterAny,
}

#[derive(Clone, Debug)]
struct PlainExclusion {
    path: PathBuf,
    tree: bool,
    segment: Option<OsString>,
}

impl PlainExclusion {
    fn matches(&self, candidate: &Path) -> bool {
        if let Some(segment) = &self.segment {
            return candidate.strip_prefix(&self.path).is_ok_and(|rest| {
                segment_exclusion_matches(
                    rest.as_os_str().as_encoded_bytes(),
                    segment.as_encoded_bytes(),
                    self.tree,
                )
            });
        }
        if self.tree {
            candidate
                .strip_prefix(&self.path)
                .is_ok_and(|rest| !rest.as_os_str().as_encoded_bytes().contains(&b'\n'))
        } else {
            candidate == self.path
        }
    }

    fn may_match_under(&self, root: &Path) -> bool {
        self.path.starts_with(root)
            || ((self.tree || self.segment.is_some()) && root.starts_with(&self.path))
    }
}

fn segment_exclusion_matches(rest: &[u8], segment: &[u8], tree: bool) -> bool {
    if rest.is_empty() || rest.contains(&b'\n') {
        return false;
    }
    let mut components = rest.split(|byte| *byte == b'/');
    if tree {
        components.any(|component| component == segment)
    } else {
        components.next_back() == Some(segment)
    }
}

fn classify_segment_exclusion(pattern: &str) -> Option<PlainExclusion> {
    let (body, tree) = match pattern.strip_suffix("/**") {
        Some(body) => (body, true),
        None => (pattern, false),
    };
    let (prefix, segment) = body.rsplit_once("/**/")?;
    if !plain_segment(segment) || segment == "." || segment == ".." {
        return None;
    }
    let prefix_segments: Vec<&str> = prefix.split('/').skip_while(|s| s.is_empty()).collect();
    let plain_prefix = !prefix_segments.is_empty()
        && prefix_segments.iter().enumerate().all(|(index, segment)| {
            (index == 0 && is_plain_windows_drive(segment))
                || (plain_segment(segment) && *segment != "." && *segment != "..")
        });
    plain_prefix.then(|| PlainExclusion {
        path: simple_path(prefix),
        tree,
        segment: Some(OsString::from(segment)),
    })
}

const PLAIN_EXCLUSIONS_SUPPORTED: bool = !cfg!(windows);

fn excluded_by_plain(exclusions: &[PlainExclusion], candidate: &Path) -> bool {
    exclusions.iter().any(|ex| ex.matches(candidate))
}

fn deduplicate_recursive_all_prefixes(prefixes: &mut Vec<PathBuf>) {
    let mut seen = HashSet::new();
    prefixes.retain(|prefix| seen.insert(prefix.clone()));
}

enum SimplePattern {
    Literal(PathBuf),
    Shallow(PathBuf, PathBuf),
    RecursiveAll(PathBuf),
    RecursiveChildren(PathBuf),
    Complex,
}

fn plain_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@' | b'+' | b' ')
        })
}

fn classify_simple_pattern(pattern: &str) -> SimplePattern {
    let segments: Vec<&str> = pattern.split('/').skip_while(|s| s.is_empty()).collect();
    if segments.is_empty() {
        return SimplePattern::Complex;
    }
    if segments.len() >= 2
        && segments[segments.len() - 1] == "**"
        && segments[..segments.len() - 1]
            .iter()
            .enumerate()
            .all(|(index, segment)| {
                (index == 0 && is_plain_windows_drive(segment)) || plain_segment(segment)
            })
    {
        return SimplePattern::RecursiveAll(simple_path(&pattern[..pattern.len() - 3]));
    }
    if segments.len() >= 3
        && segments[segments.len() - 1] == "*"
        && segments[segments.len() - 2] == "**"
        && segments[..segments.len() - 2]
            .iter()
            .enumerate()
            .all(|(index, segment)| {
                (index == 0 && is_plain_windows_drive(segment)) || plain_segment(segment)
            })
    {
        return SimplePattern::RecursiveChildren(simple_path(&pattern[..pattern.len() - 5]));
    }

    let mut star_index = None;
    for (index, segment) in segments.iter().enumerate() {
        if *segment == "*" {
            if star_index.is_some() {
                return SimplePattern::Complex;
            }
            star_index = Some(index);
        } else if index == 0 && is_plain_windows_drive(segment) {
        } else if !plain_segment(segment) {
            return SimplePattern::Complex;
        }
    }

    match star_index {
        None => SimplePattern::Literal(simple_path(pattern)),
        Some(index) if index + 1 < segments.len() && index > 0 => {
            let Some((prefix, suffix)) = pattern.split_once("/*/") else {
                return SimplePattern::Complex;
            };
            SimplePattern::Shallow(simple_path(prefix), PathBuf::from(suffix))
        }
        Some(_) => SimplePattern::Complex,
    }
}

fn is_plain_windows_drive(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || (bytes.len() == 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b'\\'
            && bytes[2] == b':')
}

fn simple_path(pattern: &str) -> PathBuf {
    let bytes = pattern.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b'\\' && bytes[2] == b':' {
        let mut path = String::with_capacity(pattern.len() - 1);
        path.push(bytes[0] as char);
        path.push_str(&pattern[2..]);
        PathBuf::from(path)
    } else {
        PathBuf::from(pattern)
    }
}

fn tree_walk_split(pattern: &str) -> Option<(&str, &str)> {
    if pattern.contains(',') {
        return None;
    }
    let mut offset = 0;
    let mut literal_end = None;
    let mut leading = true;
    for segment in pattern.split('/') {
        let start = offset;
        offset += segment.len() + 1;
        if segment.is_empty() {
            if start == 0 {
                continue;
            }
            return None;
        }
        if segment == "**" {
            return literal_end.map(|end| (&pattern[..end], &pattern[start..]));
        }
        if !(plain_segment(segment) || (leading && is_plain_windows_drive(segment))) {
            return None;
        }
        literal_end = Some(start + segment.len());
        leading = false;
    }
    None
}

fn route_independent_link_walk(
    glob: &Glob<'_>,
    exclusions: &[PlainExclusion],
    complex_exclusions: &[Glob<'_>],
) -> bool {
    let pattern = glob.to_string();
    let Some((prefix, rest)) = tree_walk_split(&pattern) else {
        return false;
    };
    let uniform_tail = rest == "**" || rest.strip_prefix("**/").is_some_and(plain_segment);
    let prefix = simple_path(prefix);
    uniform_tail
        && complex_exclusions.is_empty()
        && exclusions
            .iter()
            .all(|exclusion| exclusion.segment.is_some() && prefix.starts_with(&exclusion.path))
}

fn compile_complex_globs(
    complex_paths: Vec<String>,
) -> Result<Vec<(Glob<'static>, Option<PathBuf>)>, WalkError> {
    let compiled_originals: Vec<Glob<'static>> = complex_paths
        .par_iter()
        .map(glob_with_contextual_error)
        .collect::<Result<Vec<_>, _>>()?;

    let mut groups: std::collections::BTreeMap<&str, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (index, path) in complex_paths.iter().enumerate() {
        if let Some((prefix, rest)) = tree_walk_split(path)
            && rest.len() > 3
        {
            groups.entry(prefix).or_default().push(index);
        }
    }

    let mut compiled: Vec<(Glob<'static>, Option<PathBuf>)> = Vec::new();
    let mut replaced = vec![false; complex_paths.len()];
    for (prefix, indices) in groups {
        if indices.len() < 2 {
            continue;
        }
        let tails = indices
            .iter()
            .map(|&index| &complex_paths[index][prefix.len() + 4..])
            .join(",");
        if let Ok(glob) = glob_with_contextual_error(format!("{prefix}/**/{{{tails}}}")) {
            compiled.push((glob, Some(simple_path(prefix))));
            for index in indices {
                replaced[index] = true;
            }
        }
    }

    compiled.extend(
        compiled_originals
            .into_iter()
            .zip(complex_paths.iter().zip(&replaced))
            .filter(|(_, (_, replaced))| !**replaced)
            .map(|(glob, (path, _))| {
                let tree_prefix = tree_walk_split(path).map(|(prefix, _)| simple_path(prefix));
                (glob, tree_prefix)
            }),
    );
    Ok(compiled)
}

#[tracing::instrument(skip(include, exclude, settings))]
fn compile_globs<S: AsRef<str>>(
    base_path: &AbsoluteSystemPath,
    include: &[S],
    exclude: &[S],
    settings: Settings,
) -> Result<CompiledGlobs, WalkError> {
    let (base_path_new, include_paths, exclude_paths) =
        preprocess_paths_and_globs(base_path, include, exclude, settings.follows_links())?;

    let mut plain_exclusions = Vec::new();
    let mut complex_exclusions = Vec::new();
    for path in exclude_paths {
        match classify_simple_pattern(&path) {
            SimplePattern::RecursiveAll(prefix) if PLAIN_EXCLUSIONS_SUPPORTED => plain_exclusions
                .push(PlainExclusion {
                    path: prefix,
                    tree: true,
                    segment: None,
                }),
            SimplePattern::Literal(literal) if PLAIN_EXCLUSIONS_SUPPORTED => {
                plain_exclusions.push(PlainExclusion {
                    path: literal,
                    tree: false,
                    segment: None,
                })
            }
            _ => match classify_segment_exclusion(&path) {
                Some(exclusion) if PLAIN_EXCLUSIONS_SUPPORTED => plain_exclusions.push(exclusion),
                _ => complex_exclusions.push(path),
            },
        }
    }

    let ex_patterns: Vec<Glob<'static>> = complex_exclusions
        .into_iter()
        .map(glob_with_contextual_error)
        .collect::<Result<_, _>>()?;

    let ex_filter = FilterAny::any(ex_patterns.clone())
        .map_err(|e| WalkError::BadPattern("exclusion".into(), Box::new(e)))?;

    let mut literal_paths = Vec::new();
    let mut shallow_wildcards = Vec::new();
    let mut recursive_all = Vec::new();
    let mut recursive_children = Vec::new();
    let mut complex_paths = Vec::new();
    for path in include_paths {
        match classify_simple_pattern(&path) {
            SimplePattern::Literal(path) => literal_paths.push(path),
            SimplePattern::Shallow(prefix, suffix) => shallow_wildcards.push((prefix, suffix)),
            SimplePattern::RecursiveAll(prefix) if !settings.follows_links() => {
                recursive_all.push(prefix)
            }
            SimplePattern::RecursiveAll(_) => complex_paths.push(path),
            SimplePattern::RecursiveChildren(prefix)
                if !settings.follows_links() && !settings.ignore_nested_packages =>
            {
                recursive_children.push((prefix, path))
            }
            SimplePattern::RecursiveChildren(_) => complex_paths.push(path),
            SimplePattern::Complex => complex_paths.push(path),
        }
    }

    let (include_patterns, include_tree_prefixes) =
        compile_complex_globs(complex_paths)?.into_iter().unzip();

    deduplicate_recursive_all_prefixes(&mut recursive_all);

    let link_bound = match settings.links {
        LinkMode::Follow => Some(LinkBound::AnyTarget),
        LinkMode::FollowWithinBase => Some(LinkBound::WithinBase(
            std::fs::canonicalize(base_path).unwrap_or_else(|_| base_path.as_std_path().to_owned()),
        )),
        LinkMode::NoFollow => None,
    };

    Ok(CompiledGlobs {
        base_path: base_path_new,
        link_bound,
        include_patterns,
        include_tree_prefixes,
        recursive_children,
        literal_paths,
        shallow_wildcards,
        recursive_all,
        plain_exclusions,
        ex_patterns,
        ex_filter,
    })
}

fn try_decompose_shallow_wildcard(
    _base_path: &Path,
    glob: &Glob<'_>,
) -> Option<(PathBuf, PathBuf)> {
    let pattern = glob.to_string();

    if pattern.contains("**")
        || pattern.contains('?')
        || pattern.contains('[')
        || pattern.contains('{')
    {
        return None;
    }

    let segments: Vec<&str> = pattern.split('/').collect();
    let star_positions: Vec<usize> = segments
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.is_empty() && s.contains('*'))
        .map(|(i, _)| i)
        .collect();

    if star_positions.len() != 1 {
        return None;
    }
    let star_idx = star_positions[0];
    if segments[star_idx] != "*" {
        return None;
    }

    if star_idx + 1 >= segments.len() {
        return None;
    }

    let prefix: PathBuf = segments[..star_idx].join("/").into();

    let suffix: PathBuf = segments[star_idx + 1..].iter().collect();

    if !prefix.is_dir() {
        return None;
    }

    Some((prefix, suffix))
}

const PARALLEL_STAT_MIN_CANDIDATES: usize = 32;

fn walk_compiled_globs(
    compiled: &CompiledGlobs,
    walk_type: WalkType,
    settings: Settings,
) -> Result<HashSet<AbsoluteSystemPathBuf>, WalkError> {
    let mut literal_results: Vec<AbsoluteSystemPathBuf> = Vec::new();
    let mut shallow_wildcards: Vec<(PathBuf, PathBuf)> = compiled.shallow_wildcards.clone();
    let mut variant_globs: Vec<&Glob<'static>> = Vec::new();

    let mut check_literal = |full_path: PathBuf| {
        let dominated = full_path
            .symlink_metadata()
            .ok()
            .is_some_and(|m| match walk_type {
                WalkType::Files => m.is_file() || m.is_symlink(),
                WalkType::Folders => m.is_dir(),
                WalkType::All => true,
            });
        if dominated && let Ok(abs) = AbsoluteSystemPathBuf::try_from(full_path.as_path()) {
            literal_results.push(abs);
        }
    };

    for path in &compiled.literal_paths {
        check_literal(compiled.base_path.join(path));
    }

    let tree_walks_supported = !settings.follows_links() && !settings.ignore_nested_packages;
    let mut tree_walks: Vec<(&Path, TreeMatcher<'_>)> = Vec::new();
    let mut fallback_globs: Vec<Glob<'static>> = Vec::new();
    for (prefix, raw) in &compiled.recursive_children {
        if prefix_crosses_symlink(prefix, &compiled.base_path) {
            fallback_globs.push(glob_with_contextual_error(raw)?);
        } else {
            tree_walks.push((prefix, TreeMatcher::Children));
        }
    }
    variant_globs.extend(fallback_globs.iter());

    for (glob, tree_prefix) in compiled
        .include_patterns
        .iter()
        .zip(&compiled.include_tree_prefixes)
    {
        if let Some(path) = glob.variance().path() {
            check_literal(compiled.base_path.join(path));
        } else if let Some(decomposed) = try_decompose_shallow_wildcard(&compiled.base_path, glob) {
            shallow_wildcards.push(decomposed);
        } else if let Some(prefix) = tree_prefix
            && tree_walks_supported
            && !prefix_crosses_symlink(prefix, &compiled.base_path)
        {
            tree_walks.push((prefix, TreeMatcher::Glob(glob)));
        } else {
            variant_globs.push(glob);
        }
    }

    let shallow_candidates: Vec<PathBuf> = shallow_wildcards
        .iter()
        .flat_map(|(prefix, suffix)| {
            let Ok(entries) = std::fs::read_dir(prefix) else {
                return Vec::new();
            };
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.path().join(suffix))
                .collect::<Vec<_>>()
        })
        .collect();

    let ex_patterns = &compiled.ex_patterns;
    let plain_exclusions = &compiled.plain_exclusions;
    let shallow_match = |candidate: &PathBuf| -> Option<AbsoluteSystemPathBuf> {
        let meta = candidate.symlink_metadata().ok()?;
        let dominated = match walk_type {
            WalkType::Files => meta.is_file() || meta.is_symlink(),
            WalkType::Folders => meta.is_dir(),
            WalkType::All => true,
        };
        if !dominated {
            return None;
        }
        if excluded_by_plain(plain_exclusions, candidate) {
            return None;
        }
        if !ex_patterns.is_empty() {
            let candidate_str = candidate.to_slash_lossy();
            if ex_patterns
                .iter()
                .any(|ex| ex.is_match(candidate_str.as_ref()))
            {
                return None;
            }
        }
        AbsoluteSystemPathBuf::try_from(candidate.as_path()).ok()
    };
    let shallow_results: Vec<AbsoluteSystemPathBuf> =
        if shallow_candidates.len() < PARALLEL_STAT_MIN_CANDIDATES {
            shallow_candidates
                .iter()
                .filter_map(shallow_match)
                .collect()
        } else {
            shallow_candidates
                .par_iter()
                .filter_map(shallow_match)
                .collect()
        };

    let mut results: HashSet<AbsoluteSystemPathBuf> = variant_globs
        .par_iter()
        .flat_map_iter(|glob| {
            walk_glob(
                walk_type,
                &compiled.base_path,
                compiled.ex_filter.clone(),
                plain_exclusions,
                glob,
                settings,
                compiled.link_bound.as_ref().filter(|bound| {
                    !matches!(bound, LinkBound::AnyTarget)
                        || route_independent_link_walk(glob, plain_exclusions, ex_patterns)
                }),
            )
        })
        .collect::<Result<HashSet<_>, _>>()?;

    let recursive_results: Vec<Result<Vec<AbsoluteSystemPathBuf>, WalkError>> = compiled
        .recursive_all
        .par_iter()
        .map(|prefix| {
            let relevant_exclusions: Vec<PlainExclusion> = plain_exclusions
                .iter()
                .filter(|ex| ex.may_match_under(prefix))
                .cloned()
                .collect();
            let mut found = Vec::new();
            walk_recursive_all(
                prefix,
                walk_type,
                &compiled.base_path,
                &relevant_exclusions,
                &compiled.ex_patterns,
                settings,
                &mut found,
            )?;
            Ok(found)
        })
        .collect();
    for found in recursive_results {
        results.extend(found?);
    }

    let tree_results: Vec<Result<Vec<AbsoluteSystemPathBuf>, WalkError>> = tree_walks
        .into_par_iter()
        .map(|(root, matcher)| {
            TreeWalk {
                root,
                matcher,
                walk_type,
                plain_exclusions: plain_exclusions
                    .iter()
                    .filter(|ex| ex.may_match_under(root))
                    .cloned()
                    .collect(),
                ex_filter: &compiled.ex_filter,
            }
            .walk()
        })
        .collect();
    for found in tree_results {
        results.extend(found?);
    }

    results.extend(literal_results);
    results.extend(shallow_results);
    Ok(results)
}

fn walk_recursive_all(
    prefix: &Path,
    walk_type: WalkType,
    walk_base: &Path,
    plain_exclusions: &[PlainExclusion],
    ex_patterns: &[Glob<'static>],
    settings: Settings,
    results: &mut Vec<AbsoluteSystemPathBuf>,
) -> Result<(), WalkError> {
    let excluded = |path: &Path| -> bool {
        if excluded_by_plain(plain_exclusions, path) {
            return true;
        }
        if ex_patterns.is_empty() {
            return false;
        }
        let path_str = path.to_slash_lossy();
        ex_patterns.iter().any(|ex| ex.is_match(path_str.as_ref()))
    };
    let ignorable_io_error = |e: &std::io::Error| {
        matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        )
    };
    let prune_nested_package = |dir: &Path| {
        settings.ignore_nested_packages && dir != walk_base && dir.join("package.json").exists()
    };

    // The walk root follows symlinks (walkdir's `follow_root_links` default).
    let root_meta = match std::fs::metadata(prefix) {
        Ok(meta) => meta,
        Err(e) if ignorable_io_error(&e) => return Ok(()),
        Err(e) => {
            return Err(crate::WalkError::IO {
                operation: "walk_recursive_all",
                source: e,
            });
        }
    };

    let mut yield_entry = |path: &Path, is_file: bool, is_symlink: bool| -> Result<(), WalkError> {
        let wanted = match walk_type {
            WalkType::Files => is_file || is_symlink,
            WalkType::Folders => true,
            WalkType::All => true,
        };
        if wanted && !excluded(path) {
            results.push(AbsoluteSystemPathBuf::try_from(path)?);
        }
        Ok(())
    };

    if !root_meta.is_dir() {
        yield_entry(prefix, root_meta.is_file(), false)?;
        return Ok(());
    }
    if excluded(prefix) || prune_nested_package(prefix) {
        return Ok(());
    }
    yield_entry(prefix, false, false)?;

    let mut stack = vec![prefix.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if ignorable_io_error(&e) => continue,
            Err(e) => {
                return Err(crate::WalkError::IO {
                    operation: "walk_recursive_all",
                    source: e,
                });
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if ignorable_io_error(&e) => continue,
                Err(e) => {
                    return Err(crate::WalkError::IO {
                        operation: "walk_recursive_all",
                        source: e,
                    });
                }
            };
            let path = entry.path();
            // `file_type` does not follow symlinks: a symlink is yielded as
            // a file and never descended into, like wax's ReadFile behavior.
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(e) if ignorable_io_error(&e) => continue,
                Err(e) => {
                    return Err(crate::WalkError::IO {
                        operation: "walk_recursive_all",
                        source: e,
                    });
                }
            };
            if file_type.is_dir() {
                if excluded(&path) || prune_nested_package(&path) {
                    continue;
                }
                yield_entry(&path, false, false)?;
                stack.push(path);
            } else {
                yield_entry(&path, file_type.is_file(), file_type.is_symlink())?;
            }
        }
    }
    Ok(())
}

enum TreeMatcher<'a> {
    Children,
    Glob(&'a Glob<'static>),
}

impl TreeMatcher<'_> {
    fn matches(&self, root: &Path, path: &Path) -> bool {
        match self {
            TreeMatcher::Glob(glob) => glob.is_match(path),
            TreeMatcher::Children => {
                let Ok(rest) = path.strip_prefix(root) else {
                    return false;
                };
                if rest.as_os_str().is_empty() {
                    return false;
                }
                rest.parent()
                    .is_none_or(|dirs| !dirs.as_os_str().as_encoded_bytes().contains(&b'\n'))
            }
        }
    }
}

fn prefix_crosses_symlink(prefix: &Path, walk_directory: &Path) -> bool {
    let mut current = prefix;
    while let Some(parent) = current.parent() {
        if current == walk_directory {
            break;
        }
        if parent.is_symlink() {
            return true;
        }
        current = parent;
    }
    false
}

struct TreeWalk<'a> {
    root: &'a Path,
    matcher: TreeMatcher<'a>,
    walk_type: WalkType,
    plain_exclusions: Vec<PlainExclusion>,
    ex_filter: &'a FilterAny,
}

impl TreeWalk<'_> {
    fn residue(&self, path: &Path) -> Option<EntryResidue> {
        if excluded_by_plain(&self.plain_exclusions, path) {
            return Some(EntryResidue::Tree);
        }
        self.ex_filter.residue_for_path(path)
    }

    fn wanted(&self, path: &Path, is_file_or_symlink: bool) -> bool {
        (self.walk_type != WalkType::Files || is_file_or_symlink)
            && self.matcher.matches(self.root, path)
    }

    fn walk(&self) -> Result<Vec<AbsoluteSystemPathBuf>, WalkError> {
        let mut found = Vec::new();
        // The walk root follows symlinks (walkdir's `follow_root_links`).
        let root_meta = match std::fs::metadata(self.root) {
            Ok(meta) => meta,
            Err(e) if ignorable_walk_error(&e) => return Ok(found),
            Err(e) => {
                return Err(crate::WalkError::IO {
                    operation: "walk",
                    source: e,
                });
            }
        };
        match self.residue(self.root) {
            Some(EntryResidue::Tree) => return Ok(found),
            Some(EntryResidue::File) => {}
            None => {
                if self.wanted(self.root, root_meta.is_file()) {
                    found.push(AbsoluteSystemPathBuf::try_from(self.root)?);
                }
            }
        }
        if root_meta.is_dir() {
            found.extend(self.walk_dir(self.root)?);
        }
        Ok(found)
    }

    fn walk_dir(&self, dir: &Path) -> Result<Vec<AbsoluteSystemPathBuf>, WalkError> {
        let mut found = Vec::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if ignorable_walk_error(&e) => return Ok(found),
            Err(e) => {
                return Err(crate::WalkError::IO {
                    operation: "walk_dir",
                    source: e,
                });
            }
        };
        let mut subdirs = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if ignorable_walk_error(&e) => continue,
                Err(e) => {
                    return Err(crate::WalkError::IO {
                        operation: "walk_dir",
                        source: e,
                    });
                }
            };
            // `file_type` does not follow symlinks: a symlink is matched as
            // a file and never descended into, like wax's ReadFile behavior.
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(e) if ignorable_walk_error(&e) => continue,
                Err(e) => {
                    return Err(crate::WalkError::IO {
                        operation: "walk_dir",
                        source: e,
                    });
                }
            };
            let path = entry.path();
            match self.residue(&path) {
                Some(EntryResidue::Tree) => continue,
                Some(EntryResidue::File) => {}
                None => {
                    if self.wanted(&path, file_type.is_file() || file_type.is_symlink()) {
                        found.push(AbsoluteSystemPathBuf::try_from(path.as_path())?);
                    }
                }
            }
            if file_type.is_dir() {
                subdirs.push(path);
            }
        }
        let nested: Vec<Result<Vec<AbsoluteSystemPathBuf>, WalkError>> = subdirs
            .par_iter()
            .map(|subdir| self.walk_dir(subdir))
            .collect();
        for subtree in nested {
            found.extend(subtree?);
        }
        Ok(found)
    }
}

fn ignorable_walk_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    )
}

#[tracing::instrument(skip_all)]
fn walk_glob(
    walk_type: WalkType,
    base_path_new: &Path,
    ex_filter: FilterAny,
    plain_exclusions: &[PlainExclusion],
    glob: &Glob<'static>,
    settings: Settings,
    link_bound: Option<&LinkBound>,
) -> Vec<Result<AbsoluteSystemPathBuf, WalkError>> {
    let behavior = if settings.follows_links() {
        WalkBehavior {
            link: LinkBehavior::ReadTarget,
            ..Default::default()
        }
    } else {
        WalkBehavior::default()
    };
    let iter = glob
        .walk_with_behavior(base_path_new, behavior)
        .not_any(ex_filter);
    let mut gate = link_bound.map(|bound| LinkGate::new(base_path_new, bound, &glob.to_string()));
    let record_link_cycles = gate.is_some();
    let mut unfollowed = Vec::new();
    // walkdir reports a link back to a directory the walk is inside as an
    // error.
    let visit_or_record_cycle =
        |entry: Result<wax::walk::GlobEntry, wax::walk::WalkError>| match entry {
            Err(error) if record_link_cycles && error.is_link_cycle() => error
                .path()
                .filter(|path| glob.is_match(*path))
                .map(|path| AbsoluteSystemPathBuf::try_from(path).map_err(Into::into)),
            entry => visit_file(walk_type, entry),
        };

    let filtered =
        settings.ignore_nested_packages || !plain_exclusions.is_empty() || gate.is_some();

    let mut results = if filtered {
        iter.filter_entry(|entry| {
            let path = entry.path();
            if excluded_by_plain(plain_exclusions, path) {
                return Some(EntryResidue::Tree);
            }
            if settings.ignore_nested_packages
                && path.is_dir()
                && path != base_path_new
                && path.join("package.json").exists()
            {
                return Some(EntryResidue::Tree);
            }
            if let Some(gate) = gate.as_mut()
                && entry.depth() > 0
                && entry.file_type().is_dir()
                && path.is_symlink()
            {
                match gate.classify(path) {
                    LinkUse::Follow => {}
                    LinkUse::Skip => return Some(EntryResidue::Tree),
                    LinkUse::YieldOnly => {
                        if glob.is_match(path) {
                            unfollowed.push(path.to_path_buf());
                        }
                        return Some(EntryResidue::Tree);
                    }
                }
            }

            None
        })
        .filter_map(visit_or_record_cycle)
        .collect::<Vec<_>>()
    } else {
        iter.filter_map(visit_or_record_cycle).collect::<Vec<_>>()
    };
    results.extend(
        unfollowed
            .into_iter()
            .map(|path| AbsoluteSystemPathBuf::try_from(path.as_path()).map_err(Into::into)),
    );
    results
}

enum LinkUse {
    Follow,
    YieldOnly,
    Skip,
}

struct LinkGate {
    base: PathBuf,
    bound: LinkBound,
    pattern: String,
    entered: HashSet<PathBuf>,
}

#[derive(Clone)]
enum LinkBound {
    AnyTarget,
    WithinBase(PathBuf),
}

impl LinkGate {
    fn new(base: &Path, bound: &LinkBound, pattern: &str) -> Self {
        Self {
            base: base.to_owned(),
            bound: bound.clone(),
            pattern: pattern.to_owned(),
            entered: HashSet::new(),
        }
    }

    fn classify(&mut self, link: &Path) -> LinkUse {
        if matches!(self.bound, LinkBound::WithinBase(_))
            && package_manager_link(&self.base, link)
            && !pattern_names_path(&self.pattern, link)
        {
            return LinkUse::Skip;
        }
        if self.enter(link) {
            LinkUse::Follow
        } else {
            LinkUse::YieldOnly
        }
    }

    fn enter(&mut self, link: &Path) -> bool {
        let Ok(target) = std::fs::canonicalize(link) else {
            return false;
        };
        if let LinkBound::WithinBase(root) = &self.bound
            && !target.strip_prefix(root).is_ok_and(|relative| {
                !relative.components().any(|component| {
                    component
                        .as_os_str()
                        .to_str()
                        .is_some_and(turbopath::is_git_metadata_component)
                })
            })
        {
            return false;
        }
        self.entered.insert(target)
    }
}

fn package_manager_link(base: &Path, link: &Path) -> bool {
    link.strip_prefix(base).is_ok_and(|relative| {
        relative
            .components()
            .any(|component| component.as_os_str() == "node_modules")
    })
}

fn pattern_names_path(pattern: &str, path: &Path) -> bool {
    let path = path.to_slash_lossy();
    let mut pattern_components = pattern.split('/');
    path.split('/').all(|component| {
        pattern_components
            .next()
            .and_then(literal_component)
            .is_some_and(|candidate| candidate == component)
    })
}

fn literal_component(component: &str) -> Option<String> {
    let mut literal = String::with_capacity(component.len());
    let mut chars = component.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => literal.push(chars.next()?),
            '*' | '?' | '[' | ']' | '{' | '}' | '<' | '>' | '$' | ',' | '(' | ')' => return None,
            _ => literal.push(character),
        }
    }
    Some(literal)
}

fn visit_file(
    walk_type: WalkType,
    entry: Result<wax::walk::GlobEntry, wax::walk::WalkError>,
) -> Option<Result<AbsoluteSystemPathBuf, WalkError>> {
    match entry {
        Ok(entry)
            if walk_type == WalkType::Files
                && !entry.file_type().is_file()
                && !entry.file_type().is_symlink() =>
        {
            None
        }
        Ok(entry) => Some(AbsoluteSystemPathBuf::try_from(entry.path()).map_err(|e| e.into())),
        Err(e) => {
            let io_err = std::io::Error::from(e);
            match io_err.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => None,
                _ => Some(Err(crate::WalkError::IO {
                    operation: "visit_file",
                    source: io_err,
                })),
            }
        }
    }
}

#[cfg(test)]
mod pattern_names_path_test {
    use std::path::Path;

    use super::pattern_names_path;

    #[test]
    fn test_literal_prefix_names_the_path() {
        let link = Path::new("/repo/packages/a/node_modules/@scope/dep");
        assert!(pattern_names_path(
            "/repo/packages/a/node_modules/@scope/dep",
            link
        ));
        assert!(pattern_names_path(
            "/repo/packages/a/node_modules/@scope/dep/src/**/*.txt",
            link
        ));
    }

    #[test]
    fn test_wildcards_do_not_name_the_path() {
        let link = Path::new("/repo/packages/a/node_modules/@scope/dep");
        for pattern in [
            "/repo/packages/*/node_modules/@scope/dep/**",
            "/repo/packages/a/**/dep/**",
            "/repo/packages/a/node_modules/{@scope,@other}/dep/**",
            "/repo/packages/a/node_modules/@s?ope/dep/**",
            "/repo/packages/a/node_modules/@scope/dep\\?/**",
        ] {
            assert!(!pattern_names_path(pattern, link), "{pattern}");
        }
    }

    #[test]
    fn test_escaped_components_are_literal() {
        assert!(pattern_names_path(
            "/C\\:/repo/node_modules/dep",
            Path::new("/C:/repo/node_modules/dep")
        ));
        assert!(pattern_names_path(
            "/repo/node_modules/\\*dep",
            Path::new("/repo/node_modules/*dep")
        ));
    }

    #[test]
    fn test_shorter_pattern_does_not_name_the_path() {
        assert!(!pattern_names_path(
            "/repo/packages/a/node_modules",
            Path::new("/repo/packages/a/node_modules/@scope/dep")
        ));
    }
}

#[cfg(test)]
mod classify_test {
    use std::path::PathBuf;

    use super::{SimplePattern, classify_simple_pattern};

    fn classify(pattern: &str) -> SimplePattern {
        classify_simple_pattern(pattern)
    }

    #[test]
    fn test_literals() {
        for pattern in [
            "/repo/package.json",
            "/repo/apps/docs 2.0/package.json",
            "/repo/.github/actions/package.json",
            "C:/repo/pkg/package.json",
            "/repo/a+b/x@y/pkg_1.tgz",
        ] {
            match classify(pattern) {
                SimplePattern::Literal(path) => assert_eq!(path, PathBuf::from(pattern)),
                _ => panic!("{pattern} should classify as literal"),
            }
        }
    }

    #[test]
    fn test_shallow() {
        match classify("/repo/packages/*/package.json") {
            SimplePattern::Shallow(prefix, suffix) => {
                assert_eq!(prefix, PathBuf::from("/repo/packages"));
                assert_eq!(suffix, PathBuf::from("package.json"));
            }
            _ => panic!("should classify as shallow"),
        }
        match classify("/repo/platform/kinds/*/hooks/package.json") {
            SimplePattern::Shallow(prefix, suffix) => {
                assert_eq!(prefix, PathBuf::from("/repo/platform/kinds"));
                assert_eq!(suffix, PathBuf::from("hooks/package.json"));
            }
            _ => panic!("should classify as shallow"),
        }
    }

    #[test]
    fn test_recursive_all_preserves_platform_roots() {
        match classify("C\\:/repo/src/**") {
            SimplePattern::RecursiveAll(prefix) => {
                assert_eq!(prefix, PathBuf::from("C:/repo/src"));
            }
            _ => panic!("escaped Windows drive should classify as recursive all"),
        }
        match classify("//server/share/repo/src/**") {
            SimplePattern::RecursiveAll(prefix) => {
                assert_eq!(prefix, PathBuf::from("//server/share/repo/src"));
            }
            _ => panic!("UNC path should classify as recursive all"),
        }
    }

    #[test]
    fn test_complex_falls_through_to_wax() {
        for pattern in [
            "/repo/packages/*",
            "/repo/*/x/*/package.json",
            "/repo/pkg-*/package.json",
            "/repo/packages/**/package.json",
            "*/package.json",
            "/repo/p?g/package.json",
            "/repo/p[ab]g/package.json",
            "/repo/{a,b}/package.json",
            "/repo/a\\*b/package.json",
            "/repo/<a:1,2>/package.json",
            "/repo/a!b/package.json",
            "/repo/pkg/",
            "",
        ] {
            assert!(
                matches!(classify(pattern), SimplePattern::Complex),
                "{pattern} should classify as complex"
            );
        }
    }
}

#[cfg(test)]
mod test {
    use std::{collections::HashSet, path::PathBuf, str::FromStr};

    use itertools::Itertools;
    use tempfile::TempDir;
    use test_case::test_case;
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

    use crate::{
        PatternSet, Settings, ValidatedGlob, WalkError, WalkType, add_doublestar_to_dir,
        deduplicate_recursive_all_prefixes, directory_inclusion_tree, escape_glob_literals,
        exact_input_tree, fix_glob_pattern, globwalk, needs_path_cleaning, walk_exclusion_patterns,
    };

    #[cfg(unix)]
    const ROOT: &str = "/";
    #[cfg(windows)]
    const ROOT: &str = "C:\\";
    #[cfg(unix)]
    const GLOB_ROOT: &str = "/";
    #[cfg(windows)]
    const GLOB_ROOT: &str = "C\\:/";

    #[test]
    fn glob_normalization_fast_path_matches_original_rewrites() {
        let collapse = regex::Regex::new(r"\*\*(?:/\*\*)+").unwrap();
        let suffix = regex::Regex::new(r"\*\*(?P<suffix>[^*/]+)").unwrap();
        let prefix = regex::Regex::new(r"(?P<prefix>[^*/]+)\*\*").unwrap();
        let check = |input: &str| {
            #[cfg(not(windows))]
            let normalized = std::borrow::Cow::Borrowed(input);
            #[cfg(windows)]
            let normalized = {
                use path_slash::PathExt;
                let converted = std::path::Path::new(input).to_slash().unwrap();
                if (input.ends_with('/') || input.ends_with('\\')) && !converted.ends_with('/') {
                    std::borrow::Cow::Owned(format!("{converted}/"))
                } else {
                    converted
                }
            };
            let first = collapse.replace(&normalized, "**");
            let second = suffix.replace(&first, "**/*$suffix");
            let expected = prefix.replace(&second, "$prefix*/**");
            assert_eq!(fix_glob_pattern(input), expected, "{input:?}");
        };
        for input in [
            "",
            "packages/*",
            "**/node_modules/**",
            "**//**",
            "***x",
            "x***",
            "**/**/**",
            "***/*/**",
            "é**猫",
            "**\n**",
            r"packages\**\src\*",
            "**{a,b}/[xy]/**",
            "a**/b**/**c",
            "packages/**/",
        ] {
            check(input);
        }
        let alphabet = ["*", "/", "a", "猫"];
        for len in 0..=7u32 {
            for mut code in 0..4usize.pow(len) {
                let mut input = String::new();
                for _ in 0..len {
                    input.push_str(alphabet[code % 4]);
                    code /= 4;
                }
                check(&input);
            }
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn test_fix_glob_pattern_returns_borrowed_when_no_change() {
        use std::borrow::Cow;
        let input = "packages/*/src/**/*.ts";
        let output = fix_glob_pattern(input);
        assert!(
            matches!(output, Cow::Borrowed(_)),
            "expected Cow::Borrowed for pattern that needs no modification"
        );
        assert!(std::ptr::eq(output.as_ref(), input));
    }

    #[test]
    fn test_fix_glob_pattern_returns_owned_when_changed() {
        use std::borrow::Cow;
        let input = "**/**";
        let output = fix_glob_pattern(input);
        assert!(
            matches!(output, Cow::Owned(_)),
            "expected Cow::Owned for pattern that needs modification"
        );
        assert_eq!(output.as_ref(), "**");
    }

    #[test_case("a/b/c/d", &["/e/../../../f"], &[], "a/b", None, None ; "can traverse beyond the root")]
    #[test_case("a/b/c/d/", &["/e/../../../f"], &[], "a/b", None, None ; "can handle slash-trailing base path")]
    #[test_case("a/b/c/d/", &["e/../../../f"], &[], "a/b", None, None ; "can handle no slash on glob")]
    #[test_case("a/b/c/d", &["e/../../../f"], &[], "a/b", None, None ; "can handle no slash on either")]
    #[test_case("a/b/c/d", &["/e/f/../g"], &[], "a/b/c/d", None, None ; "can handle no collapse")]
    #[test_case("a/b/c/d", &["./././../.."], &[], "a/b", None, None ; "can handle dot followed by dotdot")]
    #[test_case("a/b/c/d", &["**"], &["**/"], "a/b/c/d", None, Some(&["a/b/c/d/**"]) ; "can handle dot followed by dotdot and dot")]
    #[test_case("a/b/c", &["**"], &["d/"], "a/b/c", None, Some(&["a/b/c/d/**"]) ; "will exclude all subfolders")]
    #[test_case("a/b/c", &["**"], &["d"], "a/b/c", None, Some(&["a/b/c/d/**", "a/b/c/d"]) ; "will exclude all subfolders and file")]
    fn preprocess_paths_and_globs(
        base_path: &str,
        include: &[&str],
        exclude: &[&str],
        base_path_exp: &str,
        include_exp: Option<&[&str]>,
        exclude_exp: Option<&[&str]>,
    ) {
        let raw_path = format!("{ROOT}{base_path}");
        let base_path = AbsoluteSystemPathBuf::new(raw_path).unwrap();
        let include = include.iter().map(|s| s.to_string()).collect_vec();
        let exclude = exclude.iter().map(|s| s.to_string()).collect_vec();

        let (result_path, include, exclude) =
            super::preprocess_paths_and_globs(&base_path, &include, &exclude, false).unwrap();

        let expected = format!(
            "{}{}",
            ROOT,
            base_path_exp.replace('/', std::path::MAIN_SEPARATOR_STR)
        );
        assert_eq!(result_path.to_string_lossy(), expected);

        if let Some(include_exp) = include_exp {
            assert_eq!(
                include,
                include_exp
                    .iter()
                    .map(|s| format!("{GLOB_ROOT}{s}"))
                    .collect_vec()
                    .as_slice()
            );
        }

        if let Some(exclude_exp) = exclude_exp {
            assert_eq!(
                exclude,
                exclude_exp
                    .iter()
                    .map(|s| format!("{GLOB_ROOT}{s}"))
                    .collect_vec()
                    .as_slice()
            );
        }
    }

    #[test]
    fn bad_patterns_report_walk_error() {
        let invalid = [
            "[x-]", "[-x]", "[a-b-d]", "[a-b-x]", "[", "[^", "[^bc", "a[", "ad[", "ab{c,d}[",
            "a{,bc}",
        ];
        for pattern in invalid {
            assert!(
                matches!(
                    PatternSet::new(&[pattern], &[] as &[&str]).matcher(),
                    Err(WalkError::BadPattern(_, _))
                ),
                "matcher should reject {pattern:?}"
            );
        }

        let tmp = tempfile::TempDir::with_prefix("globwalk-bad-pattern").unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        for pattern in ["[x-]", "ab{c,d}[", "a{,bc}"] {
            let validated = ValidatedGlob::from_str(pattern).unwrap();
            assert!(
                matches!(
                    globwalk(&root, &[validated], &[], WalkType::All),
                    Err(WalkError::BadPattern(_, _))
                ),
                "globwalk should reject {pattern:?}"
            );
        }
    }

    #[test]
    fn glob_walk_syntax_matches_expected_paths() {
        use path_slash::PathExt as _;

        let tmp = tempfile::TempDir::with_prefix("globwalk-syntax").unwrap();
        let directories = ["a/b/c", "a/c", "abc", "axbxcxdxe/xxx", "axbxcxdxexxx", "b"];
        let files = [
            "a/abc",
            "a/b/c/d",
            "a/c/b",
            "abc/b",
            "abcd",
            "abcde",
            "abxbbxdbxebxczzx",
            "abxbbxdbxebxczzy",
            "axbxcxdxe/f",
            "axbxcxdxe/xxx/f",
            "axbxcxdxexxx/f",
            "axbxcxdxexxx/fff",
            "a☺b",
            "b/c",
            "c",
            "x",
            "xxx",
            "z",
            "α",
            "abc/【test】.txt",
        ];
        for dir in directories {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        for file in files {
            std::fs::File::create(tmp.path().join(file)).unwrap();
        }
        #[cfg(unix)]
        {
            std::fs::File::create(tmp.path().join("-")).unwrap();
            std::fs::File::create(tmp.path().join("]")).unwrap();
        }

        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let all_entries: Vec<String> = walkdir::WalkDir::new(tmp.path())
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.path() != tmp.path())
            .map(|entry| {
                entry
                    .path()
                    .strip_prefix(tmp.path())
                    .unwrap()
                    .to_slash()
                    .unwrap()
                    .into_owned()
            })
            .collect();

        let all_a_star: &[&str] = &[
            "a",
            "a/abc",
            "a/b",
            "a/b/c",
            "a/b/c/d",
            "a/c",
            "a/c/b",
            "abc",
            "abc/b",
            "abc/【test】.txt",
            "abcd",
            "abcde",
            "abxbbxdbxebxczzx",
            "abxbbxdbxebxczzy",
            "axbxcxdxe",
            "axbxcxdxe/f",
            "axbxcxdxe/xxx",
            "axbxcxdxe/xxx/f",
            "axbxcxdxexxx",
            "axbxcxdxexxx/f",
            "axbxcxdxexxx/fff",
            "a☺b",
        ];

        let cases: &[(&str, &[&str])] = &[
            ("a*/**", all_a_star),
            ("a**", all_a_star),
            (
                "**/*f",
                &[
                    "axbxcxdxe/f",
                    "axbxcxdxe/xxx/f",
                    "axbxcxdxexxx/f",
                    "axbxcxdxexxx/fff",
                ],
            ),
            (
                "**f",
                &[
                    "axbxcxdxe/f",
                    "axbxcxdxe/xxx/f",
                    "axbxcxdxexxx/f",
                    "axbxcxdxexxx/fff",
                ],
            ),
            ("abc", &["abc", "abc/b", "abc/【test】.txt"]),
            ("abc/**", &["abc", "abc/b", "abc/【test】.txt"]),
            ("**/abc", &["a/abc", "abc"]),
            ("*c", &["abc", "c"]),
            (
                "a*",
                &[
                    "a",
                    "abc",
                    "abcd",
                    "abcde",
                    "abxbbxdbxebxczzx",
                    "abxbbxdbxebxczzy",
                    "axbxcxdxe",
                    "axbxcxdxexxx",
                    "a☺b",
                ],
            ),
            ("a*/b", &["a/b", "abc/b"]),
            ("a*b*c*d*e*", &["abcde", "axbxcxdxe", "axbxcxdxexxx"]),
            ("a*b*c*d*e*/f", &["axbxcxdxe/f", "axbxcxdxexxx/f"]),
            ("a*b?c*x", &["abxbbxdbxebxczzx", "axbxcxdxexxx"]),
            ("ab[c]", &["abc"]),
            ("ab[b-d]", &["abc"]),
            ("ab[e-g]", &[]),
            ("a?b", &["a☺b"]),
            ("a[!a]b", &["a☺b"]),
            ("a???b", &[]),
            ("a[^a][^a][^a]b", &[]),
            ("a*b", &["a☺b"]),
            ("*x", &["abxbbxdbxebxczzx", "axbxcxdxexxx", "x", "xxx"]),
            ("[abc]", &["a", "b", "c"]),
            (
                "a/**",
                &["a", "a/abc", "a/b", "a/b/c", "a/b/c/d", "a/c", "a/c/b"],
            ),
            ("**/c", &["a/b/c", "a/c", "b/c", "c"]),
            ("a/**/b", &["a/b", "a/c/b"]),
            ("a/**/c", &["a/b/c", "a/c"]),
            ("a/**/d", &["a/b/c/d"]),
            ("a/b/c", &["a/b/c", "a/b/c/d"]),
            ("ab{c,d}", &["abc"]),
            (
                "ab{c,d,*}",
                &[
                    "abc",
                    "abcd",
                    "abcde",
                    "abxbbxdbxebxczzx",
                    "abxbbxdbxebxczzy",
                ],
            ),
            ("a/{b/c,c/b}", &["a/b/c", "a/c/b"]),
            ("{a/{b,c},abc}", &["a/b", "a/c", "abc"]),
            ("{a/ab*}", &["a/abc"]),
            ("a/*", &["a/abc", "a/b", "a/c"]),
            ("{a/*}", &["a/abc", "a/b", "a/c"]),
            ("{a/abc}", &["a/abc"]),
            ("{a/b,a/c}", &["a/b", "a/c"]),
            ("**/*.txt", &["abc/【test】.txt"]),
            ("**/【*", &["abc/【test】.txt"]),
            ("b/**/f", &[]),
            #[cfg(unix)]
            (r"a\*b", &[]),
            #[cfg(unix)]
            (r"[\]a]", &["]", "a"]),
            #[cfg(unix)]
            (r"[\-]", &["-"]),
            #[cfg(unix)]
            (r"[x\-]", &["-", "x"]),
            #[cfg(unix)]
            (r"[\-x]", &["-", "x"]),
            #[cfg(unix)]
            (r"a/\**", &[]),
            #[cfg(unix)]
            (r"a/\[*\]", &[]),
        ];

        for &(pattern, expected) in cases {
            let expected: HashSet<String> = expected.iter().map(|s| (*s).to_owned()).collect();
            let validated = ValidatedGlob::from_str(pattern).unwrap();
            let walked: HashSet<String> = globwalk(&root, &[validated], &[], WalkType::All)
                .unwrap()
                .into_iter()
                .map(|path| {
                    path.as_std_path()
                        .strip_prefix(tmp.path())
                        .unwrap()
                        .to_slash()
                        .unwrap()
                        .into_owned()
                })
                .collect();
            let matcher = PatternSet::new(&[pattern], &[] as &[&str])
                .matcher()
                .unwrap();
            let matched: HashSet<String> = all_entries
                .iter()
                .filter(|rel| matcher.is_match(rel.as_str()))
                .cloned()
                .collect();

            assert_eq!(walked, expected, "walk mismatch for {pattern:?}");
            assert_eq!(matched, expected, "matcher mismatch for {pattern:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unfollowed_symlinks_match_entry_not_target() {
        use path_slash::PathExt as _;

        let tmp = tempfile::TempDir::with_prefix("globwalk-symlink-syntax").unwrap();
        std::fs::create_dir_all(tmp.path().join("a/b/c")).unwrap();
        std::fs::create_dir_all(tmp.path().join("b")).unwrap();
        std::fs::create_dir_all(tmp.path().join("target")).unwrap();
        std::fs::File::create(tmp.path().join("a/b/c/d")).unwrap();
        std::fs::File::create(tmp.path().join("target/f")).unwrap();
        std::os::unix::fs::symlink("../target/", tmp.path().join("b/symlink-dir")).unwrap();
        std::os::unix::fs::symlink(
            "/tmp/nonexistant-file-20160902155705",
            tmp.path().join("broken-symlink"),
        )
        .unwrap();
        std::os::unix::fs::symlink("a/b", tmp.path().join("working-symlink")).unwrap();

        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        for (pattern, expected) in [
            ("broken-symlink", &["broken-symlink"][..]),
            ("working-symlink/c/*", &[]),
            ("working-sym*/*", &[]),
            ("b/**/f", &[]),
        ] {
            let validated = ValidatedGlob::from_str(pattern).unwrap();
            let walked: HashSet<String> = globwalk(&root, &[validated], &[], WalkType::All)
                .unwrap()
                .into_iter()
                .map(|path| {
                    path.as_std_path()
                        .strip_prefix(tmp.path())
                        .unwrap()
                        .to_slash()
                        .unwrap()
                        .into_owned()
                })
                .collect();
            let expected: HashSet<String> = expected.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(walked, expected, "{pattern:?}");
        }
    }

    #[test]
    fn ignore_nested_packages_skips_nested_workspaces() {
        let dir = setup_files(&[
            "/external/file.txt",
            "/repos/some-app/package.json",
            "/repos/some-app/index.js",
            "/repos/some-app/just-a-dir/index.js",
            "/repos/some-app/packages/xzibit/package.json",
            "/repos/some-app/packages/xzibit/index.js",
            "/repos/some-app/packages/colors/package.json",
            "/repos/some-app/packages/colors/index.js",
        ]);
        let path = AbsoluteSystemPathBuf::try_from(dir.path().join("repos/some-app")).unwrap();
        let include = [ValidatedGlob::from_str("**/*.js").unwrap()];
        let expected: Vec<String> = [
            "repos/some-app/index.js",
            "repos/some-app/just-a-dir/index.js",
        ]
        .into_iter()
        .map(|p| p.replace('/', std::path::MAIN_SEPARATOR_STR))
        .sorted()
        .collect();

        for walk_type in [WalkType::Files, WalkType::All] {
            let actual = super::globwalk_with_settings(
                &path,
                &include,
                &[],
                walk_type,
                Settings::default().ignore_nested_packages(),
            )
            .unwrap()
            .into_iter()
            .map(|p| p.as_path().strip_prefix(dir.path()).unwrap().to_string())
            .sorted()
            .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{walk_type:?}");
        }
    }

    #[test_case(&[
            "/repos/spanish-inquisition/index.html",
            "/repos/some-app/dist/index.html",
            "/repos/some-app/dist/js/index.js",
            "/repos/some-app/dist/js/lib.js",
            "/repos/some-app/dist/js/node_modules/browserify.js",
        ],
        "/repos/some-app/",
        &["../spanish-inquisition/**", "dist/**"],
        &[],
        &[
            "/repos/some-app/dist",
            "/repos/some-app/dist/index.html",
            "/repos/some-app/dist/js",
            "/repos/some-app/dist/js/index.js",
            "/repos/some-app/dist/js/lib.js",
            "/repos/some-app/dist/js/node_modules",
            "/repos/some-app/dist/js/node_modules/browserify.js",
            "/repos/spanish-inquisition",
            "/repos/spanish-inquisition/index.html",
        ],
        &[
            "/repos/spanish-inquisition/index.html",
            "/repos/some-app/dist/index.html",
            "/repos/some-app/dist/js/index.js",
            "/repos/some-app/dist/js/lib.js",
            "/repos/some-app/dist/js/node_modules/browserify.js",
        ]
        ; "parent traversal includes files outside the starting directory"
    )]
    #[test_case(
        &[
            "/repos/spanish-inquisition/index.html",
            "/repos/some-app/dist/index.html",
            "/repos/some-app/dist/js/index.js",
            "/repos/some-app/dist/js/lib.js",
            "/repos/some-app/dist/js/node_modules/browserify.js",
        ],
        "/repos/some-app/",
        &["**/../../spanish-inquisition/**"],
        &[],
        &[
            "/repos/spanish-inquisition",
            "/repos/spanish-inquisition/index.html",
        ],
        &["/repos/spanish-inquisition/index.html"]
        ; "globstar parent traversal includes the matching parent path"
    )]
    fn glob_walk_parent_traversal(
        files: &[&str],
        base_path: &str,
        include: &[&str],
        exclude: &[&str],
        expected: &[&str],
        expected_files: &[&str],
    ) {
        let dir = setup_files(files);
        let base_path = base_path.trim_start_matches('/');
        let path = AbsoluteSystemPathBuf::try_from(dir.path().join(base_path)).unwrap();
        let include: Vec<_> = include
            .iter()
            .map(|pattern| ValidatedGlob::from_str(pattern).expect("valid inputs"))
            .collect();
        let exclude: Vec<_> = exclude
            .iter()
            .map(|pattern| ValidatedGlob::from_str(pattern).expect("valid inputs"))
            .collect();

        for (walk_type, expected) in [
            (crate::WalkType::Files, expected_files),
            (crate::WalkType::All, expected),
        ] {
            let success = super::globwalk(&path, &include, &exclude, walk_type).unwrap();
            let success = success
                .iter()
                .map(|path| path.as_path().strip_prefix(dir.path()).unwrap().as_str())
                .sorted()
                .collect::<Vec<_>>();

            let expected = expected
                .iter()
                .map(|path| {
                    path.trim_start_matches('/')
                        .replace('/', std::path::MAIN_SEPARATOR_STR)
                })
                .sorted()
                .collect::<Vec<_>>();

            assert_eq!(
                success, expected,
                "\n\n{walk_type:?}: expected \n{expected:#?} but got \n{success:#?}"
            );
        }
    }

    fn setup_files(files: &[&str]) -> tempfile::TempDir {
        setup_files_with_prefix("globwalk", files)
    }

    fn setup_files_with_prefix(prefix: &str, files: &[&str]) -> tempfile::TempDir {
        let tmp = tempfile::TempDir::with_prefix(prefix).unwrap();
        for file in files {
            let file = file.trim_start_matches('/');
            let path = tmp.path().join(file);
            let parent = path.parent().unwrap();
            std::fs::create_dir_all(parent)
                .unwrap_or_else(|_| panic!("failed to create {parent:?}"));
            std::fs::File::create(path).unwrap();
        }
        tmp
    }

    #[test]
    fn test_directory_traversal() {
        let files = &["root-file", "child/some-file"];
        let tmp = setup_files(files);
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let child = root.join_component("child");
        let include = &[ValidatedGlob::from_str("../*-file").unwrap()];
        let exclude = &[];
        let iter = globwalk(&child, include, exclude, WalkType::Files)
            .unwrap()
            .into_iter();
        let results = iter
            .map(|entry| root.anchor(entry).unwrap().to_string())
            .collect::<Vec<_>>();
        let expected = vec!["root-file".to_string()];
        assert_eq!(results, expected);
    }

    #[test]
    fn recursive_all_preserves_folders_walk_behavior() {
        let tmp = setup_files(&["src/file.txt", "src/nested/file.txt"]);
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let include = [ValidatedGlob::from_str("src/**").unwrap()];

        let paths: HashSet<String> = globwalk(&root, &include, &[], WalkType::Folders)
            .unwrap()
            .into_iter()
            .map(|path| root.anchor(path).unwrap().to_string())
            .collect();

        let expected = HashSet::from_iter([
            "src".replace('/', std::path::MAIN_SEPARATOR_STR),
            "src/file.txt".replace('/', std::path::MAIN_SEPARATOR_STR),
            "src/nested".replace('/', std::path::MAIN_SEPARATOR_STR),
            "src/nested/file.txt".replace('/', std::path::MAIN_SEPARATOR_STR),
        ]);
        assert_eq!(paths, expected);
    }

    #[cfg(unix)]
    #[test]
    fn recursive_all_does_not_yield_special_files() {
        use std::os::unix::net::UnixDatagram;

        let tmp = setup_files(&["src/file.txt"]);
        UnixDatagram::bind(tmp.path().join("src/socket")).unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let include = [ValidatedGlob::from_str("src/**").unwrap()];

        let paths: HashSet<String> = globwalk(&root, &include, &[], WalkType::Files)
            .unwrap()
            .into_iter()
            .map(|path| root.anchor(path).unwrap().to_string())
            .collect();

        assert_eq!(paths, HashSet::from(["src/file.txt".to_owned()]));
    }

    #[test]
    fn recursive_all_prefixes_are_deduplicated() {
        let mut prefixes = vec![
            PathBuf::from("src"),
            PathBuf::from("src"),
            PathBuf::from("other"),
            PathBuf::from("src"),
        ];

        deduplicate_recursive_all_prefixes(&mut prefixes);

        assert_eq!(prefixes, vec![PathBuf::from("src"), PathBuf::from("other")]);
    }

    #[test]
    fn duplicate_recursive_all_patterns_match_a_single_walk() {
        let tmp = setup_files(&["src/file.txt", "src/nested/file.txt"]);
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let single = [ValidatedGlob::from_str("src/**").unwrap()];
        let repeated = [
            ValidatedGlob::from_str("src/**").unwrap(),
            ValidatedGlob::from_str("src/**").unwrap(),
            ValidatedGlob::from_str("src/**").unwrap(),
        ];

        let single_paths: HashSet<String> = globwalk(&root, &single, &[], WalkType::Files)
            .unwrap()
            .into_iter()
            .map(|path| root.anchor(path).unwrap().to_string())
            .collect();
        let repeated_paths: HashSet<String> = globwalk(&root, &repeated, &[], WalkType::Files)
            .unwrap()
            .into_iter()
            .map(|path| root.anchor(path).unwrap().to_string())
            .collect();

        assert_eq!(single_paths, repeated_paths);
    }

    #[test]
    #[cfg(not(windows))] // Windows doesn't support ':' at all, so just test not-Windows for correct
    // behavior
    fn test_weird_filenames() {
        let files = &[
            "apps/foo",
            "apps/foo:bar",
            "apps/foo::bar",
            "apps/foo\\:bar",
        ];
        let tmp = setup_files(files);
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let include = ["apps/*:bar"]
            .into_iter()
            .map(ValidatedGlob::from_str)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let exclude = &[];
        let iter = globwalk(&root, &include, exclude, WalkType::Files).unwrap();
        let paths = iter
            .into_iter()
            .map(|path| {
                let relative = root.anchor(path).unwrap();
                relative.to_string()
            })
            .collect::<HashSet<_>>();
        let expected: HashSet<String> = HashSet::from_iter([
            "apps/foo:bar".to_string(),
            "apps/foo::bar".to_string(),
            "apps/foo\\:bar".to_string(),
        ]);
        assert_eq!(paths, expected);
    }

    #[test]
    fn test_base_with_brackets() {
        let files = &["foo", "bar", "baz"];
        let tmp = setup_files_with_prefix("[path]", files);
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let patterns = PatternSet::new(&["ba*"], &[] as &[&str]);
        let matcher = patterns.matcher().unwrap();
        let walked: HashSet<String> = patterns
            .walk(&root, WalkType::Files, Settings::default())
            .unwrap()
            .into_iter()
            .map(|path| root.anchor(path).unwrap().to_string())
            .collect();
        let matched: HashSet<String> = files
            .iter()
            .filter(|file| matcher.is_match(**file))
            .map(|file| (*file).to_owned())
            .collect();
        let expected: HashSet<String> = HashSet::from_iter(["bar".to_string(), "baz".to_string()]);
        assert_eq!(walked, expected);
        assert_eq!(matched, expected);
    }

    #[test]
    fn test_escape_glob_literals() {
        assert_eq!(
            escape_glob_literals("?*$:<>()[]{},"),
            r"\?\*\$\:\<\>\(\)\[\]\{\}\,"
        );
    }

    #[test_case("**/*.ts", false ; "simple glob no cleaning")]
    #[test_case("src/lib.rs", false ; "simple path no cleaning")]
    #[test_case("a/b/c", false ; "multi segment no cleaning")]
    #[test_case("./a/b", true ; "leading dot segment")]
    #[test_case("a/./b", true ; "middle dot segment")]
    #[test_case("a/b/.", true ; "trailing dot segment")]
    #[test_case("../a/b", true ; "leading dotdot segment")]
    #[test_case("a/../b", true ; "middle dotdot segment")]
    #[test_case("a/b/..", true ; "trailing dotdot segment")]
    #[test_case(".", true ; "just dot")]
    #[test_case("..", true ; "just dotdot")]
    #[test_case(".hidden", false ; "hidden file not a dot segment")]
    #[test_case("a/.hidden/b", false ; "hidden dir not a dot segment")]
    #[test_case("..hidden", false ; "dotdot prefix not a segment")]
    #[test_case("a/..hidden", false ; "dotdot prefix in middle not a segment")]
    #[test_case("a.b/c.d", false ; "dots in names not segments")]
    #[test_case("a/b./c", false ; "trailing dot in name not a segment")]
    #[test_case("a/b../c", false ; "trailing dotdot in name not a segment")]
    fn test_needs_path_cleaning(input: &str, expected: bool) {
        assert_eq!(
            needs_path_cleaning(input),
            expected,
            "needs_path_cleaning({input:?}) should be {expected}"
        );
    }

    #[test]
    fn test_add_double_star() {
        let tmpdir = TempDir::with_prefix("doublestar").unwrap();
        let base = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        base.join_component("dir").create_dir_all().unwrap();
        base.join_component("file")
            .create_with_contents(b"bar")
            .unwrap();

        for (input, expected) in [
            ("file", "file"),
            ("dir", "dir/**"),
            ("dir/", "dir/**"),
            ("d[i1]r", "d[i1]r"),
        ] {
            let mut glob = input.to_owned();
            add_doublestar_to_dir(base, &mut glob, false);
            assert_eq!(glob, expected, "{input:?}");
        }
    }

    #[test_case("pkg/dir", Some("pkg/dir/**") ; "directory")]
    #[test_case("pkg/dir/", Some("pkg/dir/**") ; "trailing slash")]
    #[test_case("", Some("**") ; "root")]
    #[test_case(".", Some("**") ; "dot root")]
    #[test_case("./", Some("**") ; "dot root slash")]
    #[test_case("pkg/*.ts", None ; "wildcard")]
    #[test_case("pkg/[ab]", None ; "class")]
    #[test_case("pkg/{a,b}", None ; "alternative")]
    #[test_case("pkg/$x", None ; "dollar")]
    #[test_case(r"pkg/a\:b", None ; "escaped colon")]
    fn test_directory_inclusion_tree(glob: &str, expected: Option<&str>) {
        assert_eq!(directory_inclusion_tree(glob).as_deref(), expected);
    }

    #[test_case("pkg/dist", &["pkg/dist/**", "pkg/dist"] ; "path")]
    #[test_case("pkg/dist/", &["pkg/dist/**"] ; "trailing slash")]
    #[test_case("pkg/**", &["pkg/**"] ; "already a tree")]
    #[test_case("pkg/**/", &["pkg/**"] ; "tree with trailing slash")]
    #[test_case("**/*.log", &["**/*.log/**", "**/*.log"] ; "glob")]
    #[test_case("", &["**"] ; "root")]
    #[test_case(".", &["**"] ; "dot root")]
    #[test_case("**", &["**"] ; "everything")]
    fn test_walk_exclusion_patterns(glob: &str, expected: &[&str]) {
        assert_eq!(walk_exclusion_patterns(glob), expected);
    }

    #[test_case("pkg/x", Some("pkg/x/**") ; "path")]
    #[test_case("pkg/x/", Some("pkg/x/**") ; "trailing slash")]
    #[test_case("**/nested", Some("**/nested/**") ; "glob")]
    #[test_case("", Some("**") ; "root")]
    #[test_case(".", Some("./**") ; "dot root keeps its dot")]
    #[test_case("**", None ; "everything")]
    #[test_case("**/", None ; "everything with trailing slash")]
    #[test_case("pkg/**", None ; "already a tree")]
    fn test_exact_input_tree(glob: &str, expected: Option<&str>) {
        assert_eq!(exact_input_tree(glob).as_deref(), expected);
    }

    // Regression tests for https://github.com/vercel/turborepo/issues/2517
    // Workspace packages behind symlinked directories must be discoverable.
    #[cfg(unix)]
    mod symlink_discovery {
        use std::{collections::HashSet, str::FromStr};

        use turbopath::AbsoluteSystemPathBuf;

        use crate::{Settings, ValidatedGlob, WalkType, globwalk, globwalk_with_settings};

        fn setup_symlinked_workspace() -> tempfile::TempDir {
            let tmp = tempfile::TempDir::with_prefix("symlink-discovery").unwrap();
            let root = tmp.path();

            std::fs::create_dir_all(root.join("apps/web")).unwrap();
            std::fs::File::create(root.join("apps/web/package.json")).unwrap();

            std::fs::create_dir_all(root.join("external/widget-a")).unwrap();
            std::fs::File::create(root.join("external/widget-a/package.json")).unwrap();

            std::fs::create_dir_all(root.join("external/nested/deep-pkg")).unwrap();
            std::fs::File::create(root.join("external/nested/deep-pkg/package.json")).unwrap();

            std::fs::create_dir_all(root.join("widgets")).unwrap();
            std::os::unix::fs::symlink("../external/widget-a", root.join("widgets/widget-a"))
                .unwrap();

            std::fs::create_dir_all(root.join("packages")).unwrap();
            std::os::unix::fs::symlink("../external/nested", root.join("packages/nested")).unwrap();

            tmp
        }

        #[test]
        fn shallow_wildcard_finds_symlinked_package() {
            let tmp = setup_symlinked_workspace();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

            let include = ["widgets/*/package.json"]
                .into_iter()
                .map(ValidatedGlob::from_str)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let exclude: &[ValidatedGlob] = &[];

            let results = globwalk_with_settings(
                &root,
                &include,
                exclude,
                WalkType::Files,
                Settings::default().follow_links(),
            )
            .unwrap();

            let paths: HashSet<String> = results
                .into_iter()
                .map(|p| root.anchor(p).unwrap().to_string())
                .collect();

            let expected: HashSet<String> = HashSet::from_iter([
                "widgets/widget-a/package.json".replace('/', std::path::MAIN_SEPARATOR_STR)
            ]);
            assert_eq!(paths, expected);
        }

        #[test]
        fn doublestar_finds_symlinked_package() {
            let tmp = setup_symlinked_workspace();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

            let include = ["packages/**/package.json"]
                .into_iter()
                .map(ValidatedGlob::from_str)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let exclude: &[ValidatedGlob] = &[];

            let results = globwalk_with_settings(
                &root,
                &include,
                exclude,
                WalkType::Files,
                Settings::default().follow_links(),
            )
            .unwrap();

            let paths: HashSet<String> = results
                .into_iter()
                .map(|p| root.anchor(p).unwrap().to_string())
                .collect();

            assert!(
                paths.contains(
                    &"packages/nested/deep-pkg/package.json"
                        .replace('/', std::path::MAIN_SEPARATOR_STR)
                ),
                "expected to find package.json behind symlinked dir via **, got: {paths:?}"
            );
        }

        #[test]
        fn doublestar_without_follow_links_misses_symlinked_package() {
            let tmp = setup_symlinked_workspace();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

            let include = ["packages/**/package.json"]
                .into_iter()
                .map(ValidatedGlob::from_str)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let exclude: &[ValidatedGlob] = &[];

            let results = globwalk(&root, &include, exclude, WalkType::Files).unwrap();

            let paths: HashSet<String> = results
                .into_iter()
                .map(|p| root.anchor(p).unwrap().to_string())
                .collect();

            assert!(
                !paths.contains(
                    &"packages/nested/deep-pkg/package.json"
                        .replace('/', std::path::MAIN_SEPARATOR_STR)
                ),
                "default globwalk should NOT follow symlinks into dirs, got: {paths:?}"
            );
        }

        #[test]
        fn trailing_doublestar_with_follow_links_finds_symlinked_files() {
            let tmp = setup_symlinked_workspace();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

            let include = ["packages/**"]
                .into_iter()
                .map(ValidatedGlob::from_str)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let exclude: &[ValidatedGlob] = &[];

            let results = globwalk_with_settings(
                &root,
                &include,
                exclude,
                WalkType::Files,
                Settings::default().follow_links(),
            )
            .unwrap();

            let paths: HashSet<String> = results
                .into_iter()
                .map(|p| root.anchor(p).unwrap().to_string())
                .collect();

            assert!(
                paths.contains(
                    &"packages/nested/deep-pkg/package.json"
                        .replace('/', std::path::MAIN_SEPARATOR_STR)
                ),
                "packages/** with follow_links should find files behind symlinked dirs, got: \
                 {paths:?}"
            );
        }

        #[test]
        fn trailing_doublestar_without_follow_links_yields_symlink_as_file() {
            let tmp = setup_symlinked_workspace();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

            let include = ["packages/**"]
                .into_iter()
                .map(ValidatedGlob::from_str)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let exclude: &[ValidatedGlob] = &[];

            let results = globwalk(&root, &include, exclude, WalkType::Files).unwrap();

            let paths: HashSet<String> = results
                .into_iter()
                .map(|p| root.anchor(p).unwrap().to_string())
                .collect();

            let symlink_entry = "packages/nested".replace('/', std::path::MAIN_SEPARATOR_STR);
            let behind_symlink =
                "packages/nested/deep-pkg/package.json".replace('/', std::path::MAIN_SEPARATOR_STR);
            assert!(
                paths.contains(&symlink_entry),
                "symlink itself should be yielded as a file, got: {paths:?}"
            );
            assert!(
                !paths.contains(&behind_symlink),
                "fast path must not descend into symlinked dirs by default, got: {paths:?}"
            );
        }

        #[test]
        fn mixed_real_and_symlinked_packages() {
            let tmp = setup_symlinked_workspace();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();

            let include = ["apps/*/package.json", "widgets/*/package.json"]
                .into_iter()
                .map(ValidatedGlob::from_str)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let exclude: &[ValidatedGlob] = &[];

            let results = globwalk_with_settings(
                &root,
                &include,
                exclude,
                WalkType::Files,
                Settings::default().follow_links(),
            )
            .unwrap();

            let paths: HashSet<String> = results
                .into_iter()
                .map(|p| root.anchor(p).unwrap().to_string())
                .collect();

            let expected: HashSet<String> = HashSet::from_iter([
                "apps/web/package.json".replace('/', std::path::MAIN_SEPARATOR_STR),
                "widgets/widget-a/package.json".replace('/', std::path::MAIN_SEPARATOR_STR),
            ]);
            assert_eq!(paths, expected);
        }

        #[test]
        fn broken_dir_symlink_does_not_crash() {
            let tmp = tempfile::TempDir::with_prefix("broken-symlink").unwrap();
            let root = tmp.path();

            std::fs::create_dir_all(root.join("packages")).unwrap();
            std::os::unix::fs::symlink("../nonexistent-dir", root.join("packages/broken-pkg"))
                .unwrap();

            let root = AbsoluteSystemPathBuf::try_from(root).unwrap();
            let include = ["packages/*/package.json"]
                .into_iter()
                .map(ValidatedGlob::from_str)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let exclude: &[ValidatedGlob] = &[];

            let results = globwalk_with_settings(
                &root,
                &include,
                exclude,
                WalkType::Files,
                Settings::default().follow_links(),
            )
            .unwrap();

            assert!(results.is_empty(), "broken symlink should yield no results");
        }

        #[test]
        fn symlink_cycle_handled_gracefully() {
            let tmp = tempfile::TempDir::with_prefix("cycle-symlink").unwrap();
            let root = tmp.path();

            std::fs::create_dir_all(root.join("packages/real-pkg")).unwrap();
            std::fs::File::create(root.join("packages/real-pkg/package.json")).unwrap();

            std::os::unix::fs::symlink("..", root.join("packages/loop")).unwrap();

            let root = AbsoluteSystemPathBuf::try_from(root).unwrap();
            let include = ["packages/**/package.json"]
                .into_iter()
                .map(ValidatedGlob::from_str)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let exclude: &[ValidatedGlob] = &[];

            let result = globwalk_with_settings(
                &root,
                &include,
                exclude,
                WalkType::Files,
                Settings::default().follow_links(),
            );

            if let Ok(paths) = result {
                let found: Vec<String> = paths
                    .into_iter()
                    .map(|p: AbsoluteSystemPathBuf| root.anchor(p).unwrap().to_string())
                    .collect();
                assert!(
                    found.contains(
                        &"packages/real-pkg/package.json"
                            .replace('/', std::path::MAIN_SEPARATOR_STR)
                    ),
                    "should still find the real package despite cycle, got: {found:?}"
                );
            }
        }

        #[test]
        fn aliases_with_different_matching_contexts_remain_discoverable() {
            for (pattern, exclusion, manifest, expected) in [
                (
                    "packages/[bz]/**/package.json",
                    None,
                    "package.json",
                    "packages/b/package.json",
                ),
                (
                    "packages/**/b/**/package.json",
                    None,
                    "package.json",
                    "packages/b/package.json",
                ),
                (
                    "packages/**/package.json",
                    Some("packages/a/nested"),
                    "nested/package.json",
                    "packages/b/nested/package.json",
                ),
            ] {
                let tmp = tempfile::TempDir::new().unwrap();
                let root = tmp.path();
                let manifest = root.join("target").join(manifest);
                std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
                std::fs::File::create(manifest).unwrap();
                std::fs::create_dir_all(root.join("packages")).unwrap();
                for alias in ["a", "b"] {
                    std::os::unix::fs::symlink("../target", root.join("packages").join(alias))
                        .unwrap();
                }
                let root = AbsoluteSystemPathBuf::try_from(root).unwrap();
                let include = [ValidatedGlob::from_str(pattern).unwrap()];
                let exclude = exclusion
                    .map(|pattern| ValidatedGlob::from_str(pattern).unwrap())
                    .into_iter()
                    .collect::<Vec<_>>();
                let results = globwalk_with_settings(
                    &root,
                    &include,
                    &exclude,
                    WalkType::Files,
                    Settings::default().follow_links(),
                )
                .unwrap();
                let expected_path = root.join_components(&expected.split('/').collect::<Vec<_>>());
                assert!(
                    results.contains(&expected_path),
                    "missing {expected} for {pattern} excluding {exclusion:?}: {results:?}"
                );
            }
        }

        #[test]
        fn shared_symlink_targets_are_entered_once() {
            const DEPTH: usize = 12;
            let tmp = tempfile::TempDir::with_prefix("symlink-diamond").unwrap();
            let root = tmp.path();
            let level = |index: usize| root.join(format!("graph/l{index}"));
            for index in 0..=DEPTH {
                std::fs::create_dir_all(level(index)).unwrap();
            }
            std::fs::File::create(level(DEPTH).join("package.json")).unwrap();
            for index in 0..DEPTH {
                let target = format!("../l{}", index + 1);
                std::os::unix::fs::symlink(&target, level(index).join("x")).unwrap();
                std::os::unix::fs::symlink(&target, level(index).join("y")).unwrap();
            }
            std::fs::create_dir_all(root.join("packages")).unwrap();
            std::os::unix::fs::symlink("../graph/l0", root.join("packages/entry")).unwrap();

            let root = AbsoluteSystemPathBuf::try_from(root).unwrap();
            let include = ["packages/**/package.json"]
                .into_iter()
                .map(ValidatedGlob::from_str)
                .collect::<Result<Vec<_>, _>>()
                .unwrap();

            let results = globwalk_with_settings(
                &root,
                &include,
                &[],
                WalkType::Files,
                Settings::default().follow_links(),
            )
            .unwrap();

            assert_eq!(results.len(), 1, "found {} paths", results.len());
        }
    }
}

#[cfg(test)]
mod combine_test {
    use std::str::FromStr;

    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

    use super::{ValidatedGlob, WalkType, compile_complex_globs, globwalk, tree_walk_split};

    #[test]
    fn test_tree_walk_split() {
        assert_eq!(
            tree_walk_split("/repo/packages/app-store/**/api/**"),
            Some(("/repo/packages/app-store", "**/api/**"))
        );
        assert_eq!(
            tree_walk_split("/repo/src/**/*.ts"),
            Some(("/repo/src", "**/*.ts"))
        );
        assert_eq!(
            tree_walk_split("C\\:/repo/src/**/*.ts"),
            Some(("C\\:/repo/src", "**/*.ts"))
        );
        assert_eq!(tree_walk_split("/repo/*/src/**"), None);
        assert_eq!(tree_walk_split("/repo/src/*.ts"), None);
        assert_eq!(tree_walk_split("/repo/a{b,c}/**"), None);
        assert_eq!(tree_walk_split("/repo/src/**/a,b.ts"), None);
        assert_eq!(tree_walk_split("/repo/sr?c/**/*.ts"), None);
        assert_eq!(tree_walk_split("/repo/s\\*rc/**/*.ts"), None);
        assert_eq!(tree_walk_split("/**/foo"), None);
        assert_eq!(tree_walk_split("/repo/src/foo.ts"), None);
    }

    #[test]
    fn malformed_patterns_are_not_healed_by_merging() {
        let err = compile_complex_globs(vec![
            "/repo/src/**/[".to_owned(),
            "/repo/src/**/]x".to_owned(),
            "/repo/src/**/z".to_owned(),
        ])
        .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("/repo/src/**/[") || message.contains("/repo/src/**/]x"),
            "error should reference a malformed original pattern: {err}"
        );
    }

    #[test]
    fn same_prefix_tree_patterns_compile_to_one_glob() {
        let compiled = compile_complex_globs(vec![
            "/repo/packages/app-store/**/api/**".to_owned(),
            "/repo/packages/app-store/**/components/**".to_owned(),
            "/repo/packages/app-store/**/config.json".to_owned(),
            "/repo/packages/app-store/**/static/**/*".to_owned(),
            "/repo/src/**/*.ts".to_owned(),
            "/repo/src/**/*.tsx".to_owned(),
            "/repo/*/mixed/**".to_owned(),
        ])
        .unwrap();
        assert_eq!(compiled.len(), 3);
    }

    fn setup_files(files: &[&str]) -> tempfile::TempDir {
        let tmp = tempfile::TempDir::with_prefix("globwalk-combine").unwrap();
        for file in files {
            let path = tmp.path().join(file.trim_start_matches('/'));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::File::create(path).unwrap();
        }
        tmp
    }

    fn walk(
        root: &AbsoluteSystemPathBuf,
        include: &[&str],
        exclude: &[&str],
        walk_type: WalkType,
    ) -> Vec<String> {
        let include = include
            .iter()
            .map(|s| ValidatedGlob::from_str(s).unwrap())
            .collect::<Vec<_>>();
        let exclude = exclude
            .iter()
            .map(|s| ValidatedGlob::from_str(s).unwrap())
            .collect::<Vec<_>>();
        let mut results = globwalk(root, &include, &exclude, walk_type)
            .unwrap()
            .into_iter()
            .map(|path| {
                AnchoredSystemPathBuf::relative_path_between(root, &path)
                    .to_unix()
                    .to_string()
            })
            .collect::<Vec<_>>();
        results.sort();
        results
    }

    const FILES: &[&str] = &[
        "store/zoom/api/webhook.ts",
        "store/zoom/lib/util.ts",
        "store/zoom/config.json",
        "store/zoom/node_modules/dep/api/index.ts",
        "store/cal/deep/nested/api/handler.ts",
        "store/cal/lib/a.ts",
        "store/readme.md",
        "src/index.ts",
        "src/component.tsx",
        "src/inner/util.ts",
        "other/file.ts",
    ];

    const INCLUDES: &[&str] = &[
        "store/**/api/**",
        "store/**/lib/**",
        "store/**/config.json",
        "src/**/*.ts",
        "src/*.tsx",
    ];

    #[test]
    fn combined_walk_equals_individual_walks() {
        let tmp = setup_files(FILES);
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let exclude = &["**/node_modules/**"];

        for walk_type in [WalkType::Files, WalkType::All, WalkType::Folders] {
            let combined = walk(&root, INCLUDES, exclude, walk_type);
            let mut individual: Vec<String> = INCLUDES
                .iter()
                .flat_map(|include| walk(&root, &[include], exclude, walk_type))
                .collect();
            individual.sort();
            individual.dedup();
            assert_eq!(combined, individual, "walk_type: {walk_type:?}");
        }

        assert_eq!(
            walk(&root, INCLUDES, exclude, WalkType::Files),
            vec![
                "src/component.tsx",
                "src/index.ts",
                "src/inner/util.ts",
                "store/cal/deep/nested/api/handler.ts",
                "store/cal/lib/a.ts",
                "store/zoom/api/webhook.ts",
                "store/zoom/config.json",
                "store/zoom/lib/util.ts",
            ]
        );
    }

    #[test]
    fn comma_patterns_are_not_reinterpreted() {
        let tmp = setup_files(&["src/a,b.ts", "src/inner/x.ts", "src/b.ts"]);
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        assert_eq!(
            walk(
                &root,
                &["src/**/a[,]b.ts", "src/**/x.ts"],
                &[],
                WalkType::Files
            ),
            vec!["src/a,b.ts", "src/inner/x.ts"]
        );
    }
}

#[cfg(test)]
#[cfg(not(windows))]
mod plain_exclusion_test {
    use std::path::Path;

    use wax::{Glob, Program};

    use super::*;

    const CANDIDATES: &[&str] = &[
        "/repo/crates/a",
        "/repo/crates/a/",
        "/repo/crates/a/.turbo",
        "/repo/crates/a/.turbo/",
        "/repo/crates/a/.turbo/x",
        "/repo/crates/a/.turbo/x/y.log",
        "/repo/crates/a/.turbo/x\ny",
        "/repo/crates/a/.turbox",
        "/repo/crates/a/.turb",
        "/repo/crates/ab",
        "/repo/crates/a/b",
        "/repo/crates",
        "/repo/x y/@scope/pkg+1",
        "/repo/x y/@scope/pkg+1/z",
        "/repo/x y/@scope/pkg+12",
        "/repo/X Y/@scope/pkg+1/z",
    ];

    #[test]
    fn plain_exclusions_match_like_wax() {
        let patterns = [
            "/repo/crates/a/.turbo/**",
            "/repo/crates/a/**",
            "/repo/crates/a",
            "/repo/crates/a/.turbo",
            "/repo/x y/@scope/pkg+1/**",
            "/repo/x y/@scope/pkg+1",
        ];
        for pattern in patterns {
            let exclusion = match classify_simple_pattern(pattern) {
                SimplePattern::RecursiveAll(path) => PlainExclusion {
                    path,
                    tree: true,
                    segment: None,
                },
                SimplePattern::Literal(path) => PlainExclusion {
                    path,
                    tree: false,
                    segment: None,
                },
                _ => panic!("{pattern} should classify as a plain exclusion"),
            };
            let glob = Glob::new(pattern).unwrap();
            for candidate in CANDIDATES {
                if candidate.ends_with('/') {
                    continue;
                }
                assert_eq!(
                    exclusion.matches(Path::new(candidate)),
                    glob.is_match(*candidate),
                    "{pattern} vs {candidate:?}"
                );
            }
        }
    }

    #[test]
    fn literal_tree_prefix_matches_like_wax() {
        for pattern in ["crates/a/.turbo/**", "crates/a/**", "x y/@scope/pkg+1/**"] {
            let prefix = literal_tree_prefix(pattern).expect(pattern);
            let glob = Glob::new(pattern).unwrap();
            for candidate in CANDIDATES {
                let relative = candidate.trim_start_matches("/repo/");
                assert_eq!(
                    matches_literal_tree(relative, prefix),
                    glob.is_match(relative),
                    "{pattern} vs {relative:?}"
                );
            }
        }
    }

    #[test]
    fn literal_tree_prefix_rejects_non_plain_patterns() {
        for pattern in [
            "**",
            "/**",
            "crates/*/.turbo/**",
            "crates/a/.turbo/**/x",
            "crates/a/.turbo",
            "crates/{a,b}/**",
            "crates/a\\:b/**",
            "crates//a/**",
            "crates/./a/**",
            "../crates/a/**",
            "crates/[a]/**",
        ] {
            assert_eq!(literal_tree_prefix(pattern), None, "{pattern}");
        }
    }

    #[test]
    fn shallow_exclusions_apply_on_both_sides_of_parallel_threshold() {
        for count in [
            PARALLEL_STAT_MIN_CANDIDATES - 1,
            PARALLEL_STAT_MIN_CANDIDATES,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
            let mut expected = HashSet::new();
            for index in 0..count {
                let path = tmp
                    .path()
                    .join(format!("packages/pkg-{index}/package.json"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, "{}").unwrap();
                if index > 1 {
                    expected.insert(AbsoluteSystemPathBuf::try_from(path).unwrap());
                }
            }
            let include = [ValidatedGlob::from_str("packages/*/package.json").unwrap()];
            let exclude = [
                ValidatedGlob::from_str("packages/pkg-0/package.json").unwrap(),
                ValidatedGlob::from_str("packages/pkg-1/**").unwrap(),
            ];
            for walk_type in [WalkType::Files, WalkType::All] {
                assert_eq!(
                    globwalk(&root, &include, &exclude, walk_type).unwrap(),
                    expected,
                    "{count} candidates, {walk_type:?}"
                );
            }
        }
    }

    #[test]
    fn plain_exclusions_walk_like_wax_exclusions() {
        let tmp = tempfile::tempdir().unwrap();
        for file in [
            "crates/a/src/lib.rs",
            "crates/a/.turbo/turbo-build.log",
            "crates/a/.turbo/cache/x.json",
            "crates/a/Cargo.toml",
            "crates/b/src/lib.rs",
            "crates/b/.turbo/turbo-build.log",
            "crates/b/package.json",
            "crates/c/package.json",
        ] {
            let path = tmp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let includes = [
            "crates/a/**",
            "crates/b/**",
            "crates/*/package.json",
            "crates/**/*.log",
        ];
        let exclusions = [
            "crates/a/.turbo/**",
            "crates/b/.turbo",
            "crates/c/package.json",
        ];
        for walk_type in [WalkType::Files, WalkType::All] {
            for include in includes {
                let include = [ValidatedGlob::from_str(include).unwrap()];
                let exclude: Vec<ValidatedGlob> = exclusions
                    .iter()
                    .map(|ex| ValidatedGlob::from_str(ex).unwrap())
                    .collect();
                let plain = globwalk(&root, &include, &exclude, walk_type).unwrap();
                let mut compiled =
                    compile_globs(&root, &include, &exclude, Settings::default()).unwrap();
                let (_, _, exclude_paths) =
                    preprocess_paths_and_globs(&root, &include, &exclude, false).unwrap();
                compiled.plain_exclusions.clear();
                compiled.ex_patterns = exclude_paths
                    .into_iter()
                    .map(glob_with_contextual_error)
                    .collect::<Result<_, _>>()
                    .unwrap();
                compiled.ex_filter = FilterAny::any(compiled.ex_patterns.clone()).unwrap();
                let wax_only =
                    walk_compiled_globs(&compiled, walk_type, Settings::default()).unwrap();
                assert_eq!(plain, wax_only, "{include:?} {walk_type:?}");
            }
        }
    }

    #[test]
    fn overlapping_compiled_and_plain_exclusions_prune_once() {
        let tmp = tempfile::tempdir().unwrap();
        for file in [
            "crates/a1/src/lib.rs",
            "crates/a1/.turbo/turbo-build.log",
            "crates/b/src/lib.rs",
            "crates/c/src/lib.rs",
        ] {
            let path = tmp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let include = [ValidatedGlob::from_str("{crates,packages}/**").unwrap()];
        let exclude: Vec<ValidatedGlob> = ["crates/a*/**", "crates/a1/**"]
            .into_iter()
            .map(|ex| ValidatedGlob::from_str(ex).unwrap())
            .collect();
        for walk_type in [WalkType::Files, WalkType::All] {
            let plain = globwalk(&root, &include, &exclude, walk_type).unwrap();
            let mut compiled =
                compile_globs(&root, &include, &exclude, Settings::default()).unwrap();
            assert!(!compiled.plain_exclusions.is_empty());
            assert!(!compiled.ex_patterns.is_empty());
            let (_, _, exclude_paths) =
                preprocess_paths_and_globs(&root, &include, &exclude, false).unwrap();
            compiled.plain_exclusions.clear();
            compiled.ex_patterns = exclude_paths
                .into_iter()
                .map(glob_with_contextual_error)
                .collect::<Result<_, _>>()
                .unwrap();
            compiled.ex_filter = FilterAny::any(compiled.ex_patterns.clone()).unwrap();
            let wax_only = walk_compiled_globs(&compiled, walk_type, Settings::default()).unwrap();
            assert_eq!(plain, wax_only, "{walk_type:?}");
        }
        assert_eq!(
            globwalk(&root, &include, &exclude, WalkType::Files).unwrap(),
            ["crates/b/src/lib.rs", "crates/c/src/lib.rs"]
                .into_iter()
                .map(|file| AbsoluteSystemPathBuf::try_from(tmp.path().join(file)).unwrap())
                .collect::<HashSet<_>>(),
        );
    }
}

#[cfg(test)]
#[cfg(not(windows))]
mod segment_exclusion_test {
    use std::path::Path;

    use wax::{Glob, Program};

    use super::*;

    const SEGMENTS: &[&str] = &["node_modules", "bower_components", ".git", "a b+c@d"];

    fn candidates(segment: &str) -> Vec<String> {
        let upper = segment.to_uppercase();
        let rels = [
            segment.to_string(),
            format!("{segment}/x"),
            format!("{segment}/x/y.js"),
            format!("a/{segment}"),
            format!("a/{segment}/b"),
            format!("a/b/{segment}/{segment}/c"),
            format!("my_{segment}"),
            format!("a/my_{segment}/b"),
            format!("{segment}_x/b"),
            format!("a/{segment}x"),
            format!("a/x{segment}"),
            format!("{upper}/b"),
            format!("a\n/{segment}"),
            format!("a/{segment}/b\nc"),
            format!("a/{segment}\n"),
            format!("a\nb/{segment}"),
            format!("{segment}/\n"),
            "a/b".to_string(),
            "".to_string(),
        ];
        let mut out: Vec<String> = rels.iter().map(|rel| format!("/repo/{rel}")).collect();
        out.extend([
            "/repo".to_string(),
            format!("/repo2/{segment}"),
            format!("/{segment}/repo"),
            format!("/other/{segment}"),
        ]);
        out
    }

    #[test]
    fn segment_exclusions_match_like_wax() {
        for segment in SEGMENTS {
            for pattern in [
                format!("/repo/**/{segment}/**"),
                format!("/repo/**/{segment}"),
                format!("/repo/sub dir/**/{segment}/**"),
                format!("/repo/sub dir/**/{segment}"),
            ] {
                let exclusion = classify_segment_exclusion(&pattern)
                    .unwrap_or_else(|| panic!("{pattern} should be a segment exclusion"));
                let glob = Glob::new(&pattern).unwrap();
                for candidate in candidates(segment).iter().chain(
                    candidates(segment)
                        .iter()
                        .map(|c| c.replacen("/repo", "/repo/sub dir", 1))
                        .collect::<Vec<_>>()
                        .iter(),
                ) {
                    if candidate.ends_with('/') || candidate.contains("//") {
                        continue;
                    }
                    assert_eq!(
                        exclusion.matches(Path::new(candidate)),
                        glob.is_match(candidate.as_str()),
                        "{pattern} vs {candidate:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn literal_segment_globs_match_like_wax() {
        for segment in SEGMENTS {
            for pattern in [
                format!("**/{segment}/**"),
                format!("**/{segment}"),
                format!("packages/a/**/{segment}/**"),
                format!("packages/a/**/{segment}"),
            ] {
                let matcher = literal_segment_glob(&pattern)
                    .unwrap_or_else(|| panic!("{pattern} should be a segment glob"));
                let glob = Glob::new(&pattern).unwrap();
                for candidate in candidates(segment) {
                    for path in [
                        candidate.trim_start_matches("/repo/").to_string(),
                        candidate.replacen("/repo", "packages/a", 1),
                        candidate.replacen("/repo", "", 1),
                        candidate.replacen("/repo", "/", 1),
                    ] {
                        assert_eq!(
                            matcher.is_match(&path),
                            glob.is_match(path.as_str()),
                            "{pattern} vs {path:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn non_plain_segment_patterns_keep_wax() {
        for pattern in [
            "/repo/**/node_*/**",
            "/repo/**/a/b/**",
            "/repo/**/a/**/b/**",
            "/repo/**/{a,b}/**",
            "/repo/**/./**",
            "/repo/**/../**",
            "/**/node_modules/**",
            "/repo/*/node_modules/**",
            "/repo/a\\:b/**/node_modules/**",
            "/repo/**/node_modules/*",
            "/repo/**/[n]ode_modules/**",
        ] {
            assert!(classify_segment_exclusion(pattern).is_none(), "{pattern}");
        }
        for pattern in [
            "**/node_*/**",
            "**/a/b/**",
            "a/**/b/**/c",
            "**/{a,b}/**",
            "**/./**",
            "../**/a/**",
            "a/*/**/b",
            "**/**/a",
            "a//**/b",
        ] {
            assert!(literal_segment_glob(pattern).is_none(), "{pattern}");
        }
    }

    #[test]
    fn segment_exclusions_walk_like_wax_exclusions() {
        let tmp = tempfile::tempdir().unwrap();
        for file in [
            "package.json",
            "node_modules/dep/package.json",
            "packages/a/package.json",
            "packages/a/node_modules/dep/package.json",
            "packages/a/node_modules/.bin/tool",
            "packages/a/my_node_modules/package.json",
            "packages/a/node_modules_extra/package.json",
            "packages/a/src/node_modules/deep/package.json",
            "packages/a/bower_components/x/package.json",
            "packages/node_modules/package.json",
            "packages/b/package.json",
            "packages/b/src/index.ts",
            "packages/b/Node_Modules/package.json",
            "packages/b/new\nline/node_modules/package.json",
            "packages/b/node_modules/new\nline/package.json",
            "packages/c/package.json",
        ] {
            let path = tmp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}").unwrap();
        }
        std::os::unix::fs::symlink("a", tmp.path().join("packages/linked")).unwrap();
        std::os::unix::fs::symlink(
            "../a/node_modules",
            tmp.path().join("packages/c/node_modules"),
        )
        .unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let includes = [
            "packages/*/package.json",
            "packages/**/package.json",
            "**/package.json",
            "packages/**",
            "packages/a/**/*.json",
        ];
        let exclusion_sets: &[&[&str]] = &[
            &[
                "**/node_modules/**",
                "**/bower_components/**",
                "**/missing/**",
            ],
            &["**/node_modules", "packages/a/**/src"],
        ];
        let settings_list = [
            Settings::default(),
            Settings::default().follow_links(),
            Settings::default().ignore_nested_packages(),
        ];
        for settings in settings_list {
            for walk_type in [WalkType::Files, WalkType::All] {
                for include in includes {
                    for exclusions in exclusion_sets {
                        let include = [ValidatedGlob::from_str(include).unwrap()];
                        let exclude: Vec<ValidatedGlob> = exclusions
                            .iter()
                            .map(|ex| ValidatedGlob::from_str(ex).unwrap())
                            .collect();
                        let plain =
                            globwalk_with_settings(&root, &include, &exclude, walk_type, settings)
                                .unwrap();
                        let mut compiled =
                            compile_globs(&root, &include, &exclude, settings).unwrap();
                        assert!(
                            compiled
                                .plain_exclusions
                                .iter()
                                .any(|ex| ex.segment.is_some()),
                            "{exclusions:?} should produce segment exclusions"
                        );
                        let (_, _, exclude_paths) =
                            preprocess_paths_and_globs(&root, &include, &exclude, false).unwrap();
                        compiled.plain_exclusions.clear();
                        compiled.ex_patterns = exclude_paths
                            .into_iter()
                            .map(glob_with_contextual_error)
                            .collect::<Result<_, _>>()
                            .unwrap();
                        compiled.ex_filter = FilterAny::any(compiled.ex_patterns.clone()).unwrap();
                        let wax_only = walk_compiled_globs(&compiled, walk_type, settings).unwrap();
                        assert_eq!(
                            plain, wax_only,
                            "{include:?} !{exclusions:?} {walk_type:?} {settings:?}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tree_walk_test {
    use std::collections::HashSet;

    use super::*;

    fn setup() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for file in [
            "pkg/src/index.ts",
            "pkg/src/.hidden",
            "pkg/src/inner/util.ts",
            "pkg/src/inner/deep/x.log",
            "pkg/src/excluded/a.ts",
            "pkg/src/new\nline/file.ts",
            "pkg/src/inner/name\nwith-newline.ts",
            "pkg/src/.turbo/cache.json",
            "pkg/package.json",
            "store/cal/static/icon.svg",
            "store/cal/static/nested/logo.png",
            "store/cal/api/handler.ts",
            "store/zoom/lib/util.ts",
            "store/zoom/static/x.svg",
            "store/static",
        ] {
            let path = tmp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        std::fs::create_dir_all(tmp.path().join("pkg/src/empty")).unwrap();
        std::os::unix::fs::symlink("index.ts", tmp.path().join("pkg/src/link-to-file")).unwrap();
        std::os::unix::fs::symlink("inner", tmp.path().join("pkg/src/link-to-dir")).unwrap();
        std::os::unix::fs::symlink("../pkg/src", tmp.path().join("store/zoom/static/linked"))
            .unwrap();
        tmp
    }

    fn validated(globs: &[&str]) -> Vec<ValidatedGlob> {
        globs
            .iter()
            .map(|glob| ValidatedGlob::from_str(glob).unwrap())
            .collect()
    }

    fn wax_walk(
        root: &AbsoluteSystemPath,
        include: &[&str],
        exclude: &[&str],
        walk_type: WalkType,
    ) -> HashSet<AbsoluteSystemPathBuf> {
        let (base, includes, excludes) =
            preprocess_paths_and_globs(root, &validated(include), &validated(exclude), false)
                .unwrap();
        let ex_patterns: Vec<Glob<'static>> = excludes
            .into_iter()
            .map(glob_with_contextual_error)
            .collect::<Result<_, _>>()
            .unwrap();
        let ex_filter = FilterAny::any(ex_patterns).unwrap();
        includes
            .iter()
            .flat_map(|pattern| {
                walk_glob(
                    walk_type,
                    &base,
                    ex_filter.clone(),
                    &[],
                    &glob_with_contextual_error(pattern).unwrap(),
                    Settings::default(),
                    None,
                )
            })
            .collect::<Result<HashSet<_>, _>>()
            .unwrap()
    }

    #[test]
    fn classifies_recursive_children() {
        match classify_simple_pattern("/repo/pkg/src/**/*") {
            SimplePattern::RecursiveChildren(prefix) => {
                assert_eq!(prefix, PathBuf::from("/repo/pkg/src"))
            }
            _ => panic!("should classify as recursive children"),
        }
        for pattern in [
            "/**/*",
            "/repo/src/**/*.ts",
            "/repo/s*c/**/*",
            "/repo/src/*/**/*",
        ] {
            assert!(
                !matches!(
                    classify_simple_pattern(pattern),
                    SimplePattern::RecursiveChildren(_)
                ),
                "{pattern}"
            );
        }
    }

    #[test]
    fn tree_walks_match_wax_walks() {
        let tmp = setup();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let cases: &[(&[&str], &[&str])] = &[
            (&["pkg/src/**/*"], &[]),
            (
                &["pkg/src/**/*"],
                &["pkg/src/excluded/**", "pkg/src/.turbo"],
            ),
            (&["pkg/src/**/*"], &["**/*.log", "pkg/src/inner"]),
            (&["pkg/src/**/*.ts"], &[]),
            (&["pkg/src/**/*.ts"], &["pkg/src/inner/**"]),
            (&["pkg/src/**/{inner,excluded}/**"], &[]),
            (&["store/**/static/**/*"], &[]),
            (&["store/**/static/**/*"], &["store/zoom/**"]),
            (
                &["store/**/api/**", "store/**/lib/**", "store/**/static/**"],
                &[],
            ),
            (&["pkg/src/**/*", "store/**/*.svg"], &["**/static"]),
            (&["missing/**/*", "pkg/package.json/**/*"], &[]),
        ];
        for walk_type in [WalkType::Files, WalkType::All] {
            for (include, exclude) in cases {
                let actual =
                    globwalk(&root, &validated(include), &validated(exclude), walk_type).unwrap();
                let expected = wax_walk(&root, include, exclude, walk_type);
                assert_eq!(actual, expected, "{include:?} !{exclude:?} {walk_type:?}");
            }
        }
    }

    #[test]
    fn symlinked_prefix_ancestor_keeps_wax_walk() {
        let tmp = setup();
        std::os::unix::fs::symlink("pkg", tmp.path().join("pkg-link")).unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        for include in [&["pkg-link/src/**/*"][..], &["pkg-link/src/**/*.ts"][..]] {
            let actual = globwalk(&root, &validated(include), &[], WalkType::Files).unwrap();
            let expected = wax_walk(&root, include, &[], WalkType::Files);
            assert_eq!(actual, expected, "{include:?}");
        }
    }
}

#[cfg(test)]
mod pattern_set_test {
    use std::{collections::HashSet, path::Path};

    use path_slash::PathExt as _;
    use tempfile::TempDir;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf};

    use crate::{PatternSet, Settings, WalkError, WalkType, globwalk_with_settings};

    fn setup() -> TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for file in [
            "README.md",
            "pkg/src/index.ts",
            "pkg/src/index.tsx",
            "pkg/src/.hidden",
            "pkg/src/inner/util.ts",
            "pkg/src/inner/deep/x.log",
            "pkg/src/excluded/a.ts",
            "pkg/src/.turbo/cache.json",
            "pkg/package.json",
            "pkg/dist/bundle.js",
            "pkg/dist/nested/map.json",
            "pkg/dist-extra/keep.js",
            "pkg/node_modules/dep/index.js",
            "pkg/node_modules/dep/package.json",
            "pkg/routes/[id]/page.tsx",
            "pkg/routes/[...slug]/page.tsx",
            "pkg/routes/i/page.tsx",
            "pkg/routes/a]b.txt",
            "pkg/.hidden-pkg/package.json",
            "other/src/index.ts",
            "other/package.json",
        ] {
            let path = tmp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        std::fs::create_dir_all(tmp.path().join("pkg/empty")).unwrap();
        tmp
    }

    fn entries(root: &Path) -> Vec<String> {
        walkdir::WalkDir::new(root)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.path() != root)
            .map(|entry| {
                entry
                    .path()
                    .strip_prefix(root)
                    .unwrap()
                    .to_slash()
                    .unwrap()
                    .into_owned()
            })
            .collect()
    }

    fn file_entries(root: &Path) -> Vec<String> {
        entries(root)
            .into_iter()
            .filter(|rel| root.join(rel).is_file())
            .collect()
    }

    fn walked(
        patterns: &PatternSet,
        root: &AbsoluteSystemPathBuf,
        walk_type: WalkType,
    ) -> HashSet<String> {
        patterns
            .walk(root, walk_type, Settings::default())
            .unwrap()
            .iter()
            .map(|path| {
                path.as_std_path()
                    .strip_prefix(root.as_std_path())
                    .unwrap()
                    .to_slash()
                    .unwrap()
                    .into_owned()
            })
            .collect()
    }

    struct AlignmentCase {
        name: &'static str,
        include: &'static [&'static str],
        exclude: &'static [&'static str],
        expected_files: &'static [&'static str],
        expected_all: &'static [&'static str],
    }

    #[test]
    fn matcher_and_walk_match_expected_paths() {
        let tmp = setup();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let all_candidates = entries(tmp.path());
        let file_candidates = file_entries(tmp.path());

        let dist_files: &[&str] = &["pkg/dist/bundle.js", "pkg/dist/nested/map.json"];
        let dist_all: &[&str] = &[
            "pkg/dist",
            "pkg/dist/bundle.js",
            "pkg/dist/nested",
            "pkg/dist/nested/map.json",
        ];
        let src_all_files: &[&str] = &[
            "pkg/src/.hidden",
            "pkg/src/.turbo/cache.json",
            "pkg/src/excluded/a.ts",
            "pkg/src/index.ts",
            "pkg/src/index.tsx",
            "pkg/src/inner/deep/x.log",
            "pkg/src/inner/util.ts",
        ];
        let src_all_entries: &[&str] = &[
            "pkg/src",
            "pkg/src/.hidden",
            "pkg/src/.turbo",
            "pkg/src/.turbo/cache.json",
            "pkg/src/excluded",
            "pkg/src/excluded/a.ts",
            "pkg/src/index.ts",
            "pkg/src/index.tsx",
            "pkg/src/inner",
            "pkg/src/inner/deep",
            "pkg/src/inner/deep/x.log",
            "pkg/src/inner/util.ts",
        ];
        let pkg_without_dist_files: &[&str] = &[
            "pkg/.hidden-pkg/package.json",
            "pkg/dist-extra/keep.js",
            "pkg/node_modules/dep/index.js",
            "pkg/node_modules/dep/package.json",
            "pkg/package.json",
            "pkg/routes/[...slug]/page.tsx",
            "pkg/routes/[id]/page.tsx",
            "pkg/routes/a]b.txt",
            "pkg/routes/i/page.tsx",
            "pkg/src/.hidden",
            "pkg/src/.turbo/cache.json",
            "pkg/src/excluded/a.ts",
            "pkg/src/index.ts",
            "pkg/src/index.tsx",
            "pkg/src/inner/deep/x.log",
            "pkg/src/inner/util.ts",
        ];
        let pkg_without_dist_all: &[&str] = &[
            "pkg",
            "pkg/.hidden-pkg",
            "pkg/.hidden-pkg/package.json",
            "pkg/dist-extra",
            "pkg/dist-extra/keep.js",
            "pkg/empty",
            "pkg/node_modules",
            "pkg/node_modules/dep",
            "pkg/node_modules/dep/index.js",
            "pkg/node_modules/dep/package.json",
            "pkg/package.json",
            "pkg/routes",
            "pkg/routes/[...slug]",
            "pkg/routes/[...slug]/page.tsx",
            "pkg/routes/[id]",
            "pkg/routes/[id]/page.tsx",
            "pkg/routes/a]b.txt",
            "pkg/routes/i",
            "pkg/routes/i/page.tsx",
            "pkg/src",
            "pkg/src/.hidden",
            "pkg/src/.turbo",
            "pkg/src/.turbo/cache.json",
            "pkg/src/excluded",
            "pkg/src/excluded/a.ts",
            "pkg/src/index.ts",
            "pkg/src/index.tsx",
            "pkg/src/inner",
            "pkg/src/inner/deep",
            "pkg/src/inner/deep/x.log",
            "pkg/src/inner/util.ts",
        ];

        let cases = [
            AlignmentCase {
                name: "bare directory exclusion does not spill into sibling prefix",
                include: &["pkg/**"],
                exclude: &["pkg/dist"],
                expected_files: pkg_without_dist_files,
                expected_all: pkg_without_dist_all,
            },
            AlignmentCase {
                name: "trailing-slash directory exclusion matches bare directory exclusion",
                include: &["pkg/**"],
                exclude: &["pkg/dist/"],
                expected_files: pkg_without_dist_files,
                expected_all: pkg_without_dist_all,
            },
            AlignmentCase {
                name: "tree directory exclusion matches bare directory exclusion",
                include: &["pkg/**"],
                exclude: &["pkg/dist/**"],
                expected_files: pkg_without_dist_files,
                expected_all: pkg_without_dist_all,
            },
            AlignmentCase {
                name: "nested segment and dotdir directory exclusions",
                include: &["pkg/src/**/*", "pkg/node_modules/**"],
                exclude: &[
                    "**/node_modules/**",
                    "pkg/src/.turbo",
                    "pkg/src/excluded/**",
                ],
                expected_files: &[
                    "pkg/src/.hidden",
                    "pkg/src/index.ts",
                    "pkg/src/index.tsx",
                    "pkg/src/inner/deep/x.log",
                    "pkg/src/inner/util.ts",
                ],
                expected_all: &[
                    "pkg/src/.hidden",
                    "pkg/src/index.ts",
                    "pkg/src/index.tsx",
                    "pkg/src/inner",
                    "pkg/src/inner/deep",
                    "pkg/src/inner/deep/x.log",
                    "pkg/src/inner/util.ts",
                ],
            },
            AlignmentCase {
                name: "depth-1 wildcard exclusion prunes children and keeps parent dir",
                include: &["pkg/src/**"],
                exclude: &["pkg/src/*"],
                expected_files: &[],
                expected_all: &["pkg/src"],
            },
            AlignmentCase {
                name: "leading and trailing wildcard directory exclusions",
                include: &["pkg/dist/**", "pkg/dist-extra/**", "pkg/package.json"],
                exclude: &["pkg/*extra", "pkg/dist*"],
                expected_files: &["pkg/package.json"],
                expected_all: &["pkg/package.json"],
            },
            AlignmentCase {
                name: "includes never override directory exclusions",
                include: &["pkg/src/*.ts", "pkg/dist/**"],
                exclude: &["pkg/dist/"],
                expected_files: &["pkg/src/index.ts"],
                expected_all: &["pkg/src/index.ts"],
            },
            AlignmentCase {
                name: "single file and nested file exclusions",
                include: &["**/package.json"],
                exclude: &["pkg/package.json", "**/node_modules/"],
                expected_files: &["other/package.json", "pkg/.hidden-pkg/package.json"],
                expected_all: &["other/package.json", "pkg/.hidden-pkg/package.json"],
            },
            AlignmentCase {
                name: "tree wildcard with segment and dotdir exclusions across whole tree",
                include: &["**/*"],
                exclude: &["**/node_modules/**", "**/.turbo/**"],
                expected_files: &[
                    "README.md",
                    "other/package.json",
                    "other/src/index.ts",
                    "pkg/.hidden-pkg/package.json",
                    "pkg/dist-extra/keep.js",
                    "pkg/dist/bundle.js",
                    "pkg/dist/nested/map.json",
                    "pkg/package.json",
                    "pkg/routes/[...slug]/page.tsx",
                    "pkg/routes/[id]/page.tsx",
                    "pkg/routes/a]b.txt",
                    "pkg/routes/i/page.tsx",
                    "pkg/src/.hidden",
                    "pkg/src/excluded/a.ts",
                    "pkg/src/index.ts",
                    "pkg/src/index.tsx",
                    "pkg/src/inner/deep/x.log",
                    "pkg/src/inner/util.ts",
                ],
                expected_all: &[
                    "README.md",
                    "other",
                    "other/package.json",
                    "other/src",
                    "other/src/index.ts",
                    "pkg",
                    "pkg/.hidden-pkg",
                    "pkg/.hidden-pkg/package.json",
                    "pkg/dist",
                    "pkg/dist-extra",
                    "pkg/dist-extra/keep.js",
                    "pkg/dist/bundle.js",
                    "pkg/dist/nested",
                    "pkg/dist/nested/map.json",
                    "pkg/empty",
                    "pkg/package.json",
                    "pkg/routes",
                    "pkg/routes/[...slug]",
                    "pkg/routes/[...slug]/page.tsx",
                    "pkg/routes/[id]",
                    "pkg/routes/[id]/page.tsx",
                    "pkg/routes/a]b.txt",
                    "pkg/routes/i",
                    "pkg/routes/i/page.tsx",
                    "pkg/src",
                    "pkg/src/.hidden",
                    "pkg/src/excluded",
                    "pkg/src/excluded/a.ts",
                    "pkg/src/index.ts",
                    "pkg/src/index.tsx",
                    "pkg/src/inner",
                    "pkg/src/inner/deep",
                    "pkg/src/inner/deep/x.log",
                    "pkg/src/inner/util.ts",
                ],
            },
            AlignmentCase {
                name: "leading slash on include and exclude",
                include: &["/pkg/src/**/*.ts"],
                exclude: &["/pkg/src/inner", "/pkg/src/excluded"],
                expected_files: &["pkg/src/index.ts"],
                expected_all: &["pkg/src/index.ts"],
            },
            AlignmentCase {
                name: "trailing slash on directory inclusion widens to tree",
                include: &["pkg/dist/"],
                exclude: &[],
                expected_files: dist_files,
                expected_all: dist_all,
            },
            AlignmentCase {
                name: "bare directory inclusion widens to tree without sibling spill",
                include: &["pkg/dist"],
                exclude: &[],
                expected_files: dist_files,
                expected_all: dist_all,
            },
            AlignmentCase {
                name: "dot-slash and inner dot segments",
                include: &["./pkg/./src/**/*.ts"],
                exclude: &["./pkg/src/inner/", "./pkg/src/excluded/"],
                expected_files: &["pkg/src/index.ts"],
                expected_all: &["pkg/src/index.ts"],
            },
            AlignmentCase {
                name: "inner parent collapse within base",
                include: &["pkg/dist/../src/inner/**"],
                exclude: &["pkg/dist/../src/inner/deep"],
                expected_files: &["pkg/src/inner/util.ts"],
                expected_all: &["pkg/src/inner", "pkg/src/inner/util.ts"],
            },
            #[cfg(windows)]
            AlignmentCase {
                name: "windows backslash separators on include and exclude",
                include: &[r"pkg\src\**\*.ts"],
                exclude: &[r"pkg\src\inner\", r"pkg\src\excluded"],
                expected_files: &["pkg/src/index.ts"],
                expected_all: &["pkg/src/index.ts"],
            },
            AlignmentCase {
                name: "tree glob yields literal bracket directories and filenames",
                include: &["pkg/routes/**"],
                exclude: &[],
                expected_files: &[
                    "pkg/routes/[...slug]/page.tsx",
                    "pkg/routes/[id]/page.tsx",
                    "pkg/routes/a]b.txt",
                    "pkg/routes/i/page.tsx",
                ],
                expected_all: &[
                    "pkg/routes",
                    "pkg/routes/[...slug]",
                    "pkg/routes/[...slug]/page.tsx",
                    "pkg/routes/[id]",
                    "pkg/routes/[id]/page.tsx",
                    "pkg/routes/a]b.txt",
                    "pkg/routes/i",
                    "pkg/routes/i/page.tsx",
                ],
            },
            AlignmentCase {
                name: "unescaped bracket class matches single character dir not literal bracket \
                       dir",
                include: &["pkg/routes/[id]/*.tsx"],
                exclude: &[],
                expected_files: &["pkg/routes/i/page.tsx"],
                expected_all: &["pkg/routes/i/page.tsx"],
            },
            #[cfg(not(windows))]
            AlignmentCase {
                name: "escaped literal bracket directory tree selects only literal bracket dir",
                include: &[r"pkg/routes/\[id\]/**"],
                exclude: &[],
                expected_files: &["pkg/routes/[id]/page.tsx"],
                expected_all: &["pkg/routes/[id]", "pkg/routes/[id]/page.tsx"],
            },
            #[cfg(not(windows))]
            AlignmentCase {
                name: "escaped literal bracket spread directory tree",
                include: &[r"pkg/routes/\[...slug\]/**"],
                exclude: &[],
                expected_files: &["pkg/routes/[...slug]/page.tsx"],
                expected_all: &["pkg/routes/[...slug]", "pkg/routes/[...slug]/page.tsx"],
            },
            #[cfg(not(windows))]
            AlignmentCase {
                name: "bare escaped bracket directory stays unwidened in matcher and walk",
                include: &[r"pkg/routes/\[id\]"],
                exclude: &[],
                expected_files: &[],
                expected_all: &["pkg/routes/[id]"],
            },
            #[cfg(not(windows))]
            AlignmentCase {
                name: "escaped literal bracket directory exclusion removes subtree",
                include: &["pkg/routes/**"],
                exclude: &[r"pkg/routes/\[id\]"],
                expected_files: &[
                    "pkg/routes/[...slug]/page.tsx",
                    "pkg/routes/a]b.txt",
                    "pkg/routes/i/page.tsx",
                ],
                expected_all: &[
                    "pkg/routes",
                    "pkg/routes/[...slug]",
                    "pkg/routes/[...slug]/page.tsx",
                    "pkg/routes/a]b.txt",
                    "pkg/routes/i",
                    "pkg/routes/i/page.tsx",
                ],
            },
            #[cfg(not(windows))]
            AlignmentCase {
                name: "escaped literal closing bracket filename",
                include: &[r"pkg/routes/a\]b.txt"],
                exclude: &[],
                expected_files: &["pkg/routes/a]b.txt"],
                expected_all: &["pkg/routes/a]b.txt"],
            },
            AlignmentCase {
                name: "empty include list selects nothing",
                include: &[],
                exclude: &[],
                expected_files: &[],
                expected_all: &[],
            },
            AlignmentCase {
                name: "missing prefix and unmatched extension select nothing",
                include: &["missing/**", "pkg/**/*.rs"],
                exclude: &[],
                expected_files: &[],
                expected_all: &[],
            },
            AlignmentCase {
                name: "file used as directory prefix selects nothing",
                include: &["pkg/package.json/**/*"],
                exclude: &["missing/**/*"],
                expected_files: &[],
                expected_all: &[],
            },
            AlignmentCase {
                name: "empty directory yields empty files and directory entry in All",
                include: &["pkg/empty/**"],
                exclude: &[],
                expected_files: &[],
                expected_all: &["pkg/empty"],
            },
            AlignmentCase {
                name: "exclude-all with double star",
                include: &["**"],
                exclude: &["**"],
                expected_files: &[],
                expected_all: &[],
            },
            AlignmentCase {
                name: "exclude-all with trailing slash double star",
                include: &["**"],
                exclude: &["**/"],
                expected_files: &[],
                expected_all: &[],
            },
            AlignmentCase {
                name: "exclude-all with dot slash",
                include: &["**"],
                exclude: &["./"],
                expected_files: &[],
                expected_all: &[],
            },
            AlignmentCase {
                name: "exclude-all with parent traversal to base",
                include: &["**"],
                exclude: &["pkg/../"],
                expected_files: &[],
                expected_all: &[],
            },
            AlignmentCase {
                name: "nested double stars",
                include: &["pkg/**/inner/**/*.ts"],
                exclude: &[],
                expected_files: &["pkg/src/inner/util.ts"],
                expected_all: &["pkg/src/inner/util.ts"],
            },
            AlignmentCase {
                name: "nested src tree across packages with nested exclusions",
                include: &["**/src/**/*.ts"],
                exclude: &["**/excluded/**", "**/inner"],
                expected_files: &["other/src/index.ts", "pkg/src/index.ts"],
                expected_all: &["other/src/index.ts", "pkg/src/index.ts"],
            },
            AlignmentCase {
                name: "brace alternation across packages",
                include: &["{pkg/src,other/src}/*.ts"],
                exclude: &[],
                expected_files: &["other/src/index.ts", "pkg/src/index.ts"],
                expected_all: &["other/src/index.ts", "pkg/src/index.ts"],
            },
            AlignmentCase {
                name: "nested brace alternation with exclusion",
                include: &["pkg/{src/{inner,excluded},dist}/*.{ts,js}"],
                exclude: &["pkg/src/excluded/**"],
                expected_files: &["pkg/dist/bundle.js", "pkg/src/inner/util.ts"],
                expected_all: &["pkg/dist/bundle.js", "pkg/src/inner/util.ts"],
            },
            AlignmentCase {
                name: "rewritten adjacent globstars agree across matcher and walk",
                include: &["pkg/**/**/src/**/**/*.ts"],
                exclude: &["pkg/src/excluded/**"],
                expected_files: &["pkg/src/index.ts", "pkg/src/inner/util.ts"],
                expected_all: &["pkg/src/index.ts", "pkg/src/inner/util.ts"],
            },
            AlignmentCase {
                name: "workspace package discovery includes dotfiles and skips missing globs",
                include: &[
                    "*/package.json",
                    "pkg/*/package.json",
                    "empty/*/package.json",
                ],
                exclude: &["**/node_modules/**"],
                expected_files: &[
                    "other/package.json",
                    "pkg/.hidden-pkg/package.json",
                    "pkg/package.json",
                ],
                expected_all: &[
                    "other/package.json",
                    "pkg/.hidden-pkg/package.json",
                    "pkg/package.json",
                ],
            },
            AlignmentCase {
                name: "redundant overlapping includes do not duplicate entries",
                include: &["pkg/src/**", "pkg/src/**/*"],
                exclude: &[],
                expected_files: src_all_files,
                expected_all: src_all_entries,
            },
            AlignmentCase {
                name: "depth-1 wildcard selects top-level file and dirs in All and file in Files",
                include: &["*"],
                exclude: &[],
                expected_files: &["README.md"],
                expected_all: &["README.md", "other", "pkg"],
            },
        ];

        for case in cases {
            let patterns = PatternSet::new(case.include, case.exclude);
            let matcher = patterns.matcher().unwrap();

            let expected_files: HashSet<String> = case
                .expected_files
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            let expected_all: HashSet<String> =
                case.expected_all.iter().map(|s| (*s).to_owned()).collect();

            let matched_files: HashSet<String> = file_candidates
                .iter()
                .filter(|path| {
                    let unix = RelativeUnixPathBuf::new((*path).clone()).unwrap();
                    let anchored = AnchoredSystemPathBuf::try_from(
                        path.replace('/', std::path::MAIN_SEPARATOR_STR),
                    )
                    .unwrap();
                    let text_match = matcher.is_match(path.as_str());
                    assert_eq!(
                        matcher.is_match(&unix),
                        text_match,
                        "{}: unix path mismatch for {path:?}",
                        case.name
                    );
                    assert_eq!(
                        matcher.is_match(&anchored),
                        text_match,
                        "{}: anchored path mismatch for {path:?}",
                        case.name
                    );
                    text_match
                })
                .cloned()
                .collect();
            let walked_files = walked(&patterns, &root, WalkType::Files);

            assert_eq!(
                matched_files, expected_files,
                "{}: matcher files mismatch ({:?} !{:?})",
                case.name, case.include, case.exclude
            );
            assert_eq!(
                walked_files, expected_files,
                "{}: walk files mismatch ({:?} !{:?})",
                case.name, case.include, case.exclude
            );

            let matched_all: HashSet<String> = all_candidates
                .iter()
                .filter(|path| matcher.is_match(path.as_str()))
                .cloned()
                .collect();
            let walked_all = walked(&patterns, &root, WalkType::All);

            assert_eq!(
                matched_all, expected_all,
                "{}: matcher all mismatch ({:?} !{:?})",
                case.name, case.include, case.exclude
            );
            assert_eq!(
                walked_all, expected_all,
                "{}: walk all mismatch ({:?} !{:?})",
                case.name, case.include, case.exclude
            );
        }
    }

    #[test]
    fn walk_is_globwalk_with_settings() {
        let tmp = setup();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let cases: &[(&[&str], &[&str])] = &[
            (&["pkg/dist"], &[]),
            (
                &["pkg/src/**/*"],
                &["pkg/src/.turbo", "pkg/src/excluded/**"],
            ),
            (&["./pkg/src/**/*.ts"], &["./pkg/src/inner"]),
            (&["missing/**"], &[]),
        ];
        for (include, exclude) in cases {
            let include: Vec<_> = include
                .iter()
                .map(|glob| glob.parse().unwrap())
                .collect::<Vec<crate::ValidatedGlob>>();
            let exclude: Vec<_> = exclude
                .iter()
                .map(|glob| glob.parse().unwrap())
                .collect::<Vec<crate::ValidatedGlob>>();
            for walk_type in [WalkType::Files, WalkType::All] {
                for settings in [
                    Settings::default(),
                    Settings::default().follow_links(),
                    Settings::default().ignore_nested_packages(),
                ] {
                    assert_eq!(
                        PatternSet::new(&include, &exclude)
                            .walk(&root, walk_type, settings)
                            .unwrap(),
                        globwalk_with_settings(&root, &include, &exclude, walk_type, settings)
                            .unwrap(),
                        "{include:?} !{exclude:?} {walk_type:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn typed_paths_match_the_same_as_text() {
        let tmp = setup();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let patterns = PatternSet::new(
            &["pkg/**/*"],
            &["**/node_modules/**", "pkg/src/inner", "pkg/src/.turbo"],
        );
        let matcher = patterns.matcher().unwrap();
        let walked = walked(&patterns, &root, WalkType::All);

        for path in entries(tmp.path()) {
            let anchored =
                AnchoredSystemPathBuf::try_from(path.replace('/', std::path::MAIN_SEPARATOR_STR))
                    .unwrap();
            let unix = RelativeUnixPathBuf::new(path.clone()).unwrap();
            let expected = walked.contains(&path);
            assert_eq!(matcher.is_match(path.as_str()), expected, "text {path:?}");
            assert_eq!(matcher.is_match(&unix), expected, "unix {path:?}");
            assert_eq!(matcher.is_match(&anchored), expected, "anchored {path:?}");
        }

        let excluded = AnchoredSystemPathBuf::try_from(
            ["pkg", "src", "inner", "util.ts"].join(std::path::MAIN_SEPARATOR_STR),
        )
        .unwrap();
        let outside = RelativeUnixPathBuf::new("other/src/index.ts").unwrap();
        assert!(matcher.is_excluded(&excluded));
        assert!(!matcher.is_match(&excluded));
        assert!(!matcher.is_match(&outside));
        assert!(!matcher.is_excluded(&outside));

        let cased = AnchoredSystemPathBuf::try_from(
            ["PKG", "src", "index.ts"].join(std::path::MAIN_SEPARATOR_STR),
        )
        .unwrap();
        assert_eq!(matcher.is_match(&cased), cfg!(windows));
    }

    #[test]
    fn literal_inclusion_reads_as_its_whole_tree() {
        let patterns = PatternSet::new(&["dist"], &[]);
        let matcher = patterns.matcher().unwrap();
        assert!(matcher.is_match("dist"));
        assert!(matcher.is_match("dist/bundle.js"));
        assert!(!matcher.is_match("dist-other/bundle.js"));
    }

    #[test]
    fn matcher_rejects_paths_outside_the_selection() {
        let patterns = PatternSet::new(&["pkg/src/**/*.ts"], &["pkg/src/inner"]);
        let matcher = patterns.matcher().unwrap();
        assert!(matcher.is_match("pkg/src/index.ts"));
        assert!(!matcher.is_match("pkg/src/index.tsx"), "wrong extension");
        assert!(!matcher.is_match("other/src/index.ts"), "outside include");
        assert!(
            !matcher.is_match("pkg/src/inner/util.ts"),
            "a literal exclusion also excludes what is under it"
        );
        assert!(
            matcher.is_match("pkg/src/inner2/util.ts"),
            "a literal exclusion does not spill into a sibling of the same prefix"
        );
    }

    #[test]
    fn root_selection_matches_every_path() {
        let tmp = setup();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let candidates = entries(tmp.path());
        let files: HashSet<String> = candidates
            .iter()
            .filter(|path| tmp.path().join(path).is_file())
            .cloned()
            .collect();
        for include in [&["."][..], &[""][..], &["./"][..]] {
            let patterns = PatternSet::new(include, &[]);
            let matcher = patterns.matcher().unwrap();
            assert!(
                candidates
                    .iter()
                    .all(|path| matcher.is_match(path.as_str()))
            );
            assert_eq!(
                walked(&patterns, &root, WalkType::Files),
                files,
                "{include:?}"
            );
        }

        let root_only = PatternSet::new(&["**"], &["./pkg", "./other", "./README.md"]);
        let root_matcher = root_only.matcher().unwrap();
        assert!(root_matcher.is_match(""));
        assert!(
            candidates
                .iter()
                .all(|path| !root_matcher.is_match(path.as_str()))
        );
        assert!(walked(&root_only, &root, WalkType::Files).is_empty());
        assert_eq!(
            walked(&root_only, &root, WalkType::All),
            HashSet::from([String::new()])
        );
    }

    #[test]
    fn matcher_follows_the_platform_case_rules() {
        let patterns = PatternSet::new(&["pkg/src/**"], &["**/node_modules/**"]);
        let matcher = patterns.matcher().unwrap();
        assert!(matcher.is_match("pkg/src/index.ts"));
        assert_eq!(matcher.is_match("PKG/SRC/index.ts"), cfg!(windows));
        assert!(!matcher.is_match("pkg/node_modules/dep/index.js"));
    }

    #[test]
    fn matcher_reports_an_invalid_glob() {
        let patterns = PatternSet::new(&["pkg/src/**"], &["pkg/{["]);
        assert!(matches!(
            patterns.matcher(),
            Err(WalkError::BadPattern(_, _))
        ));
        assert!(matches!(
            patterns.exact_matcher(),
            Err(WalkError::BadPattern(_, _))
        ));
    }

    #[test]
    fn exact_matcher_matches_wax_for_directory_globs() {
        use wax::Program as _;

        use crate::fix_glob_pattern;

        for patterns in [
            vec!["packages/*"],
            vec!["apps/*", "packages/**", "tools/{cli,web}"],
            vec!["**/node_modules/**", "**/.git", "**/.yarn"],
            vec!["пакеты/?", "apps/[a-z]*", "**foo"],
            vec![".", "packages/", "literal\\*"],
        ] {
            let raw: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
            let fixed: Vec<_> = raw
                .iter()
                .map(|pattern| fix_glob_pattern(pattern))
                .collect();
            let wax_any = wax::any(fixed.iter().map(|pattern| pattern.as_ref())).unwrap();
            let exact = PatternSet::new(&raw, &[] as &[String])
                .exact_matcher()
                .unwrap();
            for path in [
                "",
                ".",
                "packages",
                "packages/",
                "packages/web",
                "packages/a/b",
                "apps/cli",
                "tools/web",
                "пакеты/猫",
                "x/node_modules/pkg",
                "node_modules/",
                ".git",
                "foo",
                "afoo",
                "literal*",
                "apps/a\nb",
            ] {
                assert_eq!(
                    exact.is_match(path),
                    wax_any.is_match(path),
                    "{patterns:?}: {path:?}"
                );
            }
        }
        let empty = PatternSet::new(&[] as &[&str], &[] as &[&str])
            .exact_matcher()
            .unwrap();
        assert!(
            !empty.is_match(""),
            "an empty inclusion list selects nothing"
        );
    }

    #[test]
    fn exact_matcher_keeps_literal_inclusions_exact_and_widens_exclusions() {
        let literal = PatternSet::new(&["packages/web"], &[] as &[&str])
            .exact_matcher()
            .unwrap();
        assert!(literal.is_match("packages/web"));
        assert!(
            !literal.is_match("packages/web/src"),
            "a literal workspace glob names its own directory, not its tree"
        );
        assert!(!literal.is_match("packages/other"), "negative case");
        assert_eq!(
            literal.is_match("Packages/Web"),
            cfg!(windows),
            "literal casing follows wax's platform rules"
        );

        let set = PatternSet::new(&["packages/**"], &["packages/excluded"])
            .exact_matcher()
            .unwrap();
        assert!(set.is_match("packages/web/src"));
        assert!(!set.is_match("packages/excluded"));
        assert!(
            !set.is_match("packages/excluded/nested"),
            "a bare excluded directory also excludes its subtree"
        );
        assert!(set.is_match("packages/excluded-other"));
    }

    #[test]
    fn pattern_set_applies_the_same_rewrite_passes_to_walk_and_matcher() {
        let tmp = setup();
        std::fs::create_dir_all(tmp.path().join("src/generated")).unwrap();
        std::fs::write(tmp.path().join("src/generated/x.ts"), "x").unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let patterns = PatternSet::new(&["src/**/**/generated/**/**"], &[]);
        let matcher = patterns
            .matcher()
            .expect("matcher compiles the pattern the walker rewrites");
        let walked = patterns
            .walk(&root, WalkType::All, Settings::default())
            .expect("walk rewrites the stored pattern");
        assert!(walked.contains(&root.join_components(&["src", "generated", "x.ts"])));
        assert!(matcher.is_match("src/generated/x.ts"));
    }

    #[test]
    fn exact_matcher_reports_a_single_invariant_inclusion() {
        let literal = PatternSet::new(&["pkg/src/index.ts"], &[] as &[&str])
            .exact_matcher()
            .unwrap();
        assert!(literal.is_invariant());
        assert!(literal.is_match("pkg/src/index.ts"));
        assert!(!literal.is_match("pkg/src/index.tsx"));

        let glob = PatternSet::new(&["pkg/src/**"], &[] as &[&str])
            .exact_matcher()
            .unwrap();
        assert!(!glob.is_invariant());

        let tree = PatternSet::new(&["pkg/src/index.ts"], &[] as &[&str])
            .matcher()
            .unwrap();
        assert!(
            !tree.is_invariant(),
            "a walker-shaped matcher widens a literal to its tree"
        );
    }

    #[test]
    fn literal_prefix_stops_before_the_first_wildcard() {
        assert_eq!(
            crate::literal_prefix("packages/*")
                .unwrap()
                .to_slash_lossy(),
            "packages"
        );
        assert_eq!(
            crate::literal_prefix("packages/**/**")
                .unwrap()
                .to_slash_lossy(),
            "packages"
        );
        assert_eq!(
            crate::literal_prefix("dist").unwrap().to_slash_lossy(),
            "dist"
        );
        assert!(matches!(
            crate::literal_prefix("packages/{["),
            Err(WalkError::BadPattern(_, _))
        ));
    }

    #[test]
    fn parent_reaching_patterns_match_paths_inside_the_base() {
        let tmp = setup();
        let base = tmp.path().join("base");
        std::fs::create_dir_all(base.join("pkg")).unwrap();
        std::fs::write(base.join("pkg/index.ts"), "x").unwrap();
        let root = AbsoluteSystemPathBuf::try_from(base.as_path()).unwrap();
        let cases: &[(&[&str], &[&str], bool)] = &[
            (&["../**"], &[], true),
            (&["../**/*.ts"], &[], true),
            (&["../**/pkg/**"], &[], true),
            (&["**"], &["../**"], false),
        ];
        for (include, exclude, expected) in cases {
            let patterns = PatternSet::new(include, exclude);
            let matcher = patterns.matcher().unwrap();
            assert_eq!(
                matcher.is_match("pkg/index.ts"),
                *expected,
                "{include:?} !{exclude:?}"
            );
            let walked = patterns
                .walk(&root, WalkType::All, Settings::default())
                .unwrap();
            let inside: HashSet<String> = walked
                .iter()
                .filter_map(|path| path.as_std_path().strip_prefix(root.as_std_path()).ok())
                .map(|path| path.to_slash().unwrap().into_owned())
                .collect();
            assert_eq!(
                inside.contains("pkg/index.ts"),
                *expected,
                "walk {include:?} !{exclude:?}"
            );
        }
    }
}
