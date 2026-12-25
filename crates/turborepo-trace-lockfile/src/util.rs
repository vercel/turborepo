//! Small helpers shared by the parsers.

/// Maps keyed by lockfile content. The standard hasher is randomly seeded, so a
/// crafted lockfile cannot flood a fixed-seed hash table.
pub(crate) type FxHashMap<K, V> = std::collections::HashMap<K, V>;

/// Packages in one lockfile. Above this, parsing fails closed.
pub(crate) const MAX_PACKAGES: usize = 500_000;
/// Dependency edges in one lockfile.
pub(crate) const MAX_EDGES: usize = 4_000_000;
/// Bytes of expanded descriptor or snapshot metadata, counting each copy.
pub(crate) const MAX_EXPANDED_BYTES: usize = 32 * 1024 * 1024;
/// Install-path / install-key nesting. Real lockfiles stay far below this.
pub(crate) const MAX_INSTALL_DEPTH: usize = 256;
/// Ancestor lookups across a whole parse.
pub(crate) const MAX_RESOLVE_STEPS: usize = 2_000_000;
/// A single constructed package identifier.
pub(crate) const MAX_IDENT_LEN: usize = 1024 * 1024;

/// Whether `packages` and `edges` fit the parse budget.
pub(crate) fn within_parse_budget(packages: usize, edges: usize) -> bool {
    packages <= MAX_PACKAGES && edges <= MAX_EDGES
}

/// Splits `name@rest` where `name` may be scoped (`@scope/name@rest`). Returns
/// `None` when there is no separator.
pub(crate) fn split_name_at(s: &str) -> Option<(&str, &str)> {
    let from = usize::from(s.starts_with('@'));
    let at = s[from..].find('@')? + from;
    Some((&s[..at], &s[at + 1..]))
}

/// Strips a trailing `(…)` peer/patch suffix: `a@1.0.0(b@2.0.0(c@1))` →
/// `a@1.0.0`.
pub(crate) fn strip_paren_suffix(s: &str) -> &str {
    match s.find('(') {
        Some(i) => &s[..i],
        None => s,
    }
}

/// Extracts `patch_hash=<hash>` from a pnpm id's suffixes.
pub(crate) fn pnpm_patch_hash(id: &str) -> Option<&str> {
    let i = id.find("(patch_hash=")?;
    let rest = &id[i + "(patch_hash=".len()..];
    Some(&rest[..rest.find(')').unwrap_or(rest.len())])
}

/// Splits a yarn descriptor list (`a@^1, "b@npm:2"`) into descriptors,
/// unquoting each.
pub(crate) fn split_descriptors(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i] == b' ' || b[i] == b',') {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if b[i] == b'"' {
            let mut d = String::new();
            i += 1;
            while i < b.len() && b[i] != b'"' {
                if b[i] == b'\\' && i + 1 < b.len() {
                    i += 1;
                }
                let ch_len = utf8_len(b[i]);
                d.push_str(&s[i..i + ch_len]);
                i += ch_len;
            }
            i += 1;
            out.push(d);
        } else {
            let start = i;
            while i < b.len() && b[i] != b',' {
                i += 1;
            }
            out.push(s[start..i].trim().to_string());
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    match first {
        0..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(split_name_at("@a/b@1.0.0"), Some(("@a/b", "1.0.0")));
        assert_eq!(split_name_at("a@npm:b@1"), Some(("a", "npm:b@1")));
        assert_eq!(split_name_at("plain"), None);
        assert_eq!(strip_paren_suffix("a@1(b@2(c@3))"), "a@1");
        assert_eq!(pnpm_patch_hash("a@1(patch_hash=abc)(b@2)"), Some("abc"));
        assert_eq!(
            split_descriptors(r#""@a/b@^1", "@a/b@~1.2", c@npm:1"#),
            vec!["@a/b@^1", "@a/b@~1.2", "c@npm:1"]
        );
    }
}
