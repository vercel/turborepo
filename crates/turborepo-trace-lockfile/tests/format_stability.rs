#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use proptest::prelude::*;
use serde_json::Value;
use turborepo_trace_lockfile::{LockfileKind, diff, parse};

fn fixture(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/lockfile")
        .join(rel);
    std::fs::read_to_string(path).unwrap()
}

struct SwapStream<'a> {
    lists: &'a [Vec<(usize, usize)>],
    cursor: usize,
}

impl<'a> SwapStream<'a> {
    fn new(lists: &'a [Vec<(usize, usize)>]) -> Self {
        Self { lists, cursor: 0 }
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        if items.len() < 2 {
            return;
        }
        let swaps = self.lists.get(self.cursor).map_or(&[][..], Vec::as_slice);
        self.cursor += 1;
        let len = items.len();
        for &(a, b) in swaps {
            items.swap(a % len, b % len);
        }
    }
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn is_blank_or_comment(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with('#')
}

fn shuffle_mapping(lines: &[String], indent: usize, swaps: &mut SwapStream<'_>) -> Vec<String> {
    let mut prefix = Vec::new();
    let mut entries: Vec<Vec<String>> = Vec::new();
    for line in lines {
        let starts_entry = !is_blank_or_comment(line)
            && indent_of(line) == indent
            && !line.trim_start().starts_with("- ");
        if starts_entry {
            entries.push(vec![line.clone()]);
        } else if let Some(e) = entries.last_mut() {
            e.push(line.clone());
        } else {
            prefix.push(line.clone());
        }
    }
    for e in &mut entries {
        let child_indent = e[1..]
            .iter()
            .find(|l| !is_blank_or_comment(l))
            .map(|l| indent_of(l));
        if let Some(ci) = child_indent
            && ci > indent
            && !e[1..].iter().any(|l| l.trim_start().starts_with("- "))
        {
            let head = e[0].clone();
            let mut body = shuffle_mapping(&e[1..], ci, swaps);
            body.insert(0, head);
            *e = body;
        }
    }
    swaps.shuffle(&mut entries);
    prefix
        .into_iter()
        .chain(entries.into_iter().flatten())
        .collect()
}

fn key_colon(content: &str) -> Option<usize> {
    if content.starts_with(['\'', '"', '{', '[', '-', '#']) {
        return None;
    }
    let b = content.as_bytes();
    (0..b.len()).find(|&i| b[i] == b':' && (i + 1 == b.len() || b[i + 1] == b' '))
}

#[derive(Debug, Clone, Copy)]
enum QuoteAction {
    Keep,
    Single,
    Double,
}

fn apply_quote(s: &str, action: QuoteAction) -> String {
    match action {
        QuoteAction::Keep => s.to_string(),
        QuoteAction::Single => format!("'{}'", s.replace('\'', "''")),
        QuoteAction::Double => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
    }
}

fn next_quote_action(actions: &[QuoteAction], cursor: &mut usize) -> QuoteAction {
    let action = actions.get(*cursor).copied().unwrap_or(QuoteAction::Keep);
    *cursor += 1;
    action
}

fn requote_line(
    line: &str,
    keys: bool,
    values: bool,
    actions: &[QuoteAction],
    cursor: &mut usize,
) -> String {
    let ind = indent_of(line);
    let content = &line[ind..];
    let Some(c) = key_colon(content) else {
        return line.to_string();
    };
    let (key, rest) = (&content[..c], &content[c + 1..]);
    let key = if keys {
        apply_quote(key, next_quote_action(actions, cursor))
    } else {
        key.to_string()
    };
    let value = rest.trim_start();
    let plain_value = !value.is_empty()
        && !value.starts_with(['{', '[', '\'', '"', '|', '>', '&', '*', '!', '#'])
        && !matches!(value, "true" | "false" | "null" | "~")
        && value.parse::<f64>().is_err();
    let value = if values && plain_value {
        apply_quote(value, next_quote_action(actions, cursor))
    } else {
        value.to_string()
    };
    if value.is_empty() {
        format!("{}{key}:", " ".repeat(ind))
    } else {
        format!("{}{key}: {value}", " ".repeat(ind))
    }
}

fn expand_flow_line(line: &str) -> Vec<String> {
    let ind = indent_of(line);
    let content = &line[ind..];
    let Some(c) = key_colon(content) else {
        return vec![line.to_string()];
    };
    let value = content[c + 1..].trim();
    let pad = " ".repeat(ind + 2);
    let inner = |v: &str| v[1..v.len() - 1].trim().to_string();
    if value.starts_with('{')
        && value.ends_with('}')
        && value.len() > 2
        && !value[1..].contains(['{', '['])
    {
        let mut out = vec![format!("{}{}:", " ".repeat(ind), &content[..c])];
        out.extend(
            inner(value)
                .split(", ")
                .map(|kv| format!("{pad}{}", kv.trim())),
        );
        out
    } else if value.starts_with('[')
        && value.ends_with(']')
        && value.len() > 2
        && !value[1..].contains(['{', '['])
    {
        let mut out = vec![format!("{}{}:", " ".repeat(ind), &content[..c])];
        out.extend(
            inner(value)
                .split(", ")
                .map(|item| format!("{pad}- {}", item.trim())),
        );
        out
    } else {
        vec![line.to_string()]
    }
}

#[derive(Debug, Clone)]
struct YamlStyle {
    shuffle: bool,
    expand_flow: bool,
    quote_keys: bool,
    quote_values: bool,
    quote_actions: Vec<QuoteAction>,
    comments: bool,
    reindent: bool,
    crlf: bool,
    mapping_swaps: Vec<Vec<(usize, usize)>>,
    comment_slots: Vec<(usize, bool)>,
}

struct YamlRewriteStats {
    mapping_visits: usize,
    quote_visits: usize,
    line_count: usize,
}

fn restyle_yaml_with_stats(src: &str, style: &YamlStyle) -> (String, YamlRewriteStats) {
    let mut lines: Vec<String> = src.lines().map(str::to_string).collect();
    let mut mapping_visits = 0;
    if style.shuffle {
        let mut swaps = SwapStream::new(&style.mapping_swaps);
        lines = shuffle_mapping(&lines, 0, &mut swaps);
        mapping_visits = swaps.cursor;
    }
    if style.expand_flow {
        lines = lines.iter().flat_map(|l| expand_flow_line(l)).collect();
    }
    let mut quote_visits = 0;
    if style.quote_keys || style.quote_values {
        lines = lines
            .iter()
            .map(|l| {
                requote_line(
                    l,
                    style.quote_keys,
                    style.quote_values,
                    &style.quote_actions,
                    &mut quote_visits,
                )
            })
            .collect();
    }
    let line_count = lines.len();
    if style.comments && !lines.is_empty() {
        let len = lines.len();
        let mut insertions: Vec<(usize, bool)> = style
            .comment_slots
            .iter()
            .map(|&(pos, is_comment)| (pos % len, is_comment))
            .collect();
        insertions.sort_unstable_by_key(|&(pos, _)| pos);
        let mut out = Vec::with_capacity(lines.len() + insertions.len());
        let mut next = 0;
        for (idx, l) in lines.into_iter().enumerate() {
            while next < insertions.len() && insertions[next].0 == idx {
                if insertions[next].1 {
                    out.push(format!("{}# noise", " ".repeat(indent_of(&l))));
                } else {
                    out.push(String::new());
                }
                next += 1;
            }
            out.push(l);
        }
        lines = out;
    }
    if style.reindent {
        lines = lines
            .iter()
            .map(|l| format!("{}{}", " ".repeat(indent_of(l)), l))
            .collect();
    }
    let nl = if style.crlf { "\r\n" } else { "\n" };
    let mut s = lines.join(nl);
    s.push_str(nl);
    (
        s,
        YamlRewriteStats {
            mapping_visits,
            quote_visits,
            line_count,
        },
    )
}

fn restyle_yaml(src: &str, style: &YamlStyle) -> String {
    restyle_yaml_with_stats(src, style).0
}

const YAML_MAPPING_BUDGET: usize = 64;
const YAML_QUOTE_BUDGET: usize = 384;
const YAML_COMMENT_LINE_RANGE: usize = 512;
const JSON_MAPPING_BUDGET: usize = 64;
const YARN_CLASSIC_MAPPING_BUDGET: usize = 64;

fn mapping_swaps_strategy(
    max_mappings: usize,
    max_swaps: usize,
) -> impl Strategy<Value = Vec<Vec<(usize, usize)>>> {
    prop::collection::vec(
        prop::collection::vec((0..64usize, 0..64usize), 0..=max_swaps),
        0..=max_mappings,
    )
}

fn quote_actions_strategy(max_tokens: usize) -> impl Strategy<Value = Vec<QuoteAction>> {
    prop::collection::vec(
        prop_oneof![
            Just(QuoteAction::Keep),
            Just(QuoteAction::Single),
            Just(QuoteAction::Double),
        ],
        0..=max_tokens,
    )
}

fn yaml_style() -> impl Strategy<Value = YamlStyle> {
    (
        (
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            quote_actions_strategy(YAML_QUOTE_BUDGET),
        ),
        (
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            mapping_swaps_strategy(YAML_MAPPING_BUDGET, 4),
            prop::collection::vec((0..YAML_COMMENT_LINE_RANGE, any::<bool>()), 0..=4),
        ),
    )
        .prop_map(
            |(
                (shuffle, expand_flow, quote_keys, quote_values, quote_actions),
                (comments, reindent, crlf, mapping_swaps, comment_slots),
            )| YamlStyle {
                shuffle,
                expand_flow,
                quote_keys,
                quote_values,
                quote_actions,
                comments,
                reindent,
                crlf,
                mapping_swaps,
                comment_slots,
            },
        )
}

const YAML_FIXTURES: [(&str, LockfileKind); 5] = [
    ("pnpm/v9/pnpm-lock.yaml", LockfileKind::Pnpm),
    ("pnpm/v6/pnpm-lock.yaml", LockfileKind::Pnpm),
    ("pnpm/v6-single/pnpm-lock.yaml", LockfileKind::Pnpm),
    ("yarn/berry-v8/yarn.lock", LockfileKind::YarnBerry),
    ("yarn/berry-v6/yarn.lock", LockfileKind::YarnBerry),
];

const JSON_FIXTURES: [(&str, LockfileKind); 3] = [
    ("npm/v3/package-lock.json", LockfileKind::Npm),
    ("npm/v2/package-lock.json", LockfileKind::Npm),
    ("bun/v1/bun.lock", LockfileKind::Bun),
];

fn emit_json(
    v: &Value,
    swaps: &mut SwapStream<'_>,
    pretty: bool,
    trailing: bool,
    escape_slash: bool,
    depth: usize,
    out: &mut String,
) {
    let nl = |out: &mut String, d: usize| {
        if pretty {
            out.push('\n');
            out.push_str(&"  ".repeat(d));
        }
    };
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            swaps.shuffle(&mut keys);
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nl(out, depth + 1);
                emit_json(
                    &Value::String((*k).clone()),
                    swaps,
                    pretty,
                    trailing,
                    escape_slash,
                    depth + 1,
                    out,
                );
                out.push_str(if pretty { ": " } else { ":" });
                emit_json(
                    &map[*k],
                    swaps,
                    pretty,
                    trailing,
                    escape_slash,
                    depth + 1,
                    out,
                );
            }
            if trailing && !keys.is_empty() {
                out.push(',');
            }
            if !keys.is_empty() {
                nl(out, depth);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(if pretty { ", " } else { "," });
                }
                emit_json(item, swaps, pretty, trailing, escape_slash, depth + 1, out);
            }
            if trailing && !items.is_empty() {
                out.push(',');
            }
            out.push(']');
        }
        Value::String(s) => {
            let mut enc = serde_json::to_string(s).unwrap();
            if escape_slash {
                enc = enc.replace('/', "\\/");
            }
            out.push_str(&enc);
        }
        other => out.push_str(&other.to_string()),
    }
}

fn strip_trailing_commas(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut in_str = false;
    let mut i = 0;
    while i < b.len() {
        let c = b[i] as char;
        if in_str {
            out.push(c);
            if c == '\\' {
                out.push(b[i + 1] as char);
                i += 1;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if c == ',' {
            let rest = s[i + 1..].trim_start();
            if !(rest.starts_with('}') || rest.starts_with(']')) {
                out.push(c);
            }
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

fn restyle_yarn_classic(
    src: &str,
    swaps: &mut SwapStream<'_>,
    quote_flip: bool,
    crlf: bool,
) -> String {
    let mut header = Vec::new();
    let mut entries: Vec<Vec<String>> = Vec::new();
    for line in src.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with('#') && entries.is_empty() {
            header.push(line.to_string());
        } else if indent_of(line) == 0 {
            entries.push(vec![line.to_string()]);
        } else {
            entries.last_mut().unwrap().push(line.to_string());
        }
    }
    swaps.shuffle(&mut entries);
    let mut out = header;
    out.push(String::new());
    for e in entries {
        out.push(String::new());
        let mut head = e[0].clone();
        if quote_flip && !head.contains('"') {
            let keys = head.trim_end_matches(':');
            head = format!(
                "{}:",
                keys.split(", ")
                    .map(|k| format!("\"{k}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        out.push(head);
        let mut fields: Vec<Vec<String>> = Vec::new();
        for l in &e[1..] {
            if indent_of(l) == 2 {
                fields.push(vec![l.clone()]);
            } else {
                fields.last_mut().unwrap().push(l.clone());
            }
        }
        swaps.shuffle(&mut fields);
        for mut f in fields {
            let mut nested = f.split_off(1);
            swaps.shuffle(&mut nested);
            for l in f.into_iter().chain(nested) {
                out.push(if quote_flip { flip_yarn_value(&l) } else { l });
            }
        }
    }
    let nl = if crlf { "\r\n" } else { "\n" };
    let mut s = out.join(nl);
    s.push_str(nl);
    s
}

fn flip_yarn_value(line: &str) -> String {
    let ind = indent_of(line);
    let content = &line[ind..];
    if content.ends_with(':') || content.starts_with('"') {
        return line.to_string();
    }
    let Some((key, value)) = content.split_once(' ') else {
        return line.to_string();
    };
    // Yarn's SYML scalars stop at `:`, `,` and `#` unless quoted, and only
    // some first characters are valid unquoted, so flip only scalars that are
    // valid in both forms.
    let unquoted = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
    let inner = unquoted.unwrap_or(value);
    if inner.contains([' ', ':', ',', '#'])
        || inner.is_empty()
        || !inner
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '/')
    {
        return line.to_string();
    }
    let value = if unquoted.is_some() {
        inner.to_string()
    } else {
        format!("\"{value}\"")
    };
    format!("{}\"{key}\" {value}", " ".repeat(ind))
}

#[test]
fn rewrites_really_change_the_text() {
    let all = YamlStyle {
        shuffle: true,
        expand_flow: true,
        quote_keys: true,
        quote_values: true,
        quote_actions: vec![
            QuoteAction::Single,
            QuoteAction::Double,
            QuoteAction::Keep,
            QuoteAction::Single,
            QuoteAction::Double,
        ],
        comments: true,
        reindent: true,
        crlf: true,
        mapping_swaps: vec![vec![(0, 2)], vec![(0, 1)], vec![(1, 3)]],
        comment_slots: vec![(1, true), (3, false)],
    };
    let src = fixture("pnpm/v9/pnpm-lock.yaml");
    let out = restyle_yaml(&src, &all);
    assert_ne!(out, src);
    assert!(out.contains("\r\n"), "CRLF");
    assert!(out.contains("# noise"), "comments");
    assert!(
        out.contains("\r\n    ") && !out.contains("\r\n  '@fx"),
        "reindented to 4 spaces"
    );
    assert!(
        !out.contains("resolution: {integrity"),
        "flow mappings were expanded"
    );
    assert!(out.contains('\'') && out.contains('"'));
    let other = YamlStyle {
        mapping_swaps: vec![vec![(0, 1)], vec![], vec![(0, 2)]],
        ..all.clone()
    };
    let first_keys = |s: &str| {
        s.lines()
            .filter(|l| indent_of(l) == 4 && !is_blank_or_comment(l))
            .take(3)
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    assert_ne!(
        first_keys(&out),
        first_keys(&restyle_yaml(&src, &other)),
        "different swaps reorder entries"
    );
    assert_eq!(
        parse(LockfileKind::Pnpm, &out).unwrap(),
        parse(LockfileKind::Pnpm, &src).unwrap()
    );

    let sibling_json: Value =
        serde_json::from_str(r#"{"a":{"x":1,"y":2},"b":{"x":1,"y":2}}"#).unwrap();
    let independent = vec![vec![], vec![(0, 1)], vec![]];
    let mut emitted = String::new();
    emit_json(
        &sibling_json,
        &mut SwapStream::new(&independent),
        false,
        false,
        false,
        0,
        &mut emitted,
    );
    assert_eq!(emitted, r#"{"a":{"y":2,"x":1},"b":{"x":1,"y":2}}"#);

    let yarn = fixture("yarn/classic/yarn.lock");
    let yarn_swaps = vec![vec![(0, 2)], vec![(0, 1)], vec![]];
    let mut yarn_stream = SwapStream::new(&yarn_swaps);
    let out = restyle_yarn_classic(&yarn, &mut yarn_stream, true, true);
    assert_ne!(out, yarn);
    assert!(
        out.contains("\"debug@4.3.4\":") && out.contains("\"version\" 4.3.4"),
        "{out}"
    );
    assert!(
        yarn_stream.cursor <= YARN_CLASSIC_MAPPING_BUDGET,
        "yarn classic mapping visits ({}) exceeded budget ({YARN_CLASSIC_MAPPING_BUDGET})",
        yarn_stream.cursor
    );

    let full_yaml_style = YamlStyle {
        shuffle: true,
        expand_flow: true,
        quote_keys: true,
        quote_values: true,
        quote_actions: vec![QuoteAction::Single; YAML_QUOTE_BUDGET],
        comments: false,
        reindent: false,
        crlf: false,
        mapping_swaps: vec![vec![(0, 1)]; YAML_MAPPING_BUDGET],
        comment_slots: Vec::new(),
    };
    for (rel, kind) in YAML_FIXTURES {
        let src = fixture(rel);
        let (restyled, stats) = restyle_yaml_with_stats(&src, &full_yaml_style);
        assert!(
            stats.mapping_visits <= YAML_MAPPING_BUDGET,
            "{rel} mapping visits ({}) exceeded budget ({YAML_MAPPING_BUDGET})",
            stats.mapping_visits
        );
        assert!(
            stats.quote_visits <= YAML_QUOTE_BUDGET,
            "{rel} quote visits ({}) exceeded budget ({YAML_QUOTE_BUDGET})",
            stats.quote_visits
        );
        assert!(
            stats.line_count <= YAML_COMMENT_LINE_RANGE,
            "{rel} line count ({}) exceeded comment range ({YAML_COMMENT_LINE_RANGE})",
            stats.line_count
        );
        if rel == "pnpm/v9/pnpm-lock.yaml" {
            assert!(
                restyled.contains("'react-dom@18.3.1(react@18.3.1)':"),
                "quote budget must reach peer-suffixed snapshot keys"
            );
            assert!(
                restyled.starts_with("'settings':"),
                "mapping swap budget must reach the root mapping"
            );
        }
        assert_eq!(parse(kind, &restyled).unwrap(), parse(kind, &src).unwrap());
    }

    for (rel, _) in JSON_FIXTURES {
        let src = fixture(rel);
        let value: Value = serde_json::from_str(&strip_trailing_commas(&src)).unwrap();
        let mut swaps = SwapStream::new(&[]);
        let mut emitted = String::new();
        emit_json(&value, &mut swaps, false, false, false, 0, &mut emitted);
        assert!(
            swaps.cursor <= JSON_MAPPING_BUDGET,
            "{rel} object visits ({}) exceeded budget ({JSON_MAPPING_BUDGET})",
            swaps.cursor
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    #[test]
    fn yaml_rewrites_are_stable(style in yaml_style(), which in 0..YAML_FIXTURES.len()) {
        let (rel, kind) = YAML_FIXTURES[which];
        let src = fixture(rel);
        let restyled = restyle_yaml(&src, &style);
        let a = parse(kind, &src).unwrap();
        let b = parse(kind, &restyled).map_err(|e| TestCaseError::fail(format!("{e}\n---\n{restyled}")))?;
        prop_assert_eq!(&a, &b, "{}", restyled);
        prop_assert!(diff(&a, &b).is_empty());
    }

    #[test]
    fn json_rewrites_are_stable(
        mapping_swaps in mapping_swaps_strategy(JSON_MAPPING_BUDGET, 4),
        pretty: bool,
        escape_slash: bool,
        trailing: bool,
        which in 0..JSON_FIXTURES.len(),
    ) {
        let (rel, kind) = JSON_FIXTURES[which];
        let src = fixture(rel);
        let value: Value = serde_json::from_str(&strip_trailing_commas(&src)).unwrap();
        let mut restyled = String::new();
        // Trailing commas are JSONC; npm's parser is strict JSON.
        let trailing = trailing && kind == LockfileKind::Bun;
        let mut swaps = SwapStream::new(&mapping_swaps);
        emit_json(&value, &mut swaps, pretty, trailing, escape_slash, 0, &mut restyled);
        let a = parse(kind, &src).unwrap();
        let b = parse(kind, &restyled).map_err(|e| TestCaseError::fail(format!("{e}\n---\n{restyled}")))?;
        prop_assert_eq!(&a, &b, "{}", restyled);
        prop_assert!(diff(&a, &b).is_empty());
    }

    #[test]
    fn yarn_classic_rewrites_are_stable(
        mapping_swaps in mapping_swaps_strategy(YARN_CLASSIC_MAPPING_BUDGET, 4),
        quote_flip: bool,
        crlf: bool,
    ) {
        let src = fixture("yarn/classic/yarn.lock");
        let mut swaps = SwapStream::new(&mapping_swaps);
        let restyled = restyle_yarn_classic(&src, &mut swaps, quote_flip, crlf);
        let a = parse(LockfileKind::YarnClassic, &src).unwrap();
        let b = parse(LockfileKind::YarnClassic, &restyled).map_err(|e| TestCaseError::fail(format!("{e}\n---\n{restyled}")))?;
        prop_assert_eq!(&a, &b, "{}", restyled);
        prop_assert!(diff(&a, &b).is_empty());
    }
}
