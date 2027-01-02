//! Generic extraction and attribution for manifest-relative includes inside
//! exported Rust `macro_rules!` definitions.
//!
//! When a library crate exports a macro containing
//! `include!(concat!(env!("CARGO_MANIFEST_DIR"), "/..."))`, Cargo evaluates
//! `CARGO_MANIFEST_DIR` in the **invoking** package at expansion time, not in
//! the defining crate. This module records per-file macro facts during
//! extraction and resolves them conservatively across a traced workspace:
//!
//! - Proven invocations attribute `<invoking_pkg>/<rel_path>` (plus any
//!   transitively included files for `include!`) to the invoking file or crate.
//! - Unknown callers, nested expansions, custom paths, or stale evidence keep
//!   every potentially affected consumer live.
//! - Independent witnesses on the defining file or consumers are untouched.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Component, Path},
};

use turborepo_trace_core::{
    Base, ExtractCx, Fact, PathInterner, RefKind, RefSink, Span, Specifier, TraceOptions,
};

use crate::{
    cfg::{self, CfgEnv, Tri},
    extract::CRATE_ROOT,
    lexer::{BRACKETS, Tok, TokKind},
};

/// Kind of compile-time include macro inside a `macro_rules!` definition.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IncludeKind {
    /// `include!(...)` — parses Rust source and may transitively `include!`.
    Include,
    /// `include_str!(...)` — embeds UTF-8 file bytes.
    IncludeStr,
    /// `include_bytes!(...)` — embeds raw file bytes.
    IncludeBytes,
}

impl IncludeKind {
    const fn code(self) -> &'static str {
        match self {
            Self::Include => "i",
            Self::IncludeStr => "s",
            Self::IncludeBytes => "b",
        }
    }

    fn from_code(s: &str) -> Option<Self> {
        match s {
            "i" => Some(Self::Include),
            "s" => Some(Self::IncludeStr),
            "b" => Some(Self::IncludeBytes),
            _ => None,
        }
    }
}

/// Why an include site inside a `macro_rules!` cannot be statically attributed.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum UnsupportedInclude {
    /// Path uses a metavariable, non-literal expression, `OUT_DIR`, or failed
    /// evaluation.
    CustomPath,
    /// Normalized path escapes the package root (`..`) or is absolute.
    OutsidePackage,
    /// Include appears inside a nested macro call or nested `macro_rules!`.
    NestedExpansion,
}

impl UnsupportedInclude {
    const fn code(self) -> &'static str {
        match self {
            Self::CustomPath => "c",
            Self::OutsidePackage => "o",
            Self::NestedExpansion => "n",
        }
    }

    fn from_code(s: &str) -> Option<Self> {
        match s {
            "c" => Some(Self::CustomPath),
            "o" => Some(Self::OutsidePackage),
            "n" => Some(Self::NestedExpansion),
            _ => None,
        }
    }
}

/// One compile-time include inside a `macro_rules!` body.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MacroInclude {
    /// A static, package-contained manifest-relative include.
    Supported {
        /// Which include macro was used.
        kind: IncludeKind,
        /// Normalized package-root-relative path (e.g.
        /// `"tests/test_config.trs"`).
        rel_path: String,
        /// Exact byte span emitted by the Rust extractor.
        span: Span,
    },
    /// An include that cannot be safely narrowed.
    Unsupported {
        /// Exact byte span emitted by the Rust extractor.
        span: Span,
        /// Why narrowing is refused.
        reason: UnsupportedInclude,
    },
}

impl MacroInclude {
    /// Exact byte span of the include call.
    pub fn span(&self) -> Span {
        match self {
            Self::Supported { span, .. } | Self::Unsupported { span, .. } => *span,
        }
    }
}

/// A Rust path naming a macro or module in an invocation or `use` item.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MacroPath {
    /// Whether the path begins with `::`.
    pub leading_colon: bool,
    /// Path segments (e.g. `["$crate", "macro_provider", "register"]`).
    pub segments: Vec<String>,
}

impl MacroPath {
    fn encode_inline(&self) -> String {
        let mut out = String::new();
        if self.leading_colon {
            out.push_str("::");
        }
        out.push_str(&self.segments.join("::"));
        out
    }

    fn decode_inline(s: &str) -> Option<Self> {
        let (leading_colon, rest) = match s.strip_prefix("::") {
            Some(r) => (true, r),
            None => (false, s),
        };
        if rest.is_empty() {
            return None;
        }
        let segments: Vec<String> = rest.split("::").map(str::to_owned).collect();
        if segments.iter().any(String::is_empty) {
            return None;
        }
        Some(Self {
            leading_colon,
            segments,
        })
    }
}

/// One `macro_rules!` definition extracted from a Rust file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroDef {
    /// Macro identifier.
    pub name: String,
    /// Whether `#[macro_export]` (or conditional `cfg_attr(..., macro_export)`)
    /// applies.
    pub exported: bool,
    /// Whether `#[macro_export(local_inner_macros)]` was specified.
    pub local_inner_macros: bool,
    /// Manifest-relative or unsupported include sites inside the macro body.
    pub includes: Vec<MacroInclude>,
    /// Non-builtin macro invocations appearing inside the macro body.
    pub body_calls: Vec<MacroPath>,
    /// Whether a nested `macro_rules!` definition appears inside the body.
    pub defines_nested_macro: bool,
}

/// One `use`, `pub use`, or `extern crate` item extracted from a Rust file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroImport {
    /// Target path of the import.
    pub path: MacroPath,
    /// Local bound name, or `None` for a glob import (`use foo::*;`).
    pub alias: Option<String>,
    /// True when unrestricted `pub` visibility exposes the binding downstream.
    pub is_pub: bool,
    /// Enclosing inline `mod` path (`[]` at file top level).
    pub in_mod: Vec<String>,
}

/// One macro invocation outside a `macro_rules!` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroCall {
    /// Invoked macro path.
    pub path: MacroPath,
    /// Byte span of the invocation.
    pub span: Span,
}

/// Per-file macro facts persisted with each extracted Rust file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MacroFact {
    /// Sentinel proving this Rust file was scanned by the macro extractor.
    Scanned,
    /// A `macro_rules!` definition.
    Def(MacroDef),
    /// A macro invocation outside `macro_rules!`.
    Call(MacroCall),
    /// A `use`, `pub use`, or `extern crate` binding.
    Import(MacroImport),
    /// `#[macro_use]` on an `extern crate` (or inner `#![macro_use]`), which
    /// can introduce unqualified macros from dependencies.
    MacroUseExtern {
        /// External crate name when attached to `extern crate <name>;`.
        crate_name: Option<String>,
    },
    /// A non-macro manifest-relative include in the file, retained so
    /// decoy-edge cutting never drops a legitimate direct read of the same
    /// file.
    DirectManifestInclude {
        /// Normalized package-root-relative path.
        rel_path: String,
        /// Byte span of the direct include.
        span: Span,
    },
}

fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\t' => out.push_str("%09"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            ',' => out.push_str("%2C"),
            '|' => out.push_str("%7C"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_field(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            let val = u8::from_str_radix(hex, 16).ok()?;
            out.push(val as char);
            i += 3;
        } else {
            let ch = s[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Some(out)
}

impl Fact for MacroFact {
    const TAG: &'static str = "rust-macro:";
    type Decoded<'a> = Self;

    fn encode(&self) -> String {
        match self {
            Self::Scanned => format!("{}v1", Self::TAG),
            Self::Def(d) => {
                let mut includes = Vec::with_capacity(d.includes.len());
                for inc in &d.includes {
                    match inc {
                        MacroInclude::Supported {
                            kind,
                            rel_path,
                            span,
                        } => includes.push(format!(
                            "S|{}|{}|{}|{}",
                            kind.code(),
                            span.start,
                            span.end,
                            escape_field(rel_path)
                        )),
                        MacroInclude::Unsupported { span, reason } => includes.push(format!(
                            "U|{}|{}|{}",
                            reason.code(),
                            span.start,
                            span.end
                        )),
                    }
                }
                let calls: Vec<String> = d
                    .body_calls
                    .iter()
                    .map(|p| escape_field(&p.encode_inline()))
                    .collect();
                format!(
                    "{}def\t{}\t{}\t{}\t{}\t{}\t{}",
                    Self::TAG,
                    escape_field(&d.name),
                    u8::from(d.exported),
                    u8::from(d.local_inner_macros),
                    u8::from(d.defines_nested_macro),
                    includes.join(","),
                    calls.join(","),
                )
            }
            Self::Call(c) => format!(
                "{}call\t{}\t{}\t{}",
                Self::TAG,
                escape_field(&c.path.encode_inline()),
                c.span.start,
                c.span.end
            ),
            Self::Import(imp) => format!(
                "{}imp\t{}\t{}\t{}\t{}",
                Self::TAG,
                u8::from(imp.is_pub),
                escape_field(&imp.path.encode_inline()),
                imp.alias.as_deref().map(escape_field).unwrap_or_default(),
                imp.in_mod.join("::"),
            ),
            Self::MacroUseExtern { crate_name } => format!(
                "{}mu\t{}",
                Self::TAG,
                crate_name.as_deref().map(escape_field).unwrap_or_default()
            ),
            Self::DirectManifestInclude { rel_path, span } => format!(
                "{}dir\t{}\t{}\t{}",
                Self::TAG,
                span.start,
                span.end,
                escape_field(rel_path)
            ),
        }
    }

    fn decode(text: &str) -> Option<Self> {
        let rest = text.strip_prefix(Self::TAG)?;
        if rest == "v1" {
            return Some(Self::Scanned);
        }
        let mut parts = rest.split('\t');
        match parts.next()? {
            "def" => {
                let name = unescape_field(parts.next()?)?;
                let exported = parts.next()? == "1";
                let local_inner_macros = parts.next()? == "1";
                let defines_nested_macro = parts.next()? == "1";
                let inc_str = parts.next()?;
                let calls_str = parts.next()?;
                let mut includes = Vec::new();
                if !inc_str.is_empty() {
                    for item in inc_str.split(',') {
                        let mut f = item.split('|');
                        match f.next()? {
                            "S" => {
                                let kind = IncludeKind::from_code(f.next()?)?;
                                let start: u32 = f.next()?.parse().ok()?;
                                let end: u32 = f.next()?.parse().ok()?;
                                let rel_path = unescape_field(f.next()?)?;
                                includes.push(MacroInclude::Supported {
                                    kind,
                                    rel_path,
                                    span: Span::new(start, end),
                                });
                            }
                            "U" => {
                                let reason = UnsupportedInclude::from_code(f.next()?)?;
                                let start: u32 = f.next()?.parse().ok()?;
                                let end: u32 = f.next()?.parse().ok()?;
                                includes.push(MacroInclude::Unsupported {
                                    span: Span::new(start, end),
                                    reason,
                                });
                            }
                            _ => return None,
                        }
                    }
                }
                let mut body_calls = Vec::new();
                if !calls_str.is_empty() {
                    for item in calls_str.split(',') {
                        let raw = unescape_field(item)?;
                        body_calls.push(MacroPath::decode_inline(&raw)?);
                    }
                }
                Some(Self::Def(MacroDef {
                    name,
                    exported,
                    local_inner_macros,
                    includes,
                    body_calls,
                    defines_nested_macro,
                }))
            }
            "call" => {
                let path = MacroPath::decode_inline(&unescape_field(parts.next()?)?)?;
                let start: u32 = parts.next()?.parse().ok()?;
                let end: u32 = parts.next()?.parse().ok()?;
                Some(Self::Call(MacroCall {
                    path,
                    span: Span::new(start, end),
                }))
            }
            "imp" => {
                let is_pub = parts.next()? == "1";
                let path = MacroPath::decode_inline(&unescape_field(parts.next()?)?)?;
                let alias_raw = parts.next()?;
                let alias = if alias_raw.is_empty() {
                    None
                } else {
                    Some(unescape_field(alias_raw)?)
                };
                let mod_raw = parts.next()?;
                let in_mod = if mod_raw.is_empty() {
                    Vec::new()
                } else {
                    mod_raw.split("::").map(str::to_owned).collect()
                };
                Some(Self::Import(MacroImport {
                    path,
                    alias,
                    is_pub,
                    in_mod,
                }))
            }
            "mu" => {
                let raw = parts.next()?;
                let crate_name = if raw.is_empty() {
                    None
                } else {
                    Some(unescape_field(raw)?)
                };
                Some(Self::MacroUseExtern { crate_name })
            }
            "dir" => {
                let start: u32 = parts.next()?.parse().ok()?;
                let end: u32 = parts.next()?.parse().ok()?;
                let rel_path = unescape_field(parts.next()?)?;
                Some(Self::DirectManifestInclude {
                    rel_path,
                    span: Span::new(start, end),
                })
            }
            _ => None,
        }
    }
}

/// Pure standard-library macros that cannot expand a first-party macro include
/// unless shadowed by an exported macro of the same name (which the solver
/// checks and refuses to narrow).
pub(crate) fn is_std_builtin_macro(name: &str) -> bool {
    matches!(
        name,
        "include"
            | "include_str"
            | "include_bytes"
            | "concat"
            | "env"
            | "option_env"
            | "stringify"
            | "file"
            | "line"
            | "column"
            | "module_path"
            | "cfg"
            | "compile_error"
            | "format"
            | "format_args"
            | "assert"
            | "assert_eq"
            | "assert_ne"
            | "debug_assert"
            | "debug_assert_eq"
            | "debug_assert_ne"
            | "panic"
            | "todo"
            | "unimplemented"
            | "unreachable"
            | "println"
            | "print"
            | "eprintln"
            | "eprint"
            | "write"
            | "writeln"
            | "dbg"
            | "vec"
            | "matches"
            | "thread_local"
    )
}

/// Normalizes a package-relative path literal from `CARGO_MANIFEST_DIR`.
/// Returns `None` if empty, absolute with a Windows drive prefix, or escaping
/// above the package root via `..`.
pub fn normalize_package_rel_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_start_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => {
                // Reject Windows drive letters like `C:`.
                if parts.is_empty() && s.len() >= 2 && s.as_bytes()[1] == b':' {
                    return None;
                }
                parts.push(s);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Normalizes a path relative to `base_dir` (which is itself repo-relative,
/// `""` for repo root), returning `None` if it escapes the repository root.
fn join_repo_rel(base_dir: &str, rel: &str) -> Option<String> {
    let p = Path::new(rel);
    if p.is_absolute()
        || p.components()
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return None;
    }
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in rel.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// One `include!` / `include_str!` / `include_bytes!` evaluated by
/// `extract.rs`, passed into [`scan_tokens`] so spans and evaluated specs match
/// the base graph by construction.
#[derive(Clone, Debug)]
pub(crate) struct EvaluatedInclude {
    pub tok_index: usize,
    pub kind: IncludeKind,
    pub span: Span,
    pub manifest_relative: bool,
    pub out_dir: bool,
    pub literal: Option<String>,
    pub has_metavar: bool,
    pub has_uncertainty: bool,
}

#[derive(Clone, Debug)]
struct PendingMacroAttr {
    depth: usize,
    cfg: Tri,
    macro_export: bool,
    local_inner_macros: bool,
    macro_use: bool,
}

impl PendingMacroAttr {
    fn new(depth: usize) -> Self {
        Self {
            depth,
            cfg: Tri::True,
            macro_export: false,
            local_inner_macros: false,
            macro_use: false,
        }
    }
}

struct ActiveMacroDef {
    name: String,
    exported: bool,
    local_inner_macros: bool,
    close: usize,
    includes: Vec<MacroInclude>,
    body_calls: Vec<MacroPath>,
    defines_nested_macro: bool,
    nested_call_closes: Vec<usize>,
}

struct ActiveModScope {
    close: usize,
    name: Option<String>,
    is_pub: bool,
    cfg: Tri,
}

/// Scans tokenized Rust source and emits [`MacroFact`] records.
pub(crate) fn scan_tokens(
    src: &[u8],
    toks: &[Tok],
    env: &CfgEnv<'_>,
    evaluated_includes: &[EvaluatedInclude],
    mut emit: impl FnMut(MacroFact),
) {
    emit(MacroFact::Scanned);

    let inc_by_tok: HashMap<usize, &EvaluatedInclude> = evaluated_includes
        .iter()
        .map(|inc| (inc.tok_index, inc))
        .collect();

    let n = toks.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut file_cfg = Tri::True;
    let mut pending: Option<PendingMacroAttr> = None;
    let mut mod_scopes: Vec<ActiveModScope> = Vec::new();
    let mut macro_defs: Vec<ActiveMacroDef> = Vec::new();
    let mut recorded_defs: Vec<MacroDef> = Vec::new();
    let mut recorded_calls: Vec<MacroCall> = Vec::new();
    let mut recorded_imports: Vec<MacroImport> = Vec::new();
    let mut macro_use_externs: Vec<Option<String>> = Vec::new();
    let mut direct_includes: Vec<(String, Span)> = Vec::new();

    let ident = |idx: usize| -> Option<&str> {
        let t = toks.get(idx)?;
        match t.kind {
            TokKind::Ident | TokKind::RawIdent => std::str::from_utf8(t.bytes(src)).ok(),
            _ => None,
        }
    };
    let punct = |idx: usize, b: u8| -> bool { toks.get(idx).is_some_and(|t| t.is_punct(b)) };
    let keyword =
        |idx: usize, kw: &str| -> bool { toks.get(idx).is_some_and(|t| t.is_ident(src, kw)) };
    let path_sep = |idx: usize| -> bool { punct(idx, b':') && punct(idx + 1, b':') };
    let matching = |open: usize| -> usize {
        let lim = (open + 4096).min(toks.len());
        BRACKETS
            .close_from(open, lim, |j| toks[j].kind)
            .unwrap_or(lim)
    };

    while i < n {
        while macro_defs.last().is_some_and(|d| i > d.close) {
            if let Some(done) = macro_defs.pop() {
                recorded_defs.push(MacroDef {
                    name: done.name,
                    exported: done.exported,
                    local_inner_macros: done.local_inner_macros,
                    includes: done.includes,
                    body_calls: done.body_calls,
                    defines_nested_macro: done.defines_nested_macro,
                });
            }
        }
        if let Some(active) = macro_defs.last_mut() {
            while active.nested_call_closes.last().is_some_and(|&c| i > c) {
                active.nested_call_closes.pop();
            }
        }
        while mod_scopes.last().is_some_and(|s| i > s.close) {
            mod_scopes.pop();
        }

        let compute_cfg = |file_cfg: Tri,
                           mod_scopes: &[ActiveModScope],
                           pending: &Option<PendingMacroAttr>|
         -> Tri {
            let mut c = file_cfg;
            for s in mod_scopes {
                c = c.and(s.cfg);
            }
            if let Some(p) = pending.as_ref().filter(|p| p.depth == depth) {
                c = c.and(p.cfg);
            }
            c
        };

        let t = toks[i];
        match t.kind {
            TokKind::Punct(b'#') => {
                if punct(i + 1, b'[') {
                    let close = attr_close(toks, i + 1);
                    let info = parse_macro_attr(src, toks, i + 2, close, env, 0);
                    let p = match &mut pending {
                        Some(p) if p.depth == depth => p,
                        _ => pending.insert(PendingMacroAttr::new(depth)),
                    };
                    p.cfg = p.cfg.and(info.cfg);
                    p.macro_export |= info.macro_export;
                    p.local_inner_macros |= info.local_inner_macros;
                    p.macro_use |= info.macro_use;
                    i = close + 1;
                    continue;
                }
                if punct(i + 1, b'!') && punct(i + 2, b'[') {
                    let close = attr_close(toks, i + 2);
                    let info = parse_macro_attr(src, toks, i + 3, close, env, 0);
                    if let Some(scope) = mod_scopes.last_mut() {
                        scope.cfg = scope.cfg.and(info.cfg);
                    } else {
                        file_cfg = file_cfg.and(info.cfg);
                    }
                    if info.macro_use && compute_cfg(file_cfg, &mod_scopes, &pending) != Tri::False
                    {
                        macro_use_externs.push(None);
                    }
                    i = close + 1;
                    continue;
                }
            }
            TokKind::Punct(b'{' | b'(' | b'[') => {
                depth += 1;
            }
            TokKind::Punct(b'}' | b')' | b']') => {
                depth = depth.saturating_sub(1);
                if pending.as_ref().is_some_and(|p| p.depth > depth) {
                    pending = None;
                }
            }
            TokKind::Punct(b';') => {
                if pending.as_ref().is_some_and(|p| p.depth == depth) {
                    pending = None;
                }
            }
            TokKind::Ident | TokKind::RawIdent => {
                let word = t.bytes(src);
                if word == b"macro_rules"
                    && punct(i + 1, b'!')
                    && let Some(mname) = ident(i + 2)
                    && toks
                        .get(i + 3)
                        .is_some_and(|tk| matches!(tk.kind, TokKind::Punct(b'{' | b'(' | b'[')))
                {
                    let cfg_state = compute_cfg(file_cfg, &mod_scopes, &pending);
                    let attr = pending.take().filter(|p| p.depth == depth);
                    let open = i + 3;
                    let close = matching(open);
                    if cfg_state != Tri::False {
                        if let Some(parent) = macro_defs.last_mut() {
                            parent.defines_nested_macro = true;
                        }
                        macro_defs.push(ActiveMacroDef {
                            name: mname.to_owned(),
                            exported: attr.as_ref().is_some_and(|a| a.macro_export),
                            local_inner_macros: attr.as_ref().is_some_and(|a| a.local_inner_macros),
                            close,
                            includes: Vec::new(),
                            body_calls: Vec::new(),
                            defines_nested_macro: false,
                            nested_call_closes: Vec::new(),
                        });
                    }
                    i = open;
                    continue;
                }

                if macro_defs.is_empty() && word == b"mod" {
                    let cfg_state = compute_cfg(file_cfg, &mod_scopes, &pending);
                    let is_pub = is_unrestricted_pub(src, toks, i);
                    let _ = pending.take().filter(|p| p.depth == depth);
                    if let Some(mname) = ident(i + 1)
                        && punct(i + 2, b'{')
                    {
                        let close = matching(i + 2);
                        mod_scopes.push(ActiveModScope {
                            close,
                            name: Some(mname.to_owned()),
                            is_pub,
                            cfg: cfg_state,
                        });
                    }
                    i += 1;
                    continue;
                }

                if macro_defs.is_empty() && word == b"extern" && keyword(i + 1, "crate") {
                    let cfg_state = compute_cfg(file_cfg, &mod_scopes, &pending);
                    let is_pub = is_unrestricted_pub(src, toks, i);
                    let attr = pending.take().filter(|p| p.depth == depth);
                    if cfg_state != Tri::False {
                        let krate = ident(i + 2).map(str::to_owned);
                        if attr.as_ref().is_some_and(|a| a.macro_use) {
                            macro_use_externs.push(krate.clone());
                        }
                        if let Some(krate_name) = krate {
                            let alias = if keyword(i + 3, "as") {
                                ident(i + 4).map(str::to_owned)
                            } else {
                                Some(krate_name.clone())
                            };
                            if alias.as_deref() != Some("_") {
                                let (in_mod, mods_pub) = current_mod_path(&mod_scopes);
                                recorded_imports.push(MacroImport {
                                    path: MacroPath {
                                        leading_colon: false,
                                        segments: vec![krate_name],
                                    },
                                    alias,
                                    is_pub: is_pub && mods_pub,
                                    in_mod,
                                });
                            }
                        }
                    }
                    i += 2;
                    continue;
                }

                if macro_defs.is_empty() && word == b"use" {
                    let cfg_state = compute_cfg(file_cfg, &mod_scopes, &pending);
                    let is_pub = is_unrestricted_pub(src, toks, i);
                    let _ = pending.take().filter(|p| p.depth == depth);
                    let (in_mod, mods_pub) = current_mod_path(&mod_scopes);
                    let next_i = parse_use_imports(
                        src,
                        toks,
                        i,
                        is_pub && mods_pub && cfg_state != Tri::False,
                        cfg_state != Tri::False,
                        &in_mod,
                        &mut recorded_imports,
                    );
                    i = next_i;
                    continue;
                }

                if punct(i + 1, b'!')
                    && toks
                        .get(i + 2)
                        .is_some_and(|tk| matches!(tk.kind, TokKind::Punct(b'(' | b'[' | b'{')))
                {
                    let cfg_state = compute_cfg(file_cfg, &mod_scopes, &pending);
                    let open = i + 2;
                    let close = matching(open);
                    let name = std::str::from_utf8(word).unwrap_or("");
                    if cfg_state != Tri::False {
                        let mpath = extract_macro_path(toks, i, &ident, &punct, &path_sep);
                        let is_unqualified_std = mpath.segments.len() == 1
                            && !mpath.leading_colon
                            && is_std_builtin_macro(name);
                        let is_std_qualified = matches!(
                            mpath.segments.first().map(String::as_str),
                            Some("std" | "core" | "alloc")
                        ) && mpath
                            .segments
                            .last()
                            .is_some_and(|last| is_std_builtin_macro(last));

                        if let Some(inc) = inc_by_tok.get(&i) {
                            let macro_depth = macro_defs.len();
                            if let Some(active) = macro_defs.last_mut() {
                                let nested =
                                    macro_depth > 1 || !active.nested_call_closes.is_empty();
                                if nested {
                                    active.includes.push(MacroInclude::Unsupported {
                                        span: inc.span,
                                        reason: UnsupportedInclude::NestedExpansion,
                                    });
                                } else if inc.manifest_relative {
                                    if inc.has_metavar || inc.has_uncertainty {
                                        active.includes.push(MacroInclude::Unsupported {
                                            span: inc.span,
                                            reason: UnsupportedInclude::CustomPath,
                                        });
                                    } else if let Some(raw) = &inc.literal {
                                        match normalize_package_rel_path(raw) {
                                            Some(rel_path) => {
                                                active.includes.push(MacroInclude::Supported {
                                                    kind: inc.kind,
                                                    rel_path,
                                                    span: inc.span,
                                                });
                                            }
                                            None => {
                                                active.includes.push(MacroInclude::Unsupported {
                                                    span: inc.span,
                                                    reason: UnsupportedInclude::OutsidePackage,
                                                });
                                            }
                                        }
                                    } else {
                                        active.includes.push(MacroInclude::Unsupported {
                                            span: inc.span,
                                            reason: UnsupportedInclude::CustomPath,
                                        });
                                    }
                                } else if inc.out_dir
                                    || inc.has_metavar
                                    || inc.has_uncertainty
                                    || inc.literal.is_none()
                                {
                                    active.includes.push(MacroInclude::Unsupported {
                                        span: inc.span,
                                        reason: UnsupportedInclude::CustomPath,
                                    });
                                }
                            } else if inc.manifest_relative
                                && !inc.has_metavar
                                && !inc.has_uncertainty
                                && let Some(raw) = &inc.literal
                                && let Some(rel_path) = normalize_package_rel_path(raw)
                            {
                                direct_includes.push((rel_path, inc.span));
                            }
                        } else if let Some(active) = macro_defs.last_mut() {
                            if !is_unqualified_std && !is_std_qualified {
                                active.body_calls.push(mpath);
                                active.nested_call_closes.push(close);
                            }
                        } else if !is_unqualified_std && !is_std_qualified {
                            let start = toks.get(i).map_or(0, |tk| tk.start);
                            let end = toks.get(close.min(n - 1)).map_or(start, |tk| tk.end);
                            recorded_calls.push(MacroCall {
                                path: mpath,
                                span: Span::new(start, end),
                            });
                        }
                    }
                    if pending.as_ref().is_some_and(|p| p.depth == depth) {
                        pending = None;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    while let Some(done) = macro_defs.pop() {
        recorded_defs.push(MacroDef {
            name: done.name,
            exported: done.exported,
            local_inner_macros: done.local_inner_macros,
            includes: done.includes,
            body_calls: done.body_calls,
            defines_nested_macro: done.defines_nested_macro,
        });
    }

    for def in recorded_defs {
        emit(MacroFact::Def(def));
    }
    for call in recorded_calls {
        emit(MacroFact::Call(call));
    }
    for imp in recorded_imports {
        emit(MacroFact::Import(imp));
    }
    for crate_name in macro_use_externs {
        emit(MacroFact::MacroUseExtern { crate_name });
    }
    for (rel_path, span) in direct_includes {
        emit(MacroFact::DirectManifestInclude { rel_path, span });
    }
}

fn current_mod_path(scopes: &[ActiveModScope]) -> (Vec<String>, bool) {
    let mut path = Vec::new();
    let mut all_pub = true;
    for s in scopes {
        if let Some(name) = &s.name {
            path.push(name.clone());
            all_pub &= s.is_pub;
        }
    }
    (path, all_pub)
}

fn is_unrestricted_pub(src: &[u8], toks: &[Tok], item_idx: usize) -> bool {
    item_idx
        .checked_sub(1)
        .and_then(|k| toks.get(k))
        .is_some_and(|t| t.is_ident(src, "pub"))
}

fn extract_macro_path<'a>(
    toks: &'a [Tok],
    name_idx: usize,
    ident: &dyn Fn(usize) -> Option<&'a str>,
    punct: &dyn Fn(usize, u8) -> bool,
    path_sep: &dyn Fn(usize) -> bool,
) -> MacroPath {
    let mut segs: Vec<String> = Vec::new();
    if let Some(name) = ident(name_idx) {
        segs.push(name.to_owned());
    }
    let mut cur = name_idx;
    let mut leading_colon = false;
    while cur >= 2 && path_sep(cur - 2) {
        let sep_start = cur - 2;
        if sep_start >= 1 {
            if let Some(prev) = ident(sep_start - 1) {
                if sep_start >= 2 && punct(sep_start - 2, b'$') && prev == "crate" {
                    segs.push("$crate".to_owned());
                    break;
                }
                segs.push(prev.to_owned());
                cur = sep_start - 1;
                continue;
            }
            if toks
                .get(sep_start - 1)
                .is_some_and(|t| matches!(t.kind, TokKind::Punct(b'{' | b'(' | b'[' | b';' | b',')))
            {
                leading_colon = true;
                break;
            }
            leading_colon = true;
            break;
        } else {
            leading_colon = true;
            break;
        }
    }
    segs.reverse();
    MacroPath {
        leading_colon,
        segments: segs,
    }
}

fn attr_close(toks: &[Tok], open: usize) -> usize {
    let mut depth = 0usize;
    for (j, tok) in toks.iter().enumerate().skip(open) {
        match tok.kind {
            TokKind::Punct(b'(' | b'[' | b'{') => depth += 1,
            TokKind::Punct(b')' | b']' | b'}') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return j;
                }
            }
            _ => {}
        }
    }
    toks.len()
}

#[derive(Copy, Clone, Debug)]
struct MacroAttrInfo {
    cfg: Tri,
    macro_export: bool,
    local_inner_macros: bool,
    macro_use: bool,
}

impl Default for MacroAttrInfo {
    fn default() -> Self {
        Self {
            cfg: Tri::True,
            macro_export: false,
            local_inner_macros: false,
            macro_use: false,
        }
    }
}

fn parse_macro_attr(
    src: &[u8],
    toks: &[Tok],
    start: usize,
    end: usize,
    env: &CfgEnv<'_>,
    depth: usize,
) -> MacroAttrInfo {
    if depth > 4 || start >= end {
        return MacroAttrInfo::default();
    }
    let mut j = start;
    let mut last = None;
    while j < end {
        match toks[j].kind {
            TokKind::Ident | TokKind::RawIdent => {
                last = std::str::from_utf8(toks[j].bytes(src)).ok();
                j += 1;
                if j + 1 < end && toks[j].is_punct(b':') && toks[j + 1].is_punct(b':') {
                    j += 2;
                    continue;
                }
            }
            TokKind::Punct(b':') if j + 1 < end && toks[j + 1].is_punct(b':') => {
                j += 2;
                continue;
            }
            _ => {}
        }
        break;
    }
    let Some(name) = last else {
        return MacroAttrInfo::default();
    };
    match name {
        "macro_export" => {
            let mut local_inner_macros = false;
            if j < end && toks[j].is_punct(b'(') {
                let close = attr_close(toks, j).min(end);
                for tok in &toks[j + 1..close] {
                    if tok.is_ident(src, "local_inner_macros") {
                        local_inner_macros = true;
                    }
                }
            }
            MacroAttrInfo {
                cfg: Tri::True,
                macro_export: true,
                local_inner_macros,
                macro_use: false,
            }
        }
        "macro_use" => MacroAttrInfo {
            cfg: Tri::True,
            macro_export: false,
            local_inner_macros: false,
            macro_use: true,
        },
        "cfg" if j < end && toks[j].is_punct(b'(') => {
            let mut k = j + 1;
            let pred = cfg::parse(toks, src, &mut k, end);
            MacroAttrInfo {
                cfg: pred.eval(env),
                ..Default::default()
            }
        }
        "cfg_attr" if j < end && toks[j].is_punct(b'(') => {
            let close = attr_close(toks, j).min(end);
            let mut k = j + 1;
            let pred = cfg::parse(toks, src, &mut k, close);
            let cond = pred.eval(env);
            if cond == Tri::False {
                return MacroAttrInfo::default();
            }
            let elems = BRACKETS.depth_elements(
                j,
                close,
                |idx| toks[idx].kind,
                |idx| toks[idx].is_punct(b','),
            );
            let mut out = MacroAttrInfo::default();
            for (a, b) in elems.into_iter().skip(1) {
                let inner = parse_macro_attr(src, toks, a, b, env, depth + 1);
                out.macro_export |= inner.macro_export;
                out.local_inner_macros |= inner.local_inner_macros;
                out.macro_use |= inner.macro_use;
                out.cfg = out.cfg.and((!cond).or(inner.cfg));
            }
            out
        }
        _ => MacroAttrInfo::default(),
    }
}

fn parse_use_imports(
    src: &[u8],
    toks: &[Tok],
    use_idx: usize,
    is_pub: bool,
    record: bool,
    in_mod: &[String],
    out: &mut Vec<MacroImport>,
) -> usize {
    let mut path: Vec<String> = Vec::new();
    let mut marks: Vec<usize> = Vec::new();
    let mut alias: Option<String> = None;
    let mut expect_alias = false;
    let mut leaf = false;
    let mut leading_colon = false;
    let mut j = use_idx + 1;
    let lim = (use_idx + 4096).min(toks.len());

    if j + 1 < lim && toks[j].is_punct(b':') && toks[j + 1].is_punct(b':') {
        leading_colon = true;
        j += 2;
    }

    let push_leaf = |path: &[String],
                     alias: Option<String>,
                     leading_colon: bool,
                     out: &mut Vec<MacroImport>| {
        if !record {
            return;
        }
        let mut p = path.to_vec();
        if p.last().is_some_and(|l| l == "self") {
            p.pop();
        }
        let Some(last) = p.last().cloned() else {
            return;
        };
        let local = alias.unwrap_or(last);
        if local == "_" {
            return;
        }
        out.push(MacroImport {
            path: MacroPath {
                leading_colon,
                segments: p,
            },
            alias: Some(local),
            is_pub,
            in_mod: in_mod.to_vec(),
        });
    };

    while j < lim {
        let t = toks[j];
        match t.kind {
            TokKind::Punct(b';') => break,
            TokKind::Ident | TokKind::RawIdent => {
                let id = String::from_utf8_lossy(t.bytes(src)).into_owned();
                if id == "as" && t.kind == TokKind::Ident {
                    expect_alias = true;
                } else if expect_alias {
                    alias = Some(id);
                    expect_alias = false;
                } else {
                    path.push(id);
                    leaf = true;
                }
            }
            TokKind::Punct(b'*') => {
                if record && !path.is_empty() {
                    out.push(MacroImport {
                        path: MacroPath {
                            leading_colon,
                            segments: path.clone(),
                        },
                        alias: None,
                        is_pub,
                        in_mod: in_mod.to_vec(),
                    });
                }
                leaf = false;
            }
            TokKind::Punct(b'{') => marks.push(path.len()),
            TokKind::Punct(b',') => {
                if leaf {
                    push_leaf(&path, alias.take(), leading_colon, out);
                }
                leaf = false;
                alias = None;
                path.truncate(marks.last().copied().unwrap_or(0));
            }
            TokKind::Punct(b'}') => {
                if leaf {
                    push_leaf(&path, alias.take(), leading_colon, out);
                }
                leaf = false;
                alias = None;
                path.truncate(marks.pop().unwrap_or(0));
            }
            _ => {}
        }
        j += 1;
    }
    if leaf {
        push_leaf(&path, alias, leading_colon, out);
    }
    j + 1
}

/// Result of scanning an attributed included file (such as `.trs`) for
/// transitive `include!` / `include_str!` / `include_bytes!` directives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IncludedFileScan {
    /// Static transitive includes `(repo_rel_path, is_rust_include)` to add as
    /// inputs (and scan recursively when `is_rust_include`).
    pub includes: Vec<(String, IncludeKind)>,
    /// Extracted macro facts from the included file (for detecting nested calls
    /// or `#[macro_use]` inside included files).
    pub facts: Vec<MacroFact>,
    /// True if the included file contains any dynamic/unsupported include,
    /// parse diagnostic, or out-of-workspace path requiring conservative
    /// fallback.
    pub unsupported: bool,
}

/// Scans an included file (`include!(...)` target) with the Rust extractor to
/// discover transitive includes and macro hazards.
pub fn scan_included_file(
    src: &[u8],
    file_rel: &str,
    pkg_dir: &str,
    options: &TraceOptions,
) -> IncludedFileScan {
    let interner = PathInterner::new();
    let path = Path::new(file_rel);
    let cx = ExtractCx {
        file: interner.intern(path),
        path,
        options,
    };
    let mut sink = RefSink::new();
    crate::extract::extract(src, &cx, &mut sink);

    let mut out = IncludedFileScan::default();
    if !sink.diagnostics().is_empty() {
        out.unsupported = true;
    }
    for raw in sink.take_facts() {
        if let Some(f) = MacroFact::decode(&raw) {
            out.facts.push(f);
        }
    }

    let file_dir = file_rel.rsplit_once('/').map_or("", |(d, _)| d);
    let mut seen_embed_spans: HashSet<Span> = HashSet::new();
    let mut mod_spans: HashSet<Span> = HashSet::new();
    for r in sink.refs() {
        if r.kind == RefKind::Mod {
            mod_spans.insert(r.span);
        }
    }
    for r in sink.refs() {
        if r.kind != RefKind::Embed {
            if r.uncertainty.is_some() {
                out.unsupported = true;
            }
            continue;
        }
        if !seen_embed_spans.insert(r.span) {
            continue;
        }
        if r.uncertainty.is_some() {
            out.unsupported = true;
            continue;
        }
        let kind = if mod_spans.contains(&r.span) {
            IncludeKind::Include
        } else {
            IncludeKind::IncludeBytes
        };
        let base_dir = match r.base {
            Base::FileDir => file_dir,
            Base::Language(id) if id == CRATE_ROOT => pkg_dir,
            _ => {
                out.unsupported = true;
                continue;
            }
        };
        match &r.spec {
            Specifier::Literal(s) => {
                if let Some(joined) = join_repo_rel(base_dir, s.as_ref()) {
                    out.includes.push((joined, kind));
                } else {
                    out.unsupported = true;
                }
            }
            _ => {
                out.unsupported = true;
            }
        }
    }
    out
}

/// Extracts [`MacroFact`] records directly from Rust source bytes using the
/// standard Rust extractor.
pub fn extract_facts(src: &[u8], path: &Path, options: &TraceOptions) -> Vec<MacroFact> {
    let interner = PathInterner::new();
    let cx = ExtractCx {
        file: interner.intern(path),
        path,
        options,
    };
    let mut sink = RefSink::new();
    crate::extract::extract(src, &cx, &mut sink);
    sink.take_facts()
        .into_iter()
        .filter_map(|raw| MacroFact::decode(&raw))
        .collect()
}

// ============================================================================
// Workspace-level conservative macro include resolver
// ============================================================================

/// Reason why a macro definition or consumer file stayed conservatively live.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FallbackReason {
    /// Macro body uses a custom, computed, metavariable, or out-of-package
    /// path.
    CustomPath,
    /// Macro involves a nested macro expansion (wrapper macro, macro invoking
    /// another macro, nested `macro_rules!`, or first-party proc-macro crate).
    NestedExpansion,
    /// A consumer could invoke the macro through an unproven path
    /// (`#[macro_use]`, glob import/re-export, unresolved macro call, or
    /// shadowed std macro name).
    UnknownCaller,
    /// Graph or file evidence is stale, incomplete, missing manifest metadata,
    /// or unreadable.
    StaleEvidence,
}

impl FallbackReason {
    /// Human-readable short explanation for uncertainty details and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CustomPath => "custom or non-static macro include path",
            Self::NestedExpansion => "nested macro expansion",
            Self::UnknownCaller => "unproven macro caller or opaque import",
            Self::StaleEvidence => "stale or incomplete macro resolution evidence",
        }
    }
}

/// File state on disk queried when resolving attributed include targets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileProbe {
    /// File does not exist on disk.
    Missing,
    /// Regular file with its bytes.
    File(Vec<u8>),
    /// Path is a directory or could not be read cleanly.
    Unreadable,
}

/// Probes a normalized repository-relative path on disk under `root`.
///
/// Rejects absolute paths, parent traversal, and unreadable or non-regular
/// entries by returning [`FileProbe::Unreadable`].
pub fn probe_path_on_disk(root: &Path, rel: &str) -> FileProbe {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel
            .split('/')
            .any(|seg| seg == ".." || seg == "." || seg.is_empty())
    {
        return FileProbe::Unreadable;
    }
    let full = root.join(rel);
    match std::fs::metadata(&full) {
        Ok(meta) if meta.is_file() => match std::fs::read(&full) {
            Ok(bytes) => FileProbe::File(bytes),
            Err(_) => FileProbe::Unreadable,
        },
        Ok(_) => FileProbe::Unreadable,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => FileProbe::Missing,
        Err(_) => FileProbe::Unreadable,
    }
}

/// Parses a Rust crate identifier from a `RefKind::Package` edge specifier
/// emitted by [`crate::RustResolver`].
///
/// Recognizes `"crate <key>[ <ver>]"` and `"lib <name>"` while ignoring
/// `"build script"`. Hyphens are normalized to underscores to match Rust
/// identifier syntax.
pub fn parse_package_edge_ident(specifier: &str) -> Option<String> {
    let raw = if let Some(rest) = specifier.strip_prefix("crate ") {
        rest.split_whitespace().next()?
    } else {
        let rest = specifier.strip_prefix("lib ")?;
        rest.split_whitespace().next()?
    };
    if raw.is_empty() {
        return None;
    }
    Some(raw.replace('-', "_"))
}

/// Extracts the repository-relative package directory (`""` for workspace root)
/// from a `"Cargo.toml"` manifest node path.
pub fn package_dir_from_manifest_path(manifest_path: &str) -> Option<String> {
    if manifest_path == "Cargo.toml" {
        Some(String::new())
    } else {
        manifest_path
            .strip_suffix("/Cargo.toml")
            .map(ToOwned::to_owned)
    }
}

/// One file node supplied to [`resolve`].
#[derive(Clone, Debug)]
pub struct MacroFileNode {
    /// Repository-relative `/`-separated path.
    pub path: String,
    /// True if this node is a Rust source file (`.rs` / lang `"rust"`).
    pub is_rust: bool,
    /// True if this file is a Cargo target crate root (`lib.rs`, `tests/*.rs`,
    /// etc.).
    pub is_crate_root: bool,
    /// Repository-relative directory of the owning package (`""` for workspace
    /// root), derived from the file's `"Cargo.toml"` manifest edge.
    pub package_dir: Option<String>,
    /// True if the owning package is a `proc-macro` crate.
    pub is_proc_macro_crate: bool,
    /// Extracted [`MacroFact`] records for this file.
    pub facts: Vec<MacroFact>,
    /// True if the file carries a `ParseIncomplete` uncertainty.
    pub has_parse_incomplete: bool,
    /// Outgoing workspace `RefKind::Package` edges: `(crate_ident,
    /// target_file_idx)`.
    pub package_deps: Vec<(String, usize)>,
    /// Outgoing `RefKind::Mod` edges to child files.
    pub mod_children: Vec<usize>,
    /// Outgoing `RefKind::Embed` / `RefKind::Mod` edges with optional byte
    /// spans (used to identify false defining-crate decoy edges).
    pub embed_children: Vec<(usize, Option<Span>)>,
    /// Exact byte spans of `UncertaintyKind::UnresolvedSpecifier` records on
    /// this file.
    pub unresolved_spans: Vec<Span>,
}

/// Input to the pure workspace macro resolver [`resolve`].
pub struct MacroWorkspaceInput<'a> {
    /// True when the graph was not refreshed against disk (e.g. `no_refresh`).
    pub stale_graph: bool,
    /// Traced workspace files indexed by `0..files.len()`.
    pub files: Vec<MacroFileNode>,
    /// Trace options used when scanning included `.trs` files.
    pub options: TraceOptions,
    /// Reads repo-relative files on disk for transitive include scanning.
    pub probe_file: &'a dyn Fn(&str) -> FileProbe,
}

/// Files attributed to one invoking node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeAttribution {
    /// Repo-relative paths whose modify, add, or delete affects the node.
    pub inputs: BTreeSet<String>,
    /// Missing repo-relative paths whose creation affects the node.
    pub probes: BTreeSet<String>,
}

/// Per-macro resolution summary for diagnostics and shadow auditing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroDecision {
    /// Defining file index.
    pub def_file: usize,
    /// Macro identifier.
    pub macro_name: String,
    /// `None` when refined; `Some(reason)` when kept completely live.
    pub kept_live: Option<FallbackReason>,
    /// Number of proven invoking sites attributed.
    pub proven_sites: usize,
    /// Number of consumer nodes kept live via per-node fallback uncertainty.
    pub fallback_nodes: usize,
}

/// Complete shadow refinement plan returned by [`resolve`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MacroRefinementPlan {
    /// Exact `(def_file, span)` `UnresolvedSpecifier` records to drop.
    pub drop_uncertainties: BTreeSet<(usize, Span)>,
    /// False defining-crate decoy edges `(def_file, decoy_file)` to cut.
    pub cut_decoy_edges: BTreeSet<(usize, usize)>,
    /// Attributed inputs and probes per invoking node index.
    pub attributions: BTreeMap<usize, NodeAttribution>,
    /// Open uncertainties to attach so fallback consumers (or decoy-cleared
    /// unrefinable definitions) stay live: `(node_idx, reason, detail)`.
    pub fallback_uncertainties: Vec<(usize, FallbackReason, String)>,
    /// Per-macro audit summary.
    pub decisions: Vec<MacroDecision>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum SymbolTarget {
    TrackedMacro,
    CrateAlias(usize),
    NestedWrapper,
    BenignMacro,
    Opaque,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ResolvedCall {
    TrackedMacro,
    NestedWrapper,
    ProvenBenign,
    Unknown,
}

/// Resolves exported Rust macros with manifest-relative includes across a
/// traced workspace, returning a conservative [`MacroRefinementPlan`].
pub fn resolve(input: &MacroWorkspaceInput<'_>) -> MacroRefinementPlan {
    let mut plan = MacroRefinementPlan::default();
    let n = input.files.len();
    if n == 0 {
        return plan;
    }

    // 1. Identify crate roots, package lib roots, and file -> owning crate roots.
    let mut crate_roots: Vec<usize> = Vec::new();
    let mut pkg_lib_root: HashMap<&str, usize> = HashMap::new();
    let mut has_incoming_mod = vec![false; n];
    for f in &input.files {
        for &c in &f.mod_children {
            if c < n {
                has_incoming_mod[c] = true;
            }
        }
    }
    for (idx, f) in input.files.iter().enumerate() {
        if !f.is_rust {
            continue;
        }
        let is_root = f.is_crate_root || !f.package_deps.is_empty() || !has_incoming_mod[idx];
        if is_root {
            crate_roots.push(idx);
        }
    }
    // Lib targets are targets of outgoing `package_deps` or `src/lib.rs`.
    for f in &input.files {
        for &(_, target) in &f.package_deps {
            if let Some(tf) = input.files.get(target)
                && let Some(dir) = tf.package_dir.as_deref()
            {
                pkg_lib_root.entry(dir).or_insert(target);
            }
        }
    }
    for &idx in &crate_roots {
        let f = &input.files[idx];
        if let Some(dir) = f.package_dir.as_deref() {
            let expected = if dir.is_empty() {
                "src/lib.rs".to_owned()
            } else {
                format!("{dir}/src/lib.rs")
            };
            if f.path == expected {
                pkg_lib_root.entry(dir).or_insert(idx);
            }
        }
    }

    let mut owners: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut crate_files: HashMap<usize, Vec<usize>> = HashMap::new();
    for &root in &crate_roots {
        let mut visited = HashSet::new();
        let mut stack = vec![root];
        visited.insert(root);
        let mut members = Vec::new();
        while let Some(cur) = stack.pop() {
            members.push(cur);
            owners[cur].push(root);
            for &child in &input.files[cur].mod_children {
                if child < n && visited.insert(child) {
                    stack.push(child);
                }
            }
        }
        crate_files.insert(root, members);
    }

    // Reverse dependency graph on crate roots.
    let mut rev_root_deps: HashMap<usize, Vec<usize>> = HashMap::new();
    for &root in &crate_roots {
        for &(_, target) in &input.files[root].package_deps {
            if target < n && target != root {
                rev_root_deps.entry(target).or_default().push(root);
            }
        }
    }

    // Track per-file facts for quick lookup.
    let mut scanned = vec![false; n];
    let mut defs_by_file: Vec<Vec<&MacroDef>> = vec![Vec::new(); n];
    let mut calls_by_file: Vec<Vec<&MacroCall>> = vec![Vec::new(); n];
    let mut imports_by_file: Vec<Vec<&MacroImport>> = vec![Vec::new(); n];
    let mut macro_use_by_file: Vec<Vec<Option<&str>>> = vec![Vec::new(); n];
    let mut direct_inc_by_file: Vec<HashSet<&str>> = vec![HashSet::new(); n];

    for (idx, f) in input.files.iter().enumerate() {
        for fact in &f.facts {
            match fact {
                MacroFact::Scanned => scanned[idx] = true,
                MacroFact::Def(d) => defs_by_file[idx].push(d),
                MacroFact::Call(c) => calls_by_file[idx].push(c),
                MacroFact::Import(imp) => imports_by_file[idx].push(imp),
                MacroFact::MacroUseExtern { crate_name } => {
                    macro_use_by_file[idx].push(crate_name.as_deref());
                }
                MacroFact::DirectManifestInclude { rel_path, .. } => {
                    direct_inc_by_file[idx].insert(rel_path.as_str());
                }
            }
        }
    }

    let mut fallback_dedup: HashSet<(usize, FallbackReason, String)> = HashSet::new();
    let mut add_fallback =
        |plan: &mut MacroRefinementPlan, node: usize, reason: FallbackReason, detail: String| {
            if fallback_dedup.insert((node, reason, detail.clone())) {
                plan.fallback_uncertainties.push((node, reason, detail));
            }
        };

    // 2. Evaluate each exported macro with manifest-relative or unsupported
    //    includes.
    for def_idx in 0..n {
        for &def in &defs_by_file[def_idx] {
            if !def.exported || def.includes.is_empty() {
                continue;
            }
            let def_node = &input.files[def_idx];
            let def_pkg_dir = def_node.package_dir.as_deref();
            let def_lib = def_pkg_dir
                .and_then(|d| pkg_lib_root.get(d).copied())
                .or_else(|| owners[def_idx].first().copied())
                .unwrap_or(def_idx);

            // Reverse-dependency cone of crate roots reaching def_lib.
            let mut cone_roots: BTreeSet<usize> = BTreeSet::new();
            let mut stack = vec![def_lib];
            cone_roots.insert(def_lib);
            while let Some(cur) = stack.pop() {
                if let Some(parents) = rev_root_deps.get(&cur) {
                    for &p in parents {
                        if cone_roots.insert(p) {
                            stack.push(p);
                        }
                    }
                }
            }

            let mut cone_files: BTreeSet<usize> = BTreeSet::new();
            for &root in &cone_roots {
                if let Some(files) = crate_files.get(&root) {
                    cone_files.extend(files.iter().copied());
                }
            }
            cone_files.insert(def_idx);

            // Check macro-wide fallback conditions.
            let mut macro_fallback: Option<FallbackReason> = None;
            if input.stale_graph
                || def_pkg_dir.is_none()
                || def_node.has_parse_incomplete
                || cone_files
                    .iter()
                    .any(|&f| input.files[f].is_rust && !scanned[f])
            {
                macro_fallback = Some(FallbackReason::StaleEvidence);
            } else if is_std_builtin_macro(&def.name) {
                macro_fallback = Some(FallbackReason::UnknownCaller);
            } else if def.defines_nested_macro || !def.body_calls.is_empty() {
                macro_fallback = Some(FallbackReason::NestedExpansion);
            } else {
                for inc in &def.includes {
                    if let MacroInclude::Unsupported { reason, .. } = inc {
                        macro_fallback = Some(match reason {
                            UnsupportedInclude::NestedExpansion => FallbackReason::NestedExpansion,
                            UnsupportedInclude::CustomPath | UnsupportedInclude::OutsidePackage => {
                                FallbackReason::CustomPath
                            }
                        });
                        break;
                    }
                }
            }

            if let Some(reason) = macro_fallback {
                // If a decoy file in the defining crate cleared the base
                // uncertainty, re-establish an open uncertainty on def_idx so
                // every consumer stays live.
                let base_still_open = def
                    .includes
                    .iter()
                    .any(|inc| def_node.unresolved_spans.contains(&inc.span()));
                if !base_still_open {
                    add_fallback(
                        &mut plan,
                        def_idx,
                        reason,
                        format!(
                            "exported macro `{}` kept live: {}",
                            def.name,
                            reason.as_str()
                        ),
                    );
                }
                plan.decisions.push(MacroDecision {
                    def_file: def_idx,
                    macro_name: def.name.clone(),
                    kept_live: Some(reason),
                    proven_sites: 0,
                    fallback_nodes: usize::from(!base_still_open),
                });
                continue;
            }

            // Supported includes of this macro.
            let supported_includes: Vec<(IncludeKind, &str, Span)> = def
                .includes
                .iter()
                .filter_map(|inc| match inc {
                    MacroInclude::Supported {
                        kind,
                        rel_path,
                        span,
                    } => Some((*kind, rel_path.as_str(), *span)),
                    MacroInclude::Unsupported { .. } => None,
                })
                .collect();

            // 3. Build crate-level export / re-export / wrapper symbol table to fixpoint.
            let mut exports: HashMap<(usize, Vec<String>, String), SymbolTarget> = HashMap::new();
            let mut opaque_crates: HashSet<usize> = HashSet::new();

            // Seed tracked macro and benign exported macros in the cone.
            exports.insert(
                (def_lib, Vec::new(), def.name.clone()),
                SymbolTarget::TrackedMacro,
            );
            for &f_idx in &cone_files {
                let f_lib = input.files[f_idx]
                    .package_dir
                    .as_deref()
                    .and_then(|d| pkg_lib_root.get(d).copied())
                    .or_else(|| owners[f_idx].first().copied())
                    .unwrap_or(f_idx);
                for &d in &defs_by_file[f_idx] {
                    if d.exported && !(f_idx == def_idx && d.name == def.name) {
                        let key = (f_lib, Vec::new(), d.name.clone());
                        exports.entry(key).or_insert_with(|| {
                            if d.defines_nested_macro || !d.body_calls.is_empty() {
                                SymbolTarget::Opaque
                            } else {
                                SymbolTarget::BenignMacro
                            }
                        });
                    }
                }
            }

            let max_iters = (cone_files.len() * 4).clamp(8, 64);
            for _ in 0..max_iters {
                let mut changed = false;

                // Propagate `pub use` re-exports from library roots in the cone.
                for &c_root in &cone_roots {
                    let is_lib = pkg_lib_root.values().any(|&lib| lib == c_root);
                    if !is_lib {
                        continue;
                    }
                    let c_imports = &imports_by_file[c_root];
                    for &imp in c_imports {
                        if !imp.is_pub {
                            continue;
                        }
                        match &imp.alias {
                            None => {
                                // `pub use prefix::*;`
                                if path_may_enter_cone(
                                    &imp.path,
                                    c_root,
                                    &input.files,
                                    c_imports,
                                    &cone_roots,
                                    &exports,
                                ) && opaque_crates.insert(c_root)
                                {
                                    changed = true;
                                }
                            }
                            Some(local) => {
                                if let Some(target) = resolve_symbol_path(
                                    &imp.path,
                                    c_root,
                                    &input.files,
                                    c_imports,
                                    &cone_roots,
                                    &exports,
                                    &opaque_crates,
                                ) {
                                    let key = (c_root, imp.in_mod.clone(), local.clone());
                                    let prev = exports.get(&key).copied();
                                    let merged = merge_symbol_target(prev, target);
                                    if prev != Some(merged) {
                                        exports.insert(key, merged);
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                }

                // Detect wrapper `macro_rules!` definitions whose body invokes
                // the tracked macro, another wrapper, or an unresolved cone call.
                for &f_idx in &cone_files {
                    let f_root = owners[f_idx].first().copied().unwrap_or(f_idx);
                    let f_lib = input.files[f_idx]
                        .package_dir
                        .as_deref()
                        .and_then(|d| pkg_lib_root.get(d).copied())
                        .unwrap_or(f_root);
                    let f_imports = &imports_by_file[f_idx];
                    for &d in &defs_by_file[f_idx] {
                        if f_idx == def_idx && d.name == def.name {
                            continue;
                        }
                        let mut is_nested = d.defines_nested_macro;
                        for body_call in &d.body_calls {
                            let resolved = resolve_macro_call(
                                body_call,
                                def_idx,
                                &def.name,
                                f_root,
                                f_lib,
                                &input.files,
                                f_imports,
                                &defs_by_file,
                                &crate_files,
                                &cone_roots,
                                &exports,
                                &opaque_crates,
                            );
                            if !matches!(resolved, ResolvedCall::ProvenBenign) {
                                is_nested = true;
                                break;
                            }
                        }
                        if d.exported {
                            let key = (f_lib, Vec::new(), d.name.clone());
                            let target = if is_nested {
                                SymbolTarget::NestedWrapper
                            } else {
                                SymbolTarget::BenignMacro
                            };
                            if exports.get(&key).copied() != Some(target) {
                                exports.insert(key, target);
                                changed = true;
                            }
                        }
                    }
                }

                if !changed {
                    break;
                }
            }

            // 4. Classify every file in the dependency cone.
            let mut proven_sites = 0usize;
            let mut macro_fallbacks = 0usize;

            // Opaque re-export crates and first-party proc-macro crates in the
            // cone keep all of their consumers live.
            for &c_root in &cone_roots {
                if opaque_crates.contains(&c_root) {
                    add_fallback(
                        &mut plan,
                        c_root,
                        FallbackReason::UnknownCaller,
                        format!(
                            "glob re-export in `{}` may expose exported macro `{}`",
                            input.files[c_root].path, def.name
                        ),
                    );
                    macro_fallbacks += 1;
                }
                if input.files[c_root].is_proc_macro_crate {
                    add_fallback(
                        &mut plan,
                        c_root,
                        FallbackReason::NestedExpansion,
                        format!(
                            "first-party proc-macro crate `{}` depends on macro `{}`",
                            input.files[c_root].path, def.name
                        ),
                    );
                    macro_fallbacks += 1;
                }
            }

            for &f_idx in &cone_files {
                let f_node = &input.files[f_idx];
                if !f_node.is_rust {
                    continue;
                }
                let f_owners = if owners[f_idx].is_empty() {
                    vec![f_idx]
                } else {
                    owners[f_idx].clone()
                };
                let f_root = f_owners[0];
                let f_lib = f_node
                    .package_dir
                    .as_deref()
                    .and_then(|d| pkg_lib_root.get(d).copied())
                    .unwrap_or(f_root);
                let f_imports = &imports_by_file[f_idx];

                let mut file_fallback: Option<(FallbackReason, String)> = None;
                let mut file_invokes_tracked = false;

                if f_node.has_parse_incomplete {
                    file_fallback = Some((
                        FallbackReason::StaleEvidence,
                        format!(
                            "incomplete parse in `{}` prevents proving callers of `{}`",
                            f_node.path, def.name
                        ),
                    ));
                }

                // `#[macro_use] extern crate ...` or `#![macro_use]` in cone.
                if file_fallback.is_none() {
                    for &mu in &macro_use_by_file[f_idx] {
                        let enters_cone = match mu {
                            None => true,
                            Some(krate) => {
                                let k = krate.replace('-', "_");
                                dep_target_for_ident(&input.files[f_root], &k)
                                    .is_none_or(|t| cone_roots.contains(&t))
                            }
                        };
                        if enters_cone {
                            file_fallback = Some((
                                FallbackReason::UnknownCaller,
                                format!(
                                    "`#[macro_use]` in `{}` may import exported macro `{}`",
                                    f_node.path, def.name
                                ),
                            ));
                            break;
                        }
                    }
                }

                // Glob imports `use ...::*;` that can reach into the cone.
                if file_fallback.is_none() {
                    for &imp in f_imports {
                        if imp.alias.is_none()
                            && path_may_enter_cone(
                                &imp.path,
                                f_root,
                                &input.files,
                                f_imports,
                                &cone_roots,
                                &exports,
                            )
                        {
                            file_fallback = Some((
                                FallbackReason::UnknownCaller,
                                format!(
                                    "glob import `{}` in `{}` may import exported macro `{}`",
                                    imp.path.encode_inline(),
                                    f_node.path,
                                    def.name
                                ),
                            ));
                            break;
                        }
                    }
                }

                // Direct `include!("foo.trs")` to a non-scanned file could hide
                // a macro invocation.
                if file_fallback.is_none() {
                    for &child in &f_node.mod_children {
                        if child < n && !scanned[child] {
                            let child_path = &input.files[child].path;
                            let Some(pkg_dir) = f_node.package_dir.as_deref() else {
                                file_fallback = Some((
                                    FallbackReason::StaleEvidence,
                                    format!("missing package dir for `{}`", f_node.path),
                                ));
                                break;
                            };
                            match (input.probe_file)(child_path) {
                                FileProbe::File(bytes) => {
                                    let sub = scan_included_file(
                                        &bytes,
                                        child_path,
                                        pkg_dir,
                                        &input.options,
                                    );
                                    if sub.unsupported
                                        || sub.facts.iter().any(|sf| {
                                            matches!(sf, MacroFact::MacroUseExtern { .. })
                                        })
                                    {
                                        file_fallback = Some((
                                            FallbackReason::UnknownCaller,
                                            format!(
                                                "included file `{child_path}` in `{}` could not \
                                                 be proved free of macro `{}`",
                                                f_node.path, def.name
                                            ),
                                        ));
                                        break;
                                    }
                                    for sf in &sub.facts {
                                        if let MacroFact::Call(c) = sf {
                                            match resolve_macro_call(
                                                &c.path,
                                                def_idx,
                                                &def.name,
                                                f_root,
                                                f_lib,
                                                &input.files,
                                                f_imports,
                                                &defs_by_file,
                                                &crate_files,
                                                &cone_roots,
                                                &exports,
                                                &opaque_crates,
                                            ) {
                                                ResolvedCall::TrackedMacro => {
                                                    file_invokes_tracked = true;
                                                }
                                                ResolvedCall::NestedWrapper => {
                                                    file_fallback = Some((
                                                        FallbackReason::NestedExpansion,
                                                        format!(
                                                            "included file `{child_path}` expands \
                                                             wrapper `{}`",
                                                            c.path.encode_inline()
                                                        ),
                                                    ));
                                                    break;
                                                }
                                                ResolvedCall::Unknown => {
                                                    file_fallback = Some((
                                                        FallbackReason::UnknownCaller,
                                                        format!(
                                                            "included file `{child_path}` calls \
                                                             unproven macro `{}`",
                                                            c.path.encode_inline()
                                                        ),
                                                    ));
                                                    break;
                                                }
                                                ResolvedCall::ProvenBenign => {}
                                            }
                                        }
                                    }
                                }
                                FileProbe::Missing | FileProbe::Unreadable => {
                                    file_fallback = Some((
                                        FallbackReason::StaleEvidence,
                                        format!(
                                            "included file `{child_path}` in `{}` is unreadable",
                                            f_node.path
                                        ),
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                }

                // Classify each macro invocation in `f_idx`.
                for &call in &calls_by_file[f_idx] {
                    // Check across all owning crate roots in case `f_idx` is shared.
                    let mut call_verdict = ResolvedCall::ProvenBenign;
                    for &owner_root in &f_owners {
                        let owner_lib = input.files[owner_root]
                            .package_dir
                            .as_deref()
                            .and_then(|d| pkg_lib_root.get(d).copied())
                            .unwrap_or(owner_root);
                        let v = resolve_macro_call(
                            &call.path,
                            def_idx,
                            &def.name,
                            owner_root,
                            owner_lib,
                            &input.files,
                            f_imports,
                            &defs_by_file,
                            &crate_files,
                            &cone_roots,
                            &exports,
                            &opaque_crates,
                        );
                        call_verdict = combine_call_verdict(call_verdict, v);
                    }
                    match call_verdict {
                        ResolvedCall::TrackedMacro => {
                            file_invokes_tracked = true;
                        }
                        ResolvedCall::NestedWrapper => {
                            if file_fallback.is_none() {
                                file_fallback = Some((
                                    FallbackReason::NestedExpansion,
                                    format!(
                                        "`{}` invokes nested wrapper macro `{}` reaching `{}`",
                                        f_node.path,
                                        call.path.encode_inline(),
                                        def.name
                                    ),
                                ));
                            }
                        }
                        ResolvedCall::Unknown => {
                            if file_fallback.is_none() {
                                file_fallback = Some((
                                    FallbackReason::UnknownCaller,
                                    format!(
                                        "`{}` invokes unproven macro `{}` while depending on `{}`",
                                        f_node.path,
                                        call.path.encode_inline(),
                                        def.name
                                    ),
                                ));
                            }
                        }
                        ResolvedCall::ProvenBenign => {}
                    }
                }

                if file_invokes_tracked {
                    proven_sites += 1;
                    // Attribute to each distinct owning package (handles cross-package `#[path]`).
                    let owner_pkgs: Vec<(usize, Option<&str>)> = {
                        let distinct: BTreeSet<Option<&str>> = f_owners
                            .iter()
                            .map(|&r| input.files[r].package_dir.as_deref())
                            .collect();
                        if distinct.len() <= 1 {
                            vec![(f_idx, f_node.package_dir.as_deref())]
                        } else {
                            f_owners
                                .iter()
                                .map(|&r| (r, input.files[r].package_dir.as_deref()))
                                .collect()
                        }
                    };
                    for (attr_node, maybe_pkg) in owner_pkgs {
                        let Some(pkg_dir) = maybe_pkg else {
                            add_fallback(
                                &mut plan,
                                attr_node,
                                FallbackReason::StaleEvidence,
                                format!(
                                    "missing Cargo package directory for macro invocation in `{}`",
                                    input.files[attr_node].path
                                ),
                            );
                            macro_fallbacks += 1;
                            continue;
                        };
                        for &(kind, rel_path, _) in &supported_includes {
                            let Some(target_path) = join_repo_rel(pkg_dir, rel_path) else {
                                add_fallback(
                                    &mut plan,
                                    attr_node,
                                    FallbackReason::CustomPath,
                                    format!(
                                        "macro `{}` path `{rel_path}` escapes workspace in \
                                         `{pkg_dir}`",
                                        def.name
                                    ),
                                );
                                macro_fallbacks += 1;
                                continue;
                            };
                            if let Some((reason, detail)) = attribute_recursive(
                                attr_node,
                                &target_path,
                                kind,
                                pkg_dir,
                                &input.options,
                                input.probe_file,
                                &mut plan.attributions,
                            ) {
                                add_fallback(&mut plan, attr_node, reason, detail);
                                macro_fallbacks += 1;
                            }
                        }
                    }
                }

                if let Some((reason, detail)) = file_fallback {
                    add_fallback(&mut plan, f_idx, reason, detail);
                    macro_fallbacks += 1;
                }
            }

            // 5. Drop ONLY the exact manifest-relative include uncertainty spans on
            //    `def_idx` and cut any false defining-crate decoy edges.
            let supported_spans: HashSet<Span> =
                supported_includes.iter().map(|&(_, _, sp)| sp).collect();
            for &(_, rel_path, span) in &supported_includes {
                plan.drop_uncertainties.insert((def_idx, span));

                // Cut decoy edge `def_idx -> <def_pkg>/<rel_path>` only if
                // `def_idx` has no non-macro direct read of that path and every
                // edge to that target belongs to our refined macro spans.
                if let Some(def_pkg) = def_pkg_dir
                    && !direct_inc_by_file[def_idx].contains(rel_path)
                    && let Some(decoy_path) = join_repo_rel(def_pkg, rel_path)
                {
                    let mut decoy_targets: HashSet<usize> = HashSet::new();
                    let mut all_from_macro = true;
                    for &(child, edge_span) in &def_node.embed_children {
                        if child < n && input.files[child].path == decoy_path {
                            decoy_targets.insert(child);
                            if !edge_span.is_some_and(|sp| supported_spans.contains(&sp)) {
                                all_from_macro = false;
                            }
                        }
                    }
                    if all_from_macro {
                        for target in decoy_targets {
                            plan.cut_decoy_edges.insert((def_idx, target));
                        }
                    }
                }
            }

            plan.decisions.push(MacroDecision {
                def_file: def_idx,
                macro_name: def.name.clone(),
                kept_live: None,
                proven_sites,
                fallback_nodes: macro_fallbacks,
            });
        }
    }

    plan
}

fn attribute_recursive(
    attr_node: usize,
    initial_path: &str,
    initial_kind: IncludeKind,
    pkg_dir: &str,
    options: &TraceOptions,
    probe_file: &dyn Fn(&str) -> FileProbe,
    attributions: &mut BTreeMap<usize, NodeAttribution>,
) -> Option<(FallbackReason, String)> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut stack: Vec<(String, IncludeKind)> = vec![(initial_path.to_owned(), initial_kind)];

    while let Some((path, kind)) = stack.pop() {
        if !visited.insert(path.clone()) {
            continue;
        }
        let entry = attributions.entry(attr_node).or_default();
        entry.inputs.insert(path.clone());

        match probe_file(&path) {
            FileProbe::Missing => {
                entry.probes.insert(path);
            }
            FileProbe::Unreadable => {
                return Some((
                    FallbackReason::StaleEvidence,
                    format!("attributed macro include `{path}` is unreadable or a directory"),
                ));
            }
            FileProbe::File(bytes) => {
                if kind == IncludeKind::Include {
                    let sub = scan_included_file(&bytes, &path, pkg_dir, options);
                    if sub.unsupported {
                        return Some((
                            FallbackReason::CustomPath,
                            format!(
                                "attributed file `{path}` contains an unsupported transitive \
                                 include or parse issue"
                            ),
                        ));
                    }
                    for fact in &sub.facts {
                        match fact {
                            MacroFact::MacroUseExtern { .. } => {
                                return Some((
                                    FallbackReason::UnknownCaller,
                                    format!("attributed file `{path}` uses `#[macro_use]`"),
                                ));
                            }
                            MacroFact::Def(d)
                                if !d.includes.is_empty() || !d.body_calls.is_empty() =>
                            {
                                return Some((
                                    FallbackReason::NestedExpansion,
                                    format!(
                                        "attributed file `{path}` defines nested macro `{}`",
                                        d.name
                                    ),
                                ));
                            }
                            MacroFact::Call(c) => {
                                return Some((
                                    FallbackReason::NestedExpansion,
                                    format!(
                                        "attributed file `{path}` invokes macro `{}`",
                                        c.path.encode_inline()
                                    ),
                                ));
                            }
                            _ => {}
                        }
                    }
                    for (child_path, child_kind) in sub.includes {
                        stack.push((child_path, child_kind));
                    }
                }
            }
        }
    }
    None
}

fn dep_target_for_ident(root: &MacroFileNode, ident: &str) -> Option<usize> {
    let norm = ident.replace('-', "_");
    root.package_deps
        .iter()
        .find(|(k, _)| k.replace('-', "_") == norm)
        .map(|&(_, idx)| idx)
}

fn merge_symbol_target(prev: Option<SymbolTarget>, next: SymbolTarget) -> SymbolTarget {
    match (prev, next) {
        (None, x) => x,
        (Some(a), b) if a == b => a,
        (Some(SymbolTarget::Opaque), _) | (_, SymbolTarget::Opaque) => SymbolTarget::Opaque,
        (Some(SymbolTarget::NestedWrapper), _) | (_, SymbolTarget::NestedWrapper) => {
            SymbolTarget::NestedWrapper
        }
        (Some(SymbolTarget::TrackedMacro), _) | (_, SymbolTarget::TrackedMacro) => {
            SymbolTarget::TrackedMacro
        }
        _ => SymbolTarget::Opaque,
    }
}

fn combine_call_verdict(a: ResolvedCall, b: ResolvedCall) -> ResolvedCall {
    match (a, b) {
        (ResolvedCall::NestedWrapper, _) | (_, ResolvedCall::NestedWrapper) => {
            ResolvedCall::NestedWrapper
        }
        (ResolvedCall::Unknown, _) | (_, ResolvedCall::Unknown) => ResolvedCall::Unknown,
        (ResolvedCall::TrackedMacro, _) | (_, ResolvedCall::TrackedMacro) => {
            ResolvedCall::TrackedMacro
        }
        (ResolvedCall::ProvenBenign, ResolvedCall::ProvenBenign) => ResolvedCall::ProvenBenign,
    }
}

fn path_may_enter_cone(
    path: &MacroPath,
    crate_root: usize,
    files: &[MacroFileNode],
    local_imports: &[&MacroImport],
    cone_roots: &BTreeSet<usize>,
    exports: &HashMap<(usize, Vec<String>, String), SymbolTarget>,
) -> bool {
    let Some(first) = path.segments.first().map(String::as_str) else {
        return true;
    };
    if matches!(first, "std" | "core" | "alloc") {
        return false;
    }
    if matches!(first, "crate" | "$crate" | "self" | "super") {
        return true;
    }
    // Check direct dependency of crate_root.
    if let Some(target) = dep_target_for_ident(&files[crate_root], first) {
        return cone_roots.contains(&target);
    }
    // Check local import alias for `first`.
    if let Some(imp) = local_imports
        .iter()
        .find(|imp| imp.alias.as_deref() == Some(first))
    {
        if let Some(sym) = resolve_symbol_path(
            &imp.path,
            crate_root,
            files,
            local_imports,
            cone_roots,
            exports,
            &HashSet::new(),
        ) {
            return !matches!(sym, SymbolTarget::BenignMacro);
        }
        if imp
            .path
            .segments
            .first()
            .is_some_and(|s| matches!(s.as_str(), "std" | "core" | "alloc"))
        {
            return false;
        }
        if let Some(head) = imp.path.segments.first()
            && let Some(target) = dep_target_for_ident(&files[crate_root], head)
        {
            return cone_roots.contains(&target);
        }
        // Third-party crate not in workspace deps cannot be in the first-party cone.
        if !imp
            .path
            .segments
            .first()
            .is_some_and(|s| matches!(s.as_str(), "crate" | "$crate" | "self" | "super"))
        {
            return false;
        }
        return true;
    }
    // If `first` is not a workspace dep of `crate_root` and not
    // `crate`/`self`/`super`, check whether it could be a local submodule name
    // vs an external third-party crate: if `crate_root` has no local submodule
    // named `first`, it's a third-party crate outside the first-party
    // dependency cone.
    files[crate_root].mod_children.iter().any(|&c| {
        files.get(c).is_some_and(|cf| {
            Path::new(&cf.path)
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem == first)
                || cf.path.ends_with(&format!("/{first}/mod.rs"))
        })
    })
}

fn resolve_symbol_path(
    path: &MacroPath,
    crate_root: usize,
    files: &[MacroFileNode],
    local_imports: &[&MacroImport],
    cone_roots: &BTreeSet<usize>,
    exports: &HashMap<(usize, Vec<String>, String), SymbolTarget>,
    opaque_crates: &HashSet<usize>,
) -> Option<SymbolTarget> {
    resolve_symbol_path_depth(
        path,
        crate_root,
        files,
        local_imports,
        cone_roots,
        exports,
        opaque_crates,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_symbol_path_depth(
    path: &MacroPath,
    crate_root: usize,
    files: &[MacroFileNode],
    local_imports: &[&MacroImport],
    cone_roots: &BTreeSet<usize>,
    exports: &HashMap<(usize, Vec<String>, String), SymbolTarget>,
    opaque_crates: &HashSet<usize>,
    depth: usize,
) -> Option<SymbolTarget> {
    if depth > 8 || path.segments.is_empty() {
        return None;
    }
    let first = path.segments[0].as_str();
    let rest = &path.segments[1..];

    let start_crate = if matches!(first, "crate" | "$crate") {
        Some(crate_root)
    } else if let Some(target) = dep_target_for_ident(&files[crate_root], first) {
        Some(target)
    } else if !path.leading_colon
        && let Some(imp) = local_imports
            .iter()
            .find(|imp| imp.alias.as_deref() == Some(first))
    {
        let mut combined = imp.path.clone();
        combined.segments.extend(rest.iter().cloned());
        return resolve_symbol_path_depth(
            &combined,
            crate_root,
            files,
            local_imports,
            cone_roots,
            exports,
            opaque_crates,
            depth + 1,
        );
    } else {
        None
    };

    let mut cur_crate = start_crate?;
    if !cone_roots.contains(&cur_crate) {
        return None;
    }
    if rest.is_empty() {
        return Some(SymbolTarget::CrateAlias(cur_crate));
    }

    let mut mod_prefix: Vec<String> = Vec::new();
    for (idx, seg) in rest.iter().enumerate() {
        let is_last = idx + 1 == rest.len();
        if let Some(&sym) = exports.get(&(cur_crate, mod_prefix.clone(), seg.clone())) {
            match sym {
                SymbolTarget::CrateAlias(next_crate) => {
                    cur_crate = next_crate;
                    mod_prefix.clear();
                    if is_last {
                        return Some(SymbolTarget::CrateAlias(cur_crate));
                    }
                    continue;
                }
                other if is_last => return Some(other),
                _ => return Some(SymbolTarget::Opaque),
            }
        }
        if opaque_crates.contains(&cur_crate) {
            return Some(SymbolTarget::Opaque);
        }
        if is_last {
            return None;
        }
        mod_prefix.push(seg.clone());
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn resolve_macro_call(
    path: &MacroPath,
    def_idx: usize,
    def_name: &str,
    crate_root: usize,
    crate_lib: usize,
    files: &[MacroFileNode],
    local_imports: &[&MacroImport],
    defs_by_file: &[Vec<&MacroDef>],
    crate_files: &HashMap<usize, Vec<usize>>,
    cone_roots: &BTreeSet<usize>,
    exports: &HashMap<(usize, Vec<String>, String), SymbolTarget>,
    opaque_crates: &HashSet<usize>,
) -> ResolvedCall {
    let Some(first) = path.segments.first().map(String::as_str) else {
        return ResolvedCall::Unknown;
    };

    // 1. Standard library prefix is always outside the first-party cone.
    if matches!(first, "std" | "core" | "alloc") {
        return ResolvedCall::ProvenBenign;
    }

    // 2. Try resolving via crate deps / imports / exported symbol table.
    let lookup_root = if first == "$crate" {
        crate_lib
    } else {
        crate_root
    };
    if let Some(sym) = resolve_symbol_path(
        path,
        lookup_root,
        files,
        local_imports,
        cone_roots,
        exports,
        opaque_crates,
    ) {
        return match sym {
            SymbolTarget::TrackedMacro => ResolvedCall::TrackedMacro,
            SymbolTarget::NestedWrapper => ResolvedCall::NestedWrapper,
            SymbolTarget::BenignMacro => ResolvedCall::ProvenBenign,
            SymbolTarget::Opaque | SymbolTarget::CrateAlias(_) => ResolvedCall::Unknown,
        };
    }

    // 3. Qualified call `krate::...` where `krate` is proven outside `cone_roots`.
    if path.segments.len() >= 2 && !matches!(first, "crate" | "$crate" | "self" | "super") {
        // Explicit direct workspace dep outside the cone -> provably benign.
        if let Some(target) = dep_target_for_ident(&files[crate_root], first) {
            if !cone_roots.contains(&target) {
                return ResolvedCall::ProvenBenign;
            }
            return ResolvedCall::Unknown;
        }
        // Check if `first` was imported from outside the cone.
        if !path.leading_colon
            && let Some(imp) = local_imports
                .iter()
                .find(|imp| imp.alias.as_deref() == Some(first))
        {
            if !path_may_enter_cone(
                &imp.path,
                crate_root,
                files,
                local_imports,
                cone_roots,
                exports,
            ) {
                return ResolvedCall::ProvenBenign;
            }
            return ResolvedCall::Unknown;
        }
        // Not a workspace dep of `crate_root` and not a local module -> third-party
        // crate (cannot depend on first-party defining crate in Cargo's DAG).
        let has_local_mod = files[crate_root].mod_children.iter().any(|&c| {
            files.get(c).is_some_and(|cf| {
                Path::new(&cf.path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem == first)
                    || cf.path.ends_with(&format!("/{first}/mod.rs"))
            })
        });
        if !has_local_mod {
            return ResolvedCall::ProvenBenign;
        }
        return ResolvedCall::Unknown;
    }

    // 4. Unqualified call `foo!()`:
    if path.segments.len() == 1 && !path.leading_colon {
        // If imported from outside the cone (e.g. `use tracing::info; info!(...)`),
        // it cannot expand a macro in the cone.
        if let Some(imp) = local_imports
            .iter()
            .find(|imp| imp.alias.as_deref() == Some(first))
        {
            if !path_may_enter_cone(
                &imp.path,
                crate_root,
                files,
                local_imports,
                cone_roots,
                exports,
            ) {
                return ResolvedCall::ProvenBenign;
            }
            return ResolvedCall::Unknown;
        }
        // Check local `macro_rules! foo` defined in the same crate.
        if let Some(members) = crate_files.get(&crate_root) {
            let mut matched_tracked = false;
            let mut matched_local = false;
            let mut local_benign = true;
            for &m in members {
                for &d in &defs_by_file[m] {
                    if d.name == first {
                        if m == def_idx && d.name == def_name {
                            matched_tracked = true;
                        } else {
                            matched_local = true;
                            if !d.includes.is_empty()
                                || d.defines_nested_macro
                                || !d.body_calls.is_empty()
                            {
                                local_benign = false;
                            }
                        }
                    }
                }
            }
            if matched_tracked && !matched_local {
                return ResolvedCall::TrackedMacro;
            }
            if matched_local || matched_tracked {
                return if local_benign && !matched_tracked {
                    ResolvedCall::ProvenBenign
                } else {
                    ResolvedCall::NestedWrapper
                };
            }
        }
    }

    ResolvedCall::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macro_fact_round_trips() {
        let cases = vec![
            MacroFact::Scanned,
            MacroFact::Def(MacroDef {
                name: "register".into(),
                exported: true,
                local_inner_macros: true,
                includes: vec![
                    MacroInclude::Supported {
                        kind: IncludeKind::Include,
                        rel_path: "tests/test_config.trs".into(),
                        span: Span::new(10, 82),
                    },
                    MacroInclude::Unsupported {
                        span: Span::new(90, 120),
                        reason: UnsupportedInclude::CustomPath,
                    },
                ],
                body_calls: vec![MacroPath {
                    leading_colon: false,
                    segments: vec!["$crate".into(), "macro_provider".into(), "register".into()],
                }],
                defines_nested_macro: false,
            }),
            MacroFact::Call(MacroCall {
                path: MacroPath {
                    leading_colon: true,
                    segments: vec!["macro_provider".into(), "register".into()],
                },
                span: Span::new(0, 28),
            }),
            MacroFact::Import(MacroImport {
                path: MacroPath {
                    leading_colon: false,
                    segments: vec!["macro_provider".into(), "register".into()],
                },
                alias: Some("register_alias".into()),
                is_pub: true,
                in_mod: vec!["reexports".into()],
            }),
            MacroFact::Import(MacroImport {
                path: MacroPath {
                    leading_colon: false,
                    segments: vec!["macro_provider".into()],
                },
                alias: None,
                is_pub: false,
                in_mod: Vec::new(),
            }),
            MacroFact::MacroUseExtern {
                crate_name: Some("macro_provider".into()),
            },
            MacroFact::DirectManifestInclude {
                rel_path: "tests/test_config.trs".into(),
                span: Span::new(5, 40),
            },
        ];
        for fact in cases {
            let encoded = fact.encode();
            let decoded = MacroFact::decode(&encoded).expect("decode fact");
            assert_eq!(decoded, fact, "round-trip failed for `{encoded}`");
        }
    }

    #[test]
    fn normalize_package_rel_path_rejects_escapes() {
        assert_eq!(
            normalize_package_rel_path("/tests/test_config.trs"),
            Some("tests/test_config.trs".into())
        );
        assert_eq!(
            normalize_package_rel_path("./tests/sub/../test_config.trs"),
            Some("tests/test_config.trs".into())
        );
        assert_eq!(normalize_package_rel_path("/../outside.trs"), None);
        assert_eq!(normalize_package_rel_path("tests/../../outside.trs"), None);
        assert_eq!(normalize_package_rel_path("C:/abs/file.trs"), None);
        assert_eq!(normalize_package_rel_path(""), None);
    }
}
