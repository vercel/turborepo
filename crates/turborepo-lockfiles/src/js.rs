//! JavaScript lockfile format detection and parsing by file name.
//!
//! This is the single policy for deciding which parser reads a JavaScript
//! lockfile by name and contents. Callers that already know the format use the
//! concrete constructors directly.

use crate::{
    BerryLockfile, BunLockfile, Error, Lockfile, NpmLockfile, PnpmLockfile, Yarn1Lockfile,
};

/// A JavaScript lockfile format detected from a file name and contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JsLockfileKind {
    /// `pnpm-lock.yaml`.
    Pnpm,
    /// `package-lock.json` / `npm-shrinkwrap.json`.
    Npm,
    /// Yarn v1 `yarn.lock`.
    YarnClassic,
    /// Yarn v2+ `yarn.lock`.
    YarnBerry,
    /// `bun.lock`.
    Bun,
}

/// Detects a JavaScript lockfile from its file name and contents.
///
/// Returns `None` when neither the name nor the contents name a JavaScript
/// format supported by this crate's [`JsLockfileKind`].
pub fn detect_js(file_name: &str, contents: &str) -> Option<JsLockfileKind> {
    let base = file_name.rsplit(['/', '\\']).next().unwrap_or(file_name);
    match base {
        "pnpm-lock.yaml" => return Some(JsLockfileKind::Pnpm),
        "package-lock.json" | "npm-shrinkwrap.json" => return Some(JsLockfileKind::Npm),
        "bun.lock" => return Some(JsLockfileKind::Bun),
        "bun.lockb" | "vlt-lock.json" => return None,
        _ => {}
    }
    // The 4096-byte prefix may split a UTF-8 character. Search the bytes so a
    // multibyte comment at the cut cannot panic, and so an ASCII marker that
    // sits in the valid prefix is still seen.
    let head = &contents.as_bytes()[..contents.len().min(4096)];
    let has = |needle: &[u8]| head.windows(needle.len()).any(|w| w == needle);
    if has(b"__metadata:") {
        Some(JsLockfileKind::YarnBerry)
    } else if has(b"# yarn lockfile v1") || base == "yarn.lock" {
        Some(JsLockfileKind::YarnClassic)
    } else if has(b"lockfileVersion:") {
        Some(JsLockfileKind::Pnpm)
    } else if head
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|b| *b == b'{')
        && has(b"\"workspaces\"")
        && !has(b"\"requires\"")
    {
        Some(JsLockfileKind::Bun)
    } else if has(b"\"lockfileVersion\"") {
        Some(JsLockfileKind::Npm)
    } else {
        None
    }
}

/// Parses a JavaScript lockfile of a known kind.
pub fn parse_js(kind: JsLockfileKind, contents: &str) -> Result<Box<dyn Lockfile>, Error> {
    Ok(match kind {
        JsLockfileKind::Pnpm => Box::new(PnpmLockfile::from_bytes(contents.as_bytes())?),
        JsLockfileKind::Npm => Box::new(NpmLockfile::load(contents.as_bytes())?),
        JsLockfileKind::YarnClassic => Box::new(Yarn1Lockfile::from_bytes(contents.as_bytes())?),
        JsLockfileKind::YarnBerry => Box::new(BerryLockfile::load(contents.as_bytes(), None)?),
        JsLockfileKind::Bun => Box::new(BunLockfile::from_bytes(contents.as_bytes())?),
    })
}

/// Detects and parses a JavaScript lockfile by file name and contents.
///
/// Returns `Ok(None)` when the input is not a JavaScript lockfile.
pub fn parse_js_named(file_name: &str, contents: &str) -> Result<Option<Box<dyn Lockfile>>, Error> {
    match detect_js(file_name, contents) {
        None => Ok(None),
        Some(kind) => parse_js(kind, contents).map(Some),
    }
}
