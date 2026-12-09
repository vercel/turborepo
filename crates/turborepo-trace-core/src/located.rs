//! A load next to a module that is not installed: what a resolver hands to the
//! graph store.
//!
//! A JavaScript load can say where it resolves from
//! (`createRequire(require.resolve('pkg'))`, `require.resolve('dep', { paths:
//! [dir] })`). In a checkout without `node_modules` the module is not on disk,
//! so the file the load names is not known. What the module *is* decides what
//! the load can reach: a package of the registry keeps what it loads by itself
//! inside its own installed tree, a package of the repository does not (a path
//! next to it is a file of the repository).
//!
//! Which of the two it is, is the lockfile's answer for the importer, the same
//! answer that links a plain import of the module. A resolver has no lockfile,
//! and a graph must not depend on anything a refresh does not check again. So
//! the resolver emits the edge of the load with a specifier of a fixed form
//! ([`spec`]) and the record that holds for a registry package, and the store,
//! which links through the lockfile and keeps every such link in the shard's
//! key, turns the record into an open one ([`open_detail`]) when the lockfile
//! links the importer to a package of the repository.

use std::path::Path;

const MARK: &str = " (not installed: ";
const FROM: &str = " from ";

/// The specifier of the edge: `<text> (not installed: <package>)`, or with `
/// from <dir>` when the search started in a directory of another package of the
/// repository (whose lockfile importer decides). The text has spaces: no
/// lockfile entry is looked up for the edge itself.
pub fn spec(text: &str, package: &str, from: Option<&Path>) -> String {
    match from {
        Some(dir) => format!("{text}{MARK}{package}{FROM}{})", dir.display()),
        None => format!("{text}{MARK}{package})"),
    }
}

/// The package of a specifier made by [`spec`], and the directory the search
/// started in when it is not the referencing file's package.
pub fn parse(spec: &str) -> Option<(&str, Option<&str>)> {
    let rest = spec.strip_suffix(')')?;
    let rest = &rest[rest.rfind(MARK)? + MARK.len()..];
    Some(match rest.split_once(FROM) {
        Some((package, dir)) => (package, Some(dir)),
        None => (rest, None),
    })
}

const LEAVES: &str = " (not known to stay below the module's package)";

/// [`spec`] for a read that is not known to stay below the directory of the
/// module's package: its relative part climbs above the directory of the file
/// the module is, or the request does not say that the file is below the
/// package (the package's entry, a request with a parent step). For a package
/// of the repository, the directory of the package does not bound such a read.
pub fn spec_leaving(text: &str, package: &str, from: Option<&Path>) -> String {
    spec(&format!("{text}{LEAVES}"), package, from)
}

/// Whether a specifier made for a module that is not installed is one of
/// [`spec_leaving`].
pub fn leaves(spec: &str) -> bool {
    spec.rfind(MARK)
        .is_some_and(|i| spec[..i].ends_with(LEAVES))
}

/// Whether the relative path `rel`, joined onto a file, names something that
/// is not below the directory of that file: one parent step is the file's
/// directory, a second one is above it (`/../assets` stays, `/../../assets`
/// and `/../assets/../..` do not).
pub fn climbs(rel: &str) -> bool {
    // Levels below the file's directory; the file itself is one below it.
    let mut depth: i32 = 1;
    for seg in rel.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}

const INSTALLED: &str = " (in the installed package: ";

/// How the detail of a read next to a located module ends when it is neither
/// expanded nor taken to stay in an installed package: the record is open, and
/// `lint` reports it.
pub const NOT_EXPANDED: &str = "is not expanded";

/// How the detail of a read of a directory of an installed package ends when
/// the lockfile does not say what the package holds: the record is open.
pub const NOT_PINNED: &str = "so the files are not known";

/// Whether `detail` is the record of a read next to a located module that
/// nothing bounds by where the path goes ([`NOT_EXPANDED`], [`NOT_PINNED`]).
pub fn is_unbounded_read(detail: &str) -> bool {
    (detail.contains(" next to ") && detail.ends_with(NOT_EXPANDED)) || detail.ends_with(NOT_PINNED)
}

/// The specifier of the edge of a read of a directory inside an installed
/// package, next to a module of it: `<text> (in the installed package:
/// <package>)`. The record on it holds for a package whose contents the
/// lockfile entry of the referencing file's importer pins; the store decides.
pub fn installed_spec(text: &str, package: &str) -> String {
    format!("{text}{INSTALLED}{package})")
}

/// The package of a specifier made by [`installed_spec`].
pub fn parse_installed(spec: &str) -> Option<&str> {
    let rest = spec.strip_suffix(')')?;
    Some(&rest[rest.rfind(INSTALLED)? + INSTALLED.len()..])
}

/// How the detail of the record continues when the module is taken to be a
/// registry package (after what [`open_detail`] keeps).
pub const STAYS: &str = "; the ";

/// The detail of the open record: what `detail` says up to the assumption, and
/// that the file is not known.
pub fn open_detail(detail: &str) -> String {
    let head = detail.rfind(STAYS).map_or(detail, |i| &detail[..i]);
    format!("{head}, so the file is not known")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_specifier_round_trips() {
        let own = spec("require.resolve('@a/b')/../x.js", "@a/b", None);
        assert_eq!(own, "require.resolve('@a/b')/../x.js (not installed: @a/b)");
        assert_eq!(parse(&own), Some(("@a/b", None)));
        let other = spec(
            "require.resolve('c', from '../p')",
            "c",
            Some(Path::new("/r/packages/p")),
        );
        assert_eq!(parse(&other), Some(("c", Some("/r/packages/p"))));
        assert_eq!(parse("require.resolve('c') (not installed)"), None);
        assert_eq!(parse("left-pad"), None);
    }

    #[test]
    fn a_leaving_specifier_is_told_apart() {
        let text = "require.resolve('@a/b/package.json')/../../c";
        let s = spec_leaving(text, "@a/b", None);
        assert_eq!(parse(&s), Some(("@a/b", None)));
        assert!(leaves(&s));
        let s = spec_leaving(text, "@a/b", Some(Path::new("/r/apps/web")));
        assert_eq!(parse(&s), Some(("@a/b", Some("/r/apps/web"))));
        assert!(leaves(&s));
        assert!(!leaves(&spec(text, "@a/b", None)));
        assert!(!leaves(&installed_spec(text, "@a/b")));
    }

    #[test]
    fn a_second_parent_step_climbs() {
        for rel in ["/../assets", "/..", "", "/../a/../b", "/../a/b/../.."] {
            assert!(!climbs(rel), "{rel}");
        }
        for rel in [
            "/../../other",
            "/../..",
            "/../a/../..",
            "/../a/../../b",
            "\\..\\..\\other",
        ] {
            assert!(climbs(rel), "{rel}");
        }
    }

    #[test]
    fn an_installed_specifier_round_trips() {
        let s = installed_spec("require.resolve('@a/b/package.json')/../assets", "@a/b");
        assert_eq!(parse_installed(&s), Some("@a/b"));
        assert_eq!(parse(&s), None);
        assert_eq!(
            parse_installed("require.resolve('c')/../x (not installed: c)"),
            None
        );
    }

    #[test]
    fn the_open_detail_drops_the_assumption() {
        assert_eq!(
            open_detail(
                "x: 'p' is not installed (searched from a/b); the load is taken to stay in the \
                 package tree of the lockfile entry of 'p'"
            ),
            "x: 'p' is not installed (searched from a/b), so the file is not known"
        );
        assert_eq!(open_detail("x"), "x, so the file is not known");
    }
}
