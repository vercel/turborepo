//! Target selector parsing.
//!
//! This module parses filter strings into structured selectors.

use std::str::FromStr;

use regex::regex;
use thiserror::Error;
use turbopath::AnchoredSystemPathBuf;

#[derive(Debug, Default, PartialEq, Eq, Hash, Clone)]
pub struct GitRange {
    pub from_ref: Option<String>,
    pub to_ref: Option<String>,
    pub include_uncommitted: bool,
    // Allow unknown objects to be included in the range, without returning an error.
    // this is useful for shallow clones where objects may not exist.
    // When this happens, we assume that everything has changed.
    pub allow_unknown_objects: bool,
    // Calculate diff between merge base of the two refs and the second ref
    // (this is usually what you want for detecting changes)
    pub merge_base: bool,
}

impl GitRange {
    /// The change-set query `--affected` uses: uncommitted changes included,
    /// diffed from the merge base of the base ref and head. Lockfile scoping
    /// reads the same range, so both compare against the same base revision.
    pub fn affected(from_ref: Option<&str>, to_ref: Option<&str>) -> Self {
        Self {
            from_ref: from_ref.map(str::to_owned),
            to_ref: to_ref.map(str::to_owned),
            include_uncommitted: true,
            allow_unknown_objects: true,
            merge_base: true,
        }
    }
}

/// A parsed target selector from a filter string.
#[derive(Debug, Default, PartialEq, Clone)]
pub struct TargetSelector {
    pub include_dependencies: bool,
    pub match_dependencies: bool,
    pub include_dependents: bool,
    pub exclude: bool,
    pub exclude_self: bool,
    pub follow_prod_deps_only: bool,
    pub parent_dir: Option<AnchoredSystemPathBuf>,
    pub name_pattern: String,
    pub tag: Option<String>,
    pub git_range: Option<GitRange>,
    pub raw: String,
}

/// Parse a list of `--filter` patterns into target selectors.
pub fn parse_target_selectors<I, S>(
    patterns: I,
) -> Result<Vec<TargetSelector>, InvalidSelectorError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    patterns
        .into_iter()
        .map(|pattern| TargetSelector::from_str(pattern.as_ref()))
        .collect()
}

impl FromStr for TargetSelector {
    type Err = InvalidSelectorError;

    fn from_str(raw_selector: &str) -> Result<Self, Self::Err> {
        let selector = raw_selector.strip_prefix('!');
        let (exclude, selector) = match selector {
            Some(selector) => (true, selector),
            None => (false, raw_selector),
        };

        // Decode a quoted label before interpreting any selector syntax. JSON
        // escapes and syntax-like characters inside the string are literal.
        // Parse the remaining grammar with a safe placeholder, then restore the
        // decoded label and original raw selector.
        let tag_selector = selector
            .strip_prefix("...")
            .map_or(selector, |rest| rest.strip_prefix('^').unwrap_or(rest));
        if let Some(literal) = tag_selector
            .strip_prefix("tag:")
            .filter(|s| s.starts_with('"'))
        {
            let mut strings = serde_json::Deserializer::from_str(literal).into_iter::<String>();
            let tag = strings
                .next()
                .ok_or_else(|| InvalidSelectorError::InvalidQuotedTag(raw_selector.to_string()))?
                .map_err(|_| InvalidSelectorError::InvalidQuotedTag(raw_selector.to_string()))?;
            let suffix = &literal[strings.byte_offset()..];
            let prefix = &selector[..selector.len() - tag_selector.len()];
            let normalized = format!(
                "{}{}tag:__quoted_tag__{}",
                if exclude { "!" } else { "" },
                prefix,
                suffix
            );
            let mut parsed = Self::from_str(&normalized)?;
            // Reject junk after the closing quote, including the legacy
            // package-name fallback for malformed directory/range syntax.
            if parsed.tag.as_deref() != Some("__quoted_tag__") {
                return Err(InvalidSelectorError::InvalidQuotedTag(
                    raw_selector.to_string(),
                ));
            }
            parsed.tag = Some(tag);
            parsed.raw = raw_selector.to_string();
            return Ok(parsed);
        }

        let mut exclude_self = false;
        let include_dependencies = selector.strip_suffix("...");

        let (include_dependencies, selector) = if let Some(selector) = include_dependencies {
            (
                true,
                if let Some(selector) = selector.strip_suffix('^') {
                    exclude_self = true;
                    selector
                } else {
                    selector
                },
            )
        } else {
            (false, selector)
        };

        let include_dependents = selector.strip_prefix("...");
        let (include_dependents, selector) = if let Some(selector) = include_dependents {
            (
                true,
                if let Some(selector) = selector.strip_prefix('^') {
                    exclude_self = true;
                    selector
                } else {
                    selector
                },
            )
        } else {
            (false, selector)
        };

        // We explicitly allow empty git ranges so we can return a more targeted error
        // below
        //
        // Regex for parsing target selector syntax.
        // Syntax: `[name_pattern]{directory}[git_range]`
        // Pattern breakdown:
        // - `(?P<name>...)` - Package name/pattern (cannot start with `.` or contain
        //   `{}[]`)
        // - `(\{(?P<directory>[^}]*)\})?` - Optional directory in curly braces
        // - `(?P<commits>(?:\.{3})?\[[^\]]*\])?` - Optional git range in square
        //   brackets, optionally prefixed with `...` for match_dependencies
        let captures = regex!(
            r"^(?P<name>tag:[^{}\[\]]*?|[^.](?:[^{}\[\]]*[^{}\[\].])?)?(\{(?P<directory>[^}]*)})?(?P<commits>(?:\.{3})?\[[^\]]*\])?$"
        )
        .captures(selector);

        let captures = match captures {
            Some(captures) => captures,
            None => {
                return if let Some(relative_path) = is_selector_by_location(selector) {
                    Ok(TargetSelector {
                        exclude,
                        exclude_self,
                        include_dependencies,
                        include_dependents,
                        parent_dir: Some(relative_path?),
                        raw: raw_selector.to_string(),
                        ..Default::default()
                    })
                } else {
                    // A tag ending in a single dot is not a package name just
                    // because it does not fit the legacy package-name regex.
                    let tag = selector.strip_prefix("tag:");
                    if tag == Some("") {
                        return Err(InvalidSelectorError::EmptyTag);
                    }
                    Ok(TargetSelector {
                        exclude,
                        exclude_self,
                        include_dependencies,
                        include_dependents,
                        name_pattern: if tag.is_some() {
                            String::new()
                        } else {
                            selector.to_string()
                        },
                        tag: tag.map(str::to_string),
                        raw: raw_selector.to_string(),
                        ..Default::default()
                    })
                };
            }
        };

        let mut pre_add_dependencies = false;

        let name_pattern = captures
            .name("name")
            .map_or(String::new(), |m| m.as_str().to_string());

        let mut parent_dir = None;

        if let Some(directory) = captures.name("directory") {
            let directory = directory.as_str().to_string();
            if directory.is_empty() {
                return Err(InvalidSelectorError::EmptyPathSpecification);
            } else {
                let clean_directory = path_clean::clean(std::path::Path::new(directory.as_str()))
                    .into_os_string()
                    .into_string()
                    .map_err(|_| InvalidSelectorError::InvalidAnchoredPath(directory.clone()))?;
                parent_dir = Some(
                    AnchoredSystemPathBuf::try_from(clean_directory.as_str())
                        .map_err(|_| InvalidSelectorError::InvalidAnchoredPath(directory))?,
                );
            }
        }

        let git_range = if let Some(commits) = captures.name("commits") {
            let commits_str = if let Some(commits) = commits.as_str().strip_prefix("...") {
                if parent_dir.is_none() && name_pattern.is_empty() {
                    return Err(InvalidSelectorError::CantMatchDependencies);
                }
                pre_add_dependencies = true;
                commits
            } else {
                commits.as_str()
            };

            // strip the square brackets
            let commits_str = commits_str
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .ok_or_else(|| InvalidSelectorError::InvalidGitRange(commits_str.to_string()))?;
            if commits_str.is_empty() {
                return Err(InvalidSelectorError::InvalidGitRange(
                    commits_str.to_string(),
                ));
            }

            let git_range = if let Some((a, b)) = commits_str.split_once("...") {
                if a.is_empty() || b.is_empty() {
                    return Err(InvalidSelectorError::InvalidGitRange(
                        commits_str.to_string(),
                    ));
                }
                GitRange {
                    from_ref: Some(a.to_string()),
                    to_ref: Some(b.to_string()),
                    include_uncommitted: false,
                    allow_unknown_objects: false,
                    merge_base: true,
                }
            } else if let Some((a, b)) = commits_str.split_once("..") {
                if a.is_empty() || b.is_empty() {
                    return Err(InvalidSelectorError::InvalidGitRange(
                        commits_str.to_string(),
                    ));
                }
                GitRange {
                    from_ref: Some(a.to_string()),
                    to_ref: Some(b.to_string()),
                    include_uncommitted: false,
                    allow_unknown_objects: false,
                    merge_base: false,
                }
            } else {
                // If only the start of the range is specified, we assume that
                // we want to include uncommitted changes
                GitRange {
                    from_ref: Some(commits_str.to_string()),
                    to_ref: None,
                    include_uncommitted: true,
                    allow_unknown_objects: false,
                    merge_base: false,
                }
            };
            Some(git_range)
        } else {
            None
        };

        let (name_pattern, tag) = if let Some(tag) = name_pattern.strip_prefix("tag:") {
            if tag.is_empty() {
                return Err(InvalidSelectorError::EmptyTag);
            }
            (String::new(), Some(tag.to_string()))
        } else {
            (name_pattern, None)
        };

        Ok(TargetSelector {
            tag,
            git_range,
            exclude,
            exclude_self,
            include_dependencies,
            include_dependents,
            match_dependencies: pre_add_dependencies,
            name_pattern,
            parent_dir,
            raw: raw_selector.to_string(),
            ..Default::default()
        })
    }
}

/// Errors when parsing target selectors.
#[derive(Debug, Error, PartialEq)]
pub enum InvalidSelectorError {
    #[error("invalid quoted tag selector: {0}")]
    InvalidQuotedTag(String),
    #[error("empty tag label")]
    EmptyTag,
    #[error("cannot use match dependencies without specifying either a directory or package")]
    CantMatchDependencies,
    #[error("invalid anchored path: {0}")]
    InvalidAnchoredPath(String),
    #[error("empty path specification")]
    EmptyPathSpecification,
    #[error("invalid git range selector: {0}")]
    InvalidGitRange(String),

    #[error("selector \"{0}\" must have a reference, directory, or name pattern")]
    InvalidSelector(String),
}

/// checks if the selector is a filesystem path
pub fn is_selector_by_location(
    raw_selector: &str,
) -> Option<Result<AnchoredSystemPathBuf, InvalidSelectorError>> {
    let exact_matches = [".", ".."];
    let prefixes = ["./", ".\\", "../", "..\\"];

    if exact_matches.contains(&raw_selector)
        || prefixes
            .iter()
            .any(|prefix| raw_selector.starts_with(prefix))
    {
        let cleaned_selector = path_clean::clean(std::path::Path::new(raw_selector))
            .into_os_string()
            .into_string()
            .map_err(|_| InvalidSelectorError::InvalidAnchoredPath(raw_selector.to_string()));
        Some(cleaned_selector.and_then(|cleaned_selector| {
            AnchoredSystemPathBuf::try_from(cleaned_selector.as_str())
                .map_err(|_| InvalidSelectorError::InvalidAnchoredPath(raw_selector.to_string()))
        }))
    } else {
        None
    }
}

#[cfg(test)]
mod test {
    use std::str::FromStr;

    use pretty_assertions::assert_eq;
    use test_case::test_case;
    use turbopath::AnchoredSystemPathBuf;

    use super::{GitRange, TargetSelector};

    #[test]
    fn affected_range_includes_uncommitted_changes_from_merge_base() {
        assert_eq!(
            GitRange::affected(Some("main"), Some("HEAD")),
            GitRange {
                from_ref: Some("main".to_string()),
                to_ref: Some("HEAD".to_string()),
                include_uncommitted: true,
                allow_unknown_objects: true,
                merge_base: true,
            }
        );
        assert_eq!(
            GitRange::affected(None, None),
            GitRange {
                include_uncommitted: true,
                allow_unknown_objects: true,
                merge_base: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn quoted_tag_labels_round_trip_without_interpreting_contents() {
        for label in [
            "",
            "ci.",
            "ci...",
            "[]{}",
            "...^!{dir}[main]...",
            "\"quoted\"\\path",
            "line\n\t\r\0",
            "é🚀",
        ] {
            let literal = serde_json::to_string(label).unwrap();
            let raw = format!("tag:{literal}");
            let parsed: TargetSelector = raw.parse().unwrap();
            assert_eq!(
                parsed,
                TargetSelector {
                    tag: Some(label.to_string()),
                    raw: raw.clone(),
                    ..Default::default()
                }
            );
            let raw = format!("!...^tag:{literal}{{packages/*}}...[main]^...");
            let parsed: TargetSelector = raw.parse().unwrap();
            assert_eq!(
                parsed,
                TargetSelector {
                    tag: Some(label.to_string()),
                    raw,
                    exclude: true,
                    exclude_self: true,
                    include_dependents: true,
                    include_dependencies: true,
                    match_dependencies: true,
                    parent_dir: Some(AnchoredSystemPathBuf::try_from("packages/*").unwrap()),
                    git_range: Some(GitRange {
                        from_ref: Some("main".to_string()),
                        include_uncommitted: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            );
        }
        let parsed: TargetSelector = r#"tag:"\uD83D\uDE80""#.parse().unwrap();
        assert_eq!(parsed.tag.as_deref(), Some("🚀"));
    }

    #[test_case("tag:ci.", TargetSelector { tag: Some("ci.".to_string()), raw: "tag:ci.".to_string(), ..Default::default() }; "tag trailing dot")]
    #[test_case("tag:ci.{packages/*}[main]", TargetSelector { tag: Some("ci.".to_string()), raw: "tag:ci.{packages/*}[main]".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from("packages/*").unwrap()), git_range: Some(GitRange { from_ref: Some("main".to_string()), include_uncommitted: true, ..Default::default() }), ..Default::default() }; "tag trailing dot with dir git")]
    #[test_case("tag:ci...[main]", TargetSelector { tag: Some("ci".to_string()), raw: "tag:ci...[main]".to_string(), match_dependencies: true, git_range: Some(GitRange { from_ref: Some("main".to_string()), include_uncommitted: true, ..Default::default() }), ..Default::default() }; "tag match dependencies")]
    #[test_case("tag:ci", TargetSelector { tag: Some("ci".to_string()), raw: "tag:ci".to_string(), ..Default::default() }; "tag")]
    #[test_case("!...^tag:ci...", TargetSelector { tag: Some("ci".to_string()), raw: "!...^tag:ci...".to_string(), exclude: true, include_dependents: true, include_dependencies: true, exclude_self: true, ..Default::default() }; "tag modifiers")]
    #[test_case("tag:ci{packages/*}[main]", TargetSelector { tag: Some("ci".to_string()), raw: "tag:ci{packages/*}[main]".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from("packages/*").unwrap()), git_range: Some(GitRange { from_ref: Some("main".to_string()), include_uncommitted: true, ..Default::default() }), ..Default::default() }; "tag dir git")]
    #[test_case("foo", TargetSelector { name_pattern: "foo".to_string(), raw: "foo".to_string(), ..Default::default() }; "foo")]
    #[test_case("foo...", TargetSelector { name_pattern: "foo".to_string(), raw: "foo...".to_string(), include_dependencies: true, ..Default::default() }; "foo dot dot dot")]
    #[test_case("...foo", TargetSelector { name_pattern: "foo".to_string(), raw: "...foo".to_string(), include_dependents: true, ..Default::default() }; "dot dot dot foo")]
    #[test_case("...foo...", TargetSelector { name_pattern: "foo".to_string(), raw: "...foo...".to_string(), include_dependents: true, include_dependencies: true, ..Default::default() }; "dot dot dot foo dot dot dot")]
    #[test_case("foo^...", TargetSelector { name_pattern: "foo".to_string(), raw: "foo^...".to_string(), include_dependencies: true, exclude_self: true, ..Default::default() }; "foo caret dot dot dot")]
    #[test_case("...^foo", TargetSelector { name_pattern: "foo".to_string(), raw: "...^foo".to_string(), include_dependents: true, exclude_self: true, ..Default::default() }; "dot dot dot caret foo")]
    #[test_case("../foo", TargetSelector { raw: "../foo".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from(if cfg!(windows) { "..\\foo" } else { "../foo" }).unwrap()), ..Default::default() }; "dot dot slash foo")]
    #[test_case("./foo", TargetSelector { raw: "./foo".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from("foo").unwrap()), ..Default::default() }; "dot slash foo")]
    #[test_case("./foo/*", TargetSelector { raw: "./foo/*".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from(if cfg!(windows) { "foo\\*" } else { "foo/*" }).unwrap()), ..Default::default() }; "dot slash foo star")]
    #[test_case("...^./foo", TargetSelector { raw: "...^./foo".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from("foo").unwrap()), include_dependents: true, exclude_self: true, ..Default::default() }; "unbraced location dependents exclude self")]
    #[test_case("./foo^...", TargetSelector { raw: "./foo^...".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from("foo").unwrap()), include_dependencies: true, exclude_self: true, ..Default::default() }; "unbraced location dependencies exclude self")]
    #[test_case("...{./foo}", TargetSelector { raw: "...{./foo}".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from("foo").unwrap()), include_dependents: true, ..Default::default() }; "dot dot dot curly bracket foo")]
    #[test_case(".", TargetSelector { raw: ".".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from(".").unwrap()), ..Default::default() }; "parent dir dot")]
    #[test_case("..", TargetSelector { raw: "..".to_string(), parent_dir: Some(AnchoredSystemPathBuf::try_from("..").unwrap()), ..Default::default() }; "parent dir dot dot")]
    #[test_case("[master]", TargetSelector { raw: "[master]".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), ..Default::default() }; "square brackets master")]
    #[test_case("[from..to]", TargetSelector { raw: "[from..to]".to_string(), git_range: Some(GitRange { from_ref: Some("from".to_string()), to_ref: Some("to".to_string()), ..Default::default() }), ..Default::default() }; "from two dot to")]
    #[test_case("[from...to]", TargetSelector { raw: "[from...to]".to_string(), git_range: Some(GitRange { from_ref: Some("from".to_string()), to_ref: Some("to".to_string()), merge_base: true, ..Default::default() }), ..Default::default() }; "from three dot to")]
    #[test_case("[origin/main..HEAD]", TargetSelector { raw: "[origin/main..HEAD]".to_string(), git_range: Some(GitRange { from_ref: Some("origin/main".to_string()), to_ref: Some("HEAD".to_string()), ..Default::default() }), ..Default::default() }; "[origin/main..HEAD]")]
    #[test_case("{foo}[master]", TargetSelector { raw: "{foo}[master]".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), parent_dir: Some(AnchoredSystemPathBuf::try_from("foo").unwrap()), ..Default::default() }; "{foo}[master]")]
    #[test_case("pattern{foo}[master]", TargetSelector { raw: "pattern{foo}[master]".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), parent_dir: Some(AnchoredSystemPathBuf::try_from("foo").unwrap()), name_pattern: "pattern".to_string(), ..Default::default() }; "pattern{foo}[master]")]
    #[test_case("[master]...", TargetSelector { raw: "[master]...".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), include_dependencies: true, ..Default::default() }; "square brackets master dot dot dot")]
    #[test_case("...[master]", TargetSelector { raw: "...[master]".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), include_dependents: true, ..Default::default() }; "dot dot dot master square brackets")]
    #[test_case("...[master]...", TargetSelector { raw: "...[master]...".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), include_dependencies: true, include_dependents: true, ..Default::default() }; "dot dot dot master square brackets dot dot dot")]
    #[test_case("...[from...to]...", TargetSelector { raw: "...[from...to]...".to_string(), git_range: Some(GitRange { from_ref: Some("from".to_string()), to_ref: Some("to".to_string()), merge_base: true, ..Default::default() }), include_dependencies: true, include_dependents: true, ..Default::default() }; "dot dot dot [from...to] dot dot dot")]
    #[test_case("foo...[master]", TargetSelector { raw: "foo...[master]".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), name_pattern: "foo".to_string(), match_dependencies: true, ..Default::default() }; "foo...[master]")]
    #[test_case("foo...[master]...", TargetSelector { raw: "foo...[master]...".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), name_pattern: "foo".to_string(), match_dependencies: true, include_dependencies: true, ..Default::default() }; "foo...[master] dot dot dot")]
    #[test_case("{foo}...[master]", TargetSelector { raw: "{foo}...[master]".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), parent_dir: Some(AnchoredSystemPathBuf::try_from("foo").unwrap()), match_dependencies: true, ..Default::default() }; " curly brackets foo...[master]")]
    #[test_case("...@repo/pkg[master]", TargetSelector { raw: "...@repo/pkg[master]".to_string(), git_range: Some(GitRange { from_ref: Some("master".to_string()), to_ref: None, include_uncommitted: true, ..Default::default() }), name_pattern: "@repo/pkg".to_string(), include_dependents: true, ..Default::default() }; "gh 9096")]
    fn parse_target_selector(raw_selector: &str, want: TargetSelector) {
        let result = TargetSelector::from_str(raw_selector);

        match result {
            Ok(got) => {
                assert_eq!(
                    got, want,
                    "ParseTargetSelector() = {:?}, want {:?}",
                    got, want
                );
            }
            Err(e) => {
                panic!("ParseTargetSelector() error = {:?}", e)
            }
        }
    }

    #[test_case(r#"tag:"unterminated"# ; "unterminated quoted tag")]
    #[test_case(r#"tag:"bad\q""# ; "invalid quoted escape")]
    #[test_case(r#"tag:"\uD800""# ; "unpaired surrogate")]
    #[test_case("tag:\"raw\nnewline\"" ; "unescaped control character")]
    #[test_case(r#"tag:"ci"junk"# ; "junk after quoted tag")]
    #[test_case(r#"tag:"ci""other""# ; "two quoted tags")]
    #[test_case(r#"tag:"ci"[main]junk"# ; "junk after quoted range")]
    #[test_case(r#"tag:"ci"...junk"# ; "junk after quoted modifier")]
    #[test_case("tag:" ; "empty tag")]
    #[test_case("!tag:..." ; "empty tag with modifiers")]
    #[test_case("{}" ; "curly brackets")]
    #[test_case("......[master]" ; "......[master]")]
    #[test_case("[]" ; "empty git range")]
    #[test_case("[..some-ref]" ; "missing two-dot git range start")]
    #[test_case("[some-ref..]" ; "missing two-dot git range end")]
    #[test_case("[...some-ref]" ; "missing git range start")]
    #[test_case("[..]" ; "missing entire two-dot git range")]
    #[test_case("[some-ref...]" ; "missing git range end")]
    #[test_case("[...]" ; "missing entire git range")]
    fn parse_target_selector_invalid(raw_selector: &str) {
        let result = TargetSelector::from_str(raw_selector);

        match result {
            Ok(_got) => {
                panic!("expected error when parsing {}", raw_selector);
            }
            Err(e) => {
                println!("{:?}", e);
            }
        }
    }
}
