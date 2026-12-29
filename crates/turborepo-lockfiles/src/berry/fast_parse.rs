use std::collections::BTreeMap;

use super::{DependencyMeta, Entry};

pub(crate) fn parse(input: &str) -> Option<BTreeMap<String, Entry>> {
    let mut entries = BTreeMap::new();
    if input.len() >= PARALLEL_PARSE_MIN_BYTES {
        let chunks = entry_chunks(input, rayon::current_num_threads().max(2));
        if chunks.len() > 1 {
            use rayon::prelude::*;
            let parsed = chunks
                .into_par_iter()
                .map(|chunk| {
                    let mut chunk_entries = Vec::new();
                    parse_entries(chunk, |key, entry| chunk_entries.push((key, entry)))?;
                    Some(chunk_entries)
                })
                .collect::<Option<Vec<_>>>()?;
            for (key, entry) in parsed.into_iter().flatten() {
                entries.insert(key, entry);
            }
            return Some(entries);
        }
    }
    parse_entries(input, |key, entry| {
        entries.insert(key, entry);
    })?;
    Some(entries)
}

const PARALLEL_PARSE_MIN_BYTES: usize = 256 * 1024;

fn parse_entries(input: &str, mut emit: impl FnMut(String, Entry)) -> Option<()> {
    let mut parser = Parser {
        rest: input,
        line: None,
    };
    while let Some((indent, _)) = parser.peek_line()? {
        if indent != 0 {
            return None;
        }
        let (key, entry) = parser.parse_entry()?;
        emit(key, entry);
    }
    Some(())
}

fn entry_chunks(input: &str, chunk_count: usize) -> Vec<&str> {
    let bytes = input.as_bytes();
    let target = input.len() / chunk_count;
    let mut chunks = Vec::with_capacity(chunk_count);
    let mut begin = 0;
    while input.len() - begin > target {
        let mut search = begin + target;
        let split = loop {
            let Some(offset) = memchr::memchr(b'\n', &bytes[search..]) else {
                break None;
            };
            let next = search + offset + 1;
            match bytes.get(next) {
                None => break None,
                Some(b' ' | b'\n' | b'\r' | b'\t' | b'#') => search = next,
                Some(_) => break Some(next),
            }
        };
        let Some(split) = split else {
            break;
        };
        chunks.push(&input[begin..split]);
        begin = split;
    }
    chunks.push(&input[begin..]);
    chunks
}

struct Parser<'a> {
    rest: &'a str,
    line: Option<(usize, &'a str)>,
}

impl<'a> Parser<'a> {
    fn parse_entry(&mut self) -> Option<(String, Entry)> {
        let (_, content) = self.take_line()??;
        let (key, rest) = scan_key(content)?;
        if rest != ":" {
            return None;
        }

        let mut entry = Entry::default();
        let mut version = None;
        while let Some((indent, _)) = self.peek_line()? {
            if indent == 0 {
                break;
            }
            if indent != 2 {
                return None;
            }
            let (_, content) = self.take_line()??;
            let (field, rest) = scan_key(content)?;
            let rest = rest.strip_prefix(':')?;
            let value_text = rest.strip_prefix(' ').unwrap_or(rest);

            if value_text.is_empty() {
                match field.as_str() {
                    "dependencies" => entry.dependencies = Some(self.parse_string_map(4)?),
                    "peerDependencies" => entry.peer_dependencies = Some(self.parse_string_map(4)?),
                    "bin" => entry.bin = Some(self.parse_string_map(4)?),
                    "dependenciesMeta" => entry.dependencies_meta = Some(self.parse_meta_map()?),
                    "peerDependenciesMeta" => {
                        entry.peer_dependencies_meta = Some(self.parse_meta_map()?)
                    }
                    _ => return None,
                }
                continue;
            }

            let value = scan_string_value(value_text)?;
            match field.as_str() {
                "version" => version = Some(value),
                "languageName" => entry.language_name = Some(value),
                "linkType" => entry.link_type = Some(value),
                "resolution" => entry.resolution = Some(value),
                "checksum" => entry.checksum = Some(value),
                "conditions" => entry.conditions = Some(value),
                "cacheKey" => entry.cache_key = Some(value),
                _ => {}
            }
        }

        entry.version = version?;
        Some((key, entry))
    }

    fn parse_string_map(&mut self, indent_want: usize) -> Option<BTreeMap<String, String>> {
        let mut map = BTreeMap::new();
        while let Some((indent, _)) = self.peek_line()? {
            if indent < indent_want {
                break;
            }
            if indent != indent_want {
                return None;
            }
            let (_, content) = self.take_line()??;
            let (key, rest) = scan_key(content)?;
            let value_text = rest.strip_prefix(':')?.strip_prefix(' ')?;
            if value_text.is_empty() {
                return None;
            }
            map.insert(key, scan_string_value(value_text)?);
        }
        if map.is_empty() {
            // An empty block means the header's value is YAML null, which
            // the serde path types as `None`/an error, not an empty map.
            return None;
        }
        Some(map)
    }

    fn parse_meta_map(&mut self) -> Option<BTreeMap<String, DependencyMeta>> {
        let mut map = BTreeMap::new();
        while let Some((indent, _)) = self.peek_line()? {
            if indent < 4 {
                break;
            }
            if indent != 4 {
                return None;
            }
            let (_, content) = self.take_line()??;
            let (key, rest) = scan_key(content)?;
            if rest != ":" {
                return None;
            }
            let mut meta = DependencyMeta::default();
            let mut saw_field = false;
            while let Some((indent, _)) = self.peek_line()? {
                if indent < 6 {
                    break;
                }
                if indent != 6 {
                    return None;
                }
                let (_, content) = self.take_line()??;
                let (field, rest) = scan_key(content)?;
                let value = match rest.strip_prefix(':')?.strip_prefix(' ')? {
                    "true" => true,
                    "false" => false,
                    _ => return None,
                };
                match field.as_str() {
                    "optional" => meta.optional = Some(value),
                    "unplugged" => meta.unplugged = Some(value),
                    "built" => meta.built = Some(value),
                    _ => return None,
                }
                saw_field = true;
            }
            if !saw_field {
                // Empty block: the key's value is YAML null, which serde
                // rejects for the `DependencyMeta` struct.
                return None;
            }
            map.insert(key, meta);
        }
        if map.is_empty() {
            // See `parse_string_map`: an empty block is YAML null.
            return None;
        }
        Some(map)
    }

    #[allow(clippy::option_option)]
    fn peek_line(&mut self) -> Option<Option<(usize, &'a str)>> {
        if self.line.is_some() {
            return Some(self.line);
        }
        loop {
            if self.rest.is_empty() {
                return Some(None);
            }
            let (line, rest) = match memchr::memchr(b'\n', self.rest.as_bytes()) {
                Some(i) => (&self.rest[..i], &self.rest[i + 1..]),
                None => (self.rest, ""),
            };
            self.rest = rest;
            if line.contains('\r') || line.contains('\t') {
                return None;
            }
            let indent = line.len() - line.trim_start_matches(' ').len();
            let content = &line[indent..];
            if content.is_empty() {
                continue;
            }
            if content.starts_with('#') {
                continue;
            }
            if content.ends_with(' ') {
                // Trailing whitespace interacts with YAML scalar rules;
                // machine-generated files never have it.
                return None;
            }
            self.line = Some((indent, content));
            return Some(self.line);
        }
    }

    fn take_line(&mut self) -> Option<Option<(usize, &'a str)>> {
        let line = self.peek_line()?;
        self.line = None;
        Some(line)
    }
}

fn scan_key(s: &str) -> Option<(String, &str)> {
    if let Some(inner) = s.strip_prefix('"') {
        let end = memchr::memchr2(b'"', b'\\', inner.as_bytes())?;
        if inner.as_bytes()[end] == b'\\' {
            return None;
        }
        return Some((inner[..end].to_string(), &inner[end + 1..]));
    }
    let end = memchr::memchr(b':', s.as_bytes())?;
    let key = &s[..end];
    plain_scalar_ok(key)?;
    Some((key.to_string(), &s[end..]))
}

fn scan_string_value(s: &str) -> Option<String> {
    if let Some(inner) = s.strip_prefix('"') {
        let end = memchr::memchr2(b'"', b'\\', inner.as_bytes())?;
        if inner.as_bytes()[end] == b'\\' || !inner[end + 1..].is_empty() {
            return None;
        }
        return Some(inner[..end].to_string());
    }
    plain_scalar_ok(s)?;
    Some(s.to_string())
}

fn plain_scalar_ok(s: &str) -> Option<()> {
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    if !bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        return None;
    }
    match bytes[0] {
        b'!' | b'&' | b'*' | b'|' | b'>' | b'%' | b'@' | b'`' | b'\'' | b'"' | b'{' | b'}'
        | b'[' | b']' | b',' | b'#' | b'?' => return None,
        // `~` is null only as the entire scalar; `~16` (semver range) is a
        // plain string.
        b'~' if bytes.len() == 1 => return None,
        b'-' | b':' if bytes.len() == 1 || bytes[1] == b' ' => return None,
        _ => {}
    }
    if s.contains(": ") || s.ends_with(':') || s.contains(" #") {
        return None;
    }
    if matches!(
        s,
        "null" | "Null" | "NULL" | "true" | "True" | "TRUE" | "false" | "False" | "FALSE"
    ) {
        return None;
    }
    let core = s.strip_prefix('-').unwrap_or(s);
    if s.starts_with('+')
        || core.starts_with("0x")
        || core.starts_with("0o")
        || core.starts_with("0b")
    {
        return None;
    }
    if matches!(
        s,
        ".inf" | ".Inf" | ".INF" | "-.inf" | "-.Inf" | "-.INF" | ".nan" | ".NaN" | ".NAN"
    ) {
        return None;
    }
    let all_digits = !core.is_empty() && core.bytes().all(|b| b.is_ascii_digit());
    if all_digits {
        // Ints without leading zeros round-trip as raw text; leading-zero
        // forms are strings under YAML 1.2. 64-bit overflow could take a
        // different path, so huge ints bail.
        if core.len() > 18 && !core.starts_with('0') {
            return None;
        }
        return Some(());
    }
    // Float-like forms (`1.5`, `1e3`, `.5`) may normalize. Rust's float
    // parser also accepts words like `nan` and `inf` that YAML types as
    // strings (the npm package `nan` is a real dependency key), so only
    // digit- or dot-led scalars are candidates.
    let yaml_numeric_lead = core.starts_with(|c: char| c.is_ascii_digit()) || core.starts_with('.');
    if yaml_numeric_lead && s.parse::<f64>().is_ok() {
        return None;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::{
        berry::LockfileData,
        differential::{self, Rng},
    };

    fn assert_fast_matches_serde(input: &str) {
        let fast = parse(input).expect("fast path must accept this input");
        let fast_data = LockfileData::try_from(fast).expect("fast entries convert");
        let serde_data: LockfileData =
            serde_yaml_ng::from_str(input).expect("serde path must accept this input");
        assert_eq!(fast_data.metadata, serde_data.metadata);
        assert_eq!(fast_data.packages, serde_data.packages);
    }

    fn assert_falls_back(input: &str) {
        assert!(
            parse(input).is_none(),
            "input should be outside the fast subset"
        );
    }

    const HEADER: &str = "# This file is generated by running \"yarn install\".\n\n__metadata:\n  \
                          version: 8\n  cacheKey: 10c0\n\n";

    #[test]
    fn test_basic_lockfile_differential() {
        assert_fast_matches_serde(&format!(
            "{HEADER}\"@scope/pkg@npm:^1.0.0, @scope/pkg@npm:^1.2.0\":\n  version: 1.2.6\n  \
             resolution: \"@scope/pkg@npm:1.2.6\"\n  dependencies:\n    lodash: \
             \"npm:^4.17.21\"\n    nan: \"npm:^2.13.2\"\n  checksum: 10c0/e93016ab\n  \
             languageName: node\n  linkType: hard\n"
        ));
    }

    #[test]
    fn test_plain_scalar_typing_differential() {
        assert_fast_matches_serde(&format!(
            "{HEADER}\"a@npm:^1\":\n  version: 1.2.3\n  resolution: \"a@npm:1.2.3\"\n  \
             peerDependencies:\n    react: ~16\n    webpack: 3 || 4 || 5\n    nan: 2\n    zero: \
             012\n  languageName: node\n  linkType: hard\n"
        ));
    }

    #[test]
    fn test_meta_maps_and_bin_differential() {
        assert_fast_matches_serde(&format!(
            "{HEADER}\"b@npm:^2\":\n  version: 2.0.0\n  resolution: \"b@npm:2.0.0\"\n  \
             dependenciesMeta:\n    fsevents:\n      optional: true\n      built: false\n  \
             peerDependenciesMeta:\n    react:\n      optional: true\n  bin:\n    cmd: \
             ./bin/cmd.js\n  conditions: os=darwin & cpu=x64\n  languageName: node\n  linkType: \
             hard\n"
        ));
    }

    #[test]
    fn test_patch_protocol_keys_differential() {
        assert_fast_matches_serde(&format!(
            "{HEADER}\"c@patch:c@npm%3A1.0.0#~/.yarn/patches/c-npm-1.0.0-abc.patch::version=1.0.0&\
             hash=cafe\":\n  version: 1.0.0\n  resolution: \
             \"c@patch:c@npm%3A1.0.0#~/.yarn/patches/c-npm-1.0.0-abc.patch::version=1.0.0&\
             hash=cafe\"\n  languageName: node\n  linkType: hard\n"
        ));
    }

    #[test]
    fn test_bails_outside_subset() {
        assert_falls_back(&format!(
            "{HEADER}\"a@npm:^1\":\n  version: 1.5\n  resolution: \"a@npm:1.5\"\n"
        ));
        assert_falls_back(&format!(
            "{HEADER}\"a@npm:^1\":\n  version: true\n  resolution: \"a@npm:x\"\n"
        ));
        assert_falls_back(&format!(
            "{HEADER}\"a\\\"b@npm:^1\":\n  version: 1.0.0\n  resolution: \"x\"\n"
        ));
        assert_falls_back(&format!(
            "{HEADER}\"a@npm:^1\":\n  version: 1.0.0\n  resolution: \"x\"\n  unknownBlock:\n    \
             key: value\n"
        ));
        assert_falls_back(&format!(
            "{HEADER}\"a@npm:^1\":\n  version: 1.0.0\n  resolution: \"x\"\n  dependencies:\n  \
             languageName: node\n"
        ));
        assert_falls_back(&format!(
            "{HEADER}\"a@npm:^1\":\n  version: 1.0.0\n  resolution: \"x\"\n  dependencies:\n"
        ));
        assert_falls_back(&format!(
            "{HEADER}\"a@npm:^1\":\n  version: 1.0.0\n  resolution: \"x\"\n  dependenciesMeta:\n  \
             languageName: node\n"
        ));
        assert_falls_back(&format!(
            "{HEADER}\"a@npm:^1\":\n  version: 1.0.0\n  resolution: \"x\"\n  \
             peerDependenciesMeta:\n    react:\n  languageName: node\n"
        ));
        assert_falls_back("__metadata:\r\n  version: 8\r\n");
    }

    fn large_lockfile() -> String {
        let mut input = HEADER.to_string();
        let mut i = 0;
        while input.len() < 2 * PARALLEL_PARSE_MIN_BYTES {
            input.push_str(&format!(
                "\"pkg-{i}@npm:^1.0.0, pkg-{i}@npm:^1.1.0\":\n  version: 1.1.{i}\n  resolution: \
                 \"pkg-{i}@npm:1.1.{i}\"\n  dependencies:\n    dep-a: \"npm:^{i}.0.0\"\n    \
                 dep-b: \"npm:~2\"\n  dependenciesMeta:\n    dep-a:\n      optional: true\n  \
                 checksum: 10c0/{i:08x}\n  languageName: node\n  linkType: hard\n\n"
            ));
            if i % 97 == 0 {
                input.push_str("# interleaved comment\n\n");
            }
            i += 1;
        }
        input
    }

    #[test]
    fn test_chunked_parse_matches_sequential_and_serde() {
        let input = large_lockfile();
        let chunks = entry_chunks(&input, 8);
        assert!(chunks.len() > 1, "input must exercise the chunked path");
        assert_eq!(chunks.concat(), input, "chunks must tile the input");
        for chunk in &chunks[1..] {
            assert!(chunk.starts_with('"'), "chunks start at entry lines");
        }

        let mut sequential = BTreeMap::new();
        parse_entries(&input, |key, entry| {
            sequential.insert(key, entry);
        })
        .expect("sequential parse");
        let chunked = parse(&input).expect("chunked parse");
        assert_eq!(chunked.len(), sequential.len());
        let chunked = LockfileData::try_from(chunked).expect("chunked entries convert");
        let sequential = LockfileData::try_from(sequential).expect("sequential entries convert");
        assert_eq!(chunked.metadata, sequential.metadata);
        assert_eq!(chunked.packages, sequential.packages);
        assert_fast_matches_serde(&input);
    }

    #[test]
    fn test_chunked_parse_bails_like_sequential() {
        let mut input = large_lockfile();
        input.push_str("\"late@npm:^1\":\n  version: 1.0.0\n\tresolution: \"late@npm:1.0.0\"\n");
        assert!(entry_chunks(&input, 8).len() > 1);
        assert_falls_back(&input);
    }

    #[test]
    fn test_semantic_errors_use_serde_path() {
        let missing_metadata = "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: \"x\"\n";
        assert!(parse(missing_metadata).is_some());
        assert!(LockfileData::from_bytes(missing_metadata.as_bytes()).is_err());

        let missing_resolution = &format!("{HEADER}\"a@npm:^1\":\n  version: 1.0.0\n");
        assert!(parse(missing_resolution).is_some());
        assert!(LockfileData::from_bytes(missing_resolution.as_bytes()).is_err());
    }

    const BERRY_REPLAY: &str = "TURBO_LOCKFILES_REPLAY_BERRY";
    const BERRY_DEFAULT_CASES: usize = 48;
    const BERRY_LONG_CASES: usize = 1024;

    const VB_CACHE_KEY: u16 = 1 << 0;
    const VB_COMMENTS: u16 = 1 << 1;
    const VB_REVERSE: u16 = 1 << 2;
    const VB_ALL: [u16; 3] = [VB_CACHE_KEY, VB_COMMENTS, VB_REVERSE];

    const BE_DEPS: u16 = 1 << 0;
    const BE_PEER_DEPS: u16 = 1 << 1;
    const BE_DEPS_META: u16 = 1 << 2;
    const BE_PEER_META: u16 = 1 << 3;
    const BE_BIN: u16 = 1 << 4;
    const BE_CHECKSUM: u16 = 1 << 5;
    const BE_CONDITIONS: u16 = 1 << 6;
    const BE_LANG: u16 = 1 << 7;
    const BE_LINK: u16 = 1 << 8;
    const BE_UNKNOWN_SCALAR: u16 = 1 << 9;
    const BE_QUOTED_KEY: u16 = 1 << 10;
    const BE_ALL: [u16; 11] = [
        BE_DEPS,
        BE_PEER_DEPS,
        BE_DEPS_META,
        BE_PEER_META,
        BE_BIN,
        BE_CHECKSUM,
        BE_CONDITIONS,
        BE_LANG,
        BE_LINK,
        BE_UNKNOWN_SCALAR,
        BE_QUOTED_KEY,
    ];

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum BerryDecline {
        TrailingSpace,
        TabComment,
        Crlf,
        UnknownBlock,
        EmptyDependencies,
        FloatVersion,
        InvalidEscapeKey,
        MissingMetadata,
        MissingResolution,
        CacheKeyInPackage,
    }

    impl BerryDecline {
        const ALL: [Self; 10] = [
            Self::TrailingSpace,
            Self::TabComment,
            Self::Crlf,
            Self::UnknownBlock,
            Self::EmptyDependencies,
            Self::FloatVersion,
            Self::InvalidEscapeKey,
            Self::MissingMetadata,
            Self::MissingResolution,
            Self::CacheKeyInPackage,
        ];

        fn declines_parse(self) -> bool {
            !matches!(
                self,
                Self::MissingMetadata | Self::MissingResolution | Self::CacheKeyInPackage
            )
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    struct BerryEntry {
        key: String,
        variant: u8,
        flags: u16,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct BerryCase {
        flags: u16,
        entries: Vec<BerryEntry>,
        decline: Option<BerryDecline>,
    }

    const BERRY_DEP_VALUES: [&str; 6] = [
        "\"npm:^1.0.0\"",
        "npm:^4.17.21",
        "~16",
        "3 || 4 || 5",
        "2",
        "012",
    ];

    impl BerryCase {
        fn render(&self) -> String {
            let mut out = String::new();
            if self.flags & VB_COMMENTS != 0 {
                out.push_str("# generated berry lockfile\n\n");
            }
            if self.decline != Some(BerryDecline::MissingMetadata) {
                out.push_str("__metadata:\n  version: 8\n");
                if self.flags & VB_CACHE_KEY != 0 {
                    out.push_str("  cacheKey: 10c0\n");
                }
                out.push('\n');
            }
            if self.decline == Some(BerryDecline::TabComment) {
                out.push_str("# tab\tcomment\n");
            }
            let mut render_entry = |index: usize, entry: &BerryEntry| {
                if self.flags & VB_COMMENTS != 0 && index > 0 {
                    out.push_str("# next entry\n");
                }
                let first = index == 0;
                let key = if first && self.decline == Some(BerryDecline::InvalidEscapeKey) {
                    "a\"b@npm:^1".to_string()
                } else {
                    entry.key.clone()
                };
                let key_line = if entry.flags & BE_QUOTED_KEY != 0 || key.contains('"') {
                    format!("\"{}\":", key.replace('"', "\\\""))
                } else if key.contains(':') || key.starts_with('@') {
                    format!("\"{key}\":")
                } else {
                    format!("{key}:")
                };
                out.push_str(&key_line);
                out.push('\n');
                let version = if first && self.decline == Some(BerryDecline::FloatVersion) {
                    "1.5".to_string()
                } else {
                    format!("1.{}.{index}", entry.variant)
                };
                let version_line = if first && self.decline == Some(BerryDecline::TrailingSpace) {
                    format!("  version: {version}  ")
                } else {
                    format!("  version: {version}")
                };
                out.push_str(&version_line);
                out.push('\n');
                if !(first && self.decline == Some(BerryDecline::MissingResolution)) {
                    out.push_str(&format!(
                        "  resolution: \"pkg-{index}@npm:1.{}.{index}\"\n",
                        entry.variant
                    ));
                }
                if first && self.decline == Some(BerryDecline::CacheKeyInPackage) {
                    out.push_str("  cacheKey: 10c0\n");
                }
                if entry.flags & BE_DEPS != 0 {
                    out.push_str("  dependencies:\n");
                    let count = if entry.variant.is_multiple_of(2) {
                        1
                    } else {
                        2
                    };
                    for dep in 0..count {
                        let value = BERRY_DEP_VALUES
                            [(entry.variant as usize + dep) % BERRY_DEP_VALUES.len()];
                        out.push_str(&format!("    dep-{dep}: {value}\n"));
                    }
                }
                if entry.flags & BE_PEER_DEPS != 0 {
                    out.push_str("  peerDependencies:\n");
                    let count = if entry.variant.is_multiple_of(2) {
                        1
                    } else {
                        2
                    };
                    for dep in 0..count {
                        let value = BERRY_DEP_VALUES
                            [(entry.variant as usize + dep + 1) % BERRY_DEP_VALUES.len()];
                        out.push_str(&format!("    peer-{dep}: {value}\n"));
                    }
                }
                if entry.flags & BE_DEPS_META != 0 {
                    out.push_str(
                        "  dependenciesMeta:\n    dep-0:\n      optional: true\n      unplugged: \
                         false\n      built: true\n",
                    );
                }
                if entry.flags & BE_PEER_META != 0 {
                    out.push_str("  peerDependenciesMeta:\n    peer-0:\n      optional: true\n");
                }
                if entry.flags & BE_BIN != 0 {
                    out.push_str("  bin:\n    cmd: ./bin/cmd.js\n");
                }
                if entry.flags & BE_CHECKSUM != 0 {
                    out.push_str(&format!("  checksum: 10c0/abc{index}\n"));
                }
                if entry.flags & BE_CONDITIONS != 0 {
                    out.push_str("  conditions: os=darwin & cpu=x64\n");
                }
                if entry.flags & BE_LANG != 0 {
                    out.push_str("  languageName: node\n");
                }
                if entry.flags & BE_LINK != 0 {
                    out.push_str("  linkType: hard\n");
                }
                if entry.flags & BE_UNKNOWN_SCALAR != 0 {
                    out.push_str("  futureField: value\n");
                }
                if first && self.decline == Some(BerryDecline::UnknownBlock) {
                    out.push_str("  unknownBlock:\n    key: value\n");
                }
                if first && self.decline == Some(BerryDecline::EmptyDependencies) {
                    out.push_str("  dependencies:\n");
                }
                out.push('\n');
            };
            if self.flags & VB_REVERSE != 0 {
                for (index, entry) in self.entries.iter().enumerate().rev() {
                    render_entry(index, entry);
                }
            } else {
                for (index, entry) in self.entries.iter().enumerate() {
                    render_entry(index, entry);
                }
            }
            if self.decline == Some(BerryDecline::Crlf) {
                out = out.replace('\n', "\r\n");
            }
            out
        }
    }

    fn generate_berry_case(rng: &mut Rng, index: usize) -> BerryCase {
        let mut flags = 0u16;
        if index < VB_ALL.len() {
            flags |= VB_ALL[index];
        }
        for bit in VB_ALL {
            if rng.bool() {
                flags |= bit;
            }
        }
        let entry_count = rng.below(3);
        let mut entries = Vec::with_capacity(entry_count);
        for entry_index in 0..entry_count {
            let mut entry_flags = 0u16;
            for bit in BE_ALL {
                if rng.below(3) == 0 {
                    entry_flags |= bit;
                }
            }
            if index < BE_ALL.len() && entry_index == 0 {
                entry_flags |= BE_ALL[index];
            }
            let key = if entry_flags & BE_QUOTED_KEY != 0 || rng.bool() {
                format!("@scope/pkg-{entry_index}@npm:^1.0.0")
            } else {
                format!("pkg-{entry_index}@^1.0.0")
            };
            entries.push(BerryEntry {
                key,
                variant: rng.below(4) as u8,
                flags: entry_flags,
            });
        }
        BerryCase {
            flags,
            entries,
            decline: None,
        }
    }

    fn compare_berry_data(left: &LockfileData, right: &LockfileData) -> Result<(), String> {
        if left.metadata != right.metadata {
            return Err(String::from("berry metadata diverged"));
        }
        if left.packages != right.packages {
            return Err(String::from("berry packages diverged"));
        }
        Ok(())
    }

    fn check_berry_yaml(input: &str) -> Result<(), String> {
        let entries =
            parse(input).ok_or_else(|| String::from("fast path declined supported input"))?;
        let fast_data = LockfileData::try_from(entries)
            .map_err(|error| format!("fast entries failed conversion: {error}"))?;
        let serde_data: LockfileData = serde_yaml_ng::from_str(input)
            .map_err(|error| format!("serde parse error: {error}"))?;
        compare_berry_data(&fast_data, &serde_data)?;
        let via_api = LockfileData::from_bytes(input.as_bytes())
            .map_err(|error| format!("from_bytes error: {error}"))?;
        compare_berry_data(&fast_data, &via_api)?;
        let encoded = format!("{fast_data}");
        let reparsed = LockfileData::from_bytes(encoded.as_bytes())
            .map_err(|error| format!("round-trip parse error: {error}"))?;
        compare_berry_data(&fast_data, &reparsed)?;
        Ok(())
    }

    fn check_berry_fallback_yaml(input: &str) -> Result<(), String> {
        let fallback = LockfileData::from_bytes(input.as_bytes());
        let serde = serde_yaml_ng::from_str::<LockfileData>(input);
        match (fallback, serde) {
            (Ok(fallback), Ok(serde)) => compare_berry_data(&fallback, &serde),
            (Err(fallback), Err(serde)) => {
                let fallback = fallback.to_string();
                let serde = serde.to_string();
                if fallback == serde
                    || fallback
                        .strip_prefix("Unable to parse yaml: ")
                        .is_some_and(|rest| rest == serde)
                {
                    Ok(())
                } else {
                    Err(format!(
                        "fallback error diverged from serde: {fallback} vs {serde}"
                    ))
                }
            }
            (fallback, serde) => Err(format!(
                "fallback result kind diverged from serde: {:?} vs {:?}",
                fallback.map(|_| ()),
                serde.map(|_| ())
            )),
        }
    }

    fn check_berry_supported(case: &BerryCase) -> Result<(), String> {
        let input = case.render();
        check_berry_yaml(&input)?;
        let data = LockfileData::from_bytes(input.as_bytes())
            .map_err(|error| format!("from_bytes error: {error}"))?;
        if data.metadata.version != "8" {
            return Err(format!(
                "metadata version diverged: {}",
                data.metadata.version
            ));
        }
        let expected_keys: BTreeSet<_> =
            case.entries.iter().map(|entry| entry.key.clone()).collect();
        let actual_keys: BTreeSet<_> = data.packages.keys().cloned().collect();
        if actual_keys != expected_keys {
            return Err(format!(
                "package keys mismatch: {actual_keys:?} != {expected_keys:?}"
            ));
        }
        for (index, entry) in case.entries.iter().enumerate() {
            let expected_version = format!("1.{}.{index}", entry.variant);
            let package = data
                .packages
                .get(&entry.key)
                .ok_or_else(|| format!("missing generated package {}", entry.key))?;
            if package.version != expected_version {
                return Err(format!(
                    "package version mismatch for {}: {} != {expected_version}",
                    entry.key, package.version
                ));
            }
        }
        Ok(())
    }

    fn check_berry_decline(case: &BerryCase) -> Result<(), String> {
        let input = case.render();
        let parsed = parse(&input);
        let decline = case.decline.expect("decline case has a kind");
        if decline.declines_parse() {
            if parsed.is_some() {
                return Err(String::from("decline input stayed on the fast path"));
            }
        } else if parsed.is_none() {
            return Err(String::from(
                "semantic-fallback input declined before semantic conversion",
            ));
        }
        check_berry_fallback_yaml(&input)
    }

    fn berry_shrinks(case: &BerryCase) -> Vec<BerryCase> {
        let mut candidates = Vec::new();
        for bit in VB_ALL {
            if case.flags & bit != 0 {
                let mut candidate = case.clone();
                candidate.flags &= !bit;
                candidates.push(candidate);
            }
        }
        if !case.entries.is_empty() {
            let mut candidate = case.clone();
            candidate.entries.pop();
            candidates.push(candidate);
        }
        for index in 0..case.entries.len() {
            for bit in BE_ALL {
                if case.entries[index].flags & bit != 0 {
                    let mut candidate = case.clone();
                    candidate.entries[index].flags &= !bit;
                    candidates.push(candidate);
                }
            }
            if case.entries[index].variant != 0 {
                let mut candidate = case.clone();
                candidate.entries[index].variant = 0;
                candidates.push(candidate);
            }
        }
        candidates
    }

    fn run_berry_generated(count: usize, seed: u64, decline: bool, test_filter: &str) {
        let mut rng = Rng::new(seed);
        for index in 0..count {
            let mut case = generate_berry_case(&mut rng, index);
            if decline {
                case.decline = Some(BerryDecline::ALL[index % BerryDecline::ALL.len()]);
                if case.entries.is_empty() {
                    case.entries.push(BerryEntry {
                        key: String::from("pkg-0@^1.0.0"),
                        variant: 0,
                        flags: 0,
                    });
                }
            }
            let check = |candidate: &BerryCase| {
                if decline {
                    check_berry_decline(candidate)
                } else {
                    check_berry_supported(candidate)
                }
            };
            if let Err(error) = check(&case) {
                let minimized = differential::shrink(case.clone(), berry_shrinks, |candidate| {
                    let input = candidate.render();
                    let parsed = parse(&input).is_some();
                    let expect_parsed = candidate
                        .decline
                        .is_some_and(|decline| !decline.declines_parse());
                    let contract = if decline {
                        parsed == expect_parsed
                    } else {
                        parsed
                    };
                    contract && check(candidate).is_err()
                });
                let input = minimized.render();
                let detail = check(&minimized).unwrap_err();
                let name = if decline {
                    "berry-decline.lock"
                } else {
                    "berry-supported.lock"
                };
                let path = differential::save_failure(name, &input);
                panic!(
                    "berry generated differential failure (seed {seed}, case \
                     {index})\n{detail}\n--- minimized input ---\n{input}\n--- replay \
                     ---\n{BERRY_REPLAY}={} cargo test -p turborepo-lockfiles \
                     {test_filter}\noriginal error: {error}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn test_generated_berry_supported_differential() {
        if let Some(input) = differential::replay_input(BERRY_REPLAY) {
            if parse(&input).is_some() {
                check_berry_yaml(&input).expect("berry replay failed");
            } else {
                check_berry_fallback_yaml(&input).expect("berry decline replay failed");
            }
            return;
        }
        run_berry_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", BERRY_DEFAULT_CASES),
            0x4245_5252_0000_0001,
            false,
            "test_generated_berry_supported_differential",
        );
    }

    #[test]
    fn test_generated_berry_decline_differential() {
        if let Some(input) = differential::replay_input(BERRY_REPLAY) {
            if parse(&input).is_some() {
                check_berry_yaml(&input).expect("berry replay failed");
            } else {
                check_berry_fallback_yaml(&input).expect("berry decline replay failed");
            }
            return;
        }
        run_berry_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", BERRY_DEFAULT_CASES),
            0x4245_5252_0000_0002,
            true,
            "test_generated_berry_decline_differential",
        );
    }

    #[test]
    #[ignore = "extended lockfile fast-path sweep; run with --ignored"]
    fn test_generated_berry_supported_differential_long() {
        run_berry_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", BERRY_LONG_CASES),
            0x4245_5252_0000_0001,
            false,
            "test_generated_berry_supported_differential_long",
        );
    }

    #[test]
    #[ignore = "extended lockfile fast-path sweep; run with --ignored"]
    fn test_generated_berry_decline_differential_long() {
        run_berry_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", BERRY_LONG_CASES),
            0x4245_5252_0000_0002,
            true,
            "test_generated_berry_decline_differential_long",
        );
    }
}
