//! Reference closure of API specs and schemas: OpenAPI / JSON Schema `$ref`s
//! (JSON and YAML) and GraphQL `#import` lines, followed transitively through
//! local files.

use std::path::Path;

use turborepo_trace_core::UncertaintyKind;
use turborepo_trace_frameworks::fsx;

use crate::{
    recognizers::{
        codegen::config::{file_name, is_url, unknown},
        util::add_glob,
    },
    spec::TaskSpec,
};

/// Adds an API spec file (OpenAPI, JSON Schema, GraphQL SDL) and every local
/// file its `$ref`s / `#import`s reach (transitively) as inputs. URLs are
/// uncertainties (with a membership of `cfg_dir`), a glob is a membership, a
/// directory a `**` membership. Returns false when something was not statically
/// known.
pub fn add_spec(base: &Path, s: &str, cfg_dir: &Path, out: &mut TaskSpec) -> bool {
    if is_url(s) {
        unknown(
            out,
            cfg_dir,
            UncertaintyKind::EnvDependent,
            format!("remote spec `{s}`"),
        );
        return false;
    }
    if crate::glob::is_glob(s) || s.starts_with('!') {
        add_glob(base, s, "API spec", out);
        return true;
    }
    let p = fsx::join(base, s);
    if fsx::is_dir(&p) {
        out.membership(p, "**", "API spec directory");
        return true;
    }
    let mut todo = vec![p];
    let mut seen = std::collections::BTreeSet::new();
    let mut complete = true;
    while let Some(f) = todo.pop() {
        if !seen.insert(f.clone()) || seen.len() > 512 {
            continue;
        }
        out.input(f.clone());
        let Ok(text) = fsx::read_to_string(&f) else {
            continue;
        };
        let dir = f.parent().unwrap_or(base).to_path_buf();
        for r in spec_refs(&text) {
            if is_url(&r) {
                out.uncertain(
                    UncertaintyKind::EnvDependent,
                    format!("remote $ref `{r}` in {}", file_name(&f)),
                );
                complete = false;
                continue;
            }
            todo.push(fsx::join(&dir, &r));
        }
    }
    complete
}

/// Whether the `$ref` at `i` opens a reference, as `$ref:`, `"$ref":` or
/// `$ref :` do, giving the index just past its `:`. A `$ref` that runs on into
/// a name, as in `$ref.json`, is part of a file name rather than a marker.
fn opens_ref(b: &[u8], i: usize) -> Option<usize> {
    if !b[i..].starts_with(b"$ref") {
        return None;
    }
    let mut j = i + 4;
    while j < b.len() && matches!(b[j], b'"' | b'\'' | b' ' | b'\t') {
        j += 1;
    }
    match b.get(j) {
        Some(b':') => Some(j + 1),
        _ => None,
    }
}

/// Where an unquoted value ends: at a delimiter, or at the marker that follows
/// it. Stopping at the next marker keeps a line of adjacent markers from being
/// rescanned once per marker.
fn value_end(b: &[u8], start: usize) -> usize {
    let mut j = start;
    while j < b.len()
        && !matches!(b[j], b' ' | b'\t' | b'\n' | b'\r' | b',' | b'}' | b']')
        && opens_ref(b, j).is_none()
    {
        j += 1;
    }
    j
}

/// A quote that a newline or the next marker reaches first closes nothing, as
/// the apostrophe in a description does, and the caller reads the value by the
/// plain rules instead of running it over a real reference later on the line.
fn quoted_end(b: &[u8], from: usize, q: u8) -> Option<usize> {
    let mut j = from;
    while j < b.len() && b[j] != b'\n' && opens_ref(b, j).is_none() {
        if b[j] == q {
            return Some(j);
        }
        j += 1;
    }
    None
}

/// Local file targets of `$ref: "file#/pointer"` (JSON and YAML) and GraphQL
/// `#import` lines in `text` (the part before `#`; internal `#/...` refs
/// skipped).
pub fn spec_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    // Where the next marker may start: past the value the previous one consumed.
    // Scanning every marker from its own offset instead copies the same suffix
    // once per marker, which is quadratic in a comment of adjacent markers.
    let mut resume = 0;
    for (i, _) in text.match_indices("$ref") {
        if i < resume {
            continue;
        }
        let Some(mut j) = opens_ref(b, i) else {
            continue;
        };
        while j < b.len() && matches!(b[j], b' ' | b'\t') {
            j += 1;
        }
        if matches!(b.get(j).copied(), Some(b'{' | b'[')) {
            // `{"$ref": {"$ref": "x"}}`: the value is structure, so this marker
            // names no file and the marker inside it is read on its own.
            continue;
        }
        let quote = b.get(j).copied().filter(|c| matches!(c, b'"' | b'\''));
        if quote.is_some() {
            j += 1;
        }
        let start = j;
        // A quoted value ends at its closing quote and may name a file that
        // holds `$ref` (`"./defs$ref.json"`).
        let end = match quote {
            Some(q) => quoted_end(b, j, q).unwrap_or_else(|| value_end(b, j)),
            None => value_end(b, j),
        };
        let v = text[start..end].trim();
        let file = v.split('#').next().unwrap_or("");
        if !file.is_empty() {
            out.push(file.to_string());
        }
        resume = end;
    }
    for line in text.lines() {
        // graphql-import style: `# import * from "x.graphql"` / `#import "./f.graphql"`
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix('#')
            && rest.trim_start().starts_with("import")
            && let Some(q) = rest.find(['"', '\''])
        {
            let r = &rest[q + 1..];
            if let Some(e) = r.find(['"', '\'']) {
                out.push(r[..e].to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs() {
        let y = "a:\n  $ref: './common.yaml#/X'\n  b:\n    \"$ref\": \"#/components/x\"\n  c: \
                 {$ref: other.json}\n";
        assert_eq!(spec_refs(y), ["./common.yaml", "other.json"]);
        assert_eq!(
            spec_refs("#import \"./frag.graphql\"\ntype A"),
            ["./frag.graphql"]
        );
    }

    /// Adjacent markers in a comment have no delimiter between them, so each
    /// one's value runs to the end of the line. Resuming past the value keeps
    /// one marker from copying what the next one also reads.
    #[test]
    fn adjacent_markers_stay_linear() {
        let markers = "$ref:".repeat(20_000);
        let y = format!("a: {{$ref: b.yaml}}\n# {markers}\nc:\n  $ref: './d.yaml#/X'\n");
        let start = std::time::Instant::now();
        let refs = spec_refs(&y);
        let elapsed = start.elapsed();
        let copied: usize = refs.iter().map(String::len).sum();
        assert!(
            refs.contains(&"b.yaml".to_string()) && refs.contains(&"./d.yaml".to_string()),
            "{refs:?}"
        );
        assert!(
            refs.len() <= 4,
            "one reference from the comment, not one per marker: {}",
            refs.len()
        );
        assert!(
            copied <= y.len(),
            "{copied} bytes copied from a {} byte file",
            y.len()
        );
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
    }

    #[test]
    fn file_names_holding_a_marker_stay_literal() {
        for (text, want) in [
            ("$ref: $ref.json\n", "$ref.json"),
            ("$ref: ./defs$ref.json\n", "./defs$ref.json"),
            ("\n  \"$ref\": \"./defs$ref.json\"\n", "./defs$ref.json"),
            ("a:\n  $ref: $ref.json#/X\n", "$ref.json"),
            ("{$ref: other$ref.yaml}\n", "other$ref.yaml"),
        ] {
            assert_eq!(spec_refs(text), [want], "{text}");
        }
    }

    #[test]
    fn file_names_holding_a_marker_stay_linear() {
        for template in [
            "$ref: ./defs$refN.json\n",
            "\"$ref\": \"./defs$refN.json\"\n",
            "{$ref: ./defs$refN.json}\n",
        ] {
            let y: String = (0..20_000)
                .map(|n| template.replace('N', &n.to_string()))
                .collect();
            let start = std::time::Instant::now();
            let refs = spec_refs(&y);
            let elapsed = start.elapsed();
            let copied: usize = refs.iter().map(String::len).sum();
            assert_eq!(refs.len(), 20_000, "{template:?}");
            assert!(
                refs.contains(&"./defs$ref0.json".to_string())
                    && refs.contains(&"./defs$ref19999.json".to_string()),
                "{template:?}: {:?}",
                &refs[..4]
            );
            assert!(
                copied <= y.len(),
                "{copied} bytes copied from a {} byte file",
                y.len()
            );
            assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
        }
    }

    #[test]
    fn a_description_quote_does_not_swallow_a_later_reference() {
        let text = r#"{"description": "$ref: 'see", "$ref": "./real.json", "note": "it's"}"#;
        assert_eq!(spec_refs(text), ["./real.json", "see\""], "{text}");
    }

    #[test]
    fn markers_inside_apparent_values_are_still_read() {
        for (text, want) in [
            (
                r#"{"properties":{"$ref":{"$ref":"./ref-value.json"}}}"#,
                "./ref-value.json",
            ),
            (r#"{"$ref": {"$ref": "./nested.json"}}"#, "./nested.json"),
            (
                r#"{"description": "$ref: 'example", "$ref": "./common.json"}"#,
                "./common.json",
            ),
            ("$ref:$ref:$ref:./x.json\n", "./x.json"),
        ] {
            let refs = spec_refs(text);
            assert!(refs.iter().any(|r| r == want), "{text} -> {refs:?}");
        }
    }
}
