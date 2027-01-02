//! The recognizer: finds module references in the token stream.
//!
//! Recognized forms (`'x'` is a string literal or a substitution-free template
//! literal):
//!
//! | source | kind | flags |
//! |---|---|---|
//! | `import 'x'`, `import a, {b as c} from 'x'`, `import * as ns from 'x'` | `Import` | |
//! | `import type ... from 'x'`, Flow `import typeof ...` | `Import` | `TYPE_ONLY` |
//! | `export * from 'x'`, `export * as ns from 'x'`, `export {a} from 'x'` | `ReExport` | |
//! | `export type {A} from 'x'`, `export type * from 'x'` | `ReExport` | `TYPE_ONLY` |
//! | `import a = require('x')` (TS), `import type a = require('x')` | `Require` | (`TYPE_ONLY`) |
//! | `/// <reference path="x" />`, `/// <reference types="x" />` | `Import` | `TYPE_ONLY` |
//! | `import('x')` | `DynamicImport` | `LAZY` (+ `OPTIONAL` in `try`) |
//! | `require('x')`, `require.resolve('x')`, `module.require('x')` | `Require` | (`OPTIONAL` in `try`) |
//! | `import.meta.resolve('x')` | `DynamicImport` | `LAZY` (+ `OPTIONAL` in `try`) |
//!
//! Import attributes (`with { type: 'json' }`, `assert {...}`) are accepted and
//! ignored. In declaration files (`.d.ts`) every reference is `TYPE_ONLY`.
//! `typeof import('x')` (a TypeScript type query) is `TYPE_ONLY`. An import
//! whose named specifiers are all `type`-qualified (`import {type A} from 'x'`)
//! is *not* `TYPE_ONLY`: under `verbatimModuleSyntax` it is kept as a
//! side-effect import, and over-approximating is the safe choice.
//!
//! Not references: `obj.require(...)`, `obj.import`, `import.meta` (other than
//! `import.meta.resolve(...)`, which finds what `import()` would load),
//! property keys and methods named `import`/`require` (`{ require(x) {} }`),
//! `function require(...)`, TypeScript signatures (`require(id: string): any`),
//! AMD `require([...], cb)`, and anything inside comments, strings, regexes,
//! template text and JSX text.
//!
//! # Dynamic references
//!
//! Non-literal arguments go through the partial evaluator ([`evaluator`]):
//! concatenation, templates, ternaries and `||`/`??` (alternatives), top-level
//! `const` values, `__dirname`, `import.meta.url`, `path.*`, `fileURLToPath`,
//! `new URL(x, import.meta.url)`, `process.cwd()`, `process.env.X`. The result
//! is a literal, a pattern ([`Specifier::Pattern`], never with a leading
//! wildcard) or alternatives; anything else is [`Specifier::Unknown`] with a
//! [`UncertaintyKind::ComputedSpecifier`] record holding the argument's source
//! text. Paths anchored at the file (`__dirname`, `import.meta.url`) are
//! emitted relative to the file's directory with [`Base::FileDir`]; relative
//! file system paths that are not anchored are relative to [`Base::Cwd`]
//! (`CwdDependent`).
//!
//! A `require` whose specifier cannot be said but ends with `.json` in every
//! alternative (`require(join(dir, 'auth.json'))`) reads a data file: Node
//! parses a `.json` file, runs nothing in it and loads nothing further. Its
//! unknown reference is a [`RefKind::FsRead`], so the record is that of a read
//! with a computed path (bounded by names in a change query), not of a module
//! load. This goes by the extension, as Node does, and assumes that what Node's
//! fallbacks make possible is not done: a module `auth.json.js` or a
//! directory `auth.json/` with an index where no file `auth.json` exists, a
//! replaced `require.extensions['.json']`. Like every read with a computed path
//! it is then held to its package by the names bound, which is wrong where the
//! unknown start of the specifier is a package name (`require(name +
//! '/package.json')` reads the manifest of another package through
//! `node_modules`): the assumption of that bound, not checked here. A specifier
//! that can be said (a literal, a known directory prefix) stays a
//! `require` reference; `require.resolve`, `import()` and aliases of `require`
//! are not concerned, and neither is a site the value-flow engine did not
//! evaluate.
//!
//! A module load can name **a file next to a resolved module**, or a module
//! **searched from another place** than the file:
//!
//! - `require.resolve('pkg')` and `import.meta.resolve('pkg')` find a file only
//!   the resolver knows ([`JsVal::Resolved`]: the module and a path joined onto
//!   its file). The path and URL functions keep it: `path.dirname` / `join` /
//!   `resolve`, `pathToFileURL`, `fileURLToPath`, `new URL(rel, base)` (in the
//!   directory of a file, inside a directory URL), `.href`, `.pathname`, and `+
//!   '/x'`. `import(new URL('./x.js', import.meta.resolve('pkg')).href)` is the
//!   reference `import.meta.resolve('pkg')/../x.js` with the base
//!   [`evaluator::RESOLVED_BASE`]; the resolver finds `pkg` with the conditions
//!   of the call that found it and joins the rest.
//! - `require.resolve(x, { paths: [p, ...] })` searches from each `p` instead
//!   of the file, and `createRequire(p)` gives a `require` function that
//!   resolves as a module at `p` would ([`evaluator::Located`] with a
//!   [`evaluator::Start`]; a relative request is a path joined onto the place).
//!   The callee decides here, so the recognizer hands the **whole call** to the
//!   value-flow engine (`load_site`, [`crate::flow::Ask::Load`]): `req(x)` and
//!   `req.resolve(x)` of a name bound to `createRequire(a)` unless `a` is
//!   literally the file (`import.meta.url`, `__filename`) and the name is a
//!   `const`, `createRequire(a)(x)`, `createRequire(a).resolve(x)`, and any
//!   `resolve` call with a second argument. The token pass records such a call
//!   as an unknown load, and the engine replaces it with what the call
//!   resolves. A place that cannot be evaluated (a parameter, the working
//!   directory) keeps the record: **a load is never resolved from the file
//!   because its real place is not known**. A request from the environment
//!   (`req(process.env.X)`) keeps its template, which says where the function
//!   searches from ([`turborepo_trace_core::env::EnvFrom`]): the environment
//!   layer resolves a relative value from that place, and not at all when the
//!   place is not known; an absolute value names the same module from anywhere.
//!
//! Runtime file APIs come from a data table ([`api`]): `fs` / `fs/promises` /
//! `fs-extra` / `graceful-fs` reads (`FsRead`, existence probes `OPTIONAL`),
//! directory reads (`FsReadDir`), `new Worker(x)` (`Worker`),
//! `child_process.fork(x)` (`ChildProcess`), and `new URL(x, import.meta.url)`
//! anywhere (`FsRead`). Calls match through import/require bindings at any
//! depth (`const {readFileSync: r} = require('fs')`, `import * as fs from
//! 'node:fs'`, `const fsp = require('fs').promises`,
//! `require('fs').readFileSync(x)`); bindings declared inside a function end
//! with it.
//!
//! Loaders: `const r = require; r('x')` and a `require` that is shadowed by a
//! parameter, variable or function declaration (bundle wrappers such as
//! `function (require, module, exports) {...}`) still produce edges for
//! evaluable arguments, like nft does, but carry
//! [`UncertaintyKind::AliasedLoader`]. A `const` bound to
//! `createRequire(import.meta.url)` or `createRequire(__filename)` has plain
//! `require` semantics; any other `createRequire(...)` is a value (above).
//! `eval(...)` and `new Function(...)` produce no edge and an
//! [`UncertaintyKind::EvalLike`] file diagnostic. So do the functions of `vm`
//! that run source text (`vm.runInNewContext(code)`, `runInContext`,
//! `runInThisContext`, `compileFunction`, `new vm.Script(code)`, `new
//! vm.SourceTextModule(code)`, through any binding of the module), and `new
//! Worker(code, { eval: true })` with a literal `eval: true` in the options
//! object: the first argument is source text, and no file is loaded.
//!
//! TypeScript type positions: `import('x')` used as a type (`type T =
//! import('x').A`, `let a: import('x').T`, `Foo<import('x').T>`, `typeof
//! import('x')`, anything inside a `type X = ...` alias) is `TYPE_ONLY`; `await
//! import('x')`, `import('x').then(...)` and `import()` in object literals,
//! ternaries and `case` labels stay runtime.
//!
//! Top-level `let`/`var` initial values are used like constants, with a
//! `PartialSpecifier` record (later assignments are not tracked). A call
//! `x.join(a, ...)` or `x.resolve(a, ...)` on an unknown `x` whose first
//! argument is an anchored path is taken as `path.join` / `path.resolve`
//! (bundler namespace objects), also with a record.
//!
//! # Deep pass
//!
//! Files that mention `__dirname`, `__filename` or `process.cwd`, call
//! `require` with a computed argument, look like a browserify bundle or import
//! `pino`/`fastify` are re-lexed once more for nft's context-dependent rules:
//! path values emitted as assets wherever they occur, require wrappers,
//! browserify module tables and pino transport targets. See [`deep`].
//!
//! Top-level bindings (`import fs from 'fs'`, `const {readFile: rf} =
//! require('fs')`, ...) are reported in [`Extraction::bindings`] when
//! [`ScanOptions::bindings`] is set.

pub mod api;
pub mod args;
pub mod config;
mod deep;
pub use deep::{MODULE_STRING_BASE, module_string_shape};
pub mod evaluator;
pub mod exports;
pub(crate) mod origin;
mod patharg;
pub mod prefilter;
mod statuse;
#[cfg(test)]
mod tests;
mod trycatch;

use std::{borrow::Cow, collections::HashMap};

use api::{ApiBinding, ApiEntry, BaseRule, CallStyle, Loader};
use evaluator::{JsVal, Outcome, Scope};
use turborepo_trace_core::{
    Base, Origin, RawRef, RefFlags, RefKind, Span, Specifier, Uncertainty, UncertaintyKind,
    eval::Value,
};

use crate::{
    imports::Comment,
    lexer::{Dialect, Jsx, Kw, Lexer, NEWLINE_BEFORE, TYPE_POS, TokKind, Token},
};

/// Options for [`scan`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanOptions {
    /// Collect top-level import/require bindings ([`Extraction::bindings`]).
    pub bindings: bool,
    /// Collect the file's environment assignment and helper facts
    /// ([`Extraction::facts`], [`crate::flow::env`]).
    pub env_facts: bool,
}

/// What a binding refers to inside its module.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Imported<'s> {
    /// The whole module: `import * as ns`, `const m = require('m')`, `import m
    /// = require()`, `const m = await import('m')`.
    Namespace,
    /// `import d from 'm'`.
    Default,
    /// A named export: `import {a as b}`, `const {a: b} = require()`,
    /// `const b = require('m').a`.
    Named(Cow<'s, str>),
}

/// How a binding was introduced.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum BindingSource {
    /// A static `import` declaration.
    Import,
    /// `require(...)` or TS `import x = require(...)`.
    Require,
    /// `await import(...)`.
    DynamicImport,
}

/// A top-level local name bound to a module (or one of its exports).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding<'s> {
    /// The local name.
    pub local: &'s str,
    /// Where the local name is declared.
    pub local_span: Span,
    /// What it refers to.
    pub imported: Imported<'s>,
    /// The module specifier.
    pub module: Cow<'s, str>,
    /// How it was introduced.
    pub source: BindingSource,
    /// Type-only (`import type`, `import {type A}`).
    pub type_only: bool,
}

/// The result of [`scan`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extraction<'s> {
    /// References, in source order.
    pub refs: Vec<RawRef<'s>>,
    /// File-level diagnostics: at most one `ParseIncomplete` per cause (the
    /// first lexing problem, an exhausted declaration-lookahead budget), plus
    /// one `EvalLike` per `eval(...)` / `new Function(...)`.
    pub diagnostics: Vec<Uncertainty>,
    /// Top-level bindings (empty unless [`ScanOptions::bindings`]).
    pub bindings: Vec<Binding<'s>>,
    /// Whether the prefilter skipped lexing.
    pub skipped: bool,
    /// Environment facts ([`turborepo_trace_core::env`]): uses always,
    /// assignments and helpers with [`ScanOptions::env_facts`].
    pub facts: Vec<turborepo_trace_core::env::EnvFact>,
    /// The argument expressions of the sites that were evaluated (file APIs,
    /// module loads with a computed argument): what
    /// [`crate::flow::anchors`] takes as consumed by a site.
    pub site_args: Vec<Span>,
    pub(crate) flow_sites: Vec<crate::flow::facts::SiteIn>,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RefSpans {
    pub statement: Span,
    pub specifier: Span,
}

#[derive(Default)]
struct Collect {
    enabled: bool,
    spans: Vec<RefSpans>,
    comments: Vec<Comment>,
}

impl Collect {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            spans: Vec::new(),
            comments: Vec::new(),
        }
    }
}

pub(crate) struct ScanCollected<'s> {
    pub extraction: Extraction<'s>,
    pub spans: Vec<RefSpans>,
    pub comments: Vec<Comment>,
}

/// Extracts references from `src`. Linear time; never panics.
pub fn scan<'s>(src: &'s [u8], dialect: Dialect, opts: ScanOptions) -> Extraction<'s> {
    scan_named(src, dialect, opts, None)
}

pub(crate) fn scan_imports<'s>(
    src: &'s [u8],
    dialect: Dialect,
    file_name: Option<&str>,
) -> ScanCollected<'s> {
    let (extraction, collected) = scan_with(src, dialect, ScanOptions::default(), file_name, true);
    ScanCollected {
        extraction,
        spans: collected.spans,
        comments: collected.comments,
    }
}

/// [`scan`] for a file named `file_name` (its last path component), which lets
/// the evaluator express `__filename` (`path.basename(__filename)`,
/// `readFileSync(__filename)`).
pub fn scan_named<'s>(
    src: &'s [u8],
    dialect: Dialect,
    opts: ScanOptions,
    file_name: Option<&str>,
) -> Extraction<'s> {
    scan_with(src, dialect, opts, file_name, false).0
}

fn scan_with<'s>(
    src: &'s [u8],
    dialect: Dialect,
    opts: ScanOptions,
    file_name: Option<&str>,
    collect: bool,
) -> (Extraction<'s>, Collect) {
    if !collect
        && !prefilter::may_contain_refs(src)
        && (dialect.dts || !deep::may_have_module_strings(src))
    {
        let facts = if env_facts_wanted(src, opts, dialect) {
            crate::flow::evaluate(src, dialect, file_name, &[], true)
                .map(|o| o.env)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        return (
            Extraction {
                skipped: true,
                facts,
                ..Extraction::default()
            },
            Collect::new(collect),
        );
    }
    let mut ex = Extraction::default();
    let collected = match run(src, dialect, opts, file_name, &mut ex, collect) {
        Some(collected) => collected,
        None => {
            ex = Extraction::default();
            run(
                src,
                Dialect {
                    jsx: Jsx::Off,
                    ..dialect
                },
                opts,
                file_name,
                &mut ex,
                collect,
            )
            .unwrap_or_else(|| Collect::new(collect))
        }
    };
    (ex, collected)
}

fn env_facts_wanted(src: &[u8], opts: ScanOptions, dialect: Dialect) -> bool {
    static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        turborepo_trace_core::debug::var_os("ENV").is_none_or(|v| v != "0")
    });
    opts.env_facts && *ENABLED && crate::flow::env::may_have_facts(src, dialect)
}

fn run<'s>(
    src: &'s [u8],
    dialect: Dialect,
    opts: ScanOptions,
    file_name: Option<&str>,
    ex: &mut Extraction<'s>,
    collect: bool,
) -> Option<Collect> {
    let mut r = Recognizer {
        src,
        dialect,
        ts: Stream {
            lx: Lexer::new(src, dialect),
            buf: Vec::new(),
            head: 0,
            low: 0,
            cur: 0,
        },
        bindings_on: opts.bindings,
        env_facts: env_facts_wanted(src, opts, dialect),
        collect: Collect::new(collect),
        ex,
        file_name,
        consts: HashMap::new(),
        vars: HashMap::new(),
        apis: Vec::new(),
        loaders: Vec::new(),
        shadows: Vec::new(),
        max_scope: 0,
        type_region_end: 0,
        url_suppress_until: 0,
        sites: Vec::new(),
        decl_budget: Some(src.len().saturating_mul(DECL_LOOKAHEAD_PER_BYTE)),
        stat_uses: None,
    };
    if collect {
        r.ts.lx.collect_comments();
    }
    r.run();
    if r.ts.lx.jsx_failed() {
        return None;
    }
    r.flow_pass();
    r.deep_pass();
    trycatch::clear_unswallowed(src, dialect, &mut r.ex.refs);
    if let Some(u) = r.ts.lx.take_error() {
        r.ex.diagnostics.push(u);
    }
    let mut collected = std::mem::take(&mut r.collect);
    let mut comments = r.ts.lx.take_comments();
    comments.sort_by_key(|c| (c.span.start, c.span.end));
    comments.dedup();
    collected.comments = comments;
    Some(collected)
}

struct Stream<'s> {
    lx: Lexer<'s>,
    buf: Vec<Token>,
    head: usize,
    low: u32,
    cur: u32,
}

#[inline]
fn after_depth(t: &Token) -> u32 {
    t.depth
        + u32::from(matches!(
            t.kind,
            TokKind::LParen
                | TokKind::LBracket
                | TokKind::LBrace
                | TokKind::TemplateHead
                | TokKind::TemplateMiddle
        ))
}

impl Stream<'_> {
    #[inline]
    fn note(&mut self, t: &Token) {
        let d = after_depth(t);
        self.cur = d;
        self.low = self.low.min(d);
    }

    fn reset_low(&mut self) {
        self.low = self.cur;
    }

    #[inline]
    fn next(&mut self) -> Token {
        let t = if self.head < self.buf.len() {
            let t = self.buf[self.head];
            self.head += 1;
            if self.head == self.buf.len() {
                self.buf.clear();
                self.head = 0;
            }
            t
        } else {
            self.lx.next_token()
        };
        self.note(&t);
        t
    }

    #[inline]
    fn peek(&mut self, n: usize) -> Token {
        while self.buf.len() - self.head <= n {
            let t = self.lx.next_token();
            self.buf.push(t);
        }
        self.buf[self.head + n]
    }

    #[inline]
    fn next_trigger(&mut self, mask: u64, top_mask: u64) -> Token {
        while self.head < self.buf.len() {
            let t = self.buf[self.head];
            self.head += 1;
            self.note(&t);
            if is_trigger(&t, mask, top_mask, &self.lx) {
                return t;
            }
        }
        self.buf.clear();
        self.head = 0;
        self.lx.reset_low_water();
        let t = self.lx.next_matching_top(mask, top_mask);
        self.low = self.low.min(self.lx.low_water() as u32);
        self.note(&t);
        t
    }

    fn window(&self, a: usize, b: usize) -> &[Token] {
        &self.buf[self.head + a..self.head + b]
    }
}

#[inline]
fn is_trigger(t: &Token, mask: u64, top_mask: u64, lx: &Lexer<'_>) -> bool {
    match t.kind {
        TokKind::Ident => {
            let b = 1u64 << t.kw as u8;
            mask & b != 0 || (top_mask & b != 0 && t.depth == 0) || lx.is_dyn_trigger(t)
        }
        TokKind::Eof | TokKind::TripleSlash => true,
        _ => false,
    }
}

const fn bit(k: Kw) -> u64 {
    1u64 << k as u8
}

const TRIGGERS: u64 = bit(Kw::Import)
    | bit(Kw::Export)
    | bit(Kw::Require)
    | bit(Kw::Module)
    | bit(Kw::New)
    | bit(Kw::Eval);
const TOP_TRIGGERS: u64 = bit(Kw::Const) | bit(Kw::Let) | bit(Kw::Var);

const MAX_REGION_TOKENS: usize = 2048;
const MAX_BINDINGS: usize = 256;
const MAX_LOADERS: usize = 32;
const MAX_CONSTS: usize = 4096;
const DECL_LOOKAHEAD_PER_BYTE: usize = 4;

struct ArgCapture {
    first: usize,
    end: usize,
    close: Option<usize>,
    last: usize,
    truncated: bool,
}

struct Recognizer<'s, 'e> {
    src: &'s [u8],
    dialect: Dialect,
    ts: Stream<'s>,
    bindings_on: bool,
    env_facts: bool,
    collect: Collect,
    ex: &'e mut Extraction<'s>,
    file_name: Option<&'e str>,
    consts: HashMap<&'s str, (JsVal, bool)>,
    vars: HashMap<&'s str, (JsVal, bool)>,
    apis: Vec<ApiBinding<'s>>,
    loaders: Vec<Loader<'s>>,
    shadows: Vec<u32>,
    max_scope: u32,
    type_region_end: u32,
    url_suppress_until: u32,
    sites: Vec<FlowSite>,
    decl_budget: Option<usize>,
    stat_uses: Option<statuse::Uses<'s>>,
}

impl<'s> Recognizer<'s, '_> {
    fn run(&mut self) {
        let mut mask = TRIGGERS;
        if self.dialect.ts && !self.dialect.dts {
            mask |= bit(Kw::Type);
        }
        loop {
            let t = self.ts.next_trigger(mask, TOP_TRIGGERS);
            self.prune();
            match t.kind {
                TokKind::Eof => break,
                TokKind::Ident => match t.kw {
                    Kw::Import => self.on_import(t),
                    Kw::Export => self.on_export(t),
                    Kw::Require => self.on_require(t),
                    Kw::Module => self.on_module(t),
                    Kw::Const | Kw::Let | Kw::Var if t.depth == 0 => self.on_decl(t),
                    Kw::New => self.on_new(t),
                    Kw::Eval => self.on_eval(t),
                    Kw::Type => self.on_type(t),
                    Kw::None => self.on_dyn(t),
                    _ => {}
                },
                TokKind::TripleSlash => self.on_triple_slash(t),
                _ => {}
            }
        }
    }

    fn prune(&mut self) {
        let low = self.ts.low;
        if self.max_scope > low {
            self.apis.retain(|b| b.depth <= low);
            self.loaders.retain(|l| l.depth <= low);
            self.shadows.retain(|&d| d <= low);
            self.max_scope = self
                .apis
                .iter()
                .map(|b| b.depth)
                .chain(self.loaders.iter().map(|l| l.depth))
                .chain(self.shadows.iter().copied())
                .max()
                .unwrap_or(0);
        }
        self.ts.reset_low();
    }

    fn scope(&self) -> Scope<'_, 's> {
        Scope {
            src: self.src,
            consts: &self.consts,
            apis: &self.apis,
            loaders: &self.loaders,
            file_name: self.file_name,
        }
    }

    fn eval(&self, toks: &[Token]) -> Outcome {
        evaluator::evaluate_with(&self.scope(), Some(&self.vars), toks)
    }

    fn consume(&mut self, n: usize) {
        for _ in 0..n {
            self.ts.next();
        }
    }

    #[inline]
    fn text(&self, t: &Token) -> &'s [u8] {
        t.text(self.src)
    }

    fn is_literal(&self, t: &Token) -> bool {
        t.literal_content(self.src).is_some()
    }

    fn base_flags(&self) -> RefFlags {
        if self.dialect.dts {
            RefFlags::TYPE_ONLY
        } else {
            RefFlags::empty()
        }
    }

    fn push_ref(&mut self, r: RawRef<'s>, spans: RefSpans) {
        if self.collect.enabled {
            self.collect.spans.push(spans);
        }
        self.ex.refs.push(r);
    }

    fn emit_literal(&mut self, kind: RefKind, lit: &Token, span: Span, flags: RefFlags) {
        let flags = flags | self.base_flags();
        let r = match args::literal(self.src, lit) {
            Some(Ok(s)) => RawRef::new(kind, Specifier::Literal(s), span),
            Some(Err(u)) => RawRef::new(kind, Specifier::Unknown, span).with_uncertainty(u),
            None => return,
        };
        self.push_ref(
            r.with_flags(flags),
            RefSpans {
                statement: span,
                specifier: lit.span(),
            },
        );
    }

    fn literal_str(&self, lit: &Token) -> Option<Cow<'s, str>> {
        args::literal(self.src, lit)?.ok()
    }

    fn ident_str(&self, t: &Token) -> Option<&'s str> {
        std::str::from_utf8(self.text(t)).ok()
    }

    #[allow(clippy::ptr_arg)]
    fn bind(
        &mut self,
        local: &Token,
        imported: Imported<'s>,
        module: &Cow<'s, str>,
        source: BindingSource,
        type_only: bool,
    ) {
        let Some(name) = self.ident_str(local) else {
            return;
        };
        if !type_only {
            let member = match &imported {
                Imported::Namespace | Imported::Default => None,
                Imported::Named(n) => Some(n.clone()),
            };
            self.add_api(name, module.clone(), member, 0);
        }
        if self.bindings_on {
            self.ex.bindings.push(Binding {
                local: name,
                local_span: local.span(),
                imported,
                module: module.clone(),
                source,
                type_only,
            });
        }
    }

    fn add_api(
        &mut self,
        local: &'s str,
        module: Cow<'s, str>,
        member: Option<Cow<'s, str>>,
        depth: u32,
    ) {
        let module = match module {
            Cow::Borrowed(s) => Cow::Borrowed(api::normalize_module(s)),
            Cow::Owned(s) => Cow::Owned(api::normalize_module(&s).to_owned()),
        };
        if !api::is_tracked_module(&module) {
            return;
        }
        let member = member.filter(|m| m != "default");
        if self.apis.len() >= MAX_BINDINGS {
            return;
        }
        if self.apis.iter().rev().take(8).any(|b| {
            b.local == local && b.depth == depth && b.module == module && b.member == member
        }) {
            return;
        }
        self.ts.lx.add_trigger_word(local.as_bytes());
        self.max_scope = self.max_scope.max(depth);
        self.apis.push(ApiBinding {
            local,
            module,
            member,
            depth,
        });
    }

    fn on_import(&mut self, t: Token) {
        let n = self.ts.peek(0);
        match n.kind {
            _ if self.is_literal(&n) => {
                self.emit_literal(
                    RefKind::Import,
                    &n,
                    Span::new(t.start, n.end),
                    RefFlags::empty(),
                );
                self.consume(1);
            }
            TokKind::LParen => {
                let mut flags = RefFlags::LAZY;
                if t.prev_kw == Kw::Typeof {
                    flags |= RefFlags::TYPE_ONLY;
                }
                self.call(t, RefKind::DynamicImport, 0, flags, None);
            }
            TokKind::Dot => {
                let (m, d, r) = (self.ts.peek(1), self.ts.peek(2), self.ts.peek(3));
                if self.text(&m) == b"meta"
                    && d.kind == TokKind::Dot
                    && matches!(self.text(&r), b"glob" | b"globEager")
                    && self.ts.peek(4).kind == TokKind::LParen
                {
                    self.meta_glob(t);
                } else if self.text(&m) == b"meta"
                    && d.kind == TokKind::Dot
                    && self.text(&r) == b"resolve"
                    && self.ts.peek(4).kind == TokKind::LParen
                {
                    if self.more_args(4) {
                        self.load_site(t, 4, RefKind::DynamicImport, RefFlags::LAZY, false);
                    } else {
                        self.call(t, RefKind::DynamicImport, 4, RefFlags::LAZY, None);
                    }
                }
            }
            _ => self.import_decl(t),
        }
    }

    fn meta_glob(&mut self, t: Token) {
        let cap = self.capture_arg(4, 0);
        if cap.end == cap.first {
            return;
        }
        let base = self.glob_base();
        let statement_span = self.call_statement_span(t, 4, &cap);
        let toks: Vec<Token> = self.ts.window(cap.first, cap.end).to_vec();
        let end = toks.last().map_or(t.end, |l| l.end);
        let span = Span::new(t.start, end);
        let arg_span = args::arg_detail(self.src, &toks, cap.truncated).0;
        let flags = RefFlags::LAZY | self.base_flags();
        let open = |detail: &str| {
            RawRef::new(RefKind::DynamicImport, Specifier::Unknown, span)
                .with_flags(flags)
                .with_uncertainty(Uncertainty::new(
                    UncertaintyKind::ComputedSpecifier,
                    span,
                    detail,
                ))
        };
        let literals: Option<Vec<Token>> = match toks.as_slice() {
            [one] if self.is_literal(one) => Some(vec![*one]),
            [first, inner @ .., last]
                if first.kind == TokKind::LBracket && last.kind == TokKind::RBracket =>
            {
                let mut out = Vec::new();
                let mut ok = true;
                for (i, x) in inner.iter().enumerate() {
                    match (i % 2, x.kind) {
                        (0, _) if self.is_literal(x) => out.push(*x),
                        (1, TokKind::Comma) => {}
                        _ => ok = false,
                    }
                }
                ok.then_some(out)
            }
            _ => None,
        };
        let Some(literals) = literals else {
            self.push_ref(
                open("import.meta.glob with a pattern that is not a literal"),
                RefSpans {
                    statement: statement_span,
                    specifier: arg_span,
                },
            );
            return;
        };
        for lit in literals {
            let Some(glob) = self.literal_str(&lit) else {
                self.push_ref(
                    open("import.meta.glob with a pattern that is not a literal"),
                    RefSpans {
                        statement: statement_span,
                        specifier: lit.span(),
                    },
                );
                continue;
            };
            if glob.starts_with('!') {
                continue;
            }
            if !(glob.starts_with("./") || glob.starts_with("../")) {
                self.push_ref(
                    open("import.meta.glob with a pattern that is not relative to the file"),
                    RefSpans {
                        statement: statement_span,
                        specifier: lit.span(),
                    },
                );
                continue;
            }
            let glob = match &base {
                GlobBase::Importer => glob.into_owned(),
                GlobBase::Dir(dir) => join_relative(dir, &glob),
                GlobBase::Open => {
                    self.push_ref(
                        open(
                            "import.meta.glob with a base that is not a literal relative to the \
                             file",
                        ),
                        RefSpans {
                            statement: statement_span,
                            specifier: lit.span(),
                        },
                    );
                    continue;
                }
            };
            let mut parts: Vec<turborepo_trace_core::Part<'s>> = Vec::new();
            let mut text = String::new();
            let mut depth = 0u32;
            let wild = |parts: &mut Vec<turborepo_trace_core::Part<'s>>, text: &mut String| {
                if !text.is_empty() {
                    parts.push(turborepo_trace_core::Part::Lit(Cow::Owned(std::mem::take(
                        text,
                    ))));
                }
                if !matches!(parts.last(), Some(turborepo_trace_core::Part::Wild { .. })) {
                    parts.push(turborepo_trace_core::Part::Wild {
                        reason: Cow::Borrowed(GLOB_IMPORT),
                    });
                }
            };
            for c in glob.replace("**/", "**").chars() {
                match c {
                    '{' | '[' | '(' => {
                        depth += 1;
                        wild(&mut parts, &mut text);
                    }
                    '}' | ']' | ')' => depth = depth.saturating_sub(1),
                    _ if depth > 0 => {}
                    '*' | '?' | '!' | '+' | '@' => wild(&mut parts, &mut text),
                    c => text.push(c),
                }
            }
            if !text.is_empty() {
                parts.push(turborepo_trace_core::Part::Lit(Cow::Owned(text)));
            }
            let suffix_bytes: usize = parts
                .iter()
                .map(|p| match p {
                    turborepo_trace_core::Part::Lit(s) => s.len(),
                    turborepo_trace_core::Part::Wild { .. } => 1,
                })
                .sum();
            let suffix_toks = suffix_bytes;
            if suffix_bytes > turborepo_trace_core::eval::MAX_GLOB_SUFFIX_BYTES
                || suffix_toks > turborepo_trace_core::eval::MAX_GLOB_SUFFIX_TOKS
            {
                self.push_ref(
                    RawRef::new(RefKind::DynamicImport, Specifier::Unknown, span)
                        .with_flags(flags)
                        .with_uncertainty(Uncertainty::new(
                            UncertaintyKind::PatternTooBroad,
                            span,
                            "import.meta.glob pattern exceeds the expansion budget",
                        )),
                    RefSpans {
                        statement: statement_span,
                        specifier: lit.span(),
                    },
                );
                continue;
            }
            let spec = if parts
                .iter()
                .any(|p| matches!(p, turborepo_trace_core::Part::Wild { .. }))
            {
                Specifier::Pattern(parts)
            } else {
                Specifier::Literal(Cow::Owned(glob))
            };
            self.push_ref(
                RawRef::new(RefKind::DynamicImport, spec, span).with_flags(flags),
                RefSpans {
                    statement: statement_span,
                    specifier: lit.span(),
                },
            );
        }
    }

    fn glob_base(&mut self) -> GlobBase {
        let cap = self.capture_arg(4, 1);
        if cap.truncated {
            return GlobBase::Open;
        }
        if cap.end == cap.first {
            return GlobBase::Importer;
        }
        let toks: Vec<Token> = self.ts.window(cap.first, cap.end).to_vec();
        let (Some(first), Some(last)) = (toks.first(), toks.last()) else {
            return GlobBase::Importer;
        };
        if first.kind != TokKind::LBrace || last.kind != TokKind::RBrace || toks.len() < 2 {
            return GlobBase::Open;
        }
        let inner = &toks[1..toks.len() - 1];
        let top = first.depth + 1;
        let mut base = GlobBase::Importer;
        for (i, x) in inner.iter().enumerate() {
            if x.depth != top {
                continue;
            }
            if matches!(x.kind, TokKind::Ellipsis | TokKind::LBracket) {
                let key = i == 0 || inner[i - 1].kind == TokKind::Comma;
                if x.kind == TokKind::Ellipsis || key {
                    return GlobBase::Open;
                }
            }
            let named = (x.kind == TokKind::Ident && self.text(x) == b"base")
                || self.literal_str(x).is_some_and(|v| v == "base");
            let key = i == 0 || inner[i - 1].kind == TokKind::Comma;
            if !(named && key) {
                continue;
            }
            let value = match (inner.get(i + 1), inner.get(i + 2), inner.get(i + 3)) {
                (Some(colon), Some(v), after)
                    if colon.kind == TokKind::Colon
                        && after.is_none_or(|a| a.kind == TokKind::Comma && a.depth == top) =>
                {
                    self.literal_str(v)
                }
                _ => None,
            };
            base = match value {
                Some(v) if v.starts_with("./") || v.starts_with("../") => {
                    GlobBase::Dir(v.into_owned())
                }
                _ => GlobBase::Open,
            };
        }
        base
    }

    fn import_decl(&mut self, t: Token) {
        let mut i = 0;
        let mut type_only = false;
        let first = self.ts.peek(0);
        if first.kind == TokKind::Ident {
            let modifier_type = first.kw == Kw::Type || self.text(&first) == b"typeof";
            let modifier_phase = matches!(first.kw, Kw::Defer | Kw::Source);
            if modifier_type || modifier_phase {
                let second = self.ts.peek(1);
                let is_modifier = match second.kind {
                    TokKind::LBrace | TokKind::Star => true,
                    TokKind::Ident if second.kw == Kw::From => {
                        let third = self.ts.peek(2);
                        third.kind == TokKind::Ident && third.kw == Kw::From
                    }
                    TokKind::Ident => true,
                    _ => false,
                };
                if is_modifier {
                    type_only = modifier_type;
                    i = 1;
                }
            }
        }
        let collect = t.depth == 0;
        let mut pending: Vec<(Token, Imported<'s>, bool)> = Vec::new();

        let mut tk = self.ts.peek(i);
        let mut need_from = false;
        if tk.kind == TokKind::Ident {
            let after = self.ts.peek(i + 1);
            if after.kind == TokKind::Assign {
                self.import_equals(t, i, type_only);
                return;
            }
            if collect {
                pending.push((tk, Imported::Default, type_only));
            }
            i += 1;
            need_from = true;
            if after.kind == TokKind::Comma {
                i += 1;
                tk = self.ts.peek(i);
            } else {
                tk = Token::default();
            }
        }
        match tk.kind {
            TokKind::Star => {
                let a = self.ts.peek(i + 1);
                let name = self.ts.peek(i + 2);
                if a.kw != Kw::As || name.kind != TokKind::Ident {
                    return;
                }
                if collect {
                    pending.push((name, Imported::Namespace, type_only));
                }
                i += 3;
            }
            TokKind::LBrace => {
                i += 1;
                loop {
                    let e = self.ts.peek(i);
                    match e.kind {
                        TokKind::RBrace => {
                            i += 1;
                            break;
                        }
                        TokKind::Comma => i += 1,
                        TokKind::Ident | TokKind::Str => {
                            let mut name = e;
                            let mut entry_type = type_only;
                            let next = self.ts.peek(i + 1);
                            if e.kind == TokKind::Ident
                                && e.kw == Kw::Type
                                && matches!(next.kind, TokKind::Ident | TokKind::Str)
                                && !(next.kw == Kw::As
                                    && matches!(
                                        self.ts.peek(i + 2).kind,
                                        TokKind::Comma | TokKind::RBrace
                                    ))
                            {
                                entry_type = true;
                                i += 1;
                                name = next;
                            }
                            i += 1;
                            let mut local = name;
                            if self.ts.peek(i).kw == Kw::As
                                && self.ts.peek(i + 1).kind == TokKind::Ident
                            {
                                local = self.ts.peek(i + 1);
                                i += 2;
                            }
                            if collect && local.kind == TokKind::Ident {
                                let imported = if name.kind == TokKind::Str {
                                    self.literal_str(&name).map(Imported::Named)
                                } else {
                                    self.ident_str(&name)
                                        .map(|s| Imported::Named(Cow::Borrowed(s)))
                                };
                                if let Some(imported) = imported {
                                    pending.push((local, imported, entry_type));
                                }
                            }
                        }
                        _ => return,
                    }
                }
            }
            _ if need_from => {}
            _ => return,
        }
        let from = self.ts.peek(i);
        let lit = self.ts.peek(i + 1);
        if from.kind != TokKind::Ident || from.kw != Kw::From || !self.is_literal(&lit) {
            return;
        }
        let flags = if type_only {
            RefFlags::TYPE_ONLY
        } else {
            RefFlags::empty()
        };
        self.emit_literal(RefKind::Import, &lit, Span::new(t.start, lit.end), flags);
        if collect && let Some(module) = self.literal_str(&lit) {
            for (local, imported, ty) in pending {
                self.bind(&local, imported, &module, BindingSource::Import, ty);
            }
        }
        self.consume(i + 2);
    }

    fn import_equals(&mut self, t: Token, i: usize, type_only: bool) {
        let name = self.ts.peek(i);
        let req = self.ts.peek(i + 2);
        let lp = self.ts.peek(i + 3);
        let lit = self.ts.peek(i + 4);
        let rp = self.ts.peek(i + 5);
        if self.text(&req) != b"require"
            || lp.kind != TokKind::LParen
            || !self.is_literal(&lit)
            || rp.kind != TokKind::RParen
        {
            return;
        }
        let flags = if type_only {
            RefFlags::TYPE_ONLY
        } else {
            RefFlags::empty()
        };
        self.emit_literal(RefKind::Require, &lit, Span::new(t.start, rp.end), flags);
        if t.depth == 0
            && let Some(module) = self.literal_str(&lit)
        {
            self.bind(
                &name,
                Imported::Namespace,
                &module,
                BindingSource::Require,
                type_only,
            );
        }
        self.consume(i + 6);
    }

    fn on_export(&mut self, t: Token) {
        let mut i = 0;
        let mut type_only = false;
        let first = self.ts.peek(0);
        if first.kind == TokKind::Ident
            && first.kw == Kw::Type
            && matches!(self.ts.peek(1).kind, TokKind::LBrace | TokKind::Star)
        {
            type_only = true;
            i = 1;
        }
        match self.ts.peek(i).kind {
            TokKind::Star => {
                i += 1;
                if self.ts.peek(i).kw == Kw::As {
                    i += 2;
                }
            }
            TokKind::LBrace => {
                i += 1;
                loop {
                    match self.ts.peek(i).kind {
                        TokKind::RBrace => {
                            i += 1;
                            break;
                        }
                        TokKind::Comma | TokKind::Ident | TokKind::Str => i += 1,
                        _ => return,
                    }
                }
            }
            _ => return,
        }
        let from = self.ts.peek(i);
        let lit = self.ts.peek(i + 1);
        if from.kind != TokKind::Ident || from.kw != Kw::From || !self.is_literal(&lit) {
            return;
        }
        let flags = if type_only {
            RefFlags::TYPE_ONLY
        } else {
            RefFlags::empty()
        };
        self.emit_literal(RefKind::ReExport, &lit, Span::new(t.start, lit.end), flags);
        self.consume(i + 2);
    }

    fn on_require(&mut self, t: Token) {
        if matches!(
            t.prev_kw,
            Kw::Function | Kw::Const | Kw::Let | Kw::Var | Kw::Class
        ) {
            if t.prev_kw != Kw::Class {
                match self.create_require_init() {
                    None => self.push_shadow(t.depth),
                    Some(true) if t.prev_kw == Kw::Const => {}
                    Some(_) => self.add_loader("require", false, true, t.depth),
                }
            }
            return;
        }
        let aliased = self.shadow_note();
        let elsewhere = self
            .loaders
            .iter()
            .rev()
            .find(|l| l.local == "require")
            .is_some_and(|l| l.elsewhere);
        let n = self.ts.peek(0);
        match n.kind {
            TokKind::LParen if elsewhere => {
                let cap = self.capture_arg(0, 0);
                let lit = match cap.close {
                    Some(c) if c == cap.first + 1 => {
                        let a = self.ts.peek(cap.first);
                        self.literal_str(&a)
                    }
                    _ => None,
                };
                match lit {
                    Some(m) if api::is_builtin_module(&m) => {
                        if let Some(module) =
                            self.call(t, RefKind::Require, 0, RefFlags::empty(), None)
                        {
                            self.after_require(t, module);
                        }
                    }
                    Some(m) if api::is_tracked_module(api::normalize_module(&m)) => {
                        self.load_site(t, 0, RefKind::Require, RefFlags::empty(), true);
                        if let Some(c) = cap.close {
                            self.consume(c + 1);
                            self.after_require(t, m);
                        }
                    }
                    _ => self.load_site(t, 0, RefKind::Require, RefFlags::empty(), true),
                }
            }
            TokKind::LParen => {
                if let Some(module) = self.call(t, RefKind::Require, 0, RefFlags::empty(), aliased)
                {
                    self.after_require(t, module);
                }
            }
            TokKind::Dot => {
                let p = self.ts.peek(1);
                if self.text(&p) == b"resolve" && self.ts.peek(2).kind == TokKind::LParen {
                    self.resolve_call(t, 2, elsewhere, aliased);
                }
            }
            TokKind::Comma | TokKind::RParen
                if matches!(self.prev_byte(t.start), Some(b'(' | b',')) =>
            {
                self.require_param(t);
            }
            _ => {
                if let Some(Target::Name(name)) = self.assigned_target(t.start) {
                    self.add_loader(name, true, elsewhere, t.depth);
                }
            }
        }
    }

    fn on_module(&mut self, t: Token) {
        let p1 = self.ts.peek(1);
        if self.ts.peek(0).kind == TokKind::Dot && self.ts.peek(2).kind == TokKind::LParen {
            if crate::lexer::ident_eq(self.text(&p1), b"require") {
                self.call(t, RefKind::Require, 2, RefFlags::empty(), None);
            } else if crate::lexer::ident_eq(self.text(&p1), b"createRequire") {
                self.on_create_require(t, 2);
            }
        }
    }

    fn resolve_call(&mut self, t: Token, lp: usize, elsewhere: bool, aliased: Option<String>) {
        if elsewhere || self.more_args(lp) {
            self.load_site(t, lp, RefKind::Require, RefFlags::empty(), false);
        } else {
            self.call(t, RefKind::Require, lp, RefFlags::empty(), aliased);
        }
    }

    fn more_args(&mut self, lp: usize) -> bool {
        let cap = self.capture_arg(lp, 0);
        cap.close.is_none() && !cap.truncated && cap.end > cap.first
    }

    fn call_close(&mut self, lp: usize) -> Option<usize> {
        let d = self.ts.peek(lp).depth;
        let mut i = lp + 1;
        loop {
            if i - lp > args::MAX_ARG_TOKENS {
                return None;
            }
            let t = self.ts.peek(i);
            match t.kind {
                TokKind::RParen if t.depth == d => return Some(i),
                TokKind::Eof => return None,
                _ if t.depth <= d => return None,
                _ => {}
            }
            i += 1;
        }
    }

    fn call_statement_span(&mut self, t: Token, lp: usize, cap: &ArgCapture) -> Span {
        let close = cap.close.or_else(|| self.call_close(lp));
        let end = match close {
            Some(c) => self.ts.peek(c).end,
            None => self.ts.peek(cap.last).end,
        };
        Span::new(t.start, end.max(t.end))
    }

    fn load_site(
        &mut self,
        t: Token,
        lp: usize,
        kind: RefKind,
        mut flags: RefFlags,
        requires: bool,
    ) {
        if t.in_try() {
            flags |= RefFlags::OPTIONAL;
        }
        let close = self.call_close(lp);
        let last = self.ts.peek(close.unwrap_or(lp));
        let span = Span::new(t.start, last.end.max(t.end));
        let cap = self.capture_arg(lp, 0);
        let specifier_span = if cap.end > cap.first {
            args::arg_detail(self.src, self.ts.window(cap.first, cap.end), cap.truncated).0
        } else {
            span
        };
        let mut detail = evaluator::reason_text(self.src, &[t, last]).into_string();
        if close.is_none() {
            detail.push('…');
        }
        let site = Site {
            kind,
            rule: BaseRule::Module,
            span,
            statement_span: span,
            arg_span: span,
            specifier_span,
            flags,
            requires,
        };
        let start = self.ex.refs.len();
        let out = Outcome {
            val: JsVal::Unknown(detail.clone().into()),
            env: false,
            complete: false,
            guess: None,
            named: false,
            flow: false,
        };
        self.emit_outcome(site, out, &detail, None);
        if close.is_some() {
            self.note_site(start, site, span, Wants::Load, detail, None);
        }
    }

    fn after_require(&mut self, t: Token, module: Cow<'s, str>) {
        let m = api::normalize_module(&module);
        if !api::is_tracked_module(m) {
            return;
        }
        let (chain, i) = self.member_chain(0);
        if !chain.is_empty() && self.ts.peek(i).kind == TokKind::LParen {
            let path = chain.join(".");
            if m == "module" && path == "createRequire" {
                self.on_create_require(t, i);
            } else if m == "vm" && api::vm_evaluates(&path, CallStyle::Call) {
                self.eval_like(t, i, &format!("vm.{path}"), "");
            } else if let Some(e) = api::lookup(Some(m), &path, CallStyle::Call) {
                self.api_call(t, e, i);
            }
            return;
        }
        if chain.len() > 1 {
            return;
        }
        let member = chain.first().map(|s| Cow::Borrowed(*s));
        match self.assigned_target(t.start) {
            Some(Target::Name(name)) => self.add_api(name, module, member, t.depth),
            Some(Target::Destructure(entries)) if member.is_none() => {
                for (key, local) in entries {
                    self.add_api(local, module.clone(), Some(Cow::Borrowed(key)), t.depth);
                }
            }
            _ => {}
        }
    }

    fn on_create_require(&mut self, t: Token, lp: usize) {
        let own = self.names_this_file(lp);
        if let Some(close) = self.call_close(lp) {
            let end = self.ts.peek(close).end;
            self.url_suppress_until = self.url_suppress_until.max(end);
            let next = self.ts.peek(close + 1);
            if next.kind == TokKind::LParen {
                if own {
                    self.call(t, RefKind::Require, close + 1, RefFlags::empty(), None);
                } else {
                    self.load_site(t, close + 1, RefKind::Require, RefFlags::empty(), true);
                }
                return;
            }
            if next.kind == TokKind::Dot && self.ts.peek(close + 3).kind == TokKind::LParen && {
                let p = self.ts.peek(close + 2);
                self.text(&p) == b"resolve"
            } {
                self.resolve_call(t, close + 3, !own, None);
                return;
            }
        }
        if let Some(Target::Name(name)) = self.assigned_target(t.start) {
            if name == "require" {
                if !self.declares(t.start, name) {
                    self.add_loader(name, false, true, t.depth);
                }
                return;
            }
            let fixed = own && self.declares_const(t.start, name);
            self.add_loader(name, false, !fixed, t.depth);
        }
    }

    fn declared_with(&self, start: u32, name: &str, keywords: &[&[u8]]) -> bool {
        let src = self.src;
        let mut i = skip_ws_back(src, start as usize);
        if i == 0 || src[i - 1] != b'=' {
            return false;
        }
        i = skip_ws_back(src, i - 1);
        if i < name.len() || &src[i - name.len()..i] != name.as_bytes() {
            return false;
        }
        keywords.contains(&ident_before(src, i - name.len()))
    }

    fn declares_const(&self, start: u32, name: &str) -> bool {
        self.declared_with(start, name, &[b"const"])
    }

    fn declares(&self, start: u32, name: &str) -> bool {
        self.declared_with(start, name, &[b"const", b"let", b"var"])
    }

    fn names_this_file(&mut self, lp: usize) -> bool {
        let cap = self.capture_arg(lp, 0);
        if cap.truncated || cap.close.is_none() {
            return false;
        }
        let src = self.src;
        match self.ts.window(cap.first, cap.end) {
            [f] => f.text(src) == b"__filename",
            [i, d1, m, d2, u] => {
                i.kw == Kw::Import
                    && d1.kind == TokKind::Dot
                    && m.text(src) == b"meta"
                    && d2.kind == TokKind::Dot
                    && matches!(u.text(src), b"url" | b"filename")
            }
            _ => false,
        }
    }

    fn create_require_init(&mut self) -> Option<bool> {
        if self.ts.peek(0).kind != TokKind::Assign {
            return None;
        }
        let at = (1..8).find(|&i| {
            let k = self.ts.peek(i);
            crate::lexer::ident_eq(self.text(&k), b"createRequire")
        })?;
        Some(self.ts.peek(at + 1).kind == TokKind::LParen && self.names_this_file(at + 1))
    }

    fn add_loader(&mut self, local: &'s str, aliased: bool, elsewhere: bool, depth: u32) {
        if self.loaders.len() >= MAX_LOADERS {
            return;
        }
        self.ts.lx.add_trigger_word(local.as_bytes());
        self.max_scope = self.max_scope.max(depth);
        self.loaders.push(Loader {
            local,
            aliased,
            elsewhere,
            depth,
        });
    }

    fn push_shadow(&mut self, depth: u32) {
        self.max_scope = self.max_scope.max(depth);
        if self.shadows.last() != Some(&depth) {
            self.shadows.push(depth);
        }
    }

    fn shadow_note(&self) -> Option<String> {
        (!self.shadows.is_empty())
            .then(|| "`require` is shadowed by a local declaration (bundle wrapper?)".to_owned())
    }

    fn require_param(&mut self, t: Token) {
        if self.prev_byte(t.start) == Some(b'(') {
            let open = skip_ws_back(self.src, t.start as usize) - 1;
            let kw = ident_before(self.src, open);
            if matches!(kw, b"if" | b"while" | b"for" | b"with" | b"switch") {
                return;
            }
        }
        let d = t.depth;
        let mut i = 0;
        loop {
            if i > 128 {
                return;
            }
            let k = self.ts.peek(i);
            match k.kind {
                TokKind::Eof => return,
                TokKind::RParen if k.depth + 1 == d => break,
                _ if k.depth < d => return,
                _ => {}
            }
            i += 1;
        }
        let mut j = i + 1;
        if self.ts.peek(j).kind == TokKind::Arrow {
            j += 1;
        }
        if self.ts.peek(j).kind != TokKind::LBrace {
            return;
        }
        self.consume(j + 1);
        self.push_shadow(d);
        self.ts.reset_low();
    }

    fn member_chain(&mut self, mut i: usize) -> (Vec<&'s str>, usize) {
        let mut chain = Vec::new();
        while chain.len() < 4
            && self.ts.peek(i).kind == TokKind::Dot
            && self.ts.peek(i + 1).kind == TokKind::Ident
        {
            let n = self.ts.peek(i + 1);
            let Some(s) = self.ident_str(&n) else { break };
            chain.push(s);
            i += 2;
        }
        (chain, i)
    }

    fn at_member_start(&self, start: u32) -> bool {
        let mut at = start as usize;
        for _ in 0..4 {
            let i = skip_ws_back(self.src, at);
            match i.checked_sub(1).map(|j| self.src[j]) {
                None | Some(b'{' | b',' | b';' | b'}') => return true,
                Some(b'*') => at = i - 1,
                Some(_) => {
                    let w = ident_before(self.src, i);
                    if !matches!(
                        w,
                        b"async"
                            | b"static"
                            | b"public"
                            | b"private"
                            | b"protected"
                            | b"override"
                            | b"abstract"
                    ) {
                        return false;
                    }
                    at = i - w.len();
                }
            }
        }
        false
    }

    fn prev_byte(&self, start: u32) -> Option<u8> {
        let i = skip_ws_back(self.src, start as usize);
        i.checked_sub(1).map(|j| self.src[j])
    }

    fn assigned_target(&self, start: u32) -> Option<Target<'s>> {
        let src = self.src;
        let mut i = skip_ws_back(src, start as usize);
        if i == 0 || src[i - 1] != b'=' {
            return None;
        }
        i -= 1;
        if i > 0 && b"=!<>+-*/%&|^?".contains(&src[i - 1]) {
            return None;
        }
        i = skip_ws_back(src, i);
        if i > 0 && src[i - 1] == b'}' {
            return destructure_back(src, i - 1).map(Target::Destructure);
        }
        let end = i;
        while i > 0 && is_ident_byte(src[i - 1]) {
            i -= 1;
        }
        if i == end || src[i].is_ascii_digit() {
            return None;
        }
        if self.prev_byte(i as u32) == Some(b'.') {
            return None;
        }
        std::str::from_utf8(&src[i..end]).ok().map(Target::Name)
    }

    fn capture_arg(&mut self, lp: usize, n: usize) -> ArgCapture {
        let d = self.ts.peek(lp).depth;
        let mut first = lp + 1;
        let mut index = 0;
        let mut i = first;
        loop {
            if i - first > args::MAX_ARG_TOKENS {
                return ArgCapture {
                    first,
                    end: i,
                    close: None,
                    last: i - 1,
                    truncated: true,
                };
            }
            let t = self.ts.peek(i);
            match t.kind {
                TokKind::RParen if t.depth == d => {
                    if index < n {
                        first = i;
                    }
                    return ArgCapture {
                        first,
                        end: i,
                        close: Some(i),
                        last: i,
                        truncated: false,
                    };
                }
                TokKind::Comma if t.depth == d + 1 && index < n => {
                    index += 1;
                    first = i + 1;
                }
                TokKind::Comma if t.depth == d + 1 => {
                    return ArgCapture {
                        first,
                        end: i,
                        close: None,
                        last: i.saturating_sub(1).max(first),
                        truncated: false,
                    };
                }
                TokKind::Eof => {
                    return ArgCapture {
                        first,
                        end: i,
                        close: None,
                        last: i.saturating_sub(1),
                        truncated: true,
                    };
                }
                _ if t.depth <= d => {
                    return ArgCapture {
                        first,
                        end: i,
                        close: None,
                        last: i.saturating_sub(1),
                        truncated: true,
                    };
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn call(
        &mut self,
        t: Token,
        kind: RefKind,
        lp: usize,
        mut flags: RefFlags,
        aliased: Option<String>,
    ) -> Option<Cow<'s, str>> {
        let cap = self.capture_arg(lp, 0);
        if cap.end == cap.first {
            return None;
        }
        let a0 = self.ts.peek(cap.first);
        if let Some(c) = cap.close
            && !(c == cap.first + 1 && self.is_literal(&a0))
        {
            let next = self.ts.peek(c + 1);
            if next.kind == TokKind::LBrace && next.flags & NEWLINE_BEFORE == 0 {
                return None;
            }
            if self.dialect.ts && next.kind == TokKind::Colon && self.at_member_start(t.start) {
                return None;
            }
        }
        if a0.kind == TokKind::Ident {
            let a1 = self.ts.peek(cap.first + 1);
            if a1.kind == TokKind::Colon
                || (a1.kind == TokKind::Question
                    && self.ts.peek(cap.first + 2).kind == TokKind::Colon)
            {
                return None;
            }
        }
        if kind == RefKind::Require && a0.kind == TokKind::LBracket {
            return None;
        }
        if t.in_try() {
            flags |= RefFlags::OPTIONAL;
        }
        if kind == RefKind::DynamicImport && self.dialect.ts && self.ts_type_import(t, &cap) {
            flags |= RefFlags::TYPE_ONLY;
        }
        let last = self.ts.peek(cap.last);
        let span = Span::new(t.start, last.end.max(t.end));
        let statement_span = self.call_statement_span(t, lp, &cap);
        let lit = (!cap.truncated)
            .then(|| single_literal(self.ts.window(cap.first, cap.end)))
            .flatten();
        let mut literal = None;
        if let Some(lt) = lit {
            let flags = flags | self.base_flags();
            let mut r = match args::literal(self.src, &lt) {
                Some(Ok(s)) => {
                    literal = Some(s.clone());
                    RawRef::new(kind, Specifier::Literal(s), span)
                }
                Some(Err(u)) => RawRef::new(kind, Specifier::Unknown, span).with_uncertainty(u),
                None => return None,
            };
            if let Some(a) = aliased {
                r.uncertainty = Some(Uncertainty::new(
                    UncertaintyKind::AliasedLoader,
                    lt.span(),
                    a,
                ));
            }
            self.push_ref(
                r.with_flags(flags),
                RefSpans {
                    statement: statement_span,
                    specifier: lt.span(),
                },
            );
        } else {
            let requires = kind == RefKind::Require
                && !(lp >= 1 && {
                    let callee = self.ts.peek(lp - 1);
                    self.text(&callee) == b"resolve"
                });
            self.emit_arg(
                kind,
                BaseRule::Module,
                &cap,
                span,
                statement_span,
                flags,
                aliased,
                requires,
            );
        }
        if literal.is_some()
            && let Some(c) = cap.close
        {
            self.consume(c + 1);
        } else {
            self.consume(lp);
        }
        literal
    }

    fn ts_type_import(&mut self, t: Token, cap: &ArgCapture) -> bool {
        if t.prev_kw == Kw::Typeof || t.start < self.type_region_end {
            return true;
        }
        if t.prev_kw == Kw::Await {
            return false;
        }
        let type_pos = t.flags & TYPE_POS != 0;
        let Some(c) = cap.close else {
            return type_pos;
        };
        let (chain, i) = self.member_chain(c + 1);
        let next = self.ts.peek(i);
        let called = matches!(
            next.kind,
            TokKind::LParen
                | TokKind::OptChain
                | TokKind::Template
                | TokKind::TemplateHead
                | TokKind::Assign
        );
        if !chain.is_empty() {
            return !called;
        }
        next.kind == TokKind::Lt || (type_pos && !called)
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn emit_arg(
        &mut self,
        kind: RefKind,
        rule: BaseRule,
        cap: &ArgCapture,
        span: Span,
        statement_span: Span,
        flags: RefFlags,
        aliased: Option<String>,
        requires: bool,
    ) {
        let toks = self.ts.window(cap.first, cap.end);
        let (arg_span, detail) = args::arg_detail(self.src, toks, cap.truncated);
        let out = if cap.truncated {
            Outcome {
                val: JsVal::Unknown(detail.clone().into()),
                env: false,
                complete: false,
                guess: None,
                named: false,
                flow: false,
            }
        } else {
            self.eval(toks)
        };
        let site = Site {
            kind,
            rule,
            span,
            statement_span,
            arg_span,
            specifier_span: arg_span,
            flags,
            requires,
        };
        let literal = !cap.truncated
            && matches!(toks, [t] if matches!(t.kind, TokKind::Str | TokKind::Template));
        let wants = match (literal, cap.truncated) {
            (true, _) => Wants::Nothing,
            (false, false) => Wants::Value,
            (false, true) => Wants::ValueFrom,
        };
        let start = self.ex.refs.len();
        self.emit_outcome(site, out, &detail, aliased.clone());
        self.note_site(start, site, arg_span, wants, detail, aliased);
    }

    fn note_site(
        &mut self,
        start: usize,
        site: Site,
        expr: Span,
        wants: Wants,
        detail: String,
        aliased: Option<String>,
    ) {
        self.ex.site_args.push(expr);
        if self.sites.len() >= MAX_FLOW_SITES {
            if wants != Wants::Nothing {
                for r in &mut self.ex.refs[start..] {
                    unchecked(r, site.arg_span, &detail);
                }
            }
            return;
        }
        self.sites.push(FlowSite {
            refs: start..self.ex.refs.len(),
            site,
            expr,
            wants,
            detail,
            aliased,
        });
    }

    fn flow_pass(&mut self) {
        static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            turborepo_trace_core::debug::var_os("FLOW").is_none_or(|v| v != "0")
        });
        if !(self.sites.iter().any(|s| s.wants.ask().is_some()) || (self.env_facts && *ENABLED)) {
            return;
        }
        let wanted: Vec<(Span, crate::flow::Ask)> = self
            .sites
            .iter()
            .filter_map(|s| Some((s.expr, s.wants.ask()?)))
            .collect();
        static FLOW: turborepo_trace_core::timing::Span =
            turborepo_trace_core::timing::Span::new("trace: value flow (inside extract)");
        let t = FLOW.enter();
        let flow = if *ENABLED {
            crate::flow::evaluate(
                self.src,
                self.dialect,
                self.file_name,
                &wanted,
                self.env_facts,
            )
        } else {
            None
        };
        let vals = match flow {
            Some(f) => {
                self.ex.facts = f.env;
                f.sites
            }
            None => vec![None; wanted.len()],
        };
        drop(t);
        let sites = std::mem::take(&mut self.sites);
        let old_refs = std::mem::take(&mut self.ex.refs);
        let old_spans = if self.collect.enabled {
            std::mem::take(&mut self.collect.spans)
        } else {
            Vec::new()
        };
        debug_assert!(!self.collect.enabled || old_spans.len() == old_refs.len());
        let old = old_refs
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                let spans = old_spans.get(i).copied().unwrap_or(RefSpans {
                    statement: r.span,
                    specifier: r.span,
                });
                (r, spans)
            })
            .collect::<Vec<_>>();
        let mut old = old.into_iter().enumerate().peekable();
        let mut vals = vals.into_iter();
        for s in sites {
            let asked = s.wants != Wants::Nothing;
            let v = if asked { vals.next().flatten() } else { None };
            let upto = if v.is_some() {
                s.refs.start
            } else {
                s.refs.end
            };
            while let Some((i, (mut r, spans))) = old.next_if(|(i, _)| *i < upto) {
                if v.is_none() && asked && i >= s.refs.start {
                    unchecked(&mut r, s.site.arg_span, &s.detail);
                }
                self.push_ref(r, spans);
            }
            let Some(v) = v else { continue };
            while old.next_if(|(i, _)| *i < s.refs.end).is_some() {}
            let asked_load = s.wants == Wants::Load;
            let (uses, asked_from) = (v.uses, v.from);
            let (site, from) = (s.site, self.ex.refs.len());
            self.emit_outcome(
                s.site,
                Outcome {
                    val: v.val,
                    env: false,
                    complete: true,
                    guess: v.guess,
                    named: false,
                    flow: true,
                },
                &s.detail,
                s.aliased,
            );
            let mut shared = false;
            if asked_load {
                shared = self.ex.refs[from..].iter().any(|r| {
                    matches!(&r.uncertainty, Some(u) if u.kind == UncertaintyKind::ComputedSpecifier && u.origin != Origin::Call)
                });
                for r in &mut self.ex.refs[from..] {
                    if let Some(u) = &mut r.uncertainty
                        && matches!(u.origin, Origin::Param | Origin::Call | Origin::Imported)
                    {
                        u.origin = Origin::Unknown;
                    }
                }
            }
            for (origin, value) in uses {
                if asked_load && !evaluable(&value) {
                    continue;
                }
                let (origin, shared) = match origin {
                    Origin::Call if asked_load => (Origin::Unknown, shared),
                    o => (o, false),
                };
                let at = site.arg_span;
                self.ex.facts.push(turborepo_trace_core::env::EnvFact::Use {
                    span: [at.start, at.end],
                    line: 1 + memchr::memchr_iter(
                        b'\n',
                        &self.src[..(at.start as usize).min(self.src.len())],
                    )
                    .count() as u32,
                    kind: RefKind::ALL
                        .iter()
                        .position(|k| *k == site.kind)
                        .unwrap_or(0) as u8,
                    origin: Origin::ALL.iter().position(|o| *o == origin).unwrap_or(0) as u8,
                    value,
                    from: if asked_load {
                        asked_from.clone()
                    } else {
                        turborepo_trace_core::env::EnvFrom::File
                    },
                    shared,
                });
            }
            let param = self.ex.refs[from..]
                .iter()
                .any(|r| matches!(&r.uncertainty, Some(u) if matches!(u.origin, Origin::Param | Origin::Call | Origin::Imported)));
            self.ex.flow_sites.push(crate::flow::facts::SiteIn {
                kind: site.kind,
                rule: site.rule,
                expr: s.expr,
                open_end: s.wants == Wants::ValueFrom,
                load: s.wants == Wants::Load,
                arg_span: site.arg_span,
                span: site.span,
                param,
            });
        }
        for (_, (r, spans)) in old {
            self.push_ref(r, spans);
        }
    }

    fn emit_outcome(&mut self, site: Site, out: Outcome, detail: &str, aliased: Option<String>) {
        let generated = matches!(
            site.kind,
            RefKind::Require | RefKind::DynamicImport | RefKind::Worker | RefKind::ChildProcess
        ) && evaluator::in_tmp(&out.val);
        let kind = site.kind;
        let open_kind = if site.requires
            && out.flow
            && aliased.is_none()
            && !generated
            && evaluator::ends_with_json(&out.val)
        {
            RefKind::FsRead
        } else {
            kind
        };
        let mut lowered = evaluator::lower(out.val, site.rule);
        if generated {
            lowered.origins.push((
                Origin::Data,
                "a module generated in the temporary directory".to_owned(),
            ));
        }
        let mut flags = site.flags | self.base_flags();
        if lowered.count > 1 && !lowered.leaves.is_empty() {
            flags |= RefFlags::CONDITIONAL;
        }
        let mut groups: Vec<(Base, Vec<Value>, bool)> = Vec::new();
        for leaf in lowered.leaves {
            let spec = if out.flow {
                strip_marks(leaf.spec)
            } else {
                leaf.spec
            };
            match groups.iter_mut().find(|g| g.0 == leaf.base) {
                Some(g) => {
                    g.1.push(spec);
                    g.2 |= leaf.cwd;
                }
                None => groups.push((leaf.base, vec![spec], leaf.cwd)),
            }
        }
        let uncertain = |kind, d: &str, o: Origin| {
            Some(Uncertainty::new(kind, site.arg_span, d).with_origin(o))
        };
        let open = |o: &(Origin, String)| -> Option<Uncertainty> {
            if let Some(a) = &aliased {
                return uncertain(UncertaintyKind::AliasedLoader, a, o.0);
            }
            let d = if o.1.is_empty() {
                Cow::Borrowed(detail)
            } else {
                Cow::Owned(format!("{detail}; {}", o.1))
            };
            if o.0 == Origin::Env || (out.env && !out.flow) {
                return uncertain(UncertaintyKind::EnvDependent, &d, Origin::Env);
            }
            uncertain(UncertaintyKind::ComputedSpecifier, &d, o.0)
        };
        let before = self.ex.refs.len();
        let mut collapsed = false;
        for (base, specs, cwd) in groups {
            let spec = merge_specs(specs);
            if matches!(&spec, Specifier::Unknown)
                || matches!(&spec, Specifier::Pattern(p) if matches!(p.first(), Some(turborepo_trace_core::Part::Wild { .. })))
            {
                collapsed = true;
                continue;
            }
            let u = if let Some(a) = &aliased {
                uncertain(UncertaintyKind::AliasedLoader, a, Origin::Unknown)
            } else if out.env && !out.flow {
                uncertain(UncertaintyKind::EnvDependent, detail, Origin::Env)
            } else {
                let mut reasons: Vec<String> = Vec::new();
                spec_reasons(&spec, &mut reasons);
                if let Some(g) = &out.guess {
                    reasons.push(g.to_string());
                }
                if cwd {
                    match &out.guess {
                        Some(g) => uncertain(
                            UncertaintyKind::CwdDependent,
                            &format!("{detail}; {g}"),
                            Origin::Cwd,
                        ),
                        None => uncertain(UncertaintyKind::CwdDependent, detail, Origin::Cwd),
                    }
                } else if !reasons.is_empty() {
                    uncertain(
                        UncertaintyKind::PartialSpecifier,
                        &bounded_reason_list(&reasons),
                        Origin::Unknown,
                    )
                } else {
                    None
                }
            };
            let mut r = RawRef::new(site.kind, spec, site.span)
                .with_base(base)
                .with_flags(flags);
            r.uncertainty = u;
            self.push_ref(
                r,
                RefSpans {
                    statement: site.statement_span,
                    specifier: site.specifier_span,
                },
            );
        }
        let mut origins: Vec<(Origin, String)> = Vec::new();
        for o in lowered.origins {
            if !origins.iter().any(|x| x.0 == o.0) {
                origins.push(o);
            }
        }
        if collapsed && !origins.iter().any(|x| x.0 == Origin::Unknown) {
            origins.push((Origin::Unknown, String::new()));
        }
        for o in &origins {
            let mut r = RawRef::new(open_kind, Specifier::Unknown, site.span).with_flags(flags);
            r.uncertainty = open(o);
            self.push_ref(
                r,
                RefSpans {
                    statement: site.statement_span,
                    specifier: site.specifier_span,
                },
            );
        }
        if self.ex.refs.len() == before && !out.flow {
            let mut r = RawRef::new(open_kind, Specifier::Unknown, site.span).with_flags(flags);
            r.uncertainty = open(&(Origin::Unknown, String::new()));
            self.push_ref(
                r,
                RefSpans {
                    statement: site.statement_span,
                    specifier: site.specifier_span,
                },
            );
        }
    }

    fn spend_decl_lookahead(&mut self, n: usize, at: &Token) -> bool {
        let Some(left) = self.decl_budget else {
            return false;
        };
        let Some(rest) = left.checked_sub(n) else {
            self.decl_budget = None;
            self.ex.diagnostics.push(Uncertainty::new(
                UncertaintyKind::ParseIncomplete,
                at.span(),
                "declaration lookahead budget exhausted; later declarations are not tracked"
                    .to_owned(),
            ));
            return false;
        };
        self.decl_budget = Some(rest);
        true
    }

    fn on_decl(&mut self, decl: Token) {
        const MAX_PROPS: usize = 64;
        let mut i = 0;
        let mut charged = 0;
        loop {
            if !self.spend_decl_lookahead(i - charged + 1, &decl) {
                return;
            }
            charged = i;
            let mut names: Vec<(Token, Option<Token>)> = Vec::new();
            let pat = self.ts.peek(i);
            let destructured = match pat.kind {
                TokKind::Ident => {
                    i += 1;
                    false
                }
                TokKind::LBrace => {
                    i += 1;
                    loop {
                        let e = self.ts.peek(i);
                        match e.kind {
                            TokKind::RBrace => {
                                i += 1;
                                break;
                            }
                            TokKind::Comma => i += 1,
                            TokKind::Ident | TokKind::Str if names.len() < MAX_PROPS => {
                                if self.ts.peek(i + 1).kind == TokKind::Colon {
                                    let local = self.ts.peek(i + 2);
                                    if local.kind != TokKind::Ident {
                                        return;
                                    }
                                    names.push((local, Some(e)));
                                    i += 3;
                                } else if e.kind == TokKind::Ident {
                                    names.push((e, None));
                                    i += 1;
                                } else {
                                    return;
                                }
                            }
                            _ => return,
                        }
                    }
                    true
                }
                _ => return,
            };
            if self.dialect.ts && self.ts.peek(i).kind == TokKind::Colon {
                let mut j = i + 1;
                loop {
                    let k = self.ts.peek(j);
                    if k.kind == TokKind::Assign && k.depth == decl.depth {
                        break;
                    }
                    if j - i > 64
                        || k.kind == TokKind::Eof
                        || (k.depth == decl.depth
                            && matches!(k.kind, TokKind::Semi | TokKind::Comma))
                    {
                        return;
                    }
                    j += 1;
                }
                i = j;
            }
            if self.ts.peek(i).kind != TokKind::Assign {
                return;
            }
            i += 1;
            let init = i;
            if self.ts.peek(i).kw == Kw::Await {
                i += 1;
            }
            let callee = self.ts.peek(i);
            let source = match callee.kw {
                Kw::Require => Some(BindingSource::Require),
                Kw::Import => Some(BindingSource::DynamicImport),
                _ => None,
            };
            let lit = self.ts.peek(i + 2);
            let Some(source) = source.filter(|_| {
                self.ts.peek(i + 1).kind == TokKind::LParen
                    && self.is_literal(&lit)
                    && self.ts.peek(i + 3).kind == TokKind::RParen
            }) else {
                if !destructured
                    && let Some(end) = self.const_init(pat, init, decl.kw != Kw::Const)
                    && self.ts.peek(end).kind == TokKind::Comma
                {
                    i = end + 1;
                    continue;
                }
                return;
            };
            let Some(module) = self.literal_str(&lit) else {
                return;
            };
            let mut j = i + 4;
            let mut member = None;
            if self.ts.peek(j).kind == TokKind::Dot && self.ts.peek(j + 1).kind == TokKind::Ident {
                let m = self.ts.peek(j + 1);
                member = self.ident_str(&m);
                j += 2;
            }
            if matches!(
                self.ts.peek(j).kind,
                TokKind::Dot
                    | TokKind::OptChain
                    | TokKind::LParen
                    | TokKind::LBracket
                    | TokKind::Template
                    | TokKind::TemplateHead
            ) {
                if !destructured
                    && let Some(end) = self.const_init(pat, init, decl.kw != Kw::Const)
                    && self.ts.peek(end).kind == TokKind::Comma
                {
                    i = end + 1;
                    continue;
                }
                return;
            }
            i = j;
            if destructured {
                if member.is_some() {
                    return;
                }
                for (local, key) in names {
                    let key = key.unwrap_or(local);
                    let imported = if key.kind == TokKind::Str {
                        self.literal_str(&key).map(Imported::Named)
                    } else {
                        self.ident_str(&key)
                            .map(|s| Imported::Named(Cow::Borrowed(s)))
                    };
                    if let Some(imported) = imported {
                        self.bind(&local, imported, &module, source, false);
                    }
                }
            } else {
                let imported =
                    member.map_or(Imported::Namespace, |m| Imported::Named(Cow::Borrowed(m)));
                self.bind(&pat, imported, &module, source, false);
            }
            if self.ts.peek(i).kind != TokKind::Comma {
                return;
            }
            i += 1;
        }
    }

    fn const_init(&mut self, name_tok: Token, start: usize, mutable: bool) -> Option<usize> {
        let first = self.ts.peek(start);
        let plausible = match first.kind {
            TokKind::Str
            | TokKind::Template
            | TokKind::TemplateHead
            | TokKind::LParen
            | TokKind::LBracket => true,
            TokKind::Ident => {
                !matches!(first.kw, Kw::Function | Kw::Class)
                    && self.ts.peek(start + 1).kind != TokKind::Arrow
            }
            _ => false,
        };
        if !plausible {
            return None;
        }
        let d = name_tok.depth;
        let mut i = start;
        let mut prev = TokKind::Assign;
        loop {
            if i - start > args::MAX_ARG_TOKENS {
                return None;
            }
            let k = self.ts.peek(i);
            if k.kind == TokKind::Eof
                || k.depth < d
                || (k.depth == d && matches!(k.kind, TokKind::Semi | TokKind::Comma))
            {
                break;
            }
            if i > start
                && k.depth == d
                && k.flags & NEWLINE_BEFORE != 0
                && k.kind == TokKind::Ident
                && matches!(
                    prev,
                    TokKind::Ident
                        | TokKind::Str
                        | TokKind::Template
                        | TokKind::TemplateTail
                        | TokKind::Number
                        | TokKind::RParen
                        | TokKind::RBracket
                        | TokKind::RBrace
                )
            {
                break;
            }
            prev = k.kind;
            i += 1;
        }
        let name = self.ident_str(&name_tok)?;
        let out = self.eval(self.ts.window(start, i));
        if out.complete && out.val.is_useful() {
            let map = if mutable {
                &mut self.vars
            } else {
                &mut self.consts
            };
            if map.len() < MAX_CONSTS {
                map.entry(name).or_insert((out.val, out.env));
            }
        }
        Some(i)
    }

    fn on_new(&mut self, t: Token) {
        let n0 = self.ts.peek(0);
        if n0.kind != TokKind::Ident {
            return;
        }
        let Some(root) = self.ident_str(&n0) else {
            return;
        };
        let (chain, lp) = self.member_chain(1);
        if self.ts.peek(lp).kind != TokKind::LParen {
            return;
        }
        if let Some(b) = self.apis.iter().rev().find(|b| b.local == root) {
            let path = b.export_path(&chain);
            let module = b.module.clone();
            if module == "url" && path == "URL" {
                self.url_asset(t, lp);
            } else if module == "vm" && api::vm_evaluates(&path, CallStyle::New) {
                self.eval_like(t, lp, &format!("new vm.{path}"), "");
            } else if let Some(e) = api::lookup(Some(module.as_ref()), &path, CallStyle::New) {
                self.api_call(t, e, lp);
            }
            return;
        }
        if !chain.is_empty() {
            return;
        }
        match root {
            "URL" => self.url_asset(t, lp),
            "Function" => self.eval_like(t, lp, "new Function", ""),
            _ => {
                if let Some(e) = api::lookup(None, root, CallStyle::New) {
                    self.api_call(t, e, lp);
                }
            }
        }
    }

    fn api_call(&mut self, t: Token, e: &'static ApiEntry, lp: usize) {
        let cap = self.capture_arg(lp, e.arg as usize);
        if cap.end == cap.first {
            return;
        }
        if e.kind == RefKind::Worker && self.worker_evals(lp) {
            self.eval_like(t, lp, "new Worker", ", {eval: true}");
            return;
        }
        let mut flags = e.flags;
        if t.in_try() {
            flags |= RefFlags::OPTIONAL;
        }
        if api::is_stat(e)
            && let Some(close) = cap.close
        {
            let end = self.ts.peek(close).end as usize;
            let src = self.src;
            let uses = self.stat_uses.get_or_insert_with(|| statuse::Uses::of(src));
            if uses.kind_only(t.start as usize, end) {
                flags |= RefFlags::NAMES;
            }
        }
        let last = self.ts.peek(cap.last);
        let span = Span::new(t.start, last.end.max(t.end));
        self.emit_arg(e.kind, e.base, &cap, span, span, flags, None, false);
        self.url_suppress_until = self.url_suppress_until.max(span.end);
        self.consume(lp);
    }

    fn url_asset(&mut self, t: Token, lp: usize) {
        if t.start < self.url_suppress_until {
            return;
        }
        let c0 = self.capture_arg(lp, 0);
        let c1 = self.capture_arg(lp, 1);
        if c0.end == c0.first || c1.end == c1.first || c0.truncated || c1.truncated {
            return;
        }
        let sc = self.scope();
        let base =
            evaluator::evaluate_with(&sc, Some(&self.vars), self.ts.window(c1.first, c1.end));
        if !matches!(base.val, JsVal::FileUrl | JsVal::Url(..)) {
            return;
        }
        let input =
            evaluator::evaluate_with(&sc, Some(&self.vars), self.ts.window(c0.first, c0.end));
        let (arg_span, detail) =
            args::arg_detail(self.src, self.ts.window(c0.first, c0.end), false);
        let known_input = matches!(input.val, JsVal::Str(Value::Str(_)));
        let env = input.env;
        let named = input.named || base.named;
        let val = match evaluator::new_url(vec![input.val, base.val], &sc) {
            Some(v) => v,
            None if known_input => return,
            None => JsVal::Unknown(detail.clone().into()),
        };
        let last = self.ts.peek(c1.close.unwrap_or(c1.last));
        let span = Span::new(t.start, last.end.max(t.end));
        let mut flags = RefFlags::LOCATED;
        if t.in_try() {
            flags |= RefFlags::OPTIONAL;
        }
        let site = Site {
            kind: RefKind::FsRead,
            rule: BaseRule::Path,
            span,
            statement_span: span,
            arg_span,
            specifier_span: arg_span,
            flags,
            requires: false,
        };
        let out = Outcome {
            val,
            env,
            complete: true,
            guess: input.guess,
            named,
            flow: false,
        };
        let wants = if c1.close.is_some() && flow_candidate(&out) {
            Wants::Value
        } else {
            Wants::Nothing
        };
        let start = self.ex.refs.len();
        self.emit_outcome(site, out, &detail, None);
        self.note_site(start, site, span, wants, detail, None);
        self.consume(lp);
    }

    fn module_register(&mut self, t: Token, lp: usize) {
        let c0 = self.capture_arg(lp, 0);
        if c0.end == c0.first || c0.truncated {
            return;
        }
        let c1 = self.capture_arg(lp, 1);
        let mut cwd = false;
        let mut unknown_parent = None;
        if c1.end > c1.first && !c1.truncated {
            let mut toks = self.ts.window(c1.first, c1.end);
            if toks[0].kind == TokKind::LBrace {
                let d = toks[0].depth + 1;
                let key = toks
                    .iter()
                    .position(|k| k.depth == d && k.text(self.src) == b"parentURL");
                toks = match key {
                    Some(i) if toks.get(i + 1).map(|k| k.kind) == Some(TokKind::Colon) => {
                        let rest = &toks[i + 2..];
                        let end = rest
                            .iter()
                            .position(|k| k.depth < d || (k.depth == d && k.kind == TokKind::Comma))
                            .unwrap_or(rest.len());
                        &rest[..end]
                    }
                    _ => &[],
                };
            }
            if !toks.is_empty() {
                match self.eval(toks).val {
                    JsVal::FileUrl | JsVal::Url(evaluator::Anchor::FileDir, _) => {}
                    JsVal::Url(evaluator::Anchor::Cwd, _) => cwd = true,
                    _ => unknown_parent = Some(evaluator::reason_text(self.src, toks)),
                }
            }
        }
        let last = self.ts.peek(c0.close.unwrap_or(c0.last));
        let span = Span::new(t.start, last.end.max(t.end));
        let statement_span = self.call_statement_span(t, lp, &c0);
        let before = self.ex.refs.len();
        let noted = self.sites.len();
        self.emit_arg(
            RefKind::Import,
            BaseRule::Module,
            &c0,
            span,
            statement_span,
            RefFlags::empty(),
            None,
            false,
        );
        self.sites.truncate(noted);
        for r in &mut self.ex.refs[before..] {
            if cwd {
                r.base = Base::Cwd;
                if r.uncertainty.is_none() {
                    r.uncertainty = Some(Uncertainty::new(
                        UncertaintyKind::CwdDependent,
                        r.span,
                        "module.register parentURL is the working directory",
                    ));
                }
            } else if let Some(p) = &unknown_parent
                && r.uncertainty.is_none()
            {
                r.uncertainty = Some(Uncertainty::new(
                    UncertaintyKind::PartialSpecifier,
                    r.span,
                    format!("module.register parentURL `{p}` not known; resolved from the file"),
                ));
            }
        }
        self.consume(lp);
    }

    fn on_eval(&mut self, t: Token) {
        if t.prev_kw == Kw::Function
            || self.prev_byte(t.start) == Some(b'.')
            || self.ts.peek(0).kind != TokKind::LParen
        {
            return;
        }
        self.eval_like(t, 0, "eval", "");
    }

    fn eval_like(&mut self, t: Token, lp: usize, what: &str, rest: &str) {
        let cap = self.capture_arg(lp, 0);
        let last = self.ts.peek(cap.last);
        let span = Span::new(t.start, last.end.max(t.end));
        let (_, detail) =
            args::arg_detail(self.src, self.ts.window(cap.first, cap.end), cap.truncated);
        self.ex.diagnostics.push(Uncertainty::new(
            UncertaintyKind::EvalLike,
            span,
            format!("{what}({detail}{rest})"),
        ));
        self.consume(lp);
    }

    fn worker_evals(&mut self, lp: usize) -> bool {
        let cap = self.capture_arg(lp, 1);
        if cap.truncated || cap.end == cap.first {
            return false;
        }
        let src = self.src;
        let toks = self.ts.window(cap.first, cap.end);
        if toks[0].kind != TokKind::LBrace {
            return false;
        }
        let d = toks[0].depth + 1;
        let mut on = false;
        let mut i = 1;
        while i < toks.len() {
            let key = toks[i];
            let named = match key.kind {
                TokKind::Ident => key.text(src) == b"eval",
                TokKind::Str => matches!(key.text(src), b"'eval'" | b"\"eval\""),
                TokKind::Ellipsis | TokKind::LBracket => {
                    on = false;
                    false
                }
                _ => false,
            };
            let end = toks[i..]
                .iter()
                .position(|k| k.depth < d || (k.depth == d && k.kind == TokKind::Comma))
                .map_or(toks.len(), |n| i + n);
            if named {
                on = matches!(&toks[i + 1..end], [c, v]
                    if c.kind == TokKind::Colon && v.text(src) == b"true");
            }
            i = end + 1;
        }
        on
    }

    fn on_dyn(&mut self, t: Token) {
        let raw = self.text(&t);
        let mut buf = [0u8; 64];
        let decoded;
        let name = if raw.contains(&b'\\') {
            let Some(n) = crate::lexer::write_decoded_ident(raw, &mut buf)
                .ok()
                .flatten()
            else {
                return;
            };
            decoded = std::str::from_utf8(&buf[..n]).ok();
            let Some(decoded) = decoded else {
                return;
            };
            decoded
        } else {
            let Some(name) = std::str::from_utf8(raw).ok() else {
                return;
            };
            name
        };
        if self.prev_byte(t.start) == Some(b'.') {
            return;
        }
        if let Some(l) = self.loaders.iter().rev().find(|l| l.local == name) {
            let aliased = l
                .aliased
                .then(|| format!("`{name}` is an alias of `require`"));
            let elsewhere = l.elsewhere;
            let n = self.ts.peek(0);
            if n.kind == TokKind::LParen {
                if elsewhere {
                    self.load_site(t, 0, RefKind::Require, RefFlags::empty(), true);
                } else {
                    self.call(t, RefKind::Require, 0, RefFlags::empty(), aliased);
                }
            } else if n.kind == TokKind::Dot && self.ts.peek(2).kind == TokKind::LParen && {
                let p = self.ts.peek(1);
                self.text(&p) == b"resolve"
            } {
                self.resolve_call(t, 2, elsewhere, aliased);
            }
            return;
        }
        let Some(b) = self.apis.iter().rev().find(|b| b.local == name) else {
            return;
        };
        let (local, module, member) = (b.local, b.module.clone(), b.member.clone());
        let (chain, lp) = self.member_chain(0);
        if self.ts.peek(lp).kind != TokKind::LParen {
            return;
        }
        let b = ApiBinding {
            local,
            module,
            member,
            depth: 0,
        };
        let path = b.export_path(&chain);
        if b.module == "module" && path == "createRequire" {
            self.on_create_require(t, lp);
        } else if b.module == "vm" && api::vm_evaluates(&path, CallStyle::Call) {
            self.eval_like(t, lp, &format!("vm.{path}"), "");
        } else if b.module == "module" && path == "register" {
            self.module_register(t, lp);
        } else if let Some(e) = api::lookup(Some(b.module.as_ref()), &path, CallStyle::Call) {
            self.api_call(t, e, lp);
        }
    }

    fn on_type(&mut self, t: Token) {
        if self.ts.peek(0).kind != TokKind::Ident {
            return;
        }
        let mut i = 1;
        if self.ts.peek(1).kind == TokKind::Lt {
            let mut nest = 0usize;
            loop {
                if i > 256 {
                    return;
                }
                match self.ts.peek(i).kind {
                    TokKind::Lt => nest += 1,
                    TokKind::Gt => {
                        nest = nest.saturating_sub(1);
                        if nest == 0 {
                            i += 1;
                            break;
                        }
                    }
                    TokKind::Eof | TokKind::Semi => return,
                    _ => {}
                }
                i += 1;
            }
        }
        if self.ts.peek(i).kind != TokKind::Assign {
            return;
        }
        i += 1;
        let d = t.depth;
        let mut prev = TokKind::Assign;
        let end = loop {
            let k = self.ts.peek(i);
            if i > MAX_REGION_TOKENS {
                break k.start;
            }
            if k.kind == TokKind::Eof || k.depth < d || (k.depth == d && k.kind == TokKind::Semi) {
                break k.start;
            }
            if k.depth == d
                && k.flags & NEWLINE_BEFORE != 0
                && k.kind == TokKind::Ident
                && matches!(
                    prev,
                    TokKind::Ident
                        | TokKind::RParen
                        | TokKind::RBracket
                        | TokKind::RBrace
                        | TokKind::Gt
                        | TokKind::Str
                        | TokKind::Template
                        | TokKind::TemplateTail
                        | TokKind::Number
                )
            {
                break k.start;
            }
            prev = k.kind;
            i += 1;
        };
        self.type_region_end = self.type_region_end.max(end);
    }

    fn on_triple_slash(&mut self, t: Token) {
        let text = self.text(&t);
        let base = t.start as usize;
        let Some(rest) = text.strip_prefix(b"///") else {
            return;
        };
        let mut i = 3 + rest.iter().take_while(|c| c.is_ascii_whitespace()).count();
        let Some(tail) = text.get(i..) else { return };
        if !tail.starts_with(b"<reference") {
            return;
        }
        i += b"<reference".len();
        loop {
            while text.get(i).is_some_and(|c| c.is_ascii_whitespace()) {
                i += 1;
            }
            let name_start = i;
            while text
                .get(i)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_')
            {
                i += 1;
            }
            if i == name_start {
                return;
            }
            let name = &text[name_start..i];
            while text.get(i).is_some_and(|c| c.is_ascii_whitespace()) {
                i += 1;
            }
            if text.get(i) != Some(&b'=') {
                return;
            }
            i += 1;
            while text.get(i).is_some_and(|c| c.is_ascii_whitespace()) {
                i += 1;
            }
            let Some(&q @ (b'"' | b'\'')) = text.get(i) else {
                return;
            };
            let v_start = i + 1;
            let Some(len) = memchr::memchr(q, &text[v_start..]) else {
                return;
            };
            i = v_start + len + 1;
            let value = &text[v_start..v_start + len];
            let is_path = name == b"path";
            if !is_path && name != b"types" {
                continue;
            }
            let Ok(v) = std::str::from_utf8(value) else {
                return;
            };
            if v.is_empty() {
                return;
            }
            let spec: Cow<'s, str> = if is_path
                && !(v.starts_with("./") || v.starts_with("../") || v.starts_with('/'))
            {
                Cow::Owned(format!("./{v}"))
            } else {
                Cow::Borrowed(v)
            };
            let span = Span::from_usize(base + v_start - 1, base + i);
            self.push_ref(
                RawRef::new(RefKind::Import, Specifier::Literal(spec), span)
                    .with_flags(RefFlags::TYPE_ONLY),
                RefSpans {
                    statement: t.span(),
                    specifier: span,
                },
            );
            return;
        }
    }
}

#[derive(Copy, Clone)]
struct Site {
    kind: RefKind,
    rule: BaseRule,
    span: Span,
    statement_span: Span,
    arg_span: Span,
    specifier_span: Span,
    flags: RefFlags,
    requires: bool,
}

struct FlowSite {
    refs: std::ops::Range<usize>,
    site: Site,
    expr: Span,
    wants: Wants,
    detail: String,
    aliased: Option<String>,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Wants {
    Nothing,
    Value,
    ValueFrom,
    Load,
}

impl Wants {
    fn ask(self) -> Option<crate::flow::Ask> {
        match self {
            Wants::Nothing => None,
            Wants::Value => Some(crate::flow::Ask::Value),
            Wants::ValueFrom => Some(crate::flow::Ask::ValueFrom),
            Wants::Load => Some(crate::flow::Ask::Load),
        }
    }
}

const MAX_FLOW_SITES: usize = 4096;
const MAX_SITE_ALTERNATIVES: usize = 64;

fn evaluable(value: &turborepo_trace_core::env::EnvValue) -> bool {
    value
        .alts
        .iter()
        .any(|a| matches!(a, turborepo_trace_core::env::EnvAlt::Term(_)))
}

fn unchecked(r: &mut RawRef<'_>, at: Span, detail: &str) {
    let open = r
        .uncertainty
        .as_ref()
        .is_some_and(|u| u.kind != UncertaintyKind::PartialSpecifier);
    if open {
        return;
    }
    let why = match &r.uncertainty {
        Some(u) if !u.detail.is_empty() => {
            format!("{} (not checked by the value-flow engine)", u.detail)
        }
        _ => format!("{detail} (not checked by the value-flow engine)"),
    };
    r.uncertainty = Some(Uncertainty::new(
        UncertaintyKind::ComputedSpecifier,
        at,
        why,
    ));
}

fn flow_candidate(out: &Outcome) -> bool {
    fn value_known(v: &Value) -> bool {
        match v {
            Value::Str(_) => true,
            Value::Alternatives(a) => a.iter().all(value_known),
            _ => false,
        }
    }
    fn known(v: &JsVal) -> bool {
        match v {
            JsVal::Str(x) | JsVal::Path(_, x) | JsVal::Url(_, x) | JsVal::Resolved(_, x) => {
                value_known(x)
            }
            JsVal::Alts(vs) => vs.iter().all(known),
            _ => false,
        }
    }
    out.named || out.env || out.guess.is_some() || !out.complete || !known(&out.val)
}

fn merge_specs(specs: Vec<Value>) -> Specifier<'static> {
    let mut flat: Vec<Value> = Vec::new();
    for v in specs {
        match v {
            Value::Alternatives(a) => {
                for x in a {
                    if !flat.contains(&x) {
                        flat.push(x);
                    }
                }
            }
            v => {
                if !flat.contains(&v) {
                    flat.push(v);
                }
            }
        }
    }
    if flat.len() <= turborepo_trace_core::eval::MAX_ALTERNATIVES
        || flat.len() > MAX_SITE_ALTERNATIVES
    {
        return Value::alternatives(flat).to_specifier();
    }
    Specifier::Alternatives(flat.iter().map(Value::to_specifier).collect())
}

fn bounded_reason_list(reasons: &[String]) -> String {
    const LIMIT: usize = 512;
    let mut out = String::new();
    let mut bytes = 0usize;
    for (i, r) in reasons.iter().enumerate() {
        let add = r.len().saturating_add(if i == 0 { 0 } else { 2 });
        if bytes.saturating_add(add) > LIMIT {
            if !out.is_empty() {
                out.push_str(", ");
            }
            out.push_str("...");
            break;
        }
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(r);
        bytes += add;
    }
    out
}

fn spec_reasons(spec: &Specifier<'_>, out: &mut Vec<String>) {
    const LIMIT: usize = 4_096;
    fn rec(spec: &Specifier<'_>, out: &mut Vec<String>, bytes: &mut usize) {
        if *bytes > LIMIT {
            return;
        }
        match spec {
            Specifier::Pattern(parts) => {
                for p in parts {
                    if let turborepo_trace_core::Part::Wild { reason } = p {
                        *bytes = bytes.saturating_add(reason.len());
                        if *bytes > LIMIT {
                            return;
                        }
                        out.push(reason.to_string());
                    }
                }
            }
            Specifier::Alternatives(alts) => {
                for a in alts {
                    *bytes = bytes.saturating_add(1);
                    rec(a, out, bytes);
                }
            }
            Specifier::Literal(_) | Specifier::Unknown => {}
        }
    }
    let mut bytes = 0;
    rec(spec, out, &mut bytes);
}

fn strip_marks(v: Value) -> Value {
    use turborepo_trace_core::eval::PatPart;
    match v {
        Value::Str(_) => v,
        Value::Unknown { reason } => Value::unknown(origin::strip(&reason)),
        Value::Pattern(parts) => Value::Pattern(
            parts
                .into_iter()
                .map(|p| match p {
                    PatPart::Wild { reason } => PatPart::Wild {
                        reason: origin::strip(&reason).into(),
                    },
                    lit => lit,
                })
                .collect(),
        ),
        Value::Alternatives(a) => Value::Alternatives(a.into_iter().map(strip_marks).collect()),
    }
}

enum Target<'s> {
    Name(&'s str),
    Destructure(Vec<(&'s str, &'s str)>),
}

fn single_literal(toks: &[Token]) -> Option<Token> {
    let mut inner = toks;
    while inner.len() >= 3
        && inner[0].kind == TokKind::LParen
        && inner[inner.len() - 1].kind == TokKind::RParen
        && inner[inner.len() - 1].depth == inner[0].depth
        && inner[1..inner.len() - 1]
            .iter()
            .all(|t| t.depth > inner[0].depth)
    {
        inner = &inner[1..inner.len() - 1];
    }
    match inner {
        [t] if matches!(t.kind, TokKind::Str | TokKind::Template) => Some(*t),
        _ => None,
    }
}

fn skip_ws_back(src: &[u8], mut i: usize) -> usize {
    while i > 0 && src[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    i
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn ident_before(src: &[u8], end: usize) -> &[u8] {
    let e = skip_ws_back(src, end);
    let mut s = e;
    while s > 0 && is_ident_byte(src[s - 1]) {
        s -= 1;
    }
    &src[s..e]
}

fn destructure_back(src: &[u8], close: usize) -> Option<Vec<(&str, &str)>> {
    let lo = close.saturating_sub(1024);
    let mut open = None;
    for j in (lo..close).rev() {
        match src[j] {
            b'{' => {
                open = Some(j);
                break;
            }
            b'}' | b'\'' | b'"' | b'`' | b'/' | b'(' | b')' | b'[' | b']' => return None,
            _ => {}
        }
    }
    let inner = std::str::from_utf8(&src[open? + 1..close]).ok()?;
    let mut out = Vec::new();
    for entry in inner.split(',') {
        let entry = entry.split('=').next().unwrap_or("").trim();
        if entry.is_empty() || entry.starts_with("...") {
            continue;
        }
        let (key, local) = match entry.split_once(':') {
            Some((k, l)) => (k.trim(), l.trim()),
            None => (entry, entry),
        };
        let ok = |s: &str| {
            !s.is_empty() && s.bytes().all(is_ident_byte) && !s.as_bytes()[0].is_ascii_digit()
        };
        if !ok(key) || !ok(local) {
            return None;
        }
        out.push((key, local));
    }
    Some(out)
}

/// The reason of the unknown parts of an `import.meta.glob` pattern. A pattern
/// with it matches files of any kind: the resolver keeps what an asset glob
/// would leave out (`README.md`, C sources, declaration files).
pub const GLOB_IMPORT: &str = "import.meta.glob";

enum GlobBase {
    Importer,
    Dir(String),
    Open,
}

fn join_relative(dir: &str, pattern: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in dir.split('/').chain(pattern.split('/')) {
        match seg {
            "" | "." => {}
            ".." if out.last().is_some_and(|l| *l != "..") => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let joined = out.join("/");
    let slash = if pattern.ends_with('/') { "/" } else { "" };
    if joined.starts_with("..") {
        format!("{joined}{slash}")
    } else {
        format!("./{joined}{slash}")
    }
}
