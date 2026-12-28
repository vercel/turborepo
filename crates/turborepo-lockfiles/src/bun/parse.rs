use std::{borrow::Cow, collections::HashMap, str::FromStr};

use itertools::Itertools as _;
use turborepo_spanned::json::JsonParserOptions;
use turborepo_spanned::ParseDiagnostic;

use super::{BunLockfile, BunLockfileData, Error, LockfileVersion, PackageIndex};

/// Strips trailing commas without building a syntax tree: a comma is dropped
/// only when the previous significant token ends a value and the next one
/// closes an array or object. Invalid input is never repaired into valid JSON
/// (e.g. `[,]` keeps its comma). Returns `None` for an unterminated string.
fn strip_trailing_commas_fast(input: &str) -> Option<Cow<'_, str>> {
    let bytes = input.as_bytes();
    let mut removed: Vec<usize> = Vec::new();
    // Whether the last significant token ended a value (scalar, string,
    // `]` or `}`), and the offset of a comma that directly followed one.
    let mut after_value = false;
    let mut candidate: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\n' | b'\r' => {}
            b'"' => {
                i += 1;
                loop {
                    match memchr::memchr2(b'"', b'\\', bytes.get(i..)?) {
                        Some(offset) if bytes[i + offset] == b'\\' => i += offset + 2,
                        Some(offset) => {
                            i += offset;
                            break;
                        }
                        None => return None,
                    }
                }
                candidate = None;
                after_value = true;
            }
            b',' => {
                candidate = after_value.then_some(i);
                after_value = false;
            }
            b']' | b'}' => {
                removed.extend(candidate.take());
                after_value = true;
            }
            b'[' | b'{' | b':' => {
                candidate = None;
                after_value = false;
            }
            _ => {
                candidate = None;
                after_value = true;
            }
        }
        i += 1;
    }
    if removed.is_empty() {
        return Some(Cow::Borrowed(input));
    }
    let mut output = String::with_capacity(input.len());
    let mut last_end = 0;
    for comma in removed {
        output.push_str(&input[last_end..comma]);
        last_end = comma + 1;
    }
    output.push_str(&input[last_end..]);
    Some(Cow::Owned(output))
}

impl BunLockfile {
    pub fn from_bytes(input: &[u8]) -> Result<Self, crate::Error> {
        let s = std::str::from_utf8(input).map_err(Error::from)?;
        Self::from_str(s)
    }

    fn parse_data_with_json(s: &str) -> Result<BunLockfileData, crate::Error> {
        let (_, diagnostics) = turborepo_spanned::json::deserialize_from_json_str::<serde_json::Value>(
            s,
            JsonParserOptions::default().with_allow_trailing_commas(),
            "bun.lock",
        );
        if !diagnostics.is_empty() {
            let diags = diagnostics
                .iter()
                .map(|diagnostic| ParseDiagnostic::from(diagnostic).to_string())
                .join("\n");
            return Err(crate::Error::BiomeJsonError(diags));
        }
        let strict_json = strip_trailing_commas_fast(s)
            .ok_or_else(|| crate::Error::BiomeJsonError("Unable to parse JSON.".to_string()))?;
        Ok(serde_json::from_str(
            strict_json.strip_prefix('\u{feff}').unwrap_or(&strict_json),
        )?)
    }
}

impl FromStr for BunLockfile {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Fast path: strip trailing commas lexically and parse as strict JSON.
        // Anything the strict parse rejects goes through the JSONC parser,
        // which owns validation and error reporting.
        let fast = strip_trailing_commas_fast(s.strip_prefix('\u{feff}').unwrap_or(s))
            .and_then(|strict_json| serde_json::from_str::<BunLockfileData>(&strict_json).ok());
        let data = match fast {
            Some(data) => data,
            None => Self::parse_data_with_json(s)?,
        };

        if LockfileVersion::from_i32(data.lockfile_version).is_none() {
            if data.lockfile_version < LockfileVersion::LATEST.as_i32() {
                return Err(crate::Error::UnsupportedBunVersion(data.lockfile_version));
            }
            // Bun lockfile revisions have only ever added to the schema, and the
            // deserialization above already succeeded, so treat a newer version
            // like the latest one we know instead of discarding the lockfile.
            tracing::warn!(
                "bun.lock has lockfileVersion {}, newer than the latest supported version {}; \
                 treating it as version {}",
                data.lockfile_version,
                LockfileVersion::LATEST.as_i32(),
                LockfileVersion::LATEST.as_i32()
            );
        }

        validate_ident_checksums(&data.packages)?;
        let index = PackageIndex::new(&data.packages);

        Ok(Self { data, index })
    }
}

/// One ident can be installed at several keys, but every installation of it
/// must come from the same artifact.
pub(super) fn validate_ident_checksums(
    packages: &super::Map<String, super::PackageEntry>,
) -> Result<(), Error> {
    let mut checksums: HashMap<&str, &str> = HashMap::with_capacity(packages.len());
    for entry in packages.values() {
        let checksum = entry.checksum.as_deref().unwrap_or_default();
        if let Some(previous) = checksums.insert(entry.ident.as_str(), checksum)
            && previous != checksum
        {
            return Err(Error::MismatchedShas {
                ident: entry.ident.clone(),
                sha1: previous.to_string(),
                sha2: checksum.to_string(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;


    use super::BunLockfile;

    #[test]
    fn removes_only_trailing_comma_tokens() {
        let input = r#"{"key,]":"value,}", "nested": [1, {"x": "a,b",},],}"#;
        assert_eq!(
            super::strip_trailing_commas_fast(input).unwrap(),
            r#"{"key,]":"value,}", "nested": [1, {"x": "a,b"}]}"#
        );
    }

    #[test]
    fn borrows_json_without_trailing_commas() {
        let input = r#"{"lockfileVersion":1,"workspaces":{},"packages":{}}"#;
        assert!(matches!(
            super::strip_trailing_commas_fast(input),
            Some(Cow::Borrowed(_))
        ));
        assert!(BunLockfile::from_bytes(input.as_bytes()).is_ok());
    }

    #[test]
    fn parses_bun_lockfile_with_trailing_commas() {
        let input = "{\r\n\"lockfileVersion\":1,\r\n\"workspaces\":{\"\":{\"name\":\"team,}\",},},\
                     \r\n\"packages\":{},\r\n}";
        assert!(BunLockfile::from_bytes(input.as_bytes()).is_ok());
    }

    fn assert_fast_strips_to_valid_json(input: &str) {
        let stripped = super::strip_trailing_commas_fast(input).expect("lexes");
        assert!(
            serde_json::from_str::<serde_json::Value>(&stripped).is_ok(),
            "stripped JSON must be valid: {stripped}"
        );
    }

    #[test]
    fn fast_comma_stripping_produces_valid_json() {
        for input in [
            r#"{"key,]":"value,}", "nested": [1, {"x": "a,b",},],}"#,
            "{\"esc\\\"aped,]\": \"back\\\\slash\\\\\",  \"arr\": [true, false, null, -1.5e3 ,\n  \
             ] ,\n}",
            r#"{"lockfileVersion":1,"workspaces":{},"packages":{}}"#,
            "{\r\n\"a\":[1,\r\n],\r\n\"b\":{\"c\":[],},\r\n}",
            r#"{"u": "\u00e9,]", "e": [{}, [], "",],}"#,
        ] {
            assert_fast_strips_to_valid_json(input);
        }
    }

    #[test]
    fn fast_comma_stripping_produces_valid_json_on_fixtures() {
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lockfile-tests/fixtures");
        let mut checked = 0;
        for entry in std::fs::read_dir(&fixtures).expect("fixtures dir") {
            let path = entry.expect("entry").path().join("bun.lock");
            if let Ok(contents) = std::fs::read_to_string(&path) {
                assert_fast_strips_to_valid_json(contents.strip_prefix('\u{feff}').unwrap_or(&contents));
                assert!(BunLockfile::from_bytes(contents.as_bytes()).is_ok());
                checked += 1;
            }
        }
        assert!(checked > 0, "expected bun.lock fixtures");
    }

    #[test]
    fn fast_comma_stripping_never_repairs_invalid_json() {
        // Commas not preceded by a value are kept, so the strict parse fails
        // and the JSONC path reports the error.
        for invalid in [r#"[,]"#, r#"{,}"#, r#"[1,,]"#, r#"{"a":,}"#, r#"{"a":1},"#] {
            let stripped = super::strip_trailing_commas_fast(invalid).expect("lexes");
            assert!(
                serde_json::from_str::<serde_json::Value>(&stripped).is_err(),
                "{invalid} must stay invalid"
            );
        }
        assert!(super::strip_trailing_commas_fast(r#"{"unterminated"#).is_none());
        assert!(super::strip_trailing_commas_fast("\"trailing backslash\\").is_none());
    }

    #[test]
    fn rejects_invalid_json_before_removing_commas() {
        for invalid in [
            r#"{"lockfileVersion":1,"workspaces":{},"packages":{},// comment
}"#,
            r#"{"lockfileVersion":1,"workspaces":{},"packages":[,]}"#,
        ] {
            assert!(matches!(
                BunLockfile::from_bytes(invalid.as_bytes()),
                Err(crate::Error::BiomeJsonError(_))
            ));
        }
    }
}
