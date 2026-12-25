//! Simple glob matching for package names.
//!
//! This module provides glob matching that works on package names
//! rather than file paths.

use regex::Regex;
use turborepo_repository::package_graph::{PackageGraph, PackageName};

/// A simple glob-like pattern that supports a subset of
/// glob syntax for the purposes of string matching.
/// If you are matching paths, use `turborepo_wax::glob::Glob` instead.
pub enum SimpleGlob {
    Regex(Regex),
    String(String),
    Any,
}

pub trait Match {
    fn is_match(&self, s: &str) -> bool;
}

impl SimpleGlob {
    pub fn new(pattern: &str) -> Result<Self, regex::Error> {
        if pattern == "*" {
            Ok(SimpleGlob::Any)
        } else if pattern.contains('*') {
            let regex = Regex::new(&format!("^{}$", pattern.replace('*', ".*")))?;
            Ok(SimpleGlob::Regex(regex))
        } else {
            Ok(SimpleGlob::String(pattern.to_string()))
        }
    }

    /// A glob without a toolchain prefix matches only the manifest name, not
    /// the internal identity chosen to disambiguate it. Both filter modes
    /// must select the same package set before traversing their graphs.
    pub fn package_matcher<'a>(
        &'a self,
        graph: &'a PackageGraph,
    ) -> impl Fn(&PackageName) -> bool + 'a {
        let exact = match self {
            Self::String(name) => Some(graph.resolve_package_selector(name)),
            _ => None,
        };
        move |package| {
            if let Some(matches) = &exact {
                return matches.contains(package);
            }
            self.matches_package_name(graph, package)
        }
    }

    /// Whether `package` matches an exact or wildcard package pattern.
    pub fn matches_package(&self, graph: &PackageGraph, package: &PackageName) -> bool {
        if let Self::String(name) = self {
            return graph.resolve_package_selector(name).contains(package);
        }
        self.matches_package_name(graph, package)
    }

    fn matches_package_name(&self, graph: &PackageGraph, package: &PackageName) -> bool {
        if matches!(self, Self::Any) {
            return true;
        }
        let qualified_pattern = matches!(self, Self::Regex(regex) if regex.as_str().contains(':'));
        match graph.package_selectors(package) {
            Some((bare, qualified)) => {
                self.is_match(if qualified_pattern { &qualified } else { bare })
            }
            None => self.is_match(package.as_ref()),
        }
    }

    pub fn is_exact(&self) -> bool {
        matches!(self, Self::String(_))
    }
}

impl Match for SimpleGlob {
    fn is_match(&self, s: &str) -> bool {
        match self {
            SimpleGlob::Regex(regex) => regex.is_match(s),
            SimpleGlob::String(string) => string == s,
            SimpleGlob::Any => true,
        }
    }
}
