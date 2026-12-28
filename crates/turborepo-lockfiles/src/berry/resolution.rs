use std::fmt;

use regex::regex;
use thiserror::Error;

use super::identifiers::{Descriptor, Ident, Locator};

#[derive(Debug, Error)]
pub enum Error {
    #[error("Unexpected end of input.")]
    UnexpectedEOI,
    #[error("Unexpected token.")]
    UnexpectedToken,
    #[error("Invalid identifier used as specifier: {0}")]
    InvalidSpecifier(#[from] super::identifiers::Error),
}

/// A resolution that can appear in the resolutions field of the top level
/// package.json
#[derive(Debug, PartialEq, Clone, Eq, PartialOrd, Ord, Hash)]
pub struct Resolution {
    from: Option<Specifier>,
    descriptor: Specifier,
}

// This is essentially an Ident with an optional semver range
#[derive(Debug, PartialEq, Clone, Eq, PartialOrd, Ord, Hash)]
struct Specifier {
    full_name: String,
    description: Option<String>,
    ident: Ident<'static>,
}

// Mirrors Yarn's resolution grammar:
//
// resolution = SOI ~ ((specifier ~ "/" ~ specifier) | specifier) ~ EOI
// specifier = (fullName ~ "@" ~ description) | fullName
// fullName = ("@" ~ ident ~ "/" ~ ident) | ident
// ident = (!("/" | "@") ~ ANY)+
// description = (!("/") ~ ANY)+
//
// The choices are ordered and backtrack to the start of the rule, as in PEG.
pub(crate) fn parse_resolution(resolution: &str) -> Result<Resolution, Error> {
    let mut pos = 0;
    let first = parse_specifier(resolution, &mut pos)?.ok_or(Error::UnexpectedEOI)?;
    if resolution[pos..].starts_with('/') {
        pos += 1;
        if let Some(second) = parse_specifier(resolution, &mut pos)?
            && pos == resolution.len()
        {
            return Ok(Resolution {
                from: Some(first),
                descriptor: second,
            });
        }
    }

    pos = 0;
    let descriptor = parse_specifier(resolution, &mut pos)?.ok_or(Error::UnexpectedEOI)?;
    if pos != resolution.len() {
        return Err(Error::UnexpectedToken);
    }
    Ok(Resolution {
        from: None,
        descriptor,
    })
}

fn parse_specifier(input: &str, pos: &mut usize) -> Result<Option<Specifier>, Error> {
    let Some(full_name) = parse_full_name(input, pos) else {
        return Ok(None);
    };
    let after_full_name = *pos;
    let description = if input[after_full_name..].starts_with('@') {
        *pos = after_full_name + 1;
        let description = parse_description(input, pos);
        if description.is_none() {
            *pos = after_full_name;
        }
        description
    } else {
        None
    };
    Ok(Some(Specifier::new(full_name, description)?))
}

fn parse_full_name<'a>(input: &'a str, pos: &mut usize) -> Option<&'a str> {
    let start = *pos;
    if input[start..].starts_with('@') {
        *pos += 1;
        if parse_ident(input, pos).is_some() && input[*pos..].starts_with('/') {
            *pos += 1;
            if parse_ident(input, pos).is_some() {
                return Some(&input[start..*pos]);
            }
        }
        *pos = start;
    }
    parse_ident(input, pos)?;
    Some(&input[start..*pos])
}

fn parse_ident<'a>(input: &'a str, pos: &mut usize) -> Option<&'a str> {
    let start = *pos;
    let end = input.as_bytes()[start..]
        .iter()
        .position(|&b| b == b'/' || b == b'@')
        .map_or(input.len(), |offset| start + offset);
    if end == start {
        return None;
    }
    *pos = end;
    Some(&input[start..end])
}

fn parse_description<'a>(input: &'a str, pos: &mut usize) -> Option<&'a str> {
    let start = *pos;
    let end = input.as_bytes()[start..]
        .iter()
        .position(|&b| b == b'/')
        .map_or(input.len(), |offset| start + offset);
    if end == start {
        return None;
    }
    *pos = end;
    Some(&input[start..end])
}

impl Resolution {
    /// The unscoped name of the dependency this resolution overrides.
    /// [`Resolution::reduce_dependency`] can only match a dependency with
    /// this exact ident, so callers may bucket resolutions by name instead
    /// of scanning every resolution for every dependency edge.
    pub fn target_name(&self) -> &str {
        self.descriptor.ident.name()
    }

    /// The ident of the depending package this resolution is scoped to
    /// (`parent/dependency`), if any. Only scoped resolutions consult the
    /// depending package's locator in [`Resolution::reduce_dependency`], and
    /// they can only match a locator with this exact ident.
    pub fn parent_ident(&self) -> Option<&Ident<'static>> {
        self.from.as_ref().map(Specifier::ident)
    }

    /// Returns a new descriptor if an override is applicable
    // reference: version that this resolution resolves to
    // locator: package that depends on the dependency
    // dependency: package that we are considering overriding
    pub fn reduce_dependency<'b>(
        &self,
        reference: &str,
        dependency: &Descriptor<'b>,
        locator: &Locator,
    ) -> Option<Descriptor<'b>> {
        // if the ref is patch locator then it will have a suffix of
        // ::locator={ROOT_WORKSPACE}@workspace:. ( with @ and : escaped)
        if let Some(from) = &self.from {
            let from_ident = from.ident();
            // If the from doesn't match the locator we skip
            if from_ident != &locator.ident {
                return None;
            }

            // Since we have already checked the ident portion of the locator for equality
            // we can avoid an allocation caused by constructing a locator by just checking
            // the reference portion.
            if let Some(desc) = &from.description
                && !Self::eq_with_protocol(&locator.reference, desc, "npm:")
            {
                return None;
            }
        }

        // Note: berry parses this as a locator even though it's an ident
        let resolution_ident = self.descriptor.ident();
        if resolution_ident != &dependency.ident {
            return None;
        }

        if let Some(resolution_range) = &self.descriptor.description
            && resolution_range != &dependency.range
                // Yarn4 encodes the default npm protocol in yarn.lock, but not in resolutions field of package.json
                // We check if the ranges match when we add `npm:` to range coming from resolutions.
                && !Self::eq_with_protocol(&dependency.range, resolution_range, "npm:")
                // Resolutions may also encode `npm:` while the manifest range omits it,
                // e.g. `"debug@npm:^4.0.0"` targeting `"debug": "^4.0.0"`.
                && !Self::eq_with_protocol(resolution_range, &dependency.range, "npm:")
        {
            return None;
        }

        // We have a match an we now override the dependency
        let mut dependency_override = dependency.clone();
        dependency_override.range = reference.to_string().into();
        if Self::needs_default_protocol(reference) {
            dependency_override.range.to_mut().insert_str(0, "npm:")
        }

        // Patch references aren't complete in the resolutions field so we
        // instead resolve to the package getting patched.
        // The patch still gets picked up as we include patches for any
        // packages in the pruned lockfile if the package is a member.
        if matches!(dependency_override.protocol(), Some("patch")) {
            // If the patch reference can't be parsed (e.g. malformed or
            // unusual encoding), fall back to the original dependency so
            // resolution can continue instead of panicking.
            // See https://github.com/vercel/turborepo/issues/3273
            let Some(locator) = Locator::from_patch_reference(reference) else {
                return Some(dependency.clone().into_owned());
            };
            return Some(Descriptor::from(locator).into_owned());
        }

        Some(dependency_override)
    }

    // Whether a reference that carries no protocol stands for an npm package,
    // and so needs the npm protocol injected. Mirrors Yarn's
    // `semverUtils.validRange(range) || TAG_REGEXP.test(range)` check, where a
    // range is any npm SemVer range and not just an exact version: `>=3.0.3`
    // and compound ranges are written to the lockfile as `npm:>=3.0.3`.
    fn needs_default_protocol(reference: &str) -> bool {
        node_semver::Range::parse(reference).is_ok()
            || regex!(r"^[^v][a-z0-9._-]*$").is_match(reference)
    }

    // Checks if two references are equal with a default protocol
    // Avoids any allocations
    fn eq_with_protocol(
        reference: &str,
        incomplete_reference: &str,
        default_protocol: &str,
    ) -> bool {
        match Self::needs_default_protocol(incomplete_reference) {
            // We need to inject a protocol
            true => {
                if let Some(stripped_reference) = reference.strip_prefix(default_protocol) {
                    stripped_reference == incomplete_reference
                } else {
                    // The reference doesn't use the default protocol so adding it to the incomplete
                    // reference would result in the references being different
                    false
                }
            }
            // The protocol is already present
            false => reference == incomplete_reference,
        }
    }
}

impl Specifier {
    pub(crate) fn new(full_name: &str, description: Option<&str>) -> Result<Specifier, Error> {
        let ident = Ident::try_from(full_name)?.to_owned();

        Ok(Specifier {
            full_name: full_name.to_string(),
            description: description.map(|s| s.to_string()),
            ident,
        })
    }

    pub(crate) fn ident(&self) -> &Ident<'static> {
        &self.ident
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(from) = &self.from {
            f.write_fmt(format_args!("{from}/"))?;
        }
        f.write_fmt(format_args!("{}", self.descriptor))?;
        Ok(())
    }
}

impl fmt::Display for Specifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full_name)?;
        if let Some(descriptor) = &self.description {
            f.write_fmt(format_args!("@{descriptor}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use test_case::test_case;

    use super::*;

    fn full_name(input: &str) -> Option<&str> {
        let mut pos = 0;
        let name = parse_full_name(input, &mut pos)?;
        (pos == input.len()).then_some(name)
    }

    fn specifier(input: &str) -> Option<Specifier> {
        let mut pos = 0;
        let spec = parse_specifier(input, &mut pos).ok()??;
        (pos == input.len()).then_some(spec)
    }

    #[test]
    fn test_full_name() {
        assert_eq!(full_name("relay-compiler"), Some("relay-compiler"));
        assert_eq!(full_name("@babel/types"), Some("@babel/types"));
    }

    #[test]
    fn test_specifier() {
        assert_eq!(
            specifier("replay-compiler").unwrap().to_string(),
            "replay-compiler"
        );
        assert_eq!(
            specifier("replay-compiler@npm:1.0.0").unwrap().to_string(),
            "replay-compiler@npm:1.0.0"
        );
    }

    #[test]
    fn test_descriptor_only() {
        assert_eq!(
            parse_resolution("relay-compiler").unwrap(),
            Resolution {
                from: None,
                descriptor: Specifier::new("relay-compiler", None).unwrap()
            }
        )
    }

    #[test]
    fn test_descriptor_with_scope() {
        assert_eq!(
            parse_resolution("@babel/core").unwrap(),
            Resolution {
                from: None,
                descriptor: Specifier::new("@babel/core", None,).unwrap()
            }
        )
    }

    #[test]
    fn test_from_and_descriptor_only() {
        assert_eq!(
            parse_resolution("webpack/memory-fs").unwrap(),
            Resolution {
                from: Some(Specifier::new("webpack", None).unwrap()),
                descriptor: Specifier::new("memory-fs", None).unwrap()
            }
        );

        assert_eq!(
            parse_resolution("is-even/is-odd").unwrap(),
            Resolution {
                from: Some(Specifier::new("is-even", None).unwrap()),
                descriptor: Specifier::new("is-odd", None).unwrap()
            }
        );
    }

    #[test]
    fn test_descriptor_with_version() {
        assert_eq!(
            parse_resolution("@babel/core@npm:7.0.0/@babel/generator").unwrap(),
            Resolution {
                from: Some(Specifier::new("@babel/core", Some("npm:7.0.0"),).unwrap()),
                descriptor: Specifier::new("@babel/generator", None).unwrap()
            }
        )
    }

    #[test]
    fn test_patch_resolution() {
        let resolution = parse_resolution("lodash@^4.17.21").unwrap();
        let dependency = resolution.reduce_dependency(
            "patch:lodash@npm%3A4.17.21#./.yarn/patches/lodash-npm-4.17.21-6382451519.patch",
            &Descriptor::try_from("lodash@^4.17.21").unwrap(),
            &Locator::try_from("test@workspace:.").unwrap(),
        );
        assert_eq!(
            dependency,
            Some(Descriptor::try_from("lodash@npm:4.17.21").unwrap())
        );
    }

    #[test]
    fn test_patch_resolution_with_npm_protocol_selector() {
        // Resolution selectors may include `npm:` while the manifest range doesn't.
        // See https://github.com/vercel/turborepo/issues/14336
        let resolution = parse_resolution("debug@npm:^4.0.0").unwrap();
        let dependency = resolution.reduce_dependency(
            "patch:debug@npm%3A4.4.3#~/.yarn/patches/debug-npm-4.4.3.patch",
            &Descriptor::try_from("debug@^4.0.0").unwrap(),
            &Locator::try_from("app@workspace:packages/app").unwrap(),
        );
        assert_eq!(
            dependency,
            Some(Descriptor::try_from("debug@npm:4.4.3").unwrap())
        );
    }

    #[test]
    fn test_patch_resolution_unparseable_falls_back() {
        // When the patch reference can't be parsed by from_patch_reference,
        // reduce_dependency should fall back to the original dependency
        // instead of panicking. See https://github.com/vercel/turborepo/issues/3273
        let resolution = parse_resolution("lodash@^4.17.21").unwrap();
        let dependency = resolution.reduce_dependency(
            "patch:not-a-valid-patch-ref",
            &Descriptor::try_from("lodash@npm:^4.17.21").unwrap(),
            &Locator::try_from("test@workspace:.").unwrap(),
        );
        assert_eq!(
            dependency,
            Some(Descriptor::try_from("lodash@npm:^4.17.21").unwrap())
        );
    }

    #[test_case("proto:1.0.0", "proto:1.0.0", true ; "identical")]
    #[test_case("proto:1.0.0", "1.0.0", true ; "use default")]
    #[test_case("proto:1.0.0", "other:1.0.0", false ; "different protocols")]
    #[test_case("other:1.0.0", "1.0.0", false ; "non-default protocols")]
    #[test_case("proto:1.0.0", "proto:1.2.3", false ; "mismatched ref")]
    #[test_case("proto:1.0.0", "1.2.3", false ; "mismatched ref with protocol")]
    #[test_case("proto:>=3.0.3", ">=3.0.3", true ; "range uses default")]
    #[test_case("proto:^3.0.0 || ^2.0.0", "^3.0.0 || ^2.0.0", true ; "or range uses default")]
    #[test_case("proto:>=3.0.3", "proto:>=3.0.3", true ; "range with protocol")]
    fn test_reference_eq(a: &str, b: &str, expected: bool) {
        assert_eq!(Resolution::eq_with_protocol(a, b, "proto:"), expected);
    }

    #[test_case(">=3.0.3" ; "single comparator")]
    #[test_case(">=3.0.0 <4.0.0" ; "compound comparators")]
    #[test_case("^3.0.0 || ^2.0.0" ; "or range")]
    #[test_case("latest" ; "tag")]
    fn test_range_reference_uses_npm_protocol(reference: &str) {
        // Yarn records a resolution whose reference is an npm SemVer range (or
        // a tag) under the npm protocol, so the override must resolve to the
        // qualified descriptor. See
        // https://github.com/vercel/turborepo/issues/15144
        let resolution = parse_resolution("braces").unwrap();
        let dependency = resolution.reduce_dependency(
            reference,
            &Descriptor::try_from("braces@npm:^3.0.2").unwrap(),
            &Locator::try_from("web@workspace:apps/web").unwrap(),
        );
        assert_eq!(
            dependency,
            Some(Descriptor::try_from(format!("braces@npm:{reference}").as_str()).unwrap())
        );
    }

    #[test]
    fn test_range_selector_matches_lockfile_reference() {
        // A selector may spell out the same range the lockfile records under
        // the npm protocol. See
        // https://github.com/vercel/turborepo/issues/15144
        let resolution = parse_resolution("braces@>=3.0.0 <4.0.0").unwrap();
        let dependency = resolution.reduce_dependency(
            "4.0.1",
            &Descriptor::try_from("braces@npm:>=3.0.0 <4.0.0").unwrap(),
            &Locator::try_from("web@workspace:apps/web").unwrap(),
        );
        assert_eq!(
            dependency,
            Some(Descriptor::try_from("braces@npm:4.0.1").unwrap())
        );
    }
}
