use super::{
    Entry, Map,
    de::{Budget, VALUE_COST},
};

pub(super) fn parse(input: &str) -> Option<Map<String, Entry>> {
    let mut parser = Parser {
        rest: input,
        line: None,
        budget: Budget::of(input),
    };
    parser.parse_document()
}

struct Parser<'a> {
    rest: &'a str,
    line: Option<(usize, &'a str)>,
    budget: Budget,
}

const PSEUDO_FIRST_EXCLUDED: &[u8] = b"\r\n\t ?:,][{}#&*!|>'\"%@`-";
const PSEUDO_TAIL_EXCLUDED: &[u8] = b"\r\n\t,][{}:#\"'";

impl<'a> Parser<'a> {
    fn parse_document(&mut self) -> Option<Map<String, Entry>> {
        let mut entries = Map::new();
        while let Some((indent, _)) = self.peek_line()? {
            if indent != 0 {
                return None;
            }
            self.parse_top_entry(&mut entries)?;
        }
        Some(entries)
    }

    fn parse_top_entry(&mut self, entries: &mut Map<String, Entry>) -> Option<()> {
        let (_, content) = self.take_line()??;
        let keys = scan_entry_keys(content)?;

        let (entry, bytes) = self.parse_entry_body()?;
        let (last, firsts) = keys.split_last()?;
        if !self.budget.charge(
            firsts
                .len()
                .saturating_mul(VALUE_COST.saturating_add(bytes)),
        ) {
            return None;
        }
        for key in firsts {
            entries.insert(key.clone(), entry.clone());
        }
        entries.insert(last.clone(), entry);
        Some(())
    }

    fn parse_entry_body(&mut self) -> Option<(Entry, usize)> {
        let mut entry = Entry::default();
        let mut version = None;
        let mut bytes = VALUE_COST;
        while let Some((indent, _)) = self.peek_line()? {
            if indent == 0 {
                break;
            }
            if indent != 2 {
                return None;
            }
            let (_, content) = self.take_line()??;
            match parse_pair_line(content)? {
                Pair::Nested(key) => {
                    let map = self.parse_scalar_map(4)?;
                    bytes += map_bytes(&key, &map);
                    match key.as_str() {
                        "dependencies" => entry.dependencies = Some(map),
                        "optionalDependencies" => entry.optional_dependencies = Some(map),
                        _ => {}
                    }
                }
                Pair::Scalar(key, value) => {
                    bytes += field_bytes(&key, &value);
                    assign_field(&mut entry, &mut version, &key, value);
                }
            }
        }
        entry.version = version?;
        Some((entry, bytes))
    }

    fn parse_scalar_map(&mut self, indent_want: usize) -> Option<Map<String, String>> {
        let mut map = Map::new();
        while let Some((indent, content)) = self.peek_line()? {
            if indent < indent_want {
                break;
            }
            if indent != indent_want || content.starts_with('-') {
                return None;
            }
            let (_, content) = self.take_line()??;
            match parse_pair_line(content)? {
                Pair::Scalar(key, value) => {
                    map.insert(key, value);
                }
                Pair::Nested(_) => return None,
            }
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

fn field_bytes(key: &str, value: &str) -> usize {
    VALUE_COST + key.len() + value.len()
}

fn map_bytes(key: &str, map: &Map<String, String>) -> usize {
    VALUE_COST
        + key.len()
        + map
            .iter()
            .map(|(dependency, range)| field_bytes(dependency, range))
            .sum::<usize>()
}

fn assign_field(entry: &mut Entry, version: &mut Option<String>, key: &str, value: String) {
    match key {
        "name" => entry.name = Some(value),
        "version" => *version = Some(value),
        "uid" => entry.uid = Some(value),
        "resolved" => entry.resolved = Some(value),
        "integrity" => entry.integrity = Some(value),
        "registry" => entry.registry = Some(value),
        _ => {}
    }
}

enum Pair {
    Nested(String),
    Scalar(String, String),
}

fn parse_pair_line(content: &str) -> Option<Pair> {
    if let Some((key, rest)) = scan_key(content) {
        let rest = rest.trim_start_matches(' ');
        if let Some(after_colon) = rest.strip_prefix(':') {
            let after_colon = after_colon.trim_start_matches(' ');
            if after_colon.is_empty() {
                return Some(Pair::Nested(key));
            }
            return Some(Pair::Scalar(key, scan_colon_value(after_colon)?));
        }
    }
    let (key, rest) = scan_legacy_token(content)?;
    let rest_trimmed = rest.trim_start_matches(' ');
    if let Some(after_colon) = rest_trimmed.strip_prefix(':') {
        let after_colon = after_colon.trim_start_matches(' ');
        if after_colon.is_empty() {
            return Some(Pair::Nested(key));
        }
        return Some(Pair::Scalar(key, scan_colon_value(after_colon)?));
    }
    if rest.starts_with(' ') && !rest_trimmed.is_empty() {
        return Some(Pair::Scalar(key, scan_legacy_value(rest_trimmed)?));
    }
    None
}

fn scan_key(s: &str) -> Option<(String, &str)> {
    if s.as_bytes().first() == Some(&b'"') {
        return scan_quoted(s);
    }
    scan_pseudostring(s)
}

fn scan_entry_keys(content: &str) -> Option<Vec<String>> {
    let ends_clean = |rest: &str| -> Option<()> {
        let rest = rest.trim_start_matches(' ').strip_prefix(':')?;
        rest.trim_start_matches(' ').is_empty().then_some(())
    };

    if let Some((key, rest)) = scan_key(content)
        && ends_clean(rest).is_some()
    {
        return Some(vec![key]);
    }

    let mut keys = Vec::new();
    let mut rest = content;
    loop {
        let (key, after) = scan_legacy_token(rest)?;
        keys.push(key);
        let after = after.trim_start_matches(' ');
        if let Some(after_comma) = after.strip_prefix(',') {
            rest = after_comma.trim_start_matches(' ');
            continue;
        }
        ends_clean(after)?;
        return Some(keys);
    }
}

fn is_typed_literal_prefix(s: &str) -> bool {
    s.starts_with("null") || s.starts_with("true") || s.starts_with("false")
}

fn scan_colon_value(s: &str) -> Option<String> {
    if s.as_bytes().first() == Some(&b'"') {
        let (value, rest) = scan_quoted(s)?;
        if !rest.is_empty() {
            return None;
        }
        return Some(value);
    }
    if is_typed_literal_prefix(s) {
        return None;
    }
    let (value, rest) = scan_pseudostring(s)?;
    if !rest.is_empty() {
        return None;
    }
    Some(value)
}

fn scan_legacy_value(s: &str) -> Option<String> {
    if s.as_bytes().first() == Some(&b'"') {
        let (value, rest) = scan_quoted(s)?;
        if !rest.is_empty() {
            return None;
        }
        return Some(value);
    }
    if is_typed_literal_prefix(s) {
        return None;
    }
    let (value, rest) = scan_legacy_token(s)?;
    if !rest.is_empty() {
        return None;
    }
    Some(value)
}

fn scan_legacy_token(s: &str) -> Option<(String, &str)> {
    if s.as_bytes().first() == Some(&b'"') {
        return scan_quoted(s);
    }
    let bytes = s.as_bytes();
    let body_start = if s.starts_with("--") { 2 } else { 0 };
    let first = *bytes.get(body_start)?;
    if !(first.is_ascii_alphanumeric() || first == b'/') {
        return None;
    }
    let mut end = body_start + 1;
    while end < bytes.len() {
        let b = bytes[end];
        if !b.is_ascii() {
            return None;
        }
        if matches!(b, b'\r' | b'\n' | b'\t' | b' ' | b':' | b',') {
            break;
        }
        end += 1;
    }
    Some((s[..end].to_string(), &s[end..]))
}

fn scan_quoted(s: &str) -> Option<(String, &str)> {
    let inner = &s[1..];
    let bytes = inner.as_bytes();
    let mut out = String::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                out.push_str(&inner[start..i]);
                return Some((out, &inner[i + 1..]));
            }
            b'\\' => {
                out.push_str(&inner[start..i]);
                let decoded = match bytes.get(i + 1)? {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    _ => return None,
                };
                out.push(decoded);
                i += 2;
                start = i;
            }
            _ => i += 1,
        }
    }
    None
}

fn scan_pseudostring(s: &str) -> Option<(String, &str)> {
    let bytes = s.as_bytes();
    let first = *bytes.first()?;
    if !first.is_ascii() || PSEUDO_FIRST_EXCLUDED.contains(&first) {
        return None;
    }
    let mut end = 1;
    while end < bytes.len() {
        let b = bytes[end];
        if !b.is_ascii() {
            return None;
        }
        if b == b' ' {
            let mut probe = end;
            while probe < bytes.len() && bytes[probe] == b' ' {
                probe += 1;
            }
            match bytes.get(probe) {
                Some(&next) if !next.is_ascii() => return None,
                Some(&next) if !PSEUDO_TAIL_EXCLUDED.contains(&next) => end = probe + 1,
                _ => break,
            }
            continue;
        }
        if PSEUDO_TAIL_EXCLUDED.contains(&b) {
            break;
        }
        end += 1;
    }
    let raw = &s[..end];
    Some((raw.trim_matches(' ').to_string(), &s[end..]))
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::differential::{self, Rng};

    fn assert_fast_matches_nom(input: &str) {
        let fast = parse(input).expect("fast path must accept this input");
        let value = super::super::de::parse_syml(input).expect("nom accepts");
        let nom: Map<String, Entry> = serde_json::from_value(value).expect("serde accepts");
        assert_eq!(fast, nom);
    }

    fn assert_falls_back(input: &str) {
        assert!(
            parse(input).is_none(),
            "input should be outside the fast subset"
        );
    }

    #[test]
    fn test_basic_lockfile_differential() {
        assert_fast_matches_nom(
            r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1


"@babel/code-frame@^7.0.0", "@babel/code-frame@^7.10.4":
  version "7.24.2"
  resolved "https://registry.yarnpkg.com/@babel/code-frame/-/code-frame-7.24.2.tgz#718b4b19841809a58b29b68cde80bc5e1aa6d9ae"
  integrity sha512-y5+tLQyV8pg3fsiln67BVLD1P13Eg4lh5RW9mF0zUuvLrv9uIQ4MCL+CRT+FTsBlBjcIan6PGsLcBN0m3ClUyQ==
  dependencies:
    "@babel/highlight" "^7.24.2"
    picocolors "^1.0.0"

lodash@^4.17.21:
  version "4.17.21"
  resolved "https://registry.yarnpkg.com/lodash/-/lodash-4.17.21.tgz"
  integrity sha512-v2kDEe57lecTulaDIuNTPy3Ry4gLGJ6Z1O3vE1krgXZNrsQ+LFTGHVxVjcXPs17LhbZVGedAJv8XZ1tvj5FvSg==

fsevents@^2.3.2:
  version "2.3.3"
  resolved "https://registry.yarnpkg.com/fsevents/-/fsevents-2.3.3.tgz"
  integrity sha512-abc
  optionalDependencies:
    node-gyp "^9.0.0"
"#,
        );
    }

    #[test]
    fn test_file_deps_and_unquoted_values_differential() {
        assert_fast_matches_nom(
            r#""@repo/eslint-config@file:./packages/eslint-config":
  version "0.0.0"
  dependencies:
    eslint-config-prettier "8.6.0"

eslint-config-prettier@8.6.0:
  version "8.6.0"
  uid abc123
  registry npm
"#,
        );
    }

    #[test]
    fn test_multikey_legacy_key_rules() {
        assert_falls_back("_a@1, b@1:\n  version \"1.0.0\"\n");
        assert_falls_back("a@1, .b@1:\n  version \"1.0.0\"\n");
        assert!(super::super::de::parse_syml("_a@1, b@1:\n  version \"1.0.0\"\n").is_err());
        assert_fast_matches_nom("_a@1:\n  version \"1.0.0\"\n");
        assert_fast_matches_nom("--flag@1, b@1:\n  version \"1.0.0\"\n");
    }

    #[test]
    fn test_multikey_and_duplicate_keys_differential() {
        assert_fast_matches_nom(
            "a@^1, b@^2, c@^3:\n  version \"1.0.0\"\n\na@^1:\n  version \"2.0.0\"\n",
        );
    }

    #[test]
    fn test_escapes_differential() {
        assert_fast_matches_nom(
            "\"weird\\\"key\\\\name@^1\":\n  version \"1.0.0\"\n  resolved \"https://x.com/a\\nb\"\n",
        );
    }

    #[test]
    fn test_colon_field_form_differential() {
        assert_fast_matches_nom("foo@^1:\n  version: \"1.0.0\"\n  resolved: \"https://x\"\n");
    }

    #[test]
    fn test_unknown_fields_ignored_differential() {
        assert_fast_matches_nom(
            "foo@^1:\n  version \"1.0.0\"\n  languageName node\n  extra:\n    nested \"x\"\n",
        );
    }

    #[test]
    fn test_empty_and_comment_only_differential() {
        assert_fast_matches_nom("");
        assert_fast_matches_nom("# just a comment\n\n");
    }

    #[test]
    fn test_bails_outside_subset() {
        assert_falls_back("foo@^1:\n  version null\n");
        assert_falls_back("foo@^1:\n  version \"1\"\n  os:\n    - linux\n");
        assert_falls_back("foo@^1:\r\n  version \"1.0.0\"\r\n");
        assert_falls_back("\"a\\qb@^1\":\n  version \"1.0.0\"\n");
        assert_falls_back("foo@^1:\n  version \"1\"\n  a:\n    b:\n      c \"d\"\n");
    }

    #[test]
    fn test_missing_version_falls_back() {
        assert_falls_back("foo@^1:\n  resolved \"https://x\"\n");
    }

    #[test]
    fn test_multi_key_line_past_the_budget_falls_back() {
        let wide = |keys: usize, dependencies: usize| {
            let keys: Vec<String> = (0..keys).map(|key| format!("pkg{key}@^1.0.0")).collect();
            let mut lockfile = format!(
                "{}:\n  version \"1.0.0\"\n  dependencies:\n",
                keys.join(", ")
            );
            for dependency in 0..dependencies {
                lockfile.push_str(&format!("    dep{dependency} \"2.0.0\"\n"));
            }
            lockfile
        };
        assert_fast_matches_nom(&wide(10, 10));
        assert_falls_back(&wide(2_000, 2_000));
    }

    #[test]
    fn test_unknown_block_counts_towards_the_budget() {
        let wide = |keys: usize, block: usize| {
            let keys: Vec<String> = (0..keys).map(|key| format!("pkg{key}@^1.0.0")).collect();
            let mut lockfile = format!(
                "{}:\n  version \"1.0.0\"\n  peerDependencies:\n",
                keys.join(", ")
            );
            for dependency in 0..block {
                lockfile.push_str(&format!("    dep{dependency} \"2.0.0\"\n"));
            }
            lockfile
        };
        assert_fast_matches_nom(&wide(5, 5));
        assert_falls_back(&wide(1_000, 2_000));
    }

    const YARN_REPLAY: &str = "TURBO_LOCKFILES_REPLAY_YARN1";
    const YARN_DEFAULT_CASES: usize = 48;
    const YARN_LONG_CASES: usize = 1024;

    const VY_HEADER: u16 = 1 << 0;
    const VY_COMMENTS: u16 = 1 << 1;
    const VY_REVERSE: u16 = 1 << 2;
    const VY_ALL: [u16; 3] = [VY_HEADER, VY_COMMENTS, VY_REVERSE];

    const YE_RESOLVED: u16 = 1 << 0;
    const YE_INTEGRITY: u16 = 1 << 1;
    const YE_UID: u16 = 1 << 2;
    const YE_REGISTRY: u16 = 1 << 3;
    const YE_NAME: u16 = 1 << 4;
    const YE_DEPS: u16 = 1 << 5;
    const YE_OPT_DEPS: u16 = 1 << 6;
    const YE_UNKNOWN_SCALAR: u16 = 1 << 7;
    const YE_UNKNOWN_BLOCK: u16 = 1 << 8;
    const YE_COLON_STYLE: u16 = 1 << 9;
    const YE_QUOTED_KEY: u16 = 1 << 10;
    const YE_MULTIKEY: u16 = 1 << 11;
    const YE_ALL: [u16; 12] = [
        YE_RESOLVED,
        YE_INTEGRITY,
        YE_UID,
        YE_REGISTRY,
        YE_NAME,
        YE_DEPS,
        YE_OPT_DEPS,
        YE_UNKNOWN_SCALAR,
        YE_UNKNOWN_BLOCK,
        YE_COLON_STYLE,
        YE_QUOTED_KEY,
        YE_MULTIKEY,
    ];

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum YarnDecline {
        Crlf,
        TabComment,
        NullVersion,
        ListField,
        NestedBlock,
        MissingVersion,
        InvalidEscapeKey,
    }

    impl YarnDecline {
        const ALL: [Self; 7] = [
            Self::Crlf,
            Self::TabComment,
            Self::NullVersion,
            Self::ListField,
            Self::NestedBlock,
            Self::MissingVersion,
            Self::InvalidEscapeKey,
        ];
    }

    #[derive(Clone, Debug, PartialEq)]
    struct YarnEntry {
        variant: u8,
        flags: u16,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct YarnCase {
        flags: u16,
        entries: Vec<YarnEntry>,
        decline: Option<YarnDecline>,
    }

    fn yarn_entry_keys(entry: &YarnEntry, index: usize) -> Vec<String> {
        if entry.flags & YE_MULTIKEY != 0 {
            vec![
                format!("pkg-{index}-a@^1.0.0"),
                format!("pkg-{index}-b@^2.0.0"),
            ]
        } else {
            vec![format!("pkg-{index}@^1.0.0")]
        }
    }

    fn yarn_entry_version(entry: &YarnEntry, index: usize) -> String {
        format!("1.{}.{index}", entry.variant)
    }

    fn yarn_entry_dependencies(entry: &YarnEntry) -> Map<String, String> {
        let count = if entry.variant.is_multiple_of(2) {
            1
        } else {
            2
        };
        let mut deps = Map::new();
        for dep in 0..count {
            let value = if dep == 0 { "^1.0.0" } else { "2.0.0" };
            deps.insert(format!("dep-{dep}"), value.to_string());
        }
        deps
    }

    fn yarn_entry_optional_dependencies(entry: &YarnEntry) -> Map<String, String> {
        let count = if entry.variant.is_multiple_of(2) {
            1
        } else {
            2
        };
        let mut deps = Map::new();
        for dep in 0..count {
            let value = if dep == 0 { "^2.0.0" } else { "3.0.0" };
            deps.insert(format!("opt-dep-{dep}"), value.to_string());
        }
        deps
    }

    impl YarnCase {
        fn render(&self) -> String {
            let mut out = String::new();
            if self.flags & VY_HEADER != 0 {
                out.push_str(
                    "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n# yarn \
                     lockfile v1\n\n",
                );
            }
            if self.decline == Some(YarnDecline::TabComment) {
                out.push_str("# tab\tcomment\n");
            }
            let mut render_entry = |index: usize, entry: &YarnEntry| {
                if self.flags & VY_COMMENTS != 0 && index > 0 {
                    out.push_str("# next entry\n");
                }
                let first = index == 0;
                let colon = entry.flags & YE_COLON_STYLE != 0;
                let keys = yarn_entry_keys(entry, index);
                let key_line = if first && self.decline == Some(YarnDecline::InvalidEscapeKey) {
                    String::from("\"a\\qb@^1\"")
                } else if entry.flags & YE_QUOTED_KEY != 0
                    || keys.iter().any(|key| key.contains(':'))
                {
                    keys.iter()
                        .map(|key| format!("\"{key}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                } else {
                    keys.join(", ")
                };
                out.push_str(&key_line);
                out.push_str(":\n");
                if !(first && self.decline == Some(YarnDecline::MissingVersion)) {
                    if first && self.decline == Some(YarnDecline::NullVersion) {
                        out.push_str("  version null\n");
                    } else {
                        let value = format!("\"{}\"", yarn_entry_version(entry, index));
                        if colon {
                            out.push_str(&format!("  version: {value}\n"));
                        } else {
                            out.push_str(&format!("  version {value}\n"));
                        }
                    }
                }
                let scalar = |name: &str, value: &str| -> String {
                    if colon {
                        format!("  {name}: {value}\n")
                    } else {
                        format!("  {name} {value}\n")
                    }
                };
                if entry.flags & YE_RESOLVED != 0 {
                    out.push_str(&scalar(
                        "resolved",
                        &format!("\"https://registry.example/pkg-{index}.tgz#hash{index}\""),
                    ));
                }
                if entry.flags & YE_INTEGRITY != 0 {
                    out.push_str(&scalar("integrity", &format!("sha512-abc{index}")));
                }
                if entry.flags & YE_UID != 0 {
                    out.push_str(&scalar("uid", &format!("abc{index}")));
                }
                if entry.flags & YE_REGISTRY != 0 {
                    out.push_str(&scalar("registry", "npm"));
                }
                if entry.flags & YE_NAME != 0 {
                    out.push_str(&scalar("name", &format!("pkg-{index}")));
                }
                if entry.flags & YE_DEPS != 0 {
                    out.push_str("  dependencies:\n");
                    for (name, value) in yarn_entry_dependencies(entry) {
                        out.push_str(&format!("    {name} \"{value}\"\n"));
                    }
                }
                if entry.flags & YE_OPT_DEPS != 0 {
                    out.push_str("  optionalDependencies:\n");
                    for (name, value) in yarn_entry_optional_dependencies(entry) {
                        out.push_str(&format!("    {name} \"{value}\"\n"));
                    }
                }
                if entry.flags & YE_UNKNOWN_SCALAR != 0 {
                    out.push_str(&scalar("languageName", "node"));
                }
                if entry.flags & YE_UNKNOWN_BLOCK != 0 {
                    out.push_str("  extra:\n    nested \"x\"\n");
                }
                if first && self.decline == Some(YarnDecline::ListField) {
                    out.push_str("  os:\n    - linux\n");
                }
                if first && self.decline == Some(YarnDecline::NestedBlock) {
                    out.push_str("  nestedBlock:\n    inner:\n      value \"x\"\n");
                }
                out.push('\n');
            };
            if self.flags & VY_REVERSE != 0 {
                for (index, entry) in self.entries.iter().enumerate().rev() {
                    render_entry(index, entry);
                }
            } else {
                for (index, entry) in self.entries.iter().enumerate() {
                    render_entry(index, entry);
                }
            }
            if self.decline == Some(YarnDecline::Crlf) {
                out = out.replace('\n', "\r\n");
            }
            out
        }
    }

    fn generate_yarn_case(rng: &mut Rng, index: usize) -> YarnCase {
        let mut flags = 0u16;
        if index < VY_ALL.len() {
            flags |= VY_ALL[index];
        }
        for bit in VY_ALL {
            if rng.bool() {
                flags |= bit;
            }
        }
        let entry_count = rng.below(3);
        let mut entries = Vec::with_capacity(entry_count);
        for entry_index in 0..entry_count {
            let mut entry_flags = 0u16;
            for bit in YE_ALL {
                if rng.below(3) == 0 {
                    entry_flags |= bit;
                }
            }
            if index < YE_ALL.len() && entry_index == 0 {
                entry_flags |= YE_ALL[index];
            }
            entries.push(YarnEntry {
                variant: rng.below(4) as u8,
                flags: entry_flags,
            });
        }
        YarnCase {
            flags,
            entries,
            decline: None,
        }
    }

    fn yarn_oracle(input: &str) -> Result<Map<String, Entry>, super::super::Error> {
        let value = super::super::de::parse_syml(input)?;
        serde_json::from_value(value).map_err(Into::into)
    }

    fn expected_yarn_map(case: &YarnCase) -> Map<String, Entry> {
        let mut expected = Map::new();
        for (index, entry) in case.entries.iter().enumerate() {
            let mut expected_entry = Entry {
                version: yarn_entry_version(entry, index),
                ..Default::default()
            };
            if entry.flags & YE_RESOLVED != 0 {
                expected_entry.resolved = Some(format!(
                    "https://registry.example/pkg-{index}.tgz#hash{index}"
                ));
            }
            if entry.flags & YE_INTEGRITY != 0 {
                expected_entry.integrity = Some(format!("sha512-abc{index}"));
            }
            if entry.flags & YE_UID != 0 {
                expected_entry.uid = Some(format!("abc{index}"));
            }
            if entry.flags & YE_REGISTRY != 0 {
                expected_entry.registry = Some(String::from("npm"));
            }
            if entry.flags & YE_NAME != 0 {
                expected_entry.name = Some(format!("pkg-{index}"));
            }
            if entry.flags & YE_DEPS != 0 {
                expected_entry.dependencies = Some(yarn_entry_dependencies(entry));
            }
            if entry.flags & YE_OPT_DEPS != 0 {
                expected_entry.optional_dependencies =
                    Some(yarn_entry_optional_dependencies(entry));
            }
            for key in yarn_entry_keys(entry, index) {
                expected.insert(key, expected_entry.clone());
            }
        }
        expected
    }

    fn check_yarn_yaml(input: &str) -> Result<(), String> {
        let fast =
            parse(input).ok_or_else(|| String::from("fast path declined supported input"))?;
        let oracle = yarn_oracle(input).map_err(|error| format!("full parse error: {error}"))?;
        if fast != oracle {
            return Err(String::from(
                "fast parse diverged from independent full parse",
            ));
        }
        let lockfile = <super::super::Yarn1Lockfile as std::str::FromStr>::from_str(input)
            .map_err(|error| format!("yarn1 from_str error: {error}"))?;
        if lockfile.inner != fast {
            return Err(String::from("from_str diverged from fast entry map"));
        }
        let encoded =
            crate::Lockfile::encode(&lockfile).map_err(|error| format!("encode error: {error}"))?;
        let reparsed = <super::super::Yarn1Lockfile as std::str::FromStr>::from_str(
            std::str::from_utf8(&encoded).map_err(|error| format!("utf8 error: {error}"))?,
        )
        .map_err(|error| format!("round-trip parse error: {error}"))?;
        if reparsed.inner != lockfile.inner {
            return Err(String::from("semantic round trip diverged"));
        }
        Ok(())
    }

    fn yarn_error_detail(error: &str) -> &str {
        error
            .strip_prefix("Unable to parse: ")
            .or_else(|| error.strip_prefix("Unable to convert to structured syml: "))
            .or_else(|| error.strip_prefix("Unable to convert from json: "))
            .unwrap_or(error)
    }

    fn check_yarn_fallback_yaml(input: &str) -> Result<(), String> {
        if parse(input).is_some() {
            return Err(String::from("decline input stayed on the fast path"));
        }
        let fallback = <super::super::Yarn1Lockfile as std::str::FromStr>::from_str(input)
            .map(|lockfile| lockfile.inner)
            .map_err(|error| error.to_string());
        let oracle = yarn_oracle(input).map_err(|error| error.to_string());
        match (fallback, oracle) {
            (Ok(fallback), Ok(oracle)) if fallback == oracle => Ok(()),
            (Ok(_), Ok(_)) => Err(String::from("fallback parse diverged from full parse")),
            (Err(fallback), Err(oracle))
                if yarn_error_detail(&fallback) == yarn_error_detail(&oracle) =>
            {
                Ok(())
            }
            (Err(fallback), Err(oracle)) => Err(format!(
                "fallback error diverged from full parse: {fallback} vs {oracle}"
            )),
            (fallback, oracle) => Err(format!(
                "fallback result kind diverged from full parse: {:?} vs {:?}",
                fallback.map(|_| ()),
                oracle.map(|_| ())
            )),
        }
    }

    fn check_yarn_supported(case: &YarnCase) -> Result<(), String> {
        let input = case.render();
        check_yarn_yaml(&input)?;
        let fast = parse(&input).expect("fast path accepted after check");
        let expected = expected_yarn_map(case);
        if fast != expected {
            return Err(String::from(
                "parsed entries diverged from generated expectation",
            ));
        }
        let keys: Vec<_> = fast.keys().cloned().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        if keys != sorted {
            return Err(String::from("parsed entries were not in sorted order"));
        }
        Ok(())
    }

    fn check_yarn_decline(case: &YarnCase) -> Result<(), String> {
        let input = case.render();
        check_yarn_fallback_yaml(&input)
    }

    fn yarn_shrinks(case: &YarnCase) -> Vec<YarnCase> {
        let mut candidates = Vec::new();
        for bit in VY_ALL {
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
            for bit in YE_ALL {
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

    fn run_yarn_generated(count: usize, seed: u64, decline: bool, test_filter: &str) {
        let mut rng = Rng::new(seed);
        for index in 0..count {
            let mut case = generate_yarn_case(&mut rng, index);
            if decline {
                case.decline = Some(YarnDecline::ALL[index % YarnDecline::ALL.len()]);
                if case.entries.is_empty() {
                    case.entries.push(YarnEntry {
                        variant: 0,
                        flags: 0,
                    });
                }
            }
            let check = |candidate: &YarnCase| {
                if decline {
                    check_yarn_decline(candidate)
                } else {
                    check_yarn_supported(candidate)
                }
            };
            if let Err(error) = check(&case) {
                let minimized = differential::shrink(case.clone(), yarn_shrinks, |candidate| {
                    let input = candidate.render();
                    let declined = parse(&input).is_none();
                    if decline {
                        declined && check_yarn_decline(candidate).is_err()
                    } else {
                        !declined && check_yarn_supported(candidate).is_err()
                    }
                });
                let input = minimized.render();
                let detail = check(&minimized).unwrap_err();
                let name = if decline {
                    "yarn1-decline.lock"
                } else {
                    "yarn1-supported.lock"
                };
                let path = differential::save_failure(name, &input);
                panic!(
                    "yarn1 generated differential failure (seed {seed}, case \
                     {index})\n{detail}\n--- minimized input ---\n{input}\n--- replay \
                     ---\n{YARN_REPLAY}={} cargo test -p turborepo-lockfiles \
                     {test_filter}\noriginal error: {error}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn test_generated_yarn1_supported_differential() {
        if let Some(input) = differential::replay_input(YARN_REPLAY) {
            if parse(&input).is_some() {
                check_yarn_yaml(&input).expect("yarn1 replay failed");
            } else {
                check_yarn_fallback_yaml(&input).expect("yarn1 decline replay failed");
            }
            return;
        }
        run_yarn_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", YARN_DEFAULT_CASES),
            0x5941_524E_0000_0001,
            false,
            "test_generated_yarn1_supported_differential",
        );
    }

    #[test]
    fn test_generated_yarn1_decline_differential() {
        if let Some(input) = differential::replay_input(YARN_REPLAY) {
            if parse(&input).is_some() {
                check_yarn_yaml(&input).expect("yarn1 replay failed");
            } else {
                check_yarn_fallback_yaml(&input).expect("yarn1 decline replay failed");
            }
            return;
        }
        run_yarn_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", YARN_DEFAULT_CASES),
            0x5941_524E_0000_0002,
            true,
            "test_generated_yarn1_decline_differential",
        );
    }

    #[test]
    #[ignore = "extended lockfile fast-path sweep; run with --ignored"]
    fn test_generated_yarn1_supported_differential_long() {
        run_yarn_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", YARN_LONG_CASES),
            0x5941_524E_0000_0001,
            false,
            "test_generated_yarn1_supported_differential_long",
        );
    }

    #[test]
    #[ignore = "extended lockfile fast-path sweep; run with --ignored"]
    fn test_generated_yarn1_decline_differential_long() {
        run_yarn_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", YARN_LONG_CASES),
            0x5941_524E_0000_0002,
            true,
            "test_generated_yarn1_decline_differential_long",
        );
    }
}
