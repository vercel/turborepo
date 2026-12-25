//! Matching changed files against user-configured global dependency globs.
//!
//! Negated globs exclude files from the union of positive globs, as they do
//! when the global hash collects files.

use globwalk::{MatchPath, Matcher, PatternSet, WalkError};

pub struct GlobalDepsMatcher {
    matcher: Matcher,
}

impl GlobalDepsMatcher {
    /// Compile global dependency globs, returning an error for invalid
    /// patterns.
    pub fn new<'a>(globs: impl IntoIterator<Item = &'a str>) -> Result<Self, WalkError> {
        let (inclusions, exclusions) = split_globs(globs);
        Ok(Self {
            matcher: PatternSet::new(&inclusions, &exclusions).matcher()?,
        })
    }

    /// Compile valid globs and report invalid patterns without discarding the
    /// remaining patterns. Used for task-level affected detection.
    pub fn new_ignoring_invalid<'a>(
        globs: impl IntoIterator<Item = &'a str>,
        mut on_invalid: impl FnMut(&str, &WalkError),
    ) -> Result<Self, WalkError> {
        let globs: Vec<&str> = globs.into_iter().collect();
        let (inclusions, exclusions) = split_globs(globs.iter().copied());
        if let Ok(matcher) = PatternSet::new(&inclusions, &exclusions).matcher() {
            return Ok(Self { matcher });
        }

        let mut inclusions = Vec::new();
        let mut exclusions = Vec::new();
        for raw_glob in globs {
            let (glob, is_exclusion) = raw_glob
                .strip_prefix('!')
                .map_or((raw_glob, false), |glob| (glob, true));
            let compiled = if is_exclusion {
                PatternSet::new(&[] as &[&str], &[glob]).matcher()
            } else {
                PatternSet::new(&[glob], &[] as &[&str]).matcher()
            };
            match compiled {
                Ok(_) if is_exclusion => exclusions.push(glob.to_owned()),
                Ok(_) => inclusions.push(glob.to_owned()),
                Err(error) => on_invalid(raw_glob, &error),
            }
        }
        Ok(Self {
            matcher: PatternSet::new(&inclusions, &exclusions).matcher()?,
        })
    }

    pub fn is_match(&self, path: &(impl MatchPath + ?Sized)) -> bool {
        self.matcher.is_match(path)
    }
}

fn split_globs<'a>(globs: impl IntoIterator<Item = &'a str>) -> (Vec<String>, Vec<String>) {
    let mut inclusions = Vec::new();
    let mut exclusions = Vec::new();
    for raw_glob in globs {
        if let Some(exclusion) = raw_glob.strip_prefix('!') {
            exclusions.push(exclusion.to_owned());
        } else {
            inclusions.push(raw_glob.to_owned());
        }
    }
    (inclusions, exclusions)
}

#[cfg(test)]
mod tests {
    use super::GlobalDepsMatcher;

    #[test]
    fn excluded_files_do_not_match() {
        let matcher = GlobalDepsMatcher::new(["ci/**", "!ci/test/**"]).unwrap();
        assert!(matcher.is_match("ci/plan.ts"));
        assert!(!matcher.is_match("ci/test/plan.test.ts"));
        assert!(!matcher.is_match("docs/notes.md"));
    }

    #[test]
    fn invalid_patterns_can_be_skipped() {
        let mut invalid = Vec::new();
        let matcher = GlobalDepsMatcher::new_ignoring_invalid(
            ["[invalid", "ci/**", "!ci/test/**"],
            |glob, _| invalid.push(glob.to_string()),
        )
        .unwrap();
        assert_eq!(invalid, ["[invalid"]);
        assert!(matcher.is_match("ci/plan.ts"));
        assert!(!matcher.is_match("ci/test/plan.test.ts"));
    }

    #[test]
    fn bare_directories_follow_the_shared_walk_policy() {
        let matcher = GlobalDepsMatcher::new(["ci", "!ci/generated"]).unwrap();
        assert!(matcher.is_match("ci/plan.ts"));
        assert!(!matcher.is_match("ci/generated/out.ts"));
        assert!(matcher.is_match("ci/generated-other/out.ts"));
        assert!(!matcher.is_match("docs/plan.ts"));
    }

    #[test]
    fn repeated_globstars_are_normalized() {
        let matcher = GlobalDepsMatcher::new(["config/**/**/*.yaml"]).unwrap();
        assert!(matcher.is_match("config/ci.yaml"));
        assert!(matcher.is_match("config/a/ci.yaml"));
        assert!(!matcher.is_match("config/a/ci.json"));
    }
}
