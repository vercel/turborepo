use std::collections::HashMap;

use turborepo_trace_core::{RefFlags, RefKind, Span, eval::Value};

use super::{
    Recognizer, Site,
    api::BaseRule,
    deep::{NONE, Tree},
    evaluator::{self, Anchor, JsVal, Outcome},
};
use crate::lexer::{Kw, TokKind, Token};

const MAX_LEN: usize = 200;
const MAX_PER_FILE: usize = 256;

struct Covered {
    starts: Vec<u32>,
    reach: Vec<u32>,
}

pub(super) fn shape(s: &[u8]) -> bool {
    if s.len() < 5 || s.len() > MAX_LEN || !(s.starts_with(b"./") || s.starts_with(b"../")) {
        return false;
    }
    if !s.iter().all(|&c| {
        c.is_ascii_alphanumeric() || matches!(c, b'/' | b'.' | b'-' | b'_' | b'@' | b'+' | b'~')
    }) {
        return false;
    }
    let last = s.rsplit(|&c| c == b'/').next().unwrap_or(s);
    match last.iter().rposition(|&c| c == b'.') {
        Some(dot) if dot > 0 => {
            let ext = &last[dot + 1..];
            (1..=8).contains(&ext.len()) && ext.iter().all(u8::is_ascii_alphanumeric)
        }
        _ => false,
    }
}

pub(super) fn may_have(src: &[u8]) -> bool {
    for q in memchr::memchr3_iter(b'\'', b'"', b'`', src) {
        if !(src[q + 1..].starts_with(b"./") || src[q + 1..].starts_with(b"../")) {
            continue;
        }
        let mut i = q;
        while i > 0 && src[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        if i > 0 && matches!(src[i - 1], b'(' | b',') {
            return true;
        }
    }
    false
}

fn module_file(spec: &str) -> bool {
    matches!(
        spec.rsplit('.').next(),
        Some("js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts")
    )
}

fn tracked_module(m: &str) -> bool {
    let m = m.strip_prefix("node:").unwrap_or(m);
    matches!(
        m,
        "fs" | "fs/promises"
            | "fs-extra"
            | "graceful-fs"
            | "path"
            | "path/posix"
            | "url"
            | "module"
            | "child_process"
            | "worker_threads"
            | "vitest"
            | "@jest/globals"
    )
}

impl Covered {
    fn new(spans: impl Iterator<Item = Span>) -> Self {
        let mut spans: Vec<Span> = spans.collect();
        spans.sort_unstable_by_key(|s| s.start);
        let mut starts = Vec::with_capacity(spans.len());
        let mut reach = Vec::with_capacity(spans.len());
        let mut farthest = 0;
        for s in spans {
            starts.push(s.start);
            farthest = farthest.max(s.end);
            reach.push(farthest);
        }
        Self { starts, reach }
    }

    fn covers(&self, span: Span) -> bool {
        let before = self.starts.partition_point(|&s| s <= span.start);
        before > 0 && self.reach[before - 1] >= span.end
    }
}

impl<'s> Recognizer<'s, '_> {
    fn import_bindings(&self, toks: &[Token]) -> HashMap<&'s [u8], &'s [u8]> {
        let src = self.src;
        let mut out: HashMap<&'s [u8], &'s [u8]> = HashMap::new();
        let binding = |t: &Token| t.kind == TokKind::Ident && t.kw == Kw::None;
        let mut k = 0;
        while k < toks.len() {
            let t = &toks[k];
            if t.kw == Kw::Import && t.depth == 0 {
                let mut names: Vec<&'s [u8]> = Vec::new();
                let mut j = k + 1;
                while j < toks.len() && j < k + 512 {
                    let x = &toks[j];
                    if x.kind == TokKind::Str {
                        if let Some(m) = x.literal_content(src) {
                            for n in names.drain(..) {
                                out.insert(n, m);
                            }
                        }
                        break;
                    }
                    if matches!(x.kind, TokKind::LParen | TokKind::Semi | TokKind::Assign) {
                        break;
                    }
                    if binding(x)
                        && toks.get(j + 1).is_some_and(|n| {
                            matches!(n.kind, TokKind::Comma | TokKind::RBrace)
                                || n.text(src) == b"from"
                        })
                        && x.text(src) != b"type"
                    {
                        names.push(x.text(src));
                    }
                    j += 1;
                }
                k = j + 1;
                continue;
            }
            if t.kw == Kw::Require
                && k >= 2
                && toks[k - 1].kind == TokKind::Assign
                && toks.get(k + 1).is_some_and(|n| n.kind == TokKind::LParen)
                && toks.get(k + 2).is_some_and(|n| n.kind == TokKind::Str)
                && let Some(m) = toks[k + 2].literal_content(src)
            {
                let lhs = &toks[k - 2];
                if binding(lhs) {
                    out.insert(lhs.text(src), m);
                } else if lhs.kind == TokKind::RBrace {
                    let mut j = k - 2;
                    while j > 0 && toks[j].kind != TokKind::LBrace && k - j < 256 {
                        let x = &toks[j];
                        if binding(x)
                            && matches!(toks[j + 1].kind, TokKind::Comma | TokKind::RBrace)
                        {
                            out.insert(x.text(src), m);
                        }
                        j -= 1;
                    }
                }
            }
            k += 1;
        }
        out
    }

    pub(super) fn deep_path_args(&mut self, toks: &[Token], tree: &Tree) {
        let src = self.src;
        let imports = self.import_bindings(toks);
        if imports.is_empty() {
            return;
        }
        let covered = Covered::new(self.ex.refs.iter().map(|r| r.span));
        let mut sites: Vec<(Span, &'s str)> = Vec::new();
        for k in 2..toks.len().saturating_sub(1) {
            let t = &toks[k];
            if !matches!(t.kind, TokKind::Str | TokKind::Template) {
                continue;
            }
            let p = tree.parent[k];
            if p == NONE
                || toks[p as usize].kind != TokKind::LParen
                || !matches!(toks[k - 1].kind, TokKind::LParen | TokKind::Comma)
                || !matches!(toks[k + 1].kind, TokKind::Comma | TokKind::RParen)
            {
                continue;
            }
            let Some(content) = t.literal_content(src) else {
                continue;
            };
            if !shape(content) {
                continue;
            }
            let p = p as usize;
            if p == 0 || toks[p - 1].kind != TokKind::Ident || toks[p - 1].kw != Kw::None {
                continue;
            }
            let mut r = p - 1;
            while r >= 2
                && matches!(toks[r - 1].kind, TokKind::Dot | TokKind::OptChain)
                && toks[r - 2].kind == TokKind::Ident
                && toks[r - 2].kw == Kw::None
            {
                r -= 2;
            }
            if r >= 1 && matches!(toks[r - 1].kind, TokKind::Dot | TokKind::OptChain) {
                continue;
            }
            let Some(module) = imports.get(toks[r].text(src)) else {
                continue;
            };
            if std::str::from_utf8(module).is_ok_and(tracked_module) {
                continue;
            }
            let Ok(spec) = std::str::from_utf8(content) else {
                continue;
            };
            let span = t.span();
            if covered.covers(span) {
                continue;
            }
            sites.push((span, spec));
            if sites.len() >= MAX_PER_FILE {
                break;
            }
        }
        for (span, spec) in sites {
            let detail = format!("path argument {spec}");
            let mut alternatives = vec![JsVal::Path(Anchor::FileDir, Value::Str(spec.to_owned()))];
            if !module_file(spec) {
                alternatives.insert(0, JsVal::Path(Anchor::Cwd, Value::Str(spec.to_owned())));
            }
            self.emit_outcome(
                Site {
                    kind: RefKind::Asset,
                    rule: BaseRule::Path,
                    span,
                    statement_span: span,
                    arg_span: span,
                    specifier_span: span,
                    flags: RefFlags::OPTIONAL,
                    requires: false,
                },
                Outcome {
                    val: evaluator::alts(alternatives),
                    env: false,
                    complete: true,
                    guess: None,
                    named: false,
                    flow: false,
                },
                &detail,
                None,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use turborepo_trace_core::{Base, RefKind, Span};

    use crate::{
        extract::{ScanOptions, scan_named},
        lexer::Dialect,
    };

    fn assets(src: &str) -> Vec<String> {
        let ex = scan_named(
            src.as_bytes(),
            Dialect::TS,
            ScanOptions::default(),
            Some("main.test.ts"),
        );
        ex.refs
            .iter()
            .filter(|r| r.kind == RefKind::Asset)
            .map(|r| {
                let base = match r.base {
                    Base::FileDir => "dir",
                    Base::Cwd => "cwd",
                    _ => "other",
                };
                let mut s = format!("{base}:{}", r.spec);
                if let Some(u) = &r.uncertainty {
                    s.push_str(&format!(" !{}", u.kind.as_str()));
                }
                s
            })
            .collect()
    }

    #[test]
    fn shapes() {
        for ok in [
            "./routes.jsonc",
            "../data/x.json",
            "./a/b-c/d_e.test.ts",
            "./.env.test",
        ] {
            assert!(super::shape(ok.as_bytes()), "{ok}");
        }
        for no in [
            "./settings",
            "routes.jsonc",
            "/api/x.json",
            "https://x.example/a.json",
            "./a b.json",
            "./*.json",
            "./x.",
            "./",
            "../..",
            "./dir/",
        ] {
            assert!(!super::shape(no.as_bytes()), "{no}");
        }
    }

    #[test]
    fn a_path_handed_to_an_imported_function() {
        let src = "import { KNOWN } from './known.mjs';\nimport { readTable } from \
                   '@scope/routing/testing';\ntest('no unknown paths', () => {\n  const table = \
                   readTable('./routes.jsonc');\n  expect(table.paths.every((p) => \
                   KNOWN.has(p))).toBe(true);\n});\n";
        let got = assets(src);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(
            got.iter()
                .any(|a| a.starts_with("cwd:") && a.contains("routes.jsonc")),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|a| a.starts_with("dir:") && a.contains("routes.jsonc")),
            "{got:?}"
        );
    }

    #[test]
    fn callee_forms() {
        for call in [
            "import * as ns from 'pkg';\nns.load('./a.json');\n",
            "import pkg from 'pkg';\npkg.sub.load('./a.json');\n",
            "import { Loader } from 'pkg';\nnew Loader('./a.json');\n",
            "const { load } = require('pkg');\nload('./a.json');\n",
            "const pkg = require('pkg');\npkg.load({ strict: true }, './a.json');\n",
            "import { load } from '../helpers/load';\nload('./a.json');\n",
        ] {
            assert_eq!(assets(call).len(), 2, "{call}: {:?}", assets(call));
        }
    }

    #[test]
    fn a_source_file_is_relative_to_the_caller() {
        let got = assets(
            "import { mock } from 'node:test';\nmock.module('../../lib/check.ts', { namedExports: \
             {} });\n",
        );
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(
            got[0].starts_with("dir:") && !got[0].contains('!'),
            "{got:?}"
        );
    }

    #[test]
    fn what_is_not_a_path_argument() {
        for src in [
            "function load(p: string) { return p; }\nload('./a.json');\n",
            "expect(x).toBe('./a.json');\nPromise.resolve('./a.json');\n",
            "import { make } from 'pkg';\nmake().load('./a.json');\n",
            "import { go } from 'pkg';\ngo('./settings');\ngo('a.json');\ngo('/x/a.json');\n",
            "import { load } from 'pkg';\nload(['./a.json']);\nload({ file: './a.json' \
             });\nload('./a.json' + x);\n",
            "import { vi } from 'vitest';\nvi.mock('./a.js');\n",
            "import fs from 'node:fs';\nfs.readFileSync('./a.json');\n",
        ] {
            assert!(assets(src).is_empty(), "{src}: {:?}", assets(src));
        }
    }

    #[test]
    fn covered_arguments_stay_linear() {
        let mut src = String::from("import fs from 'node:fs';\n");
        for _ in 0..200_000 {
            src.push_str("fs.readFileSync('./a.json');\n");
        }
        let start = std::time::Instant::now();
        let ex = scan_named(
            src.as_bytes(),
            Dialect::TS,
            ScanOptions::default(),
            Some("main.test.ts"),
        );
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
        assert_eq!(ex.refs.len(), 200_001);
        assert!(ex.refs.iter().all(|r| r.kind != RefKind::Asset));
    }

    #[test]
    fn nested_covered_arguments_stay_linear() {
        let mut src = String::from("import fs from 'node:fs';\nimport { load } from 'pkg';\n");
        for _ in 0..200_000 {
            src.push_str("fs.readFileSync(load('./a.json'));\n");
        }
        let start = std::time::Instant::now();
        let ex = scan_named(
            src.as_bytes(),
            Dialect::TS,
            ScanOptions::default(),
            Some("main.js"),
        );
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
        assert_eq!(ex.refs.len(), 200_002);
        assert!(ex.refs.iter().all(|r| r.kind != RefKind::Asset));
    }

    #[test]
    fn coverage_is_by_containment() {
        let recorded = [Span::new(40, 50), Span::new(10, 30), Span::new(20, 60)];
        let covered = super::Covered::new(recorded.into_iter());
        assert!(covered.covers(Span::new(55, 60)));
        assert!(covered.covers(Span::new(45, 50)));
        assert!(!covered.covers(Span::new(25, 61)));
        assert!(!covered.covers(Span::new(0, 5)));
        assert!(!super::Covered::new(std::iter::empty::<Span>()).covers(Span::new(0, 0)));
    }
}
