//! Scans test (and setup) files for runner calls that create dependencies no
//! import expresses: `jest.mock('x')`, `jest.requireActual('x')`,
//! `vi.mock('x')`, `vi.importActual('x')`, ..., and per-file environment
//! pragmas in the leading comments (`@jest-environment jsdom`,
//! `@vitest-environment happy-dom`).

use std::borrow::Cow;

use turborepo_trace_core::lexkit::{EscapeRules, decode};
use turborepo_trace_lang_js::{
    Dialect,
    lexer::{Lexer, TokKind, Token},
    mocks::{self, MockRole},
};

/// What a runner call does with its module argument.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CallKind {
    /// Replaces the module (`jest.mock`, `jest.doMock`, `vi.mock`, `vi.doMock`,
    /// `jest.unstable_mockModule`, `jest.setMock`): a manual mock is used
    /// unless a factory is given.
    Mock,
    /// Returns the mock (`jest.requireMock`, `vi.importMock`): manual mock
    /// lookup.
    RequireMock,
    /// Loads the real module (`jest.requireActual`, `vi.importActual`,
    /// `jest.createMockFromModule`).
    RequireActual,
    /// A computed member access on a runner object whose method is not known
    /// (`jest[name]('./a')`): it may replace a module or load the real one.
    Computed,
    /// `jest.enableAutomock()`.
    EnableAutomock,
}

/// A runner call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerCall {
    /// `jest.mock`, `vi.importActual`, ...
    pub call: String,
    /// What it does.
    pub kind: CallKind,
    /// The module request, if it is a literal.
    pub request: Option<String>,
    /// A second argument was given (factory or options).
    pub factory: bool,
    /// 1-based line.
    pub line: u32,
}

/// The result of [`scan`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scanned {
    /// Runner calls, in source order.
    pub calls: Vec<RunnerCall>,
    /// The environment pragma, if any.
    pub environment: Option<String>,
}

fn classify(object: &str, method: &str) -> Option<CallKind> {
    Some(match mocks::find_api(object, method)?.role {
        MockRole::Replace | MockRole::ReplaceLate => CallKind::Mock,
        MockRole::Actual => CallKind::RequireActual,
        MockRole::MockOf => CallKind::RequireMock,
        MockRole::Automock => CallKind::EnableAutomock,
        MockRole::Unmock | MockRole::AutomockOff | MockRole::Registry => return None,
    })
}

/// Scans `src` for calls on `objects` (`["jest"]`, `["vi"]`) and the
/// environment pragma `@<pragma>` (`jest-environment`, `vitest-environment`).
pub fn scan(src: &[u8], dialect: Dialect, objects: &[&str], pragma: &str) -> Scanned {
    let mut out = Scanned {
        environment: environment_pragma(src, pragma),
        ..Scanned::default()
    };
    // Cheap prefilter.
    if !objects.iter().any(|o| mentions_runner(src, o)) {
        return out;
    }
    let mut lx = Lexer::new(src, dialect);
    let mut toks: Vec<Token> = Vec::new();
    loop {
        let t = lx.next_token();
        if t.kind == TokKind::Eof || toks.len() > 2_000_000 {
            break;
        }
        toks.push(t);
    }
    let text = |t: &Token| t.text(src);
    let mut line = 1u32;
    let mut line_at = 0usize;
    for i in 0..toks.len() {
        let t = toks[i];
        if t.kind != TokKind::Ident {
            continue;
        }
        let Some(obj) = objects.iter().find(|o| text(&t) == o.as_bytes()) else {
            continue;
        };
        if i > 0 && matches!(toks[i - 1].kind, TokKind::Dot | TokKind::OptChain) {
            continue;
        }
        let start = t.start as usize;
        line += src[line_at..start].iter().filter(|b| **b == b'\n').count() as u32;
        line_at = start;
        let (method, call) = match mocks::bracket_access(src, &toks, i) {
            mocks::Bracket::Known { api, paren } => (api.method.to_owned(), paren),
            mocks::Bracket::Loose { name, .. } => {
                out.calls.push(RunnerCall {
                    call: format!("{obj}['{name}']"),
                    kind: CallKind::Computed,
                    request: None,
                    factory: false,
                    line,
                });
                continue;
            }
            mocks::Bracket::Hazard => {
                out.calls.push(RunnerCall {
                    call: format!("{obj}[...]"),
                    kind: CallKind::Computed,
                    request: None,
                    factory: false,
                    line,
                });
                continue;
            }
            mocks::Bracket::UnknownLiteral => continue,
            mocks::Bracket::No => {
                let (Some(d), Some(m), Some(lp)) =
                    (toks.get(i + 1), toks.get(i + 2), toks.get(i + 3))
                else {
                    continue;
                };
                if d.kind != TokKind::Dot || m.kind != TokKind::Ident || lp.kind != TokKind::LParen
                {
                    continue;
                }
                (String::from_utf8_lossy(text(m)).into_owned(), i + 3)
            }
        };
        let Some(kind) = classify(obj, &method) else {
            continue;
        };
        // The first argument: a literal, or `import('x')` (vitest).
        let mut j = call + 1;
        let request = match toks.get(j) {
            Some(a) if matches!(a.kind, TokKind::Str | TokKind::Template) => {
                j += 1;
                a.literal_content(src)
                    .and_then(|raw| decode(raw, EscapeRules::JS).ok())
                    .map(Cow::into_owned)
            }
            Some(a)
                if text(a) == b"import"
                    && toks.get(j + 1).is_some_and(|x| x.kind == TokKind::LParen)
                    && toks
                        .get(j + 2)
                        .is_some_and(|x| matches!(x.kind, TokKind::Str | TokKind::Template))
                    && toks.get(j + 3).is_some_and(|x| x.kind == TokKind::RParen) =>
            {
                let lit = toks[j + 2];
                j += 4;
                lit.literal_content(src)
                    .and_then(|raw| decode(raw, EscapeRules::JS).ok())
                    .map(Cow::into_owned)
            }
            _ => None,
        };
        let factory = request.is_some()
            && toks.get(j).is_some_and(|c| c.kind == TokKind::Comma)
            && toks.get(j + 1).is_some_and(|n| n.kind != TokKind::RParen);
        if kind == CallKind::EnableAutomock || request.is_some() {
            out.calls.push(RunnerCall {
                call: format!("{obj}.{method}"),
                kind,
                request,
                factory,
                line,
            });
        } else if !(kind == CallKind::Mock
            && toks
                .get(call + 1)
                .is_some_and(|a| a.kind == TokKind::RParen))
        {
            out.calls.push(RunnerCall {
                call: format!("{obj}.{method}"),
                kind,
                request: None,
                factory,
                line,
            });
        }
    }
    out
}

/// The files `toMatchFileSnapshot(path)` calls in `src` name: `Some` for a
/// literal path (relative to the test file), `None` for a computed one or a
/// call without a path (the default name is not known here). With the 1-based
/// line.
pub fn file_snapshots(src: &[u8], dialect: Dialect) -> Vec<(Option<String>, u32)> {
    const NAME: &[u8] = b"toMatchFileSnapshot";
    let mut out = Vec::new();
    if !memfind(src, NAME) {
        return out;
    }
    // One pass: the call and the three tokens after it, and the line counted
    // on from the call before.
    let mut lx = Lexer::new(src, dialect);
    let mut window: std::collections::VecDeque<Token> =
        std::collections::VecDeque::with_capacity(4);
    let (mut line, mut counted) = (1u32, 0usize);
    let mut eof = false;
    loop {
        while !eof && window.len() < 4 {
            let t = lx.next_token();
            if t.kind == TokKind::Eof {
                eof = true;
            } else {
                window.push_back(t);
            }
        }
        let Some(t) = window.pop_front() else {
            break;
        };
        if t.kind != TokKind::Ident
            || t.text(src) != NAME
            || window.front().is_none_or(|l| l.kind != TokKind::LParen)
        {
            continue;
        }
        let at = (t.start as usize).min(src.len());
        if at > counted {
            line += src[counted..at].iter().filter(|b| **b == b'\n').count() as u32;
            counted = at;
        }
        // A literal first argument that is the whole argument.
        let path = match (window.get(1), window.get(2)) {
            (Some(a), Some(end))
                if matches!(a.kind, TokKind::Str | TokKind::Template)
                    && matches!(end.kind, TokKind::RParen | TokKind::Comma) =>
            {
                a.literal_content(src)
                    .and_then(|raw| decode(raw, EscapeRules::JS).ok())
                    .map(Cow::into_owned)
            }
            _ => None,
        };
        out.push((path, line));
    }
    out
}

fn memfind(h: &[u8], n: &[u8]) -> bool {
    h.windows(n.len()).any(|w| w == n)
}

/// Whether `src` has `object` followed by `.`, `[` or `?` (possibly after
/// whitespace): the start of a dotted or computed access on it.
fn mentions_runner(src: &[u8], object: &str) -> bool {
    let bytes = object.as_bytes();
    if bytes.is_empty() {
        return true;
    }
    let mut from = 0;
    while from + bytes.len() <= src.len() {
        let Some(rel) = src[from..].windows(bytes.len()).position(|w| w == bytes) else {
            return false;
        };
        let mut after = from + rel + bytes.len();
        while src.get(after).is_some_and(|b| b.is_ascii_whitespace()) {
            after += 1;
        }
        if src
            .get(after)
            .is_some_and(|b| matches!(b, b'.' | b'[' | b'?'))
        {
            return true;
        }
        from += rel + 1;
    }
    false
}

/// The value of `@<pragma> value` in the leading comments of `src`.
pub fn environment_pragma(src: &[u8], pragma: &str) -> Option<String> {
    let mut i = 0;
    if src.starts_with(b"#!") {
        i = src.iter().position(|b| *b == b'\n').unwrap_or(src.len());
    }
    let needle = format!("@{pragma}");
    loop {
        while i < src.len() && src[i].is_ascii_whitespace() {
            i += 1;
        }
        let (body, next) = if src[i..].starts_with(b"/*") {
            let end = src[i + 2..]
                .windows(2)
                .position(|w| w == b"*/")
                .map_or(src.len(), |p| i + 2 + p + 2);
            (&src[i..end.min(src.len())], end)
        } else if src[i..].starts_with(b"//") {
            let end = src[i..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(src.len(), |p| i + p);
            (&src[i..end], end)
        } else {
            return None;
        };
        let s = String::from_utf8_lossy(body);
        if let Some(p) = s.find(&needle) {
            let rest = &s[p + needle.len()..];
            if rest.starts_with(|c: char| c.is_whitespace()) {
                let v: String = rest
                    .trim_start()
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != '*')
                    .collect();
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        if next <= i {
            return None;
        }
        i = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_snapshot_calls() {
        let src =
            b"test('a', async () => {\n  await expect(a).toMatchFileSnapshot('./out/a.txt');\n  \
                    await expect(b).toMatchFileSnapshot(\n    name,\n  );\n  await \
                    expect(c).toMatchFileSnapshot(`./out/c.txt`, 'hint');\n  \
                    expect(d).toMatchFileSnapshot();\n  toMatchFileSnapshot;\n});\n";
        assert_eq!(
            file_snapshots(src, Dialect::TS),
            [
                (Some("./out/a.txt".to_string()), 2),
                (None, 3),
                (Some("./out/c.txt".to_string()), 6),
                (None, 7),
            ]
        );
        // Many calls on many lines: each has its own line.
        let many = "expect(x).toMatchFileSnapshot('./s.txt');\n".repeat(20_000);
        let found = file_snapshots(many.as_bytes(), Dialect::TS);
        assert_eq!(found.len(), 20_000);
        assert!(
            found
                .iter()
                .enumerate()
                .all(|(i, (p, line))| p.as_deref() == Some("./s.txt") && *line as usize == i + 1)
        );
    }

    #[test]
    fn jest_calls() {
        let src = br#"/**
 * @jest-environment jsdom
 */
import { jest } from '@jest/globals';
jest.mock('fs');
jest.mock('../lib/db', () => ({ query: jest.fn() }));
jest.mock(`./local`);
const real = jest.requireActual('../lib/db');
const m = jest.requireMock("axios");
jest.mock(name);
foo.jest.mock('nope');
jest.unstable_mockModule('esm-thing', () => ({}));
"#;
        let s = scan(src, Dialect::TS, &["jest"], "jest-environment");
        assert_eq!(s.environment.as_deref(), Some("jsdom"));
        let got: Vec<(String, Option<String>, bool, u32)> = s
            .calls
            .iter()
            .map(|c| (c.call.clone(), c.request.clone(), c.factory, c.line))
            .collect();
        assert_eq!(
            got,
            [
                ("jest.mock".into(), Some("fs".into()), false, 5),
                ("jest.mock".into(), Some("../lib/db".into()), true, 6),
                ("jest.mock".into(), Some("./local".into()), false, 7),
                (
                    "jest.requireActual".into(),
                    Some("../lib/db".into()),
                    false,
                    8
                ),
                ("jest.requireMock".into(), Some("axios".into()), false, 9),
                ("jest.mock".into(), None, false, 10),
                (
                    "jest.unstable_mockModule".into(),
                    Some("esm-thing".into()),
                    true,
                    12
                ),
            ]
        );
    }

    #[test]
    fn vi_calls_and_pragma() {
        let src = b"// @vitest-environment happy-dom\nvi.mock(import('./a'));\nvi.mock('b', { spy: true });\nawait vi.importActual('c');\n";
        let s = scan(src, Dialect::TS, &["vi"], "vitest-environment");
        assert_eq!(s.environment.as_deref(), Some("happy-dom"));
        assert_eq!(s.calls.len(), 3);
        assert_eq!(s.calls[0].request.as_deref(), Some("./a"));
        assert!(!s.calls[0].factory);
        assert!(s.calls[1].factory);
        assert_eq!(s.calls[2].kind, CallKind::RequireActual);
        assert_eq!(
            environment_pragma(b"const a = 1; // @jest-environment x", "jest-environment"),
            None
        );
    }

    #[test]
    fn bracket_access_calls() {
        // The prefilter accepts a bracket call when no dotted call is present.
        let only = scan(
            b"jest['requireActual']('./a');\n",
            Dialect::TS,
            &["jest"],
            "jest-environment",
        );
        assert_eq!(only.calls.len(), 1);
        assert_eq!(only.calls[0].kind, CallKind::RequireActual);
        assert_eq!(only.calls[0].request.as_deref(), Some("./a"));

        // Literal runner utilities are not mock APIs, matching dotted calls.
        let utilities = scan(
            b"jest['fn']();\nvi['spyOn'](obj, 'method');\n",
            Dialect::TS,
            &["jest", "vi"],
            "jest-environment",
        );
        assert!(utilities.calls.is_empty(), "{:?}", utilities.calls);

        let src = br#"import { a } from './a';
jest.mock('./a', () => ({}));
jest['requireActual']('./a');
jest?.["requireMock"]('./b');
jest['unmock']('./c');
jest[name]('./d');
jest['mock']('./e', () => ({}));
"#;
        let s = scan(src, Dialect::TS, &["jest"], "jest-environment");
        let got: Vec<_> = s
            .calls
            .iter()
            .map(|c| {
                (
                    c.call.as_str(),
                    c.kind,
                    c.request.as_deref(),
                    c.factory,
                    c.line,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("jest.mock", CallKind::Mock, Some("./a"), true, 2),
                (
                    "jest.requireActual",
                    CallKind::RequireActual,
                    Some("./a"),
                    false,
                    3
                ),
                (
                    "jest.requireMock",
                    CallKind::RequireMock,
                    Some("./b"),
                    false,
                    4
                ),
                ("jest[...]", CallKind::Computed, None, false, 6),
                ("jest.mock", CallKind::Mock, Some("./e"), true, 7),
            ]
        );

        let src = b"import { b } from './b';\nvi.mock('./b', () => ({}));\nvi[\"importActual\"]('./b');\n";
        let s = scan(src, Dialect::TS, &["vi"], "vitest-environment");
        let got: Vec<_> = s
            .calls
            .iter()
            .map(|c| (c.call.as_str(), c.kind, c.request.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("vi.mock", CallKind::Mock, Some("./b")),
                ("vi.importActual", CallKind::RequireActual, Some("./b")),
            ]
        );
    }

    #[test]
    fn classify_reads_the_shared_table() {
        for api in mocks::MOCK_APIS.iter() {
            let want = match api.role {
                MockRole::Replace | MockRole::ReplaceLate => Some(CallKind::Mock),
                MockRole::Actual => Some(CallKind::RequireActual),
                MockRole::MockOf => Some(CallKind::RequireMock),
                MockRole::Automock => Some(CallKind::EnableAutomock),
                MockRole::Unmock | MockRole::AutomockOff | MockRole::Registry => None,
            };
            assert_eq!(
                classify(api.object, api.method),
                want,
                "{}.{}",
                api.object,
                api.method
            );
        }
    }

    #[test]
    fn the_vitest_alias_and_automock_off() {
        let src = b"vitest.mock('./a');\nvitest.importActual('./b');\nvitest.doUnmock('./c');\n";
        let s = scan(src, Dialect::TS, &["vitest"], "vitest-environment");
        assert_eq!(s.calls.len(), 2);
        assert_eq!(s.calls[0].kind, CallKind::Mock);
        assert_eq!(s.calls[1].kind, CallKind::RequireActual);
        let src = b"jest.disableAutomock();\njest.enableAutomock();\n";
        let s = scan(src, Dialect::TS, &["jest"], "jest-environment");
        assert_eq!(s.calls.len(), 1);
        assert_eq!(s.calls[0].kind, CallKind::EnableAutomock);
    }
}
