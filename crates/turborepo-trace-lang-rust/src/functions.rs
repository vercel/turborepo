//! Refine a Cargo harness without executing the compiler or expanding macros.
//! The graph deliberately merges equal spellings: an ambiguous reference can
//! keep extra tests, but must never pick just one of several possible callees.
//! Raw identifiers (`r#ident`) normalize to their unrawed name for resolution
//! and out-of-line module paths, while test paths containing `r#` fail open
//! because `libtest`'s displayed test name depends on the crate edition.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Range,
};

use syn::{Attribute, Item, UseTree};

mod dispatch;

use crate::lexer::{Tok, TokKind, tokenize};

/// A module declaration whose source is in another file.
#[derive(Debug)]
pub struct Module {
    /// Conventional path components relative to this file's module directory.
    pub path: Vec<String>,
    /// Full module name relative to the harness root.
    pub name: String,
    /// Whether a `#[cfg(test)]` ancestor makes this module test-only.
    pub cfg_test: bool,
}

/// Only names that are safe to exclude across the entire Cargo invocation.
#[derive(Debug, Default)]
pub struct Selection {
    /// Names for `libtest --exact --skip=...`.
    pub skip: BTreeSet<String>,
    /// Complete names across sibling harnesses, if substring skips can be
    /// expanded.
    pub harness_names: Option<BTreeSet<String>>,
    /// Remaining tests by target source path, for trace reporting.
    pub selected: BTreeMap<String, Vec<String>>,
}

/// Proven-complete function analysis outcome for a single Cargo test target.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TargetOutcome {
    /// All libtest function names proven to exist in this target's harness.
    pub harness_names: BTreeSet<String>,
    /// Tests in this target that must run, sorted and deduplicated.
    pub selected: Vec<String>,
    /// Tests in this target proven safe to skip within this target alone.
    pub skip: BTreeSet<String>,
}

/// One invocation, including all harnesses that share its filter arguments.
#[derive(Default)]
pub struct Index {
    dispatch: dispatch::Sources,
    tokens: usize,
    callers: HashMap<String, Vec<String>>,
    definitions: HashSet<String>,
    calls: HashSet<String>,
    unresolved: HashSet<String>,
    changed: HashSet<String>,
    isolated_test: bool,
    isolated_target: Option<String>,
    fixture_reads: BTreeSet<u32>,
    fixture_functions: HashSet<String>,
    fixture_references: HashMap<String, HashSet<String>>,
    fixture_unsafe_references: HashMap<String, HashSet<String>>,
    alias_edges: HashMap<String, Vec<String>>,
    read_aliases: HashSet<String>,
    qualifier_aliases: HashSet<String>,
    process_aliases: HashSet<String>,
    opaque: HashSet<String>,
    trait_methods: HashSet<String>,
    has_trait_impl: bool,
    types: HashMap<String, TypeInfo>,
    tests: BTreeMap<String, Vec<(String, String)>>,
}

#[derive(Default)]
struct TypeInfo {
    external: bool,
    references: HashSet<String>,
}

struct Function {
    name: String,
    test: Option<String>,
    body: Range<usize>,
}

#[derive(Default)]
struct File {
    items: Vec<Item>,
    cfg_test: bool,
    local_trait: bool,
    functions: Vec<Function>,
    modules: Vec<Module>,
    local_imports: HashSet<usize>,
    trait_methods: HashSet<String>,
    has_trait_impl: bool,
    aliases: Vec<(String, String)>,
    alias_imports: Vec<(String, String)>,
    read_aliases: HashSet<String>,
    qualifier_aliases: HashSet<String>,
    process_aliases: HashSet<String>,
    source_reads: HashSet<String>,
    source_aliases: HashMap<String, String>,
    fixture_types: HashMap<String, String>,
    fixture_shadows: HashSet<String>,
    type_aliases: Vec<(String, HashSet<String>)>,
    imports: Vec<String>,
    types: Vec<(String, TypeInfo)>,
    tokens: Vec<Tok>,
}

fn source_read(word: &str) -> bool {
    matches!(
        word,
        "fs" | "fs_err"
            | "File"
            | "OpenOptions"
            | "Read"
            | "open"
            | "open_buffered"
            | "read"
            | "read_to_string"
            | "read_dir"
            | "read_to_end"
            | "read_exact"
            | "read_line"
            | "read_until"
            | "copy"
            | "hard_link"
            | "metadata"
    )
}

impl File {
    fn resolve_source_types(&mut self) {
        loop {
            let additions: Vec<(String, String)> = self
                .type_aliases
                .iter()
                .filter(|(name, _)| !self.source_reads.contains(name))
                .filter_map(|(name, references)| {
                    let reference = references
                        .iter()
                        .find(|r| source_read(r) || self.source_reads.contains(r.as_str()))?;
                    let canonical = if source_read(reference) {
                        reference.clone()
                    } else {
                        self.source_aliases
                            .get(reference)
                            .cloned()
                            .unwrap_or_else(|| reference.clone())
                    };
                    Some((name.clone(), canonical))
                })
                .collect();
            if additions.is_empty() {
                break;
            }
            for (name, canonical) in additions {
                self.source_reads.insert(name.clone());
                self.source_aliases.insert(name, canonical);
            }
        }
    }
    fn resolved_import(&self, path: &[String]) -> Option<String> {
        let mut first = path.first()?.as_str();
        for _ in 0..32 {
            let Some(next) = self.source_aliases.get(first) else {
                break;
            };
            if next == first {
                break;
            }
            first = next.as_str();
        }
        if path.len() == 1 {
            Some(first.to_owned())
        } else {
            path.last().cloned()
        }
    }

    fn note_source_import(&mut self, path: &[String], local: &str) {
        if local == "_" || local == "test" || builtin_macro(local) {
            return;
        }
        let Some(imported) = self.resolved_import(path) else {
            return;
        };
        if source_read(&imported) {
            self.source_reads.insert(local.to_owned());
            self.source_aliases.insert(local.to_owned(), imported);
        }
    }

    fn note_fixture_shadow(&mut self, name: &str) {
        self.fixture_shadows.insert(name.to_owned());
    }

    fn note_fixture_import(&mut self, path: &[String], local: &str) {
        if local == "_" || local == "test" || builtin_macro(local) {
            return;
        }
        if path
            .first()
            .is_some_and(|root| self.fixture_shadows.contains(root))
        {
            self.fixture_shadows.insert(local.to_owned());
            return;
        }
        let parts: Vec<&str> = path.iter().map(String::as_str).collect();
        let canonical = match parts.as_slice() {
            ["std" | "core", "path"] => "path",
            ["std" | "core", "path", "Path"] => "Path",
            ["std" | "core", "path", "PathBuf"] => "PathBuf",
            ["std" | "alloc", "string"] => "string",
            ["std" | "alloc", "string", "String"] => "String",
            ["std" | "core", "ffi"] => "ffi",
            ["std" | "core", "ffi", "OsString"] => "OsString",
            ["std" | "core", "str"] => "str",
            _ => {
                self.fixture_shadows.insert(local.to_owned());
                return;
            }
        };
        self.fixture_types
            .insert(local.to_owned(), canonical.to_owned());
    }

    fn resolve_source_read_aliases(&mut self) {
        let reads: Vec<(String, String)> = self
            .source_reads
            .iter()
            .map(|name| {
                let canonical = self
                    .source_aliases
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| name.clone());
                (name.clone(), canonical)
            })
            .collect();
        for (name, canonical) in reads {
            if is_read_qualifier(&canonical) {
                self.qualifier_aliases.insert(name);
            } else {
                self.read_aliases.insert(name);
            }
        }
    }
}

fn qualify(module: &str, name: &str) -> String {
    if module.is_empty() {
        name.to_owned()
    } else {
        format!("{module}::{name}")
    }
}

// A field initializer like `items: vec![]` has a single colon, not `::`.
fn qualified(tokens: &[Tok], index: usize) -> bool {
    index >= 2 && tokens[index - 2].is_punct(b':') && tokens[index - 1].is_punct(b':')
}

fn is_read_api(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "read_to_string"
            | "read_dir"
            | "read_to_end"
            | "read_exact"
            | "read_line"
            | "read_until"
            | "read_vectored"
            | "read_buf"
            | "copy"
            | "hard_link"
            | "metadata"
            | "symlink_metadata"
            | "canonicalize"
            | "read_link"
            | "try_exists"
            | "exists"
            | "is_file"
            | "is_dir"
            | "file_type"
            | "permissions"
            | "open"
            | "open_buffered"
    )
}

fn is_read_qualifier(name: &str) -> bool {
    matches!(
        name,
        "fs" | "fs_err" | "File" | "OpenOptions" | "Read" | "BufRead" | "BufReader" | "io"
    )
}

fn is_process_api(name: &str) -> bool {
    matches!(
        name,
        "Command"
            | "CommandExt"
            | "process"
            | "current_exe"
            | "new"
            | "spawn"
            | "status"
            | "output"
            | "exec"
            | "execv"
            | "execvp"
            | "execve"
            | "exit"
            | "abort"
    )
}

fn is_ident_token(token: &Tok) -> bool {
    matches!(token.kind, TokKind::Ident | TokKind::RawIdent)
}

pub(super) fn ident_name(ident: &syn::Ident) -> String {
    let raw = ident.to_string();
    raw.strip_prefix("r#").map(str::to_owned).unwrap_or(raw)
}

pub(super) fn path_is_ident(path: &syn::Path, name: &str) -> bool {
    path.get_ident().is_some_and(|ident| {
        let raw = ident.to_string();
        raw.strip_prefix("r#").unwrap_or(&raw) == name
    })
}

fn token_word<'a>(token: &Tok, bytes: &'a [u8]) -> Option<&'a str> {
    std::str::from_utf8(token.bytes(bytes)).ok()
}

fn fixture_builtin_macro_bang(body: &[Tok], bang: usize, bytes: &[u8]) -> bool {
    let Some(word) = bang
        .checked_sub(1)
        .and_then(|index| body.get(index))
        .filter(|token| is_ident_token(token))
        .and_then(|token| token_word(token, bytes))
    else {
        return false;
    };
    if !matches!(
        word,
        "assert"
            | "assert_eq"
            | "assert_ne"
            | "matches"
            | "debug_assert"
            | "debug_assert_eq"
            | "debug_assert_ne"
            | "env"
    ) {
        return false;
    }
    !body.iter().any(|token| {
        matches!(token.kind, TokKind::Str(_))
            && (token.bytes(bytes).contains(&b'{') || token.bytes(bytes).contains(&b'}'))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FixtureValue {
    Path,
    PathBuf,
    OptionPath,
    String,
    OptionString,
    ResultString,
    ResultBytes,
    Bytes,
    Other,
}

fn fixture_method_result(receiver: FixtureValue, method: &str) -> Option<FixtureValue> {
    match receiver {
        FixtureValue::Path => match method {
            "join" | "with_file_name" | "with_extension" => Some(FixtureValue::PathBuf),
            "parent" => Some(FixtureValue::OptionPath),
            "to_path_buf" => Some(FixtureValue::PathBuf),
            "to_str" => Some(FixtureValue::OptionString),
            "to_string_lossy" => Some(FixtureValue::String),
            "file_name" | "file_stem" | "extension" | "display" | "components" | "ancestors"
            | "as_os_str" => Some(FixtureValue::Other),
            _ => None,
        },
        FixtureValue::PathBuf => None,
        FixtureValue::OptionPath => match method {
            "unwrap" | "expect" => Some(FixtureValue::Path),
            _ => None,
        },
        FixtureValue::String => None,
        FixtureValue::ResultString => match method {
            "unwrap" | "expect" => Some(FixtureValue::String),
            "ok" => Some(FixtureValue::OptionString),
            _ => None,
        },
        FixtureValue::OptionString => match method {
            "unwrap" | "expect" => Some(FixtureValue::String),
            _ => None,
        },
        FixtureValue::ResultBytes => match method {
            "unwrap" | "expect" => Some(FixtureValue::Bytes),
            _ => None,
        },
        FixtureValue::Bytes | FixtureValue::Other => None,
    }
}

fn fixture_method_value(
    body: &[Tok],
    dot: usize,
    bytes: &[u8],
    fixture_reads: &BTreeSet<u32>,
    fixture_types: &HashMap<String, String>,
    fixture_shadows: &HashSet<String>,
) -> Option<FixtureValue> {
    if dot == 0 {
        return None;
    }
    let method = body.get(dot + 1)?;
    if !is_ident_token(method) {
        return None;
    }
    let word = token_word(method, bytes)?;
    let receiver = fixture_expression_value(
        body,
        dot - 1,
        bytes,
        fixture_reads,
        fixture_types,
        fixture_shadows,
    )?;
    fixture_method_result(receiver, word)
}

fn fixture_method_safe_at(
    body: &[Tok],
    dot: usize,
    bytes: &[u8],
    fixture_reads: &BTreeSet<u32>,
    fixture_types: &HashMap<String, String>,
    fixture_shadows: &HashSet<String>,
) -> bool {
    fixture_method_value(
        body,
        dot,
        bytes,
        fixture_reads,
        fixture_types,
        fixture_shadows,
    )
    .is_some()
}

fn fixture_std_name(word: &str) -> bool {
    matches!(
        word,
        "std"
            | "core"
            | "alloc"
            | "path"
            | "ffi"
            | "string"
            | "str"
            | "Path"
            | "PathBuf"
            | "String"
            | "OsString"
            | "env"
    )
}

fn fixture_path_segment(
    word: &str,
    body: &[Tok],
    index: usize,
    fixture_types: &HashMap<String, String>,
    fixture_shadows: &HashSet<String>,
) -> bool {
    let qualified = index >= 2 && body[index - 1].is_punct(b':') && body[index - 2].is_punct(b':');
    ((qualified || !fixture_shadows.contains(word))
        && matches!(
            word,
            "std"
                | "core"
                | "alloc"
                | "path"
                | "ffi"
                | "string"
                | "str"
                | "Path"
                | "PathBuf"
                | "String"
                | "OsString"
                | "env"
        )
        || fixture_types.contains_key(word))
        && body.get(index + 1).is_some_and(|t| t.is_punct(b':'))
        && body.get(index + 2).is_some_and(|t| t.is_punct(b':'))
}

fn fixture_constructor_value(
    word: &str,
    body: &[Tok],
    bytes: &[u8],
    index: usize,
    fixture_types: &HashMap<String, String>,
    fixture_shadows: &HashSet<String>,
) -> Option<FixtureValue> {
    if !fixture_path_constructor(word, body, bytes, index, fixture_types, fixture_shadows) {
        return None;
    }
    let owner = token_word(&body[index - 3], bytes)?;
    let canonical = fixture_types
        .get(owner)
        .map(String::as_str)
        .unwrap_or(owner);
    match (word, canonical) {
        ("new", "Path") => Some(FixtureValue::Path),
        ("new", "PathBuf") => Some(FixtureValue::PathBuf),
        ("new", "String") => Some(FixtureValue::String),
        ("from_utf8", "String") | ("from_utf8", "str") => Some(FixtureValue::ResultString),
        _ => None,
    }
}

fn fixture_constructor(word: &str, owner: &str) -> bool {
    match word {
        "new" => matches!(owner, "Path" | "PathBuf" | "String" | "OsString"),
        "from_utf8" => matches!(owner, "String" | "str"),
        _ => false,
    }
}

fn fixture_path_constructor(
    word: &str,
    body: &[Tok],
    bytes: &[u8],
    index: usize,
    fixture_types: &HashMap<String, String>,
    fixture_shadows: &HashSet<String>,
) -> bool {
    if index < 3
        || !body[index - 1].is_punct(b':')
        || !body[index - 2].is_punct(b':')
        || !is_ident_token(&body[index - 3])
    {
        return false;
    }
    let Some(owner) = token_word(&body[index - 3], bytes) else {
        return false;
    };
    let canonical = fixture_types
        .get(owner)
        .map(String::as_str)
        .unwrap_or(owner);
    if !fixture_constructor(word, canonical) {
        return false;
    }
    let mut segments = Vec::new();
    let mut cursor = index - 3;
    while cursor >= 3
        && body[cursor - 1].is_punct(b':')
        && body[cursor - 2].is_punct(b':')
        && is_ident_token(&body[cursor - 3])
    {
        let Some(segment) = token_word(&body[cursor - 3], bytes) else {
            return false;
        };
        segments.push(segment);
        cursor -= 3;
    }
    segments.reverse();
    let known_owner = fixture_types
        .get(owner)
        .is_some_and(|canonical_type| canonical_type == canonical);
    let known_module = |module: &str| {
        segments.len() == 1
            && fixture_types
                .get(segments[0])
                .is_some_and(|canonical_module| canonical_module == module)
    };
    // A local import or type can shadow a standard-library root; only an
    // unshadowed root may authorize a fixture constructor.
    let segments_unshadowed = segments
        .first()
        .is_none_or(|root| !fixture_shadows.contains(*root));
    match canonical {
        "Path" | "PathBuf" => {
            segments_unshadowed
                && (segments == ["std", "path"]
                    || segments == ["core", "path"]
                    || known_module("path"))
                || (segments.is_empty() && known_owner)
        }
        "String" => {
            segments_unshadowed
                && (segments == ["std", "string"]
                    || segments == ["alloc", "string"]
                    || known_module("string"))
                || (segments.is_empty() && known_owner)
        }
        "OsString" => {
            segments_unshadowed
                && (segments == ["std", "ffi"]
                    || segments == ["core", "ffi"]
                    || known_module("ffi"))
                || (segments.is_empty() && known_owner)
        }
        "str" => {
            segments_unshadowed
                && (segments == ["std", "str"]
                    || segments == ["core", "str"]
                    || known_module("str"))
                || (segments.is_empty() && known_owner)
        }
        _ => false,
    }
}

fn fixture_expression_value(
    body: &[Tok],
    end: usize,
    bytes: &[u8],
    fixture_reads: &BTreeSet<u32>,
    fixture_types: &HashMap<String, String>,
    fixture_shadows: &HashSet<String>,
) -> Option<FixtureValue> {
    let token = body.get(end)?;
    if !token.is_punct(b')') {
        return None;
    }
    let mut depth = 0usize;
    let mut open = None;
    let mut cursor = end + 1;
    while cursor > 0 {
        cursor -= 1;
        if body[cursor].is_punct(b')') {
            depth += 1;
        } else if body[cursor].is_punct(b'(') {
            if depth == 0 {
                return None;
            }
            depth -= 1;
            if depth == 0 {
                open = Some(cursor);
                break;
            }
        }
    }
    let open = open?;
    if open == 0 {
        return None;
    }
    let before = open - 1;
    if body[before].is_punct(b'!') {
        return (before > 0
            && is_ident_token(&body[before - 1])
            && token_word(&body[before - 1], bytes) == Some("env"))
            .then_some(FixtureValue::String);
    }
    if !is_ident_token(&body[before]) {
        return None;
    }
    let word = token_word(&body[before], bytes)?;
    if fixture_reads.contains(&body[before].start) {
        return Some(if word == "read" {
            FixtureValue::ResultBytes
        } else {
            FixtureValue::ResultString
        });
    }
    if let Some(value) =
        fixture_constructor_value(word, body, bytes, before, fixture_types, fixture_shadows)
    {
        return Some(value);
    }
    if before >= 2 && body[before - 1].is_punct(b'.') {
        let receiver = fixture_expression_value(
            body,
            before - 2,
            bytes,
            fixture_reads,
            fixture_types,
            fixture_shadows,
        )?;
        return fixture_method_result(receiver, word);
    }
    None
}

#[derive(Clone, Copy)]
enum AliasKind {
    Read,
    Qualifier,
    Process,
}

fn builtin_macro(word: &str) -> bool {
    matches!(
        word,
        "assert"
            | "assert_eq"
            | "assert_ne"
            | "matches"
            | "debug_assert"
            | "debug_assert_eq"
            | "debug_assert_ne"
            | "vec"
            | "format"
            | "env"
            | "panic"
    )
}

// Only keywords reserved in every supported Rust edition may be skipped as
// macro names. Edition-dependent spellings such as `gen`, `async`, `await`,
// `dyn` and `try` can be valid macros in another edition.
fn keyword(word: &str) -> bool {
    matches!(
        word,
        "as" | "break"
            | "const"
            | "continue"
            | "crate"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "macro"
            | "override"
            | "priv"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
    )
}

fn item_keyword(word: &str) -> bool {
    matches!(
        word,
        "impl"
            | "trait"
            | "struct"
            | "enum"
            | "union"
            | "mod"
            | "use"
            | "macro_rules"
            | "fn"
            | "const"
            | "static"
            | "type"
            | "extern"
            | "unsafe"
    )
}

fn type_position_keyword(tokens: &[Tok], index: usize, word: &str, src: &[u8]) -> bool {
    let prev = index.checked_sub(1).and_then(|i| tokens.get(i));
    let next = tokens.get(index + 1);
    match word {
        // `impl Trait` in argument, return, generic and reference positions.
        "impl" => prev.is_some_and(|t| {
            matches!(
                t.kind,
                TokKind::Punct(b':' | b'<' | b',' | b'&' | b'(' | b'+' | b'=' | b'>' | b'|')
            ) || (match t.kind {
                TokKind::Lifetime => true,
                TokKind::Ident => !["unsafe", "pub", "extern", "default", "trait"]
                    .iter()
                    .any(|word| t.is_ident(src, word)),
                _ => false,
            })
        }),
        // `fn()` pointer types, distinct from `fn name(...)` items.
        "fn" => next.is_some_and(|t| t.is_punct(b'(')),
        // `const N: usize` generic parameters follow `<` or `,`; `*const T`
        // and `const fn` are type/qualifier positions, not const items.
        "const" => {
            prev.is_some_and(|t| matches!(t.kind, TokKind::Punct(b'<' | b',' | b'*')))
                || next.is_some_and(|t| {
                    t.is_ident(src, "fn") || t.is_ident(src, "unsafe") || t.is_ident(src, "extern")
                })
        }
        // `'static` is a lifetime, not a static item declaration.
        "static" => prev.is_some_and(|t| t.is_punct(b'\'') || t.bytes(src).starts_with(b"'")),
        "unsafe" => next.is_some_and(|t| t.is_ident(src, "fn") || t.is_ident(src, "extern")),
        "extern" => {
            next.is_some_and(|t| t.is_ident(src, "fn"))
                || (next.is_some_and(|t| matches!(t.kind, TokKind::Str(_)))
                    && tokens.get(index + 2).is_some_and(|t| t.is_ident(src, "fn")))
        }
        _ => false,
    }
}

fn collect_item_starts(items: &[Item], starts: &mut HashSet<usize>) {
    for item in items {
        match item {
            Item::Fn(f) => {
                starts.insert(f.sig.fn_token.span.byte_range().start);
            }
            Item::Mod(m) => {
                starts.insert(m.mod_token.span.byte_range().start);
                if let Some((_, content)) = &m.content {
                    collect_item_starts(content, starts);
                }
            }
            Item::Impl(i) => {
                starts.insert(i.impl_token.span.byte_range().start);
                for item in &i.items {
                    if let syn::ImplItem::Fn(f) = item {
                        starts.insert(f.sig.fn_token.span.byte_range().start);
                    }
                }
            }
            Item::Trait(t) => {
                starts.insert(t.trait_token.span.byte_range().start);
                for item in &t.items {
                    if let syn::TraitItem::Fn(f) = item {
                        starts.insert(f.sig.fn_token.span.byte_range().start);
                    }
                }
            }
            Item::Struct(s) => {
                starts.insert(s.struct_token.span.byte_range().start);
            }
            Item::Enum(e) => {
                starts.insert(e.enum_token.span.byte_range().start);
            }
            Item::Union(u) => {
                starts.insert(u.union_token.span.byte_range().start);
            }
            Item::Use(u) => {
                starts.insert(u.use_token.span.byte_range().start);
            }
            Item::ExternCrate(e) => {
                starts.insert(e.extern_token.span.byte_range().start);
            }
            Item::Const(c) => {
                starts.insert(c.const_token.span.byte_range().start);
            }
            Item::Static(s) => {
                starts.insert(s.static_token.span.byte_range().start);
            }
            Item::Type(t) => {
                starts.insert(t.type_token.span.byte_range().start);
            }
            _ => {}
        }
    }
}

fn is_macro_bang(tokens: &[Tok], bang: usize, src: &[u8]) -> bool {
    let Some(prev) = bang.checked_sub(1).and_then(|index| tokens.get(index)) else {
        return false;
    };
    let is_macro_name = match prev.kind {
        TokKind::Ident => std::str::from_utf8(prev.bytes(src)).is_ok_and(|word| !keyword(word)),
        TokKind::RawIdent => true,
        _ => false,
    };
    is_macro_name
        && tokens
            .get(bang + 1)
            .is_some_and(|t| matches!(t.kind, TokKind::Punct(b'(' | b'[' | b'{')))
}

fn primitive(word: &str) -> bool {
    matches!(
        word,
        "bool"
            | "char"
            | "str"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "f32"
            | "f64"
    )
}

fn benign_container(word: &str) -> bool {
    primitive(word)
        || matches!(
            word,
            "Vec"
                | "Option"
                | "Result"
                | "String"
                | "Box"
                | "BTreeMap"
                | "BTreeSet"
                | "HashMap"
                | "HashSet"
        )
}

fn collect_generics(generics: &syn::Generics, info: &mut TypeInfo, names: &mut HashSet<String>) {
    for param in &generics.params {
        match param {
            syn::GenericParam::Type(param) => {
                names.insert(ident_name(&param.ident));
                if let Some(default) = &param.default {
                    collect_type(default, info, names);
                }
            }
            syn::GenericParam::Const(param) => {
                names.insert(ident_name(&param.ident));
                if let Some(default) = &param.default
                    && !matches!(default, syn::Expr::Lit(_))
                {
                    info.external = true;
                }
            }
            syn::GenericParam::Lifetime(param) => {
                names.insert(ident_name(&param.lifetime.ident));
            }
        }
    }
}

fn collect_bounds(
    bounds: &syn::punctuated::Punctuated<syn::TypeParamBound, syn::token::Plus>,
    info: &mut TypeInfo,
    generics: &HashSet<String>,
) {
    for bound in bounds {
        match bound {
            syn::TypeParamBound::Trait(bound) => collect_path(&bound.path, info, generics),
            syn::TypeParamBound::Lifetime(_) => {}
            _ => info.external = true,
        }
    }
}

fn collect_path(path: &syn::Path, info: &mut TypeInfo, generics: &HashSet<String>) {
    if path.leading_colon.is_some()
        || (path.segments.len() > 1
            && path.segments.first().is_some_and(|segment| {
                !matches!(
                    segment.ident.to_string().as_str(),
                    "crate" | "self" | "Self" | "super"
                )
            }))
    {
        info.external = true;
    }
    for segment in &path.segments {
        let raw = segment.ident.to_string();
        let ident = ident_name(&segment.ident);
        if !matches!(raw.as_str(), "crate" | "self" | "Self" | "super")
            && !generics.contains(&ident)
        {
            info.references.insert(ident);
        }
        match &segment.arguments {
            syn::PathArguments::None => {}
            syn::PathArguments::AngleBracketed(arguments) => {
                for argument in &arguments.args {
                    match argument {
                        syn::GenericArgument::Lifetime(_) => {}
                        syn::GenericArgument::Type(ty) => collect_type(ty, info, generics),
                        syn::GenericArgument::AssocType(assoc) => {
                            collect_type(&assoc.ty, info, generics);
                            if assoc.generics.is_some() {
                                info.external = true;
                            }
                        }
                        syn::GenericArgument::Const(expr) => {
                            if !matches!(expr, syn::Expr::Lit(_)) {
                                info.external = true;
                            }
                        }
                        _ => info.external = true,
                    }
                }
            }
            syn::PathArguments::Parenthesized(arguments) => {
                for input in &arguments.inputs {
                    collect_type(input, info, generics);
                }
                if let syn::ReturnType::Type(_, output) = &arguments.output {
                    collect_type(output, info, generics);
                }
            }
        }
    }
}

fn collect_type(ty: &syn::Type, info: &mut TypeInfo, generics: &HashSet<String>) {
    match ty {
        syn::Type::Array(array) => collect_type(&array.elem, info, generics),
        syn::Type::BareFn(bare) => {
            for input in &bare.inputs {
                collect_type(&input.ty, info, generics);
            }
            if let syn::ReturnType::Type(_, output) = &bare.output {
                collect_type(output, info, generics);
            }
        }
        syn::Type::Group(group) => collect_type(&group.elem, info, generics),
        syn::Type::ImplTrait(imp) => collect_bounds(&imp.bounds, info, generics),
        syn::Type::Infer(_) | syn::Type::Never(_) => {}
        syn::Type::Paren(paren) => collect_type(&paren.elem, info, generics),
        syn::Type::Path(path) => {
            if path.qself.is_some() {
                info.external = true;
            }
            collect_path(&path.path, info, generics);
        }
        syn::Type::Ptr(ptr) => collect_type(&ptr.elem, info, generics),
        syn::Type::Reference(reference) => collect_type(&reference.elem, info, generics),
        syn::Type::Slice(slice) => collect_type(&slice.elem, info, generics),
        syn::Type::TraitObject(object) => collect_bounds(&object.bounds, info, generics),
        syn::Type::Tuple(tuple) => {
            for elem in &tuple.elems {
                collect_type(elem, info, generics);
            }
        }
        syn::Type::Macro(_) | syn::Type::Verbatim(_) => info.external = true,
        _ => info.external = true,
    }
}

pub(super) fn has_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        path_is_ident(attr.path(), "cfg")
            && attr
                .parse_args::<syn::Ident>()
                .is_ok_and(|ident| ident_name(&ident) == "test")
    })
}

fn ordinary(attrs: &[Attribute]) -> Option<()> {
    attrs
        .iter()
        .all(|a| {
            if path_is_ident(a.path(), "cfg_attr") {
                // Only lint allowances, never conditional code generation.
                type Args = syn::punctuated::Punctuated<syn::Meta, syn::Token![,]>;
                let Ok(args) = a.parse_args_with(Args::parse_terminated) else {
                    return false;
                };
                let mut args = args.iter();
                return matches!(args.next(), Some(syn::Meta::Path(path)) if path_is_ident(path, "test"))
                    && args.len() > 0
                    && args.all(
                        |arg| matches!(arg, syn::Meta::List(list) if path_is_ident(&list.path, "allow")),
                    );
            }
            if path_is_ident(a.path(), "cfg") {
                return a
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|ident| ident_name(&ident) == "test");
            }
            [
                "test",
                "ignore",
                "should_panic",
                "inline",
                "allow",
                "warn",
                "deny",
                "forbid",
                "doc",
                "must_use",
                "cold",
            ]
            .iter()
            .any(|key| path_is_ident(a.path(), key))
        })
        .then_some(())
}

impl File {
    fn parse(text: &str, module: &str) -> Option<Self> {
        Self::parse_with_cfg_test(text, module, false)
    }

    fn parse_with_cfg_test(text: &str, module: &str, cfg_test: bool) -> Option<Self> {
        if text.len() > 512 * 1024 {
            return None;
        }
        let mut file = Self::default();
        let mut issues = Vec::new();
        tokenize(text.as_bytes(), &mut file.tokens, &mut issues);
        if !issues.is_empty() || text.starts_with('\u{feff}') || file.tokens.len() > 65_536 {
            return None;
        }
        // Bound parser recursion before constructing the syntax tree. In
        // particular, a long chain of operators need not have nested braces.
        let mut depth = 0_usize;
        let mut run = 0;
        for token in &file.tokens {
            // Bound identifier length and reject non-ASCII spellings rather than
            // guess at rustc's Unicode normalization.
            if is_ident_token(token)
                && (token.bytes(text.as_bytes()).len() > 256
                    || !token.bytes(text.as_bytes()).is_ascii())
            {
                return None;
            }
            match token.kind {
                TokKind::Punct(b'(' | b'[' | b'{') => depth += 1,
                TokKind::Punct(b')' | b']' | b'}') => depth = depth.checked_sub(1)?,
                _ => {}
            }
            run += 1;
            if token.is_punct(b';') || token.is_punct(b'}') {
                run = 0;
            }
            if depth > 48 || run > 512 {
                return None;
            }
        }
        let parsed = syn::parse_file(text).ok()?;
        if parsed.shebang.is_some() {
            return None;
        }
        let cfg_test = cfg_test || has_cfg_test(&parsed.attrs);
        file.cfg_test = cfg_test;
        let mut observer = false;
        crate::equivalent::observers(text.as_bytes(), &file.tokens, |_| observer = true);
        if observer {
            return None;
        }
        ordinary(&parsed.attrs)?;
        file.items(&parsed.items, module, &mut Vec::new(), cfg_test)?;
        file.resolve_source_types();
        file.resolve_imports();
        file.resolve_source_read_aliases();
        if ["std", "core", "alloc"]
            .iter()
            .any(|root| file.fixture_shadows.contains(*root))
        {
            file.fixture_types.clear();
        }
        let shadows: Vec<String> = file.fixture_shadows.iter().cloned().collect();
        for shadow in shadows {
            file.fixture_types.remove(&shadow);
        }
        // Items outside function bodies (for example in signature const
        // expressions) are not indexed, yet their implementations can run
        // implicitly. Only item declaration keywords at their real top-level
        // or module/impl/trait-method positions are allowed.
        let mut item_starts = HashSet::new();
        collect_item_starts(&parsed.items, &mut item_starts);
        // An impl nested in a block is visible outside that function. A
        // body edit could therefore affect callers with no reference to it.
        let mut functions = file.functions.iter().peekable();
        for (index, token) in file.tokens.iter().enumerate() {
            let offset = token.start as usize;
            while functions.peek().is_some_and(|f| f.body.end <= offset) {
                functions.next();
            }
            let in_body = functions.peek().is_some_and(|f| f.body.start <= offset);
            if in_body
                && (token.is_punct(b'#')
                    || (token.is_ident(text.as_bytes(), "use")
                        && !file.local_imports.contains(&offset))
                    || ["impl", "macro_rules", "unsafe"]
                        .iter()
                        .any(|word| token.is_ident(text.as_bytes(), word)))
            {
                return None;
            }
            if !in_body && matches!(token.kind, TokKind::Ident) {
                let word = std::str::from_utf8(token.bytes(text.as_bytes())).ok()?;
                if item_keyword(word)
                    && !item_starts.contains(&offset)
                    && !type_position_keyword(&file.tokens, index, word, text.as_bytes())
                {
                    return None;
                }
            }
            if is_ident_token(token)
                && file.tokens.get(index + 1).is_some_and(|t| t.is_punct(b'!'))
                && file
                    .tokens
                    .get(index + 2)
                    .is_some_and(|t| matches!(t.kind, TokKind::Punct(b'(' | b'[' | b'{')))
            {
                let word = std::str::from_utf8(token.bytes(text.as_bytes())).ok()?;
                // A macro invocation is an identifier followed by `!` and a
                // delimited token tree. Keywords can precede unary negation
                // (`if !(flag)`), which is not a macro call, whereas a raw
                // identifier is never a keyword (`r#match!()` is a macro).
                if matches!(token.kind, TokKind::Ident) && keyword(word) {
                    continue;
                }
                // Macros outside indexed function bodies (signatures, const
                // generics, array type expressions, attributes) can read source
                // bytes without entering the dependency graph.
                if !in_body {
                    return None;
                }
                // An opaque macro can expand to a non-local implementation or
                // otherwise reference code outside this function. Without
                // expanding it, no exact test exclusion is safe.
                if !builtin_macro(word) || qualified(&file.tokens, index) {
                    return None;
                }
            }
        }
        file.items = parsed.items;
        Some(file)
    }

    fn items(
        &mut self,
        items: &[Item],
        module: &str,
        path: &mut Vec<String>,
        cfg_test: bool,
    ) -> Option<()> {
        for item in items {
            match item {
                // Local trait declarations require a closed dispatch analysis.
                Item::Trait(t) => {
                    self.local_trait = true;
                    for member in &t.items {
                        if let syn::TraitItem::Fn(f) = member
                            && let Some(block) = &f.default
                        {
                            self.function(&f.sig, &f.attrs, block, module)?;
                        }
                    }
                }
                Item::Fn(f) => {
                    self.note_fixture_shadow(&ident_name(&f.sig.ident));
                    self.function(&f.sig, &f.attrs, &f.block, module)?;
                }
                Item::Use(u) => {
                    ordinary(&u.attrs)?;
                    // A wildcard from an unknown module could shadow an
                    // assertion macro or the built-in test attribute.
                    if !matches!(&u.tree, UseTree::Path(path) if path.ident == "super" && matches!(*path.tree,UseTree::Glob(_)))
                    {
                        self.import(&u.tree)?;
                    }
                }
                Item::Mod(m) => {
                    ordinary(&m.attrs)?;
                    let part = ident_name(&m.ident);
                    let raw_part = m.ident.to_string();
                    self.note_fixture_shadow(&part);
                    // Preserve raw `r#` on test module paths so libtest's
                    // edition-dependent spelling fails open if tests live inside.
                    let name = qualify(module, &raw_part);
                    let cfg_test = cfg_test || has_cfg_test(&m.attrs);
                    path.push(part);
                    if let Some((_, content)) = &m.content {
                        self.items(content, &name, path, cfg_test)?;
                    } else {
                        self.modules.push(Module {
                            path: path.clone(),
                            name,
                            cfg_test,
                        });
                    }
                    path.pop();
                }
                Item::Impl(i) if i.unsafety.is_none() => {
                    ordinary(&i.attrs)?;
                    if i.trait_.is_some() {
                        // Trait implementations can introduce implicit calls
                        // (Drop, operators, default methods) that no lexical
                        // call site names. Retain the whole plan.
                        self.has_trait_impl = true;
                    }
                    for member in &i.items {
                        let syn::ImplItem::Fn(f) = member else {
                            return None;
                        };
                        if i.trait_.is_some() {
                            self.trait_methods.insert(ident_name(&f.sig.ident));
                        }
                        self.function(&f.sig, &f.attrs, &f.block, module)?;
                    }
                }
                // A literal fixture cannot hide a function pointer.
                Item::Const(c) if matches!(*c.expr, syn::Expr::Lit(_)) => ordinary(&c.attrs)?,
                Item::Struct(s) => {
                    ordinary(&s.attrs)?;
                    let name = ident_name(&s.ident);
                    self.note_fixture_shadow(&name);
                    let mut info = TypeInfo::default();
                    let mut generics = HashSet::new();
                    collect_generics(&s.generics, &mut info, &mut generics);
                    for field in s.fields.iter() {
                        collect_type(&field.ty, &mut info, &generics);
                    }
                    self.types.push((name, info));
                }
                Item::Enum(e) => {
                    ordinary(&e.attrs)?;
                    let name = ident_name(&e.ident);
                    self.note_fixture_shadow(&name);
                    let mut info = TypeInfo::default();
                    let mut generics = HashSet::new();
                    collect_generics(&e.generics, &mut info, &mut generics);
                    for variant in &e.variants {
                        if variant.discriminant.is_some() {
                            info.external = true;
                        }
                        for field in variant.fields.iter() {
                            collect_type(&field.ty, &mut info, &generics);
                        }
                    }
                    self.types.push((name, info));
                }
                Item::Type(t) => {
                    ordinary(&t.attrs)?;
                    let name = ident_name(&t.ident);
                    self.note_fixture_shadow(&name);
                    let mut info = TypeInfo::default();
                    let mut generics = HashSet::new();
                    collect_generics(&t.generics, &mut info, &mut generics);
                    collect_type(&t.ty, &mut info, &generics);
                    self.type_aliases
                        .push((name.clone(), info.references.clone()));
                    self.types.push((name, info));
                    self.resolve_source_types();
                }
                // Generated items, statics and non-literal constants may
                // reference functions without an ordinary call expression.
                _ => return None,
            }
        }
        Some(())
    }

    fn import(&mut self, tree: &UseTree) -> Option<()> {
        self.import_path(Vec::new(), tree)
    }

    fn import_path(&mut self, mut path: Vec<String>, tree: &UseTree) -> Option<()> {
        let name = match tree {
            UseTree::Rename(r) => {
                let imported = ident_name(&r.ident);
                let local = ident_name(&r.rename);
                self.aliases.push((imported.clone(), local.clone()));
                if r.ident == "self" {
                    if let Some(terminal) = path.last() {
                        self.alias_imports.push((terminal.clone(), local.clone()));
                    }
                    self.note_source_import(&path, &local);
                    self.note_fixture_import(&path, &local);
                } else {
                    path.push(imported.clone());
                    self.alias_imports.push((imported.clone(), local.clone()));
                    self.note_source_import(&path, &local);
                    self.note_fixture_import(&path, &local);
                }
                local
            }
            UseTree::Group(group) => {
                return group
                    .items
                    .iter()
                    .try_for_each(|t| self.import_path(path.clone(), t));
            }
            UseTree::Path(p) => {
                path.push(ident_name(&p.ident));
                return self.import_path(path, &p.tree);
            }
            UseTree::Glob(_) => return None,
            UseTree::Name(n) => {
                let imported = ident_name(&n.ident);
                if n.ident == "self" {
                    let local = path.last()?.clone();
                    self.alias_imports.push((local.clone(), local.clone()));
                    self.note_source_import(&path, &local);
                    self.note_fixture_import(&path, &local);
                    local
                } else {
                    path.push(imported.clone());
                    self.alias_imports
                        .push((imported.clone(), imported.clone()));
                    self.note_source_import(&path, &imported);
                    self.note_fixture_import(&path, &imported);
                    imported
                }
            }
        };
        if name == "test" || builtin_macro(&name) {
            return None;
        }
        self.imports.push(name);
        Some(())
    }

    fn resolve_imports(&mut self) {
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        for (terminal, local) in &self.alias_imports {
            if is_read_api(terminal) {
                self.read_aliases.insert(local.clone());
            }
            if is_read_qualifier(terminal) {
                self.qualifier_aliases.insert(local.clone());
            }
            if is_process_api(terminal) {
                self.process_aliases.insert(local.clone());
            }
            if terminal != local {
                edges
                    .entry(terminal.clone())
                    .or_default()
                    .push(local.clone());
            }
        }
        let mut pending: Vec<(String, AliasKind)> = self
            .read_aliases
            .iter()
            .map(|name| (name.clone(), AliasKind::Read))
            .chain(
                self.qualifier_aliases
                    .iter()
                    .map(|name| (name.clone(), AliasKind::Qualifier)),
            )
            .chain(
                self.process_aliases
                    .iter()
                    .map(|name| (name.clone(), AliasKind::Process)),
            )
            .collect();
        while let Some((source, kind)) = pending.pop() {
            let Some(targets) = edges.get(&source) else {
                continue;
            };
            for target in targets {
                let inserted = match kind {
                    AliasKind::Read => self.read_aliases.insert(target.clone()),
                    AliasKind::Qualifier => self.qualifier_aliases.insert(target.clone()),
                    AliasKind::Process => self.process_aliases.insert(target.clone()),
                };
                if inserted {
                    pending.push((target.clone(), kind));
                }
            }
        }
    }

    fn function(
        &mut self,
        sig: &syn::Signature,
        attrs: &[Attribute],
        block: &syn::Block,
        module: &str,
    ) -> Option<()> {
        ordinary(attrs)?;
        if sig.abi.is_some() || sig.unsafety.is_some() || sig.constness.is_some() {
            return None;
        }
        // Validate block imports just like module imports. Nested imports
        // not inspected here still cause the token scan to fall back.
        for stmt in &block.stmts {
            if let syn::Stmt::Item(item) = stmt {
                match item {
                    Item::Use(u) => {
                        ordinary(&u.attrs)?;
                        self.import(&u.tree)?;
                        self.local_imports
                            .insert(u.use_token.span.byte_range().start);
                    }
                    Item::Fn(f) => self.note_fixture_shadow(&ident_name(&f.sig.ident)),
                    Item::Struct(s) => self.note_fixture_shadow(&ident_name(&s.ident)),
                    Item::Enum(e) => self.note_fixture_shadow(&ident_name(&e.ident)),
                    Item::Type(t) => self.note_fixture_shadow(&ident_name(&t.ident)),
                    Item::Mod(m) => self.note_fixture_shadow(&ident_name(&m.ident)),
                    Item::Const(c) => self.note_fixture_shadow(&ident_name(&c.ident)),
                    Item::Static(s) => self.note_fixture_shadow(&ident_name(&s.ident)),
                    Item::Trait(t) => self.note_fixture_shadow(&ident_name(&t.ident)),
                    Item::ExternCrate(e) => {
                        self.note_fixture_shadow(&ident_name(&e.ident));
                        if let Some((_, rename)) = &e.rename {
                            self.note_fixture_shadow(&ident_name(rename));
                        }
                    }
                    _ => return None,
                }
            }
        }
        let name = ident_name(&sig.ident);
        let raw_name = sig.ident.to_string();
        let test = attrs
            .iter()
            .any(|a| path_is_ident(a.path(), "test"))
            .then(|| qualify(module, &raw_name));
        let span: proc_macro2::Span = block.brace_token.span.join();
        let body = span.byte_range();
        self.functions.push(Function { name, test, body });
        Some(())
    }

    fn changed(&self, text: &str, before: &str, module: &str) -> Option<Vec<&Function>> {
        let mut changed = Vec::new();
        let old = Self::parse(before, module)?;
        if old.functions.len() != self.functions.len() {
            return None;
        }
        let (mut a, mut b) = (0, 0);
        for (left, right) in old.functions.iter().zip(&self.functions) {
            if before.get(a..left.body.start)? != text.get(b..right.body.start)? {
                return None;
            }
            if before.get(left.body.clone())? != text.get(right.body.clone())? {
                changed.push(right);
            }
            (a, b) = (left.body.end, right.body.end);
        }
        (before.get(a..)? == text.get(b..)?).then_some(changed)
    }
}

/// Rust removes `#[test]` functions from the production build. Only
/// classify edits to their bodies, never attributes, signatures or helpers.
pub fn only_test_bodies_changed(before: &str, after: &str) -> bool {
    File::parse(after, "").is_some_and(|file| {
        !file.local_trait
            && file.changed(after, before, "").is_some_and(|changed| {
                !changed.is_empty() && changed.iter().all(|f| f.test.is_some())
            })
    })
}

impl Index {
    /// Only for a standalone test binary with no importers. External crates
    /// cannot refer to its test functions by a qualified or generic call.
    /// `fixture_reads` holds byte offsets of resolved reads in the root file.
    pub fn isolated_test(fixture_reads: BTreeSet<u32>) -> Self {
        Self {
            isolated_test: true,
            fixture_reads,
            ..Self::default()
        }
    }

    /// Variant of [`Self::isolated_test`] scoped to one harness root so
    /// dependency crate roots never match its byte offsets.
    pub fn isolated_test_target(target: &str, fixture_reads: BTreeSet<u32>) -> Self {
        Self {
            isolated_test: true,
            isolated_target: Some(target.into()),
            fixture_reads,
            ..Self::default()
        }
    }

    /// Cargo's extern names are scoped to the importing target. Never
    /// infer a binding from a package or directory spelling.
    pub fn add_dependency(&mut self, target: &str, name: &str, library: &str) {
        self.dispatch.dependency(target, name, library);
    }

    /// Add one harness module. Discard the entire index on `None`. If the
    /// module changed, `before` must be its contents from the same SCM base.
    pub fn add(
        &mut self,
        target: &str,
        module: &str,
        text: &str,
        before: Option<&str>,
    ) -> Option<Vec<Module>> {
        self.add_with_cfg_test(target, module, text, before, false)
    }

    /// Add a harness module whose declaration ancestry may be `#[cfg(test)]`.
    pub fn add_with_cfg_test(
        &mut self,
        target: &str,
        module: &str,
        text: &str,
        before: Option<&str>,
        cfg_test: bool,
    ) -> Option<Vec<Module>> {
        let file = File::parse_with_cfg_test(text, module, cfg_test)?;
        self.tokens += file.tokens.len();
        if self.tokens > 262_144 {
            return None;
        }
        let mut edits = HashSet::new();
        if let Some(old) = before {
            for function in file.changed(text, old, module)? {
                edits.insert(function.body.start);
                self.isolated_test &= function.test.is_some();
                self.changed.insert(function.name.clone());
            }
        }
        self.dispatch.add(
            target,
            module,
            file.items,
            edits,
            file.local_trait,
            file.cfg_test,
        );
        self.trait_methods.extend(file.trait_methods);
        self.has_trait_impl |= file.has_trait_impl;
        let fixture_types = file.fixture_types;
        let fixture_shadows = file.fixture_shadows;
        let local_imports = file.local_imports;
        for import in file.imports {
            if !fixture_types.contains_key(&import) {
                self.unresolved.insert(import);
            }
        }
        for (name, info) in file.types {
            if let Some(existing) = self.types.get_mut(&name) {
                existing.external = true;
                existing.references.extend(info.references);
            } else {
                self.types.insert(name, info);
            }
        }
        self.resolve_types();
        for (from, alias) in file.aliases {
            self.calls.insert(from.clone());
            if !self.definitions.insert(alias.clone()) {
                self.unresolved.insert(alias.clone());
            }
            self.callers.entry(from).or_default().push(alias);
        }
        let mut alias_seeds = Vec::new();
        for name in file.read_aliases {
            if self.read_aliases.insert(name.clone()) {
                alias_seeds.push((name, AliasKind::Read));
            }
        }
        for name in file.qualifier_aliases {
            if self.qualifier_aliases.insert(name.clone()) {
                alias_seeds.push((name, AliasKind::Qualifier));
            }
        }
        for name in file.process_aliases {
            if self.process_aliases.insert(name.clone()) {
                alias_seeds.push((name, AliasKind::Process));
            }
        }
        let mut new_edges = Vec::new();
        for (terminal, local) in file.alias_imports {
            if terminal != local {
                self.alias_edges
                    .entry(terminal.clone())
                    .or_default()
                    .push(local.clone());
                new_edges.push((terminal, local));
            }
        }
        self.propagate_import_aliases(&alias_seeds, &new_edges);
        let source_reads = file.source_reads;
        let bytes = text.as_bytes();
        let mut start = 0;
        for function in file.functions {
            let name = function.name;
            if !self.definitions.insert(name.clone()) {
                self.unresolved.insert(name.clone());
            }
            if let Some(test) = function.test {
                if !test.is_ascii() || test.contains('#') {
                    return None;
                }
                self.tests
                    .entry(target.into())
                    .or_default()
                    .push((test, name.clone()));
            }
            while file
                .tokens
                .get(start)
                .is_some_and(|t| (t.start as usize) < function.body.start)
            {
                start += 1;
            }
            let end = start
                + file.tokens[start..].partition_point(|t| (t.start as usize) < function.body.end);
            let body = &file.tokens[start..end];
            start = end;
            // Offsets belong to this harness root, never its submodules or
            // dependency crates.
            let fixture = self.isolated_test
                && module.is_empty()
                && self
                    .isolated_target
                    .as_deref()
                    .is_none_or(|isolated| isolated == target)
                && !body.iter().any(|t| t.is_ident(bytes, "mut"))
                && self
                    .fixture_reads
                    .range(function.body.start as u32..function.body.end as u32)
                    .next()
                    .is_some();
            if fixture {
                self.fixture_functions.insert(name.clone());
                for (index, token) in body.iter().enumerate() {
                    if !matches!(token.kind, TokKind::Ident) {
                        continue;
                    }
                    let Some(word) = token_word(token, bytes) else {
                        continue;
                    };
                    if !matches!(
                        word,
                        "extern"
                            | "struct"
                            | "enum"
                            | "type"
                            | "mod"
                            | "trait"
                            | "fn"
                            | "const"
                            | "static"
                            | "union"
                    ) {
                        continue;
                    }
                    for inner in &body[index + 1..body.len().min(index + 9)] {
                        if inner.is_punct(b';') || inner.is_punct(b'{') {
                            break;
                        }
                        if is_ident_token(inner)
                            && token_word(inner, bytes).is_some_and(fixture_std_name)
                        {
                            self.opaque.insert(name.clone());
                        }
                    }
                }
            }
            let mut local_import = false;
            for (i, token) in body.iter().enumerate() {
                if fixture && local_imports.contains(&(token.start as usize)) {
                    local_import = true;
                    let mut root = None;
                    let mut aliasing = false;
                    for import in &body[i..] {
                        if import.is_punct(b';') {
                            break;
                        }
                        let Some(word) = token_word(import, bytes) else {
                            continue;
                        };
                        if !is_ident_token(import) {
                            continue;
                        }
                        if matches!(import.kind, TokKind::Ident) && word == "use" {
                            continue;
                        }
                        if matches!(import.kind, TokKind::Ident) && word == "as" {
                            aliasing = true;
                            continue;
                        }
                        if root.is_none() {
                            root = Some(word);
                        }
                        let root_is_std = matches!(root, Some("std" | "core" | "alloc"));
                        if (aliasing || !root_is_std) && fixture_std_name(word) {
                            self.opaque.insert(name.clone());
                        }
                    }
                }
                if fixture && local_import {
                    if token.is_punct(b';') {
                        local_import = false;
                    }
                    continue;
                }
                let next = body.get(i + 1);
                if token.is_punct(b'!') {
                    // Unary `!` invokes `Not::not` implicitly. Accepted macro
                    // calls (assertions, formatting, collection macros) can
                    // also invoke traits in their expansion that the lexical
                    // call graph cannot follow. A fixture read only excuses a
                    // builtin macro invocation directly beside it, not arbitrary
                    // external macros.
                    if !(fixture && fixture_builtin_macro_bang(body, i, bytes))
                        && (is_macro_bang(body, i, bytes)
                            || !next.is_some_and(|t| t.is_punct(b'=')))
                    {
                        self.opaque.insert(name.clone());
                    }
                    continue;
                }
                if matches!(
                    token.kind,
                    TokKind::Punct(
                        b'=' | b'+'
                            | b'-'
                            | b'*'
                            | b'/'
                            | b'%'
                            | b'&'
                            | b'|'
                            | b'^'
                            | b'<'
                            | b'>'
                            | b'?'
                            | b'.'
                            | b'['
                    )
                ) {
                    // Operators, assignment, `?`, indexing and dot access can
                    // invoke implicit trait methods (`PartialEq`, `Add`,
                    // `Try`, `Index`, `Deref`, ...) that the lexical call graph
                    // cannot follow. Keep anything that can reach this function
                    // live, except the exact syntax of proven fixture path/read
                    // expressions.
                    let fixture_punct_safe = fixture
                        && (token.is_punct(b'=')
                            || (token.is_punct(b'.')
                                && fixture_method_safe_at(
                                    body,
                                    i,
                                    bytes,
                                    &self.fixture_reads,
                                    &fixture_types,
                                    &fixture_shadows,
                                ))
                            || (token.is_punct(b'&')
                                && next.is_some_and(is_ident_token)
                                && !body.get(i + 2).is_some_and(|t| t.is_punct(b':'))));
                    if !fixture_punct_safe {
                        self.opaque.insert(name.clone());
                    }
                    continue;
                }
                if token.is_ident(bytes, "for") {
                    // A `for` loop invokes `IntoIterator`.
                    self.opaque.insert(name.clone());
                    continue;
                }
                if !is_ident_token(token) {
                    if matches!(token.kind, TokKind::Punct(b')' | b']' | b'?' | b'}'))
                        && next.is_some_and(|t| t.is_punct(b'('))
                    {
                        self.opaque.insert(name.clone());
                    }
                    continue;
                }
                let word = std::str::from_utf8(token.bytes(bytes)).ok()?;
                let is_use_keyword = token.is_ident(bytes, "use");
                // A block-local import can shadow an assertion macro. A
                // subprocess can invoke another test by name, not by path.
                // Check each read separately. A resolved fixture alongside
                // a dynamic read or a read of the changed test isn't enough.
                let base_opaque = is_use_keyword
                    || matches!(
                        word,
                        "env"
                            | "current_exe"
                            | "Command"
                            | "OpenOptions"
                            | "File"
                            | "Read"
                            | "open"
                            | "open_buffered"
                            | "read"
                            | "read_to_string"
                            | "read_dir"
                            | "read_to_end"
                            | "read_exact"
                            | "read_line"
                            | "read_until"
                            | "fs"
                    )
                    || source_reads.contains(word);
                let process_alias = self.process_aliases.contains(word);
                let read_qualifier = word == "fs" || self.qualifier_aliases.contains(word);
                let read_direct = self.read_aliases.contains(word)
                    || matches!(
                        word,
                        "read"
                            | "read_to_string"
                            | "read_dir"
                            | "copy"
                            | "hard_link"
                            | "metadata"
                            | "symlink_metadata"
                            | "canonicalize"
                            | "read_link"
                            | "try_exists"
                            | "exists"
                            | "is_file"
                            | "is_dir"
                            | "file_type"
                            | "permissions"
                            | "open"
                            | "open_buffered"
                            | "read_to_end"
                            | "read_exact"
                            | "read_line"
                            | "read_until"
                            | "read_vectored"
                            | "read_buf"
                            | "fill_buf"
                            | "OpenOptions"
                            | "Read"
                            | "BufRead"
                            | "BufReader"
                    );
                let fixture_env = body.get(i + 1..i + 5).is_some_and(|args| {
                    args[0].is_punct(b'!')
                        && args[1].is_punct(b'(')
                        && matches!(args[2].kind, TokKind::Str(_))
                        && args[2].bytes(bytes) == b"CARGO_MANIFEST_DIR"
                        && args[3].is_punct(b')')
                });
                let fixture_qualifier = body.get(i + 1..i + 4).is_some_and(|path| {
                    path[0].is_punct(b':')
                        && path[1].is_punct(b':')
                        && self.fixture_reads.contains(&path[2].start)
                });
                let fixture_independent = self.fixture_reads.contains(&token.start)
                    || (read_qualifier && fixture_qualifier)
                    || fixture_env;
                let fixture_safe = fixture
                    && (fixture_independent
                        || fixture_path_segment(word, body, i, &fixture_types, &fixture_shadows)
                        || fixture_path_constructor(
                            word,
                            body,
                            bytes,
                            i,
                            &fixture_types,
                            &fixture_shadows,
                        )
                        || (i > 0
                            && body[i - 1].is_punct(b'.')
                            && fixture_method_safe_at(
                                body,
                                i - 1,
                                bytes,
                                &self.fixture_reads,
                                &fixture_types,
                                &fixture_shadows,
                            )));
                if fixture && !fixture_independent {
                    self.fixture_references
                        .entry(name.clone())
                        .or_default()
                        .insert(word.to_owned());
                    if !fixture_safe {
                        self.fixture_unsafe_references
                            .entry(name.clone())
                            .or_default()
                            .insert(word.to_owned());
                    }
                }
                let opaque = (base_opaque && !fixture_safe)
                    || (is_use_keyword && !fixture)
                    || match word {
                        "current_exe" | "Command" => true,
                        "env" => !fixture_env,
                        "process" | "spawn" | "status" | "output" | "exec" | "execv" | "execvp"
                        | "execve" | "CommandExt" => true,
                        _ if process_alias => !fixture_safe,
                        _ if read_qualifier => !fixture_safe,
                        _ if read_direct => !fixture_safe,
                        _ => false,
                    };
                if opaque {
                    self.opaque.insert(name.clone());
                }
                // Follow references, not just calls: paths, method receivers,
                // aliases, callbacks and assertion arguments all count.
                self.callers
                    .entry(word.into())
                    .or_default()
                    .push(name.clone());
                let called = next.is_some_and(|t| t.is_punct(b'('));
                let qualified = qualified(body, i);
                // Turbofish calls like `value::<u32>()` do not have `(` right
                // after the identifier, so detect the `::<` spelling too.
                let generic = next.is_some_and(|t| t.is_punct(b':'))
                    && body.get(i + 2).is_some_and(|t| t.is_punct(b':'))
                    && body.get(i + 3).is_some_and(|t| t.is_punct(b'<'));
                let mut root = i;
                while root >= 3
                    && body[root - 1].is_punct(b':')
                    && body[root - 2].is_punct(b':')
                    && is_ident_token(&body[root - 3])
                {
                    root -= 3;
                }
                let local = root != i
                    && ["crate", "self", "Self", "super"]
                        .iter()
                        .any(|keyword| body[root].is_ident(bytes, keyword));
                if called && !fixture_safe {
                    self.calls.insert(word.into());
                }
                if qualified && !local && !fixture_safe {
                    // Any non-local path may reference an external type whose
                    // construction or destruction has implicit side effects
                    // (for example a `Drop` implementation).
                    self.opaque.insert(name.clone());
                }
                // A qualified or generic call can target an unindexed crate even
                // when an unrelated indexed file defines the same bare name.
                if ((called && qualified) || generic) && !local && !fixture_safe {
                    self.unresolved.insert(word.into());
                }
            }
        }
        Some(file.modules)
    }

    fn propagate_import_aliases(
        &mut self,
        seeds: &[(String, AliasKind)],
        new_edges: &[(String, String)],
    ) {
        let mut pending = seeds.to_vec();
        for (source, target) in new_edges {
            if self.read_aliases.contains(source) && self.read_aliases.insert(target.clone()) {
                pending.push((target.clone(), AliasKind::Read));
            }
            if self.qualifier_aliases.contains(source)
                && self.qualifier_aliases.insert(target.clone())
            {
                pending.push((target.clone(), AliasKind::Qualifier));
            }
            if self.process_aliases.contains(source) && self.process_aliases.insert(target.clone())
            {
                pending.push((target.clone(), AliasKind::Process));
            }
        }
        while let Some((source, kind)) = pending.pop() {
            let Some(targets) = self.alias_edges.get(&source) else {
                continue;
            };
            let targets = targets.clone();
            for target in targets {
                let inserted = match kind {
                    AliasKind::Read => self.read_aliases.insert(target.clone()),
                    AliasKind::Qualifier => self.qualifier_aliases.insert(target.clone()),
                    AliasKind::Process => self.process_aliases.insert(target.clone()),
                };
                if inserted {
                    pending.push((target, kind));
                }
            }
        }
    }

    fn resolve_types(&mut self) {
        let known: HashSet<String> = self.types.keys().cloned().collect();
        let mut suspect: HashSet<String> = self
            .types
            .iter()
            .filter_map(|(name, info)| {
                let external = info.external
                    || info.references.iter().any(|reference| {
                        self.unresolved.contains(reference)
                            || (!benign_container(reference)
                                && !matches!(
                                    reference.as_str(),
                                    "crate" | "self" | "Self" | "super"
                                )
                                && !known.contains(reference))
                    });
                external.then(|| name.clone())
            })
            .collect();
        loop {
            let mut changed = false;
            for (name, info) in &self.types {
                if !suspect.contains(name)
                    && info
                        .references
                        .iter()
                        .any(|reference| suspect.contains(reference))
                {
                    suspect.insert(name.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        self.unresolved.extend(suspect);
    }

    /// Close the reverse call graph. A candidate exclusion is invalid if the
    /// same exact name must run in even one other harness.
    pub fn finish(self, targets: &BTreeSet<&str>) -> Option<Selection> {
        self.finish_unbounded(targets)?.bounded()
    }

    /// Analyze a single proven-complete target closure without requiring the
    /// target itself to exclude a test. A complete zero-test harness or a
    /// target where every test is live still contributes its harness inventory
    /// to shared-invocation safety checks.
    pub fn finish_target(self, target: &str, is_selected: bool) -> Option<TargetOutcome> {
        let target_tests = self.tests.get(target);
        if target_tests.is_none_or(Vec::is_empty) {
            if is_selected && self.changed.is_empty() {
                return None;
            }
            return Some(TargetOutcome::default());
        }
        if !is_selected && self.changed.is_empty() {
            let harness_names = target_tests
                .into_iter()
                .flatten()
                .map(|(full, _)| full.clone())
                .collect();
            return Some(TargetOutcome {
                harness_names,
                selected: Vec::new(),
                skip: BTreeSet::new(),
            });
        }
        let targets = BTreeSet::from([target]);
        let mut selection = self.finish_unbounded(&targets)?;
        let selected = selection.selected.remove(target).unwrap_or_default();
        let selected_set: HashSet<&str> = selected.iter().map(String::as_str).collect();
        let mut skip = selection.skip;
        skip.retain(|name| !selected_set.contains(name.as_str()));
        let harness_names = selected
            .iter()
            .cloned()
            .chain(skip.iter().cloned())
            .collect();
        Some(TargetOutcome {
            harness_names,
            selected,
            skip,
        })
    }

    fn finish_unbounded(mut self, targets: &BTreeSet<&str>) -> Option<Selection> {
        if self.dispatch.has_traits {
            return self.dispatch.select(targets);
        }
        if self.changed.is_empty() {
            return None;
        }
        if self.has_trait_impl {
            // Trait implementations (including external traits with inherited
            // default methods) can run implicitly at arbitrary call sites.
            // Without complete trait-method indexing, retain the original plan.
            return None;
        }
        for (caller, references) in &self.fixture_references {
            if references.iter().any(|reference| {
                self.read_aliases.contains(reference)
                    || self.qualifier_aliases.contains(reference)
                    || self.process_aliases.contains(reference)
            }) {
                self.opaque.insert(caller.clone());
            }
        }
        let mut live = self.changed;
        let close = |live: &mut HashSet<String>| {
            let mut pending: Vec<_> = live.iter().cloned().collect();
            while let Some(symbol) = pending.pop() {
                for caller in self.callers.get(&symbol).into_iter().flatten() {
                    if live.insert(caller.clone()) {
                        pending.push(caller.clone());
                    }
                }
            }
        };
        close(&mut live);
        // An opaque call alone isn't evidence that we found a path from
        // the edit to a test. Keep the original plan in that case.
        if !self.tests.iter().any(|(path, tests)| {
            targets.contains(path.as_str()) && tests.iter().any(|(_, symbol)| live.contains(symbol))
        }) {
            return None;
        }
        live.extend(self.opaque);
        close(&mut live);
        // Imported and external call roots can still check source bytes or
        // reach runtime behavior. Keep them live even for a single harness,
        // except for functions whose reads resolve to unrelated fixtures.
        let mut pending: Vec<String> = self
            .calls
            .difference(&self.definitions)
            .cloned()
            .chain(self.unresolved.iter().cloned())
            .collect();
        let mut tainted: HashSet<String> = self
            .read_aliases
            .iter()
            .cloned()
            .chain(self.qualifier_aliases.iter().cloned())
            .chain(self.process_aliases.iter().cloned())
            .collect();
        let mut taint_pending: Vec<String> = tainted.iter().cloned().collect();
        while let Some(symbol) = taint_pending.pop() {
            for caller in self.callers.get(&symbol).into_iter().flatten() {
                if tainted.insert(caller.clone()) {
                    taint_pending.push(caller.clone());
                }
            }
        }
        while let Some(symbol) = pending.pop() {
            live.insert(symbol.clone());
            for caller in self.callers.get(&symbol).into_iter().flatten() {
                if self.fixture_functions.contains(caller) {
                    let unsafe_reference = self
                        .fixture_unsafe_references
                        .get(caller)
                        .is_some_and(|references| references.contains(&symbol));
                    let tainted_reference = tainted.contains(&symbol)
                        && self
                            .fixture_references
                            .get(caller)
                            .is_some_and(|references| references.contains(&symbol));
                    if !unsafe_reference && !tainted_reference {
                        continue;
                    }
                }
                if live.insert(caller.clone()) {
                    pending.push(caller.clone());
                }
            }
        }
        // Drop, operators and other trait calls need not name their method.
        // We can exclude tests only if the edit is isolated to a test binary
        // and no trait method can reach an edited test or an opaque read.
        if !self.trait_methods.is_empty()
            && (!self.isolated_test || !self.trait_methods.is_disjoint(&live))
        {
            return None;
        }
        let mut result = Selection {
            harness_names: Some(
                self.tests
                    .values()
                    .flatten()
                    .map(|(name, _)| name.clone())
                    .collect(),
            ),
            ..Selection::default()
        };
        for (target, tests) in self.tests {
            if !targets.contains(target.as_str()) {
                continue;
            }
            let names = result.selected.entry(target).or_default();
            for (full, symbol) in tests {
                if live.contains(&symbol) {
                    names.push(full);
                } else {
                    result.skip.insert(full);
                }
            }
            names.sort();
            names.dedup();
        }
        Some(result)
    }
}

impl Selection {
    /// Whether `skip` is non-empty and fits within the libtest filter length
    /// cap.
    pub fn fits_skip_budget(skip: &BTreeSet<String>) -> bool {
        let bytes = skip
            .iter()
            .map(|s| s.len() + " --skip=".len())
            .sum::<usize>();
        !skip.is_empty() && bytes + " -- --exact".len() <= 8192
    }

    fn bounded(self) -> Option<Self> {
        Self::fits_skip_budget(&self.skip).then_some(self)
    }
}

/// Custom harnesses are not required to understand libtest flags.
pub fn standard_harness(manifest: &str) -> bool {
    let Ok(table) = toml::from_str::<toml::Table>(manifest) else {
        return false;
    };
    if table
        .get("package")
        .and_then(|p| p.get("build"))
        .is_some_and(|v| v.as_bool() != Some(false))
    {
        return false;
    }
    let standard = |target: &toml::Value| {
        target.get("proc-macro").is_none()
            && target
                .get("harness")
                .is_none_or(|h| h.as_bool() == Some(true))
    };
    table.get("lib").is_none_or(standard)
        && ["test", "bin", "example", "bench"].iter().all(|key| {
            table.get(*key).is_none_or(|v| {
                v.as_array()
                    .is_some_and(|targets| targets.iter().all(standard))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(before: &str, after: &str) -> Option<Selection> {
        let mut index = Index::default();
        index.add("lib.rs", "", after, Some(before))?;
        index.finish(&BTreeSet::from(["lib.rs"]))
    }

    #[test]
    fn follows_methods_callbacks_and_recursive_helpers_but_not_strings() {
        let source = r#"
            struct Price;
            impl Price { fn tax(&self) -> u32 { 1 } }
            fn subtotal() -> u32 { Price.tax() }
            fn total(n: u32) -> u32 { if n == 0 { subtotal() } else { total(n - 1) } }
            #[cfg(test)] mod tests {
                use super::*;
                #[test] fn recursive() { total(2); }
                #[test] fn callback() { let f = Price::tax; f(&Price); }
                #[test] fn opaque() { subtotal()(); }
                #[test] fn independent() { "tax()"; }
            }
        "#;
        let Some(plan) = edit(source, &source.replace("{ 1 }", "{ 2 }")) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["tests::independent".to_owned()].into());
        assert_eq!(
            plan.selected["lib.rs"],
            ["tests::callback", "tests::opaque", "tests::recursive"]
        );
    }

    #[test]
    fn shared_filters_cannot_suppress_a_test_needed_in_another_binary() {
        let mut index = Index::default();
        let source = "fn price() { 1; } #[test] fn same() { price(); }";
        assert!(
            index
                .add("lib.rs", "", &source.replace('1', "2"), Some(source))
                .is_some()
        );
        assert!(
            index
                .add(
                    "it.rs",
                    "",
                    "#[test] fn same() {} #[test] fn other() {}",
                    None
                )
                .is_some()
        );
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs", "it.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["other".to_owned()].into());
        assert_eq!(plan.selected["it.rs"], ["same"]);
    }

    #[test]
    fn unsupported_or_unexplained_edits_keep_the_original_plan() {
        let source = "fn price() { 1; } #[test] fn one() { price(); } #[test] fn two() {}";
        for changed in [
            source.replace("fn price", "pub fn price"),
            source.replace("1;", "line!();"),
            source.replace("1;", "("),
            source.replace("price() {", "r#price() {"),
            source.to_owned(),
        ] {
            assert!(edit(source, &changed).is_none(), "{changed}");
        }
        for extra in [
            "#[custom] fn wrapper() {}",
            "generate_tests!();",
            "use custom::assert_eq;",
            "fn shadow() { use custom::assert; assert!(); }",
            "fn shadow_env() { use custom::env; env!(); }",
            "fn glob() { use custom::*; }",
            "fn nested() { impl Price { fn amount() {} } }",
            "impl Drop for Price { fn drop(&mut self) {} }",
        ] {
            let old = format!("{source} {extra}");
            assert!(edit(&old, &old.replace("1;", "2;")).is_none());
        }
        assert!(!standard_harness(
            "[[test]]\nname = 'custom'\nharness = false"
        ));
        assert!(!standard_harness("[package]\nbuild = 'custom.rs'"));
    }

    #[test]
    fn unary_negation_is_not_treated_as_a_macro() {
        let source = r#"
            fn ready(flag: bool) -> bool {
                if !flag { return false; }
                if !(flag) { return !flag; }
                while !(flag) { return false; }
                true
            }
            fn decide(flag: bool) -> bool {
                match !(flag) { true => false, false => true }
            }
            fn price() -> u32 { 1 }
            #[test] fn direct() { price(); }
            #[test] fn unrelated() { ready(true); decide(false); }
            #[test] fn independent() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("{ 1 }", "{ 2 }")) else {
            panic!("expected exact selection")
        };
        // Unary negation may invoke `Not::not`, so tests reaching those
        // helpers stay selected, but unrelated tests still refine away.
        assert_eq!(plan.skip, ["independent".to_owned()].into());
        assert_eq!(plan.selected["lib.rs"], ["direct", "unrelated"]);
    }

    #[test]
    fn unary_negation_keeps_tests_that_may_call_not_impls() {
        let mut index = Index::default();
        let library = "pub fn tax() -> u32 { 1 } #[test] fn positive() { tax(); }";
        assert!(
            index
                .add(
                    "lib.rs",
                    "",
                    &library.replace("{ 1 }", "{ 2 }"),
                    Some(library)
                )
                .is_some()
        );
        let application = r#"
            #[test] fn flag() { if !lib_b::Flag { return; } }
            #[test] fn unrelated() { 4; }
        "#;
        assert!(index.add("app.rs", "", application, None).is_some());
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs", "app.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["unrelated".to_owned()].into());
        assert_eq!(plan.selected["app.rs"], ["flag"]);
    }

    #[test]
    fn implicit_trait_operator_syntax_keeps_tests_selected() {
        let mut index = Index::default();
        let library = "pub fn tax() -> u32 { 1 } #[test] fn positive() { tax(); }";
        assert!(
            index
                .add(
                    "lib.rs",
                    "",
                    &library.replace("{ 1 }", "{ 2 }"),
                    Some(library)
                )
                .is_some()
        );
        let application = r#"
            #[test] fn equality() { lib_b::Flag == lib_b::Flag; }
            #[test] fn arithmetic() { lib_b::Amount + lib_b::Amount; }
            #[test] fn indexed() { lib_b::Items[0]; }
            #[test] fn fallible() { lib_b::Fallible?; }
            #[test] fn dot() { lib_b::Value.get(); }
            #[test] fn looped() { for _ in lib_b::Items {} }
            #[test] fn unrelated() { 4; }
        "#;
        assert!(index.add("app.rs", "", application, None).is_some());
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs", "app.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["unrelated".to_owned()].into());
        assert_eq!(
            plan.selected["app.rs"],
            [
                "arithmetic",
                "dot",
                "equality",
                "fallible",
                "indexed",
                "looped"
            ]
        );
    }

    #[test]
    fn type_alias_guard_drop_keeps_tests_selected() {
        let mut index = Index::default();
        let library = "pub fn tax() -> u32 { 1 } #[test] fn positive() { tax(); }";
        assert!(
            index
                .add(
                    "lib.rs",
                    "",
                    &library.replace("{ 1 }", "{ 2 }"),
                    Some(library)
                )
                .is_some()
        );
        let application = r#"
            type G = lib_b::Guard;
            type Wrapper = G;
            struct Holder(G);
            #[test] fn guard() { G; }
            #[test] fn wrapped() { Wrapper; }
            #[test] fn holder() { Holder; }
            #[test] fn unrelated() { 4; }
        "#;
        assert!(index.add("app.rs", "", application, None).is_some());
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs", "app.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["unrelated".to_owned()].into());
        assert_eq!(plan.selected["app.rs"], ["guard", "holder", "wrapped"]);
    }

    #[test]
    fn qualified_guard_drop_keeps_tests_selected() {
        let mut index = Index::default();
        let library = "pub fn tax() -> u32 { 1 } #[test] fn positive() { tax(); }";
        assert!(
            index
                .add(
                    "lib.rs",
                    "",
                    &library.replace("{ 1 }", "{ 2 }"),
                    Some(library)
                )
                .is_some()
        );
        let application = r#"
            #[test] fn guard() { lib_b::Guard; }
            #[test] fn unrelated() { 4; }
        "#;
        assert!(index.add("app.rs", "", application, None).is_some());
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs", "app.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["unrelated".to_owned()].into());
        assert_eq!(plan.selected["app.rs"], ["guard"]);
    }

    #[test]
    fn imported_guard_drop_keeps_tests_selected() {
        let mut index = Index::default();
        let library = "pub fn tax() -> u32 { 1 } #[test] fn positive() { tax(); }";
        assert!(
            index
                .add(
                    "lib.rs",
                    "",
                    &library.replace("{ 1 }", "{ 2 }"),
                    Some(library)
                )
                .is_some()
        );
        let application = r#"
            use lib_b::Guard;
            #[test] fn guard() { Guard; }
            #[test] fn unrelated() { 4; }
        "#;
        assert!(index.add("app.rs", "", application, None).is_some());
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs", "app.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["unrelated".to_owned()].into());
        assert_eq!(plan.selected["app.rs"], ["guard"]);
    }

    #[test]
    fn assertion_macros_keep_tests_that_may_call_trait_impls() {
        let mut index = Index::default();
        let library = "pub fn tax() -> u32 { 1 } #[test] fn positive() { tax(); }";
        assert!(
            index
                .add(
                    "lib.rs",
                    "",
                    &library.replace("{ 1 }", "{ 2 }"),
                    Some(library)
                )
                .is_some()
        );
        let application = r#"
            #[test] fn compares() { assert_eq!(lib_b::Unit, lib_b::Unit); }
            #[test] fn unrelated() { 4; }
        "#;
        assert!(index.add("app.rs", "", application, None).is_some());
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs", "app.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["unrelated".to_owned()].into());
        assert_eq!(plan.selected["app.rs"], ["compares"]);
    }

    #[test]
    fn imported_and_ambiguous_calls_stay_unresolved() {
        let mut index = Index::default();
        let library = "pub fn tax() -> u32 { 1 } pub fn value() -> u32 { 0 } pub fn duplicate() \
                       -> u32 { 0 } #[test] fn direct() { tax(); }";
        assert!(
            index
                .add(
                    "lib.rs",
                    "",
                    &library.replace("{ 1 }", "{ 2 }"),
                    Some(library)
                )
                .is_some()
        );
        let application = r#"
            use lib_b::value;
            use lib_b::forwarded as renamed;
            fn duplicate() {}
            #[test] fn imported_call() { value(); }
            #[test] fn renamed_call() { renamed(); }
            #[test] fn ambiguous() { duplicate(); }
            #[test] fn unrelated() { 4; }
        "#;
        assert!(index.add("app.rs", "", application, None).is_some());
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs", "app.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["unrelated".to_owned()].into());
        assert_eq!(
            plan.selected["app.rs"],
            ["ambiguous", "imported_call", "renamed_call"]
        );
    }

    #[test]
    fn unrecognized_and_qualified_macros_keep_the_original_plan() {
        let source = "fn price() { 1; } #[test] fn one() { price(); } #[test] fn two() {}";
        for macro_call in [
            "external!();",
            "custom::external!();",
            "gen!();",
            "custom::gen!();",
        ] {
            let old = format!("{source} fn helper() {{ {macro_call} }}");
            assert!(
                edit(&old, &old.replace("1;", "2;")).is_none(),
                "{macro_call}"
            );
            let with_macro = old.replace(macro_call, "assert_eq!(1, 1);");
            assert!(edit(&old, &with_macro).is_none(), "adding {macro_call}");
        }
    }

    #[test]
    fn isolated_test_body_edits_keep_module_imported_source_reads() {
        for (import, call) in [
            ("use std::fs::read;", r#"read("tests/prices.rs")"#),
            (
                "use std::fs::read as read_source;",
                r#"read_source("tests/prices.rs")"#,
            ),
            (
                "use std::fs::File as Source;",
                r#"Source::open("tests/prices.rs")"#,
            ),
            (
                "type Source = std::fs::File;",
                r#"Source::open("tests/prices.rs")"#,
            ),
            (
                "use std::fs::File as FileAlias; type Source = FileAlias;",
                r#"Source::open("tests/prices.rs")"#,
            ),
            (
                "type Source = std::fs::File; type Open = Source;",
                r#"Open::open("tests/prices.rs")"#,
            ),
            (
                "type Options = std::fs::OpenOptions; use std::io::Read;",
                r#"Options::new().read(true).open("tests/prices.rs").unwrap().read_to_end(&mut Vec::new())"#,
            ),
            (
                "use std::fs as file_system;",
                r#"file_system::read("tests/prices.rs")"#,
            ),
            (
                "use std::fs::{self, read_to_string as rts};",
                r#"rts("tests/prices.rs")"#,
            ),
            (
                "use std::fs::OpenOptions; use std::io::Read;",
                r#"OpenOptions::new().read(true).open("tests/prices.rs").unwrap().read_to_end(&mut Vec::new())"#,
            ),
            (
                "use std::{fs::File, io::Read};",
                r#"File::open("tests/prices.rs").unwrap().read_to_end(&mut Vec::new())"#,
            ),
            (
                "use std::fs::OpenOptions as Options; use std::io::Read as ReadBytes;",
                r#"Options::new().read(true).open("tests/prices.rs").unwrap().read_to_end(&mut Vec::new())"#,
            ),
            (
                "",
                r#"std::fs::OpenOptions::new().read(true).open("tests/prices.rs").unwrap().read_to_end(&mut Vec::new())"#,
            ),
            (
                "use std::fs::read_dir; const DIR: &str = \"tests\";",
                r#"read_dir(DIR)"#,
            ),
            (
                "use std::fs::read_dir as entries; const DIR: &str = \"tests\";",
                r#"entries(DIR)"#,
            ),
            (
                "use std::fs as f; use f::read as r;",
                r#"r("tests/prices.rs")"#,
            ),
            (
                "use std::fs as f; use f::OpenOptions; use std::io::Read;",
                r#"OpenOptions::new().read(true).open("tests/prices.rs").unwrap().read_to_end(&mut Vec::new())"#,
            ),
            (
                "use std::fs as f; use f::File as Source; use std::io::Read;",
                r#"Source::open("tests/prices.rs").unwrap().read_to_end(&mut Vec::new())"#,
            ),
            (
                "use std::fs as f; use f as g; const DIR: &str = \"tests\";",
                r#"g::read_dir(DIR)"#,
            ),
            ("use std::io::Read as R; use R as Bytes;", "Bytes"),
        ] {
            let before = format!(
                "{import}\n#[test] fn changed() {{ assert_eq!(1, 1); }}\n#[test] fn validates() \
                 {{ let _ = {call}; }}\n#[test] fn independent() {{ 4; }}\n"
            );
            let after = before.replace("1, 1", "1, 2");
            let mut index = Index::isolated_test(BTreeSet::new());
            assert!(
                index
                    .add("tests/prices.rs", "", &after, Some(&before))
                    .is_some(),
                "{import}"
            );
            let Some(plan) = index.finish(&BTreeSet::from(["tests/prices.rs"])) else {
                panic!("expected exact selection for {import}")
            };
            assert_eq!(plan.skip, ["independent".to_owned()].into(), "{import}");
            assert_eq!(
                plan.selected["tests/prices.rs"],
                ["changed", "validates"],
                "{import}"
            );
        }
    }

    #[test]
    fn isolated_test_body_edits_keep_imported_source_validators() {
        let before = r#"
            use validation::check_source;
            #[test] fn changed() { assert_eq!(1, 1); }
            #[test] fn validates() { check_source(); }
            #[test] fn independent() { 4; }
        "#;
        let after = before.replace("1, 1", "1, 2");
        let mut index = Index::default();
        assert!(
            index
                .add("tests/prices.rs", "", &after, Some(before))
                .is_some()
        );
        let Some(plan) = index.finish(&BTreeSet::from(["tests/prices.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(plan.skip, ["independent".to_owned()].into());
        assert_eq!(plan.selected["tests/prices.rs"], ["changed", "validates"]);
    }

    #[test]
    fn qualified_and_generic_calls_stay_unresolved_when_names_collide() {
        let mut index = Index::default();
        let library =
            "pub fn tax() -> u32 { 1 } pub fn value() -> u32 { 0 } #[test] fn direct() { tax(); }";
        assert!(
            index
                .add(
                    "lib.rs",
                    "",
                    &library.replace("{ 1 }", "{ 2 }"),
                    Some(library)
                )
                .is_some()
        );
        let application = r#"
            fn helper() {}
            #[test] fn qualified() { lib_b::value(); }
            #[test] fn generic() { lib_b::value::<u32>(); }
            #[test] fn local() { super::helper(); }
            #[test] fn unrelated() { 4; }
        "#;
        assert!(index.add("app.rs", "", application, None).is_some());
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs", "app.rs"])) else {
            panic!("expected exact selection")
        };
        assert_eq!(
            plan.skip,
            ["local".to_owned(), "unrelated".to_owned()].into()
        );
        assert_eq!(plan.selected["app.rs"], ["generic", "qualified"]);
    }

    #[test]
    fn module_imported_read_aliases_disable_fixture_exemptions() {
        let source = r#"use std::fs::read as read_file;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn aliased_source_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = read_file(&source).unwrap();
}
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert_eq!(
            plan.skip,
            ["fixture_reader".to_owned(), "unrelated".to_owned()].into()
        );
        assert_eq!(
            plan.selected["tests/reads.rs"],
            ["aliased_source_reader", "edited"]
        );
    }

    #[test]
    fn module_imported_fs_and_file_aliases_disable_fixture_exemptions() {
        let source = r#"use std::fs as fs_alias;
use std::fs::File as FileAlias;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn aliased_source_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = fs_alias::read_to_string(&fixture).unwrap();
    let _ = FileAlias::open("tests/reads.rs").unwrap();
}
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = fs_alias::read_to_string(&fixture).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert_eq!(
            plan.skip,
            ["fixture_reader".to_owned(), "unrelated".to_owned()].into()
        );
        assert_eq!(
            plan.selected["tests/reads.rs"],
            ["aliased_source_reader", "edited"]
        );
    }

    #[test]
    fn chained_module_and_function_aliases_disable_fixture_exemptions() {
        for imports in [
            "use std::fs as fs_alias;\nuse fs_alias::read as read_file;\n",
            "use std::fs as f;\nuse f as g;\nuse g::read as read_file;\n",
            "use std::fs as f;\nuse f as g;\nuse g as h;\nuse h::read as read_file;\n",
            "use std::fs::{self as fs_alias, read as read_file};\n",
            "use std::fs as f;\nuse f::{self as g, read as read_file};\n",
            "use std::fs::read as first;\nuse first as read_file;\n",
        ] {
            let source = format!(
                r#"{imports}
#[test] fn edited() {{ assert_eq!(1, 1); }}
#[test] fn aliased_source_reader() {{
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = read_file(&source).unwrap();
}}
#[test] fn fixture_reader() {{
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}}
#[test] fn unrelated() {{}}
"#
            );
            let fixture_reads = source
                .match_indices("read_to_string")
                .map(|(offset, _)| offset as u32)
                .collect();
            let after = source.replace("1, 1", "2, 1");
            let mut index = Index::isolated_test(fixture_reads);
            assert!(
                index
                    .add("tests/reads.rs", "", &after, Some(&source))
                    .is_some(),
                "{imports}"
            );
            let plan = index
                .finish(&BTreeSet::from(["tests/reads.rs"]))
                .expect("expected exact selection");
            assert_eq!(
                plan.skip,
                ["fixture_reader".to_owned(), "unrelated".to_owned()].into(),
                "{imports}"
            );
            assert_eq!(
                plan.selected["tests/reads.rs"],
                ["aliased_source_reader", "edited"],
                "{imports}"
            );
        }
    }

    #[test]
    fn open_options_and_read_aliases_disable_fixture_exemptions() {
        let source = r#"use std::fs as fs_alias;
use fs_alias::OpenOptions as Options;
use std::io::Read as Reader;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn open_options_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let _ = Options::new().read(true).open("tests/reads.rs").unwrap();
}
#[test] fn read_trait_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let mut file = std::fs::File::open("tests/reads.rs").unwrap();
    let mut buf = Vec::new();
    Reader::read_to_end(&mut file, &mut buf).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert_eq!(plan.skip, ["unrelated".to_owned()].into());
        assert_eq!(
            plan.selected["tests/reads.rs"],
            ["edited", "open_options_reader", "read_trait_reader"]
        );
    }

    #[test]
    fn sibling_local_import_does_not_erase_source_reader_alias() {
        let source = r#"use std::fs::read as read_file;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn sibling() {
    use std::string::String as read_file;
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let _ = String::from("value");
}
#[test] fn aliased_source_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = read_file(&source).unwrap();
}
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|name| name == "aliased_source_reader"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn repeated_scoped_fs_aliases_are_bounded_and_conservative() {
        let mut source = String::from("use std::fs::read as read_file;\n");
        for index in 0..1000 {
            source.push_str(&format!(
                "mod scope{index} {{ use std::string as std; use std::string::String as \
                 read_file; }}\n"
            ));
        }
        source.push_str(
            r#"
#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn aliased_source_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = read_file(&source).unwrap();
}
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn unrelated() {}
"#,
        );
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(&source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|name| name == "aliased_source_reader"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn metadata_source_reads_disable_fixture_exemptions() {
        let source = r#"#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn metadata_source_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    assert_eq!(source.symlink_metadata().unwrap().len(), 10);
}
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|name| name == "metadata_source_reader"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn aliased_metadata_source_reads_disable_fixture_exemptions() {
        for imports in [
            "use std::fs::symlink_metadata as metadata_file;\n",
            "use std::fs as f;\nuse f as g;\nuse g::symlink_metadata as metadata_file;\n",
        ] {
            let source = format!(
                r#"{imports}
#[test] fn edited() {{ assert_eq!(1, 1); }}
#[test] fn aliased_metadata_reader() {{
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = metadata_file(&source).unwrap().len();
}}
#[test] fn fixture_reader() {{
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}}
#[test] fn unrelated() {{}}
"#
            );
            let fixture_reads = source
                .match_indices("read_to_string")
                .map(|(offset, _)| offset as u32)
                .collect();
            let after = source.replace("1, 1", "2, 1");
            let mut index = Index::isolated_test(fixture_reads);
            assert!(
                index
                    .add("tests/reads.rs", "", &after, Some(&source))
                    .is_some(),
                "{imports}"
            );
            let plan = index
                .finish(&BTreeSet::from(["tests/reads.rs"]))
                .expect("expected exact selection");
            assert!(
                plan.selected["tests/reads.rs"]
                    .iter()
                    .any(|name| name == "aliased_metadata_reader"),
                "{imports}: {plan:?}"
            );
            assert!(plan.skip.contains("fixture_reader"), "{imports}: {plan:?}");
            assert!(plan.skip.contains("unrelated"), "{imports}: {plan:?}");
        }
    }

    #[test]
    fn aliased_subprocess_launchers_disable_fixture_exemptions() {
        for imports in [
            "use std::process::Command as Process;\n",
            "use std::process as p;\nuse p::Command as Process;\n",
            "use std::process as p;\nuse p as q;\nuse q::Command as Process;\n",
        ] {
            for launch in [
                "let _ = Process::new(\"sh\").args([\"-c\", \"true\"]);",
                "let _ = Process::new(\"sh\").args([\"-c\", \"true\"]).status().unwrap();",
            ] {
                let source = format!(
                    r#"{imports}
#[test] fn edited() {{ assert_eq!(1, 1); }}
#[test] fn process_reader() {{
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    {launch}
}}
#[test] fn fixture_reader() {{
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}}
#[test] fn unrelated() {{}}
"#
                );
                let fixture_reads = source
                    .match_indices("read_to_string(&fixture)")
                    .map(|(offset, _)| offset as u32)
                    .collect();
                let after = source.replace("1, 1", "2, 1");
                let mut index = Index::isolated_test(fixture_reads);
                assert!(
                    index
                        .add("tests/reads.rs", "", &after, Some(&source))
                        .is_some(),
                    "{imports}"
                );
                let plan = index
                    .finish(&BTreeSet::from(["tests/reads.rs"]))
                    .expect("expected exact selection");
                assert!(
                    plan.selected["tests/reads.rs"]
                        .iter()
                        .any(|name| name == "process_reader"),
                    "{imports} / {launch}: {plan:?}"
                );
                assert!(plan.skip.contains("fixture_reader"), "{imports}: {plan:?}");
                assert!(plan.skip.contains("unrelated"), "{imports}: {plan:?}");
            }
        }
    }

    #[test]
    fn fixture_reads_do_not_suppress_aliased_source_reader_tests() {
        let source = r#"use std::fs::read_to_string as load;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn aliased_source_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = load(&path).unwrap();
}
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string(&fixture)")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|name| name == "aliased_source_reader"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");

        let source = r#"use std::fs::read_to_string as load;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn aliased_source_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = load(&fixture).unwrap();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = load(&path).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("load(&fixture)")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|name| name == "aliased_source_reader"),
            "{plan:?}"
        );
    }

    #[test]
    fn child_module_renamed_read_alias_does_not_let_fixture_exemption_skip_validator() {
        let source = r#"mod child;
use child::load;
use std::path::Path;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn child_source_validator() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = load(&path).unwrap();
}
#[test] fn fixture_reader() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string(&fixture)")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        // The child module is discovered after the root fixture validator.
        assert!(
            index
                .add(
                    "tests/reads/child.rs",
                    "child",
                    "pub use std::fs::read_to_string as load;\n",
                    None,
                )
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|name| name == "child_source_validator"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn nested_child_module_functions_are_source_readers() {
        let source = r#"mod child {
    pub mod nested {
        use std::fs::read_to_string as load;
        pub fn read_source(path: &std::path::Path) -> String {
            load(path).unwrap()
        }
    }
}

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn child_source_validator() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = child::nested::read_source(&path);
}
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string(&fixture)")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|name| name == "child_source_validator"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn external_child_module_source_reader_is_preserved_with_fixture() {
        let source = r#"mod child;
use child::read_source;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn child_source_validator() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = read_source(&path);
}
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string(&fixture)")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        assert!(
            index
                .add(
                    "tests/reads/child.rs",
                    "child",
                    r#"use std::fs::read_to_string as load;
pub fn read_source(path: &std::path::Path) -> String { load(path).unwrap() }
"#,
                    None,
                )
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|name| name == "child_source_validator"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn child_module_allowlisted_reexport_does_not_bypass_fixture_exemption() {
        for name in [
            "join",
            "to_path_buf",
            "as_path",
            "display",
            "unwrap",
            "expect",
            "ok",
            "contains",
            "as_bytes",
            "new",
            "from",
            "from_utf8",
            "Path",
            "PathBuf",
            "String",
            "std",
            "var",
            "current_dir",
            "parent",
        ] {
            let source = format!(
                r#"mod child;
use child::{name};

#[test] fn edited() {{ assert_eq!(1, 1); }}
#[test] fn fixture_reader() {{
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}}
#[test] fn child_source_validator() {{
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = {name}(&source);
}}
#[test] fn unrelated() {{}}
"#
            );
            let fixture_reads = source
                .match_indices("read_to_string(&fixture)")
                .map(|(offset, _)| offset as u32)
                .collect();
            let after = source.replace("1, 1", "2, 1");
            let mut index = Index::isolated_test(fixture_reads);
            assert!(
                index
                    .add("tests/reads.rs", "", &after, Some(&source))
                    .is_some(),
                "{name}"
            );
            assert!(
                index
                    .add(
                        "tests/reads/child.rs",
                        "child",
                        &format!("pub use lib_a::check_source as {name};\n"),
                        None,
                    )
                    .is_some(),
                "{name}"
            );
            let plan = index
                .finish(&BTreeSet::from(["tests/reads.rs"]))
                .expect("expected exact selection");
            assert!(
                plan.selected["tests/reads.rs"]
                    .iter()
                    .any(|function| function == "child_source_validator"),
                "{name}: {plan:?}"
            );
            if !matches!(name, "new" | "std") {
                assert!(plan.skip.contains("fixture_reader"), "{name}: {plan:?}");
            }
            assert!(plan.skip.contains("unrelated"), "{name}: {plan:?}");
        }
    }

    #[test]
    fn qualified_child_path_constructor_does_not_bypass_fixture_exemption() {
        let source = r#"mod child;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn child_source_validator() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = child::Path::new(&source);
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string(&fixture)")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        assert!(
            index
                .add(
                    "tests/reads/child.rs",
                    "child",
                    "pub mod Path { pub use lib_a::check_source as new; }\n",
                    None,
                )
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|function| function == "child_source_validator"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn direct_std_fixture_path_and_local_string_stay_exempt() {
        let source = r#"
#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn reads_fixture() {
    use std::string::String;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "data");
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string(&path)")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|function| function == "edited"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("reads_fixture"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn constructor_shaped_child_reexport_does_not_bypass_fixture_exemption() {
        let source = r#"mod child;
use child::path;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn child_source_validator() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
    let _ = path::Path::from(&source);
}
#[test] fn unrelated() {}
"#;
        for (child, opaque_reader) in [
            (
                "pub mod path { pub mod Path { pub use lib_a::check_source as from; } }\n",
                true,
            ),
            (
                "pub mod path { pub mod Path { pub use std::fs::read_to_string as from; } }\n",
                false,
            ),
        ] {
            let fixture_reads = source
                .match_indices("read_to_string(&fixture)")
                .map(|(offset, _)| offset as u32)
                .collect();
            let after = source.replace("1, 1", "2, 1");
            let mut index = Index::isolated_test(fixture_reads);
            assert!(
                index
                    .add("tests/reads.rs", "", &after, Some(source))
                    .is_some()
            );
            assert!(
                index
                    .add("tests/reads/child.rs", "child", child, None)
                    .is_some()
            );
            let plan = index
                .finish(&BTreeSet::from(["tests/reads.rs"]))
                .expect("expected exact selection");
            assert!(
                plan.selected["tests/reads.rs"]
                    .iter()
                    .any(|function| function == "child_source_validator"),
                "{child}: {plan:?}"
            );
            if opaque_reader {
                assert!(plan.skip.contains("fixture_reader"), "{child}: {plan:?}");
            }
            assert!(plan.skip.contains("unrelated"), "{child}: {plan:?}");
        }
    }

    #[test]
    fn shadowed_std_constructor_is_not_fixture_safe() {
        let source = r#"use std::path::Path;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn shadowed_validator() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    use lib_a::Path;
    let _ = Path::new("tests/reads.rs");
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string(&fixture)")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|function| function == "shadowed_validator"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn qualified_and_generic_external_calls_beside_fixture_are_retained() {
        let source = r#"fn check_source(_: &str) {}

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn qualified_observer() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let _ = lib_a::check_source("tests/reads.rs");
}
#[test] fn generic_observer() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
    let _ = lib_a::check_source::<()>("tests/reads.rs");
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string(&fixture)")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        for observer in ["qualified_observer", "generic_observer"] {
            assert!(
                plan.selected["tests/reads.rs"]
                    .iter()
                    .any(|function| function == observer),
                "{observer}: {plan:?}"
            );
        }
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn external_destructor_beside_fixture_is_retained() {
        let source = r#"
#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
}
#[test] fn qualified_destructor_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    let _guard = lib_a::Guard;
}
#[test] fn imported_destructor_observer() {
    use lib_a::Guard;
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    let _guard = Guard;
}
#[test] fn operator_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    let _ = 1 + 2;
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string(\"fixture.txt\")")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        for observer in [
            "qualified_destructor_observer",
            "imported_destructor_observer",
            "operator_observer",
        ] {
            assert!(
                plan.selected["tests/reads.rs"]
                    .iter()
                    .any(|function| function == observer),
                "{observer}: {plan:?}"
            );
        }
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn extension_trait_method_on_path_is_not_fixture_exempt() {
        let source = r#"use lib_a::Check;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture.txt");
    let _ = std::fs::read_to_string(&fixture).unwrap();
}
#[test] fn trait_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    assert!(std::path::Path::new("tests/reads.rs").contains("assert_eq!(1,1)"));
}
#[test] fn trait_as_path_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    let _ = std::path::Path::new("tests/reads.rs").as_path();
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 1");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        for observer in ["trait_observer", "trait_as_path_observer"] {
            assert!(
                plan.selected["tests/reads.rs"]
                    .iter()
                    .any(|function| function == observer),
                "{observer}: {plan:?}"
            );
        }
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn shadowed_std_root_constructor_is_not_fixture_exempt() {
        let source = r#"use lib_a as core;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
}
#[test] fn shadow_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    core::path::Path::new("tests/reads.rs");
}
#[test] fn local_shadow_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    use lib_a as core;
    core::path::Path::new("tests/reads.rs");
}
#[test] fn extern_shadow_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    extern crate lib_a as core;
    core::path::Path::new("tests/reads.rs");
}
#[test] fn nested_shadow_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    { extern crate lib_a as core; core::path::Path::new("tests/reads.rs"); }
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 2");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        for observer in [
            "shadow_observer",
            "local_shadow_observer",
            "extern_shadow_observer",
            "nested_shadow_observer",
        ] {
            assert!(
                plan.selected["tests/reads.rs"]
                    .iter()
                    .any(|function| function == observer),
                "{observer}: {plan:?}"
            );
        }
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn shadowed_import_root_does_not_trust_fixture_types() {
        let source = r#"use std::path::Path;
use lib_a as std;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
}
#[test] fn root_alias_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    let _ = Path::new("tests/reads.rs");
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 2");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|function| function == "root_alias_observer"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn formatting_macro_implicit_capture_is_not_fixture_exempt() {
        let source = r#"use lib_b::CHECK;

#[test] fn edited() { assert_eq!(1, 1); }
#[test] fn fixture_reader() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
}
#[test] fn format_observer() {
    let _ = std::fs::read_to_string("fixture.txt").unwrap();
    assert_eq!(format!("{CHECK}"), "ok");
}
#[test] fn unrelated() {}
"#;
        let fixture_reads = source
            .match_indices("read_to_string")
            .map(|(offset, _)| offset as u32)
            .collect();
        let after = source.replace("1, 1", "2, 2");
        let mut index = Index::isolated_test(fixture_reads);
        assert!(
            index
                .add("tests/reads.rs", "", &after, Some(source))
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/reads.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/reads.rs"]
                .iter()
                .any(|function| function == "format_observer"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("fixture_reader"), "{plan:?}");
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
    }

    #[test]
    fn trait_implementations_only_allow_isolated_edits_outside_implicit_calls() {
        fn isolate(source: &str) -> Option<Selection> {
            let mut index = Index::isolated_test(BTreeSet::new());
            index.add(
                "tests/prices.rs",
                "",
                &source.replace("1, 1", "2, 1"),
                Some(source),
            )?;
            index.finish(&BTreeSet::from(["tests/prices.rs"]))
        }
        let source = r#"#![cfg_attr(test, allow(clippy::unwrap_used))]
            struct Guard;
            struct State { items: Vec<usize> }
            impl Drop for Guard { fn drop(&mut self) { cleanup(); } }
            fn cleanup() {}
            #[test] fn edited() { assert_eq!(1, 1); }
            #[test] fn other() {
                let _guard = Guard;
                let _state = State { items: vec![] };
                let _ = std::fs::create_dir_all("tmp");
            }
        "#;
        assert!(
            isolate(source).is_none(),
            "trait implementations must retain the original test plan"
        );
        assert!(
            isolate(&source.replace("fn cleanup() {}", "fn cleanup() { edited(); }")).is_none()
        );
        assert!(
            isolate(&source.replace("allow(clippy::unwrap_used)", "custom_attribute")).is_none()
        );
        assert!(isolate(&source.replace("cleanup();", "assert_eq!(1, 1);")).is_none());
        assert!(isolate(&source.replace("create_dir_all", "read_dir")).is_none());
        assert!(isolate(&source.replace("items: vec!", "items: custom::vec!")).is_none());
        assert!(edit(source, &source.replace("1, 1", "2, 1")).is_none());
    }

    #[test]
    fn extension_method_name_collision_keeps_source_validators_selected() {
        let source = r#"use helper::VerifySource;
fn verify_source() {}
#[test] fn edited() { 1; }
#[test] fn other() { "tests/example.rs".verify_source(); }
#[test] fn unrelated() { 4; }
"#;
        let mut index = Index::isolated_test(BTreeSet::new());
        assert!(
            index
                .add(
                    "tests/example.rs",
                    "",
                    &source.replace("1;", "2;"),
                    Some(source),
                )
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/example.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/example.rs"]
                .iter()
                .any(|function| function == "other"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
        assert!(!plan.skip.contains("other"), "{plan:?}");
    }

    #[test]
    fn formatting_capture_with_trait_impl_retains_tests() {
        let source = r#"use helper::CHECK;
struct Guard;
impl Drop for Guard { fn drop(&mut self) {} }
#[test] fn edited() { 1; }
#[test] fn other() { format!("{CHECK}"); }
"#;
        let mut index = Index::isolated_test(BTreeSet::new());
        assert!(
            index
                .add(
                    "tests/prices.rs",
                    "",
                    &source.replace("1;", "2;"),
                    Some(source),
                )
                .is_some()
        );
        assert!(
            index.finish(&BTreeSet::from(["tests/prices.rs"])).is_none(),
            "trait implementation must not allow formatting-based skips"
        );
    }

    #[test]
    fn formatting_macro_captures_stay_opaque_in_isolated_tests() {
        let source = r#"use helper::CHECK;
#[test] fn edited() { 1; }
#[test] fn other() { format!("{CHECK}"); }
#[test] fn unrelated() { 4; }
"#;
        let mut index = Index::isolated_test(BTreeSet::new());
        assert!(
            index
                .add(
                    "tests/prices.rs",
                    "",
                    &source.replace("1;", "2;"),
                    Some(source),
                )
                .is_some()
        );
        let plan = index
            .finish(&BTreeSet::from(["tests/prices.rs"]))
            .expect("expected exact selection");
        assert!(
            plan.selected["tests/prices.rs"]
                .iter()
                .any(|function| function == "other"),
            "{plan:?}"
        );
        assert!(plan.skip.contains("unrelated"), "{plan:?}");
        assert!(!plan.skip.contains("other"), "{plan:?}");
    }

    #[test]
    fn macro_in_const_generic_signature_rejects_isolated_refinement() {
        let source = r#"struct Source<const N: usize>;
fn helper() -> Source<{ include_str!("tests/prices.rs").len() }> { Source }
#[test] fn edited() { 1; }
#[test] fn other() { helper(); }
"#;
        let mut index = Index::isolated_test(BTreeSet::new());
        assert!(
            index
                .add(
                    "tests/prices.rs",
                    "",
                    &source.replace("1;", "2;"),
                    Some(source),
                )
                .is_none(),
            "signature macros are outside the dependency graph"
        );
    }
    #[test]
    fn dispatch_distinguishes_methods_and_retains_unknown_receivers() {
        let source = r#"
            trait Store { fn save(&mut self); fn load(&mut self); }
            struct A; struct B;
            impl Store for A { fn save(&mut self) { 1; } fn load(&mut self) {} }
            impl Store for B { fn save(&mut self) {} fn load(&mut self) { A.save(); } }
            fn persist<S: Store>(s: &mut S) { s.save(); }
            fn forward<S: Store>(s: &mut S) { persist(s); }
            #[test] fn edited() { let mut db = A; forward(&mut db); }
            #[test] fn same_receiver() { A.load(); }
            #[test] fn same_method() { let mut db = B; forward(&mut db); }
            #[test] fn delegates() { B.load(); }
            #[test] fn unknown() { let db: &mut dyn Store = if true { &mut A } else { &mut B }; db.save(); }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("expected dispatch selection")
        };
        assert_eq!(plan.selected["lib.rs"], ["delegates", "edited", "unknown"]);
        assert_eq!(
            plan.skip,
            ["same_method".into(), "same_receiver".into()].into()
        );
        assert!(edit(source, &source.replace("persist(s);", "s.load();")).is_none());
        assert!(
            edit(
                source,
                &source
                    .replace("1;", "2;")
                    .replace("struct A;", "pub struct A;")
            )
            .is_none()
        );
    }

    #[test]
    fn trait_dispatch_requires_a_closed_harness() {
        let base = "trait Save { fn save(&self); } struct A; impl Save for A { fn save(&self) { \
                    1; } } #[test] fn hit() { A.save(); } #[test] fn unrelated() {}";
        for extra in [
            "impl Drop for A { fn drop(&mut self) {} }",
            "mod external;",
            "use another::A;",
            "trait Other { fn save(&self); }",
            "mod tests { use super::A as B; struct B; }",
        ] {
            let source = format!("{base} {extra}");
            assert!(
                edit(&source, &source.replace("1;", "2;")).is_none(),
                "{extra}"
            );
        }
        let shadow = format!(
            "{base} fn helper() {{}} mod tests {{ #[test] fn helper() {{ super::A.save(); }} }}"
        );
        let Some(plan) = edit(&shadow, &shadow.replace("1;", "2;")) else {
            panic!("separate module scopes")
        };
        assert_eq!(plan.selected["lib.rs"], ["hit", "tests::helper"]);
    }

    #[test]
    fn dispatch_shares_exclusions_across_cargo_harnesses() {
        let source = "pub trait Save { fn save(&self); } pub struct A; impl Save for A { fn \
                      save(&self) { 1; } } #[test] fn shared() {} #[test] fn local() {}";
        let mut index = Index::default();
        index.add_dependency("app.rs", "renamed", "lib.rs");
        assert!(
            index
                .add(
                    "app.rs",
                    "",
                    "use renamed::{A, Save}; #[test] fn shared() { A.save(); }",
                    None
                )
                .is_some()
        );
        assert!(
            index
                .add("lib.rs", "", &source.replace("1;", "2;"), Some(source))
                .is_some()
        );
        let Some(plan) = index.finish(&BTreeSet::from(["app.rs", "lib.rs"])) else {
            panic!("missing plan")
        };
        assert_eq!(plan.skip, ["local".into()].into());
        assert_eq!(plan.selected["lib.rs"], ["shared"]);
        assert_eq!(plan.selected["app.rs"], ["shared"]);
    }

    #[test]
    fn dispatch_resolves_equal_method_names_by_trait_bound() {
        let source = r#"
            trait Write { fn check(&self); }
            trait Read { fn check(&self); }
            struct Db;
            impl Write for Db { fn check(&self) { 1; } }
            impl Read for Db { fn check(&self) { 2; } }
            fn write<T: Write>(db: T) { db.check(); }
            fn read(db: &dyn Read) { db.check(); }
            #[test] fn writing() { write(Db); }
            #[test] fn reading() { read(&Db); }
            #[test] fn uncertain() { if true { write(Db); } }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "3;")) else {
            panic!("missing plan")
        };
        assert_eq!(plan.selected["lib.rs"], ["uncertain", "writing"]);
        assert_eq!(plan.skip, ["reading".into()].into());
    }

    #[test]
    fn dispatch_follows_struct_initializers_constructors_and_factory_results() {
        let source = r#"
            trait Score { fn score(&self) -> u32; }
            struct X { n: u32 }
            struct Y(u32);
            impl X { fn new(n: u32) -> Self { Self { n } } }
            impl Y { fn new(n: u32) -> Self { Self(n) } }
            impl Score for X { fn score(&self) -> u32 { self.n } }
            impl Score for Y { fn score(&self) -> u32 { self.0 } }
            fn factory() -> impl Score { let y = Y::new(1); y }
            #[test] fn direct() { X { n: 1 }.score(); }
            #[test] fn constructor() { X::new(1).score(); }
            #[test] fn nested() { Y(X::new(1).score()).score(); }
            #[test] fn dynamic() { let n = if true { 1 } else { 2 }; Y(n).score(); }
            #[test] fn tuple() { Y(1).score(); }
            #[test] fn returned() { factory().score(); }
        "#;
        let Some(plan) = edit(source, &source.replace("self.n", "0")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["constructor", "direct", "dynamic", "nested"]
        );
        let Some(plan) = edit(source, &source.replace("self.0", "0")) else {
            panic!("missing tuple plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["dynamic", "nested", "returned", "tuple"]
        );
        let opaque = source.replace("n: u32 }", "n: External }");
        assert!(edit(&opaque, &opaque.replace("self.n", "0")).is_none());
    }

    #[test]
    fn dispatch_separates_defaults_overrides_and_supertrait_calls() {
        let source = r#"trait Base { fn value(&self) -> u32; }
trait Store: Base {
 fn save(&self) -> u32 { 11 }
 fn check(&self) -> u32 { self.save() }
 fn load(&self) -> u32 { self.value() }
}
struct A; struct B;
impl Base for A { fn value(&self) -> u32 { 21 } }
impl Base for B { fn value(&self) -> u32 { 22 } }
impl Store for A {}
impl Store for B { fn save(&self) -> u32 { 12 } }
fn persist<T:Store>(db:T) -> u32 { db.check() }
#[test] fn inherited() { assert_eq!(A.save(),11); }
#[test] fn overridden() { assert_eq!(B.save(),12); }
#[test] fn through_a() { assert_eq!(persist(A),11); }
#[test] fn through_b() { assert_eq!(persist(B),12); }
#[test] fn parent_a() { assert_eq!(A.load(),21); }
#[test] fn parent_b() { assert_eq!(B.load(),22); }
#[test] fn explicit() { assert_eq!(Store::save(&A), 11); }
#[test] fn qualified() { assert_eq!(<B as Store>::save(&B), 12); }
"#;
        for (value, expected) in [
            (11, vec!["explicit", "inherited", "through_a"]),
            (12, vec!["overridden", "qualified", "through_b"]),
            (21, vec!["parent_a"]),
            (22, vec!["parent_b"]),
        ] {
            let Some(plan) = edit(source, &source.replace(&format!("{{ {value} }}"), "{ 0 }"))
            else {
                panic!("missing dispatch for {value}")
            };
            assert_eq!(plan.selected["lib.rs"], expected);
        }
        for unsupported in [
            source.replace("Store: Base", "Store: External"),
            source.replace(
                "fn save(&self) -> u32 { 12 }",
                "#[cfg(test)] fn save(&self) -> u32 { 12 }",
            ),
        ] {
            assert!(edit(&unsupported, &unsupported.replace("{ 11 }", "{ 0 }")).is_none());
        }
    }

    #[test]
    fn dispatch_retains_parent_method_under_mut_supertrait_collision() {
        let source = r#"
            trait Parent { fn check(&self) -> u32; }
            trait Child: Parent { fn check(&mut self) -> u32; }
            struct A;
            impl Parent for A { fn check(&self) -> u32 { 1 } }
            impl Child for A { fn check(&mut self) -> u32 { 2 } }
            fn via_ref<T: Child>(x: &T) -> u32 { x.check() }
            fn via_mut<T: Child>(x: &mut T) -> u32 { x.check() }
            fn via_dyn(x: &dyn Child) -> u32 { x.check() }
            #[test] fn direct() { assert_eq!(Parent::check(&A), 1); }
            #[test] fn regression() { assert_eq!(via_ref(&A), 1); }
            #[test] fn dynamic() { assert_eq!(via_dyn(&A), 1); }
            #[test] fn mutating() { let mut a = A; assert_eq!(via_mut(&mut a), 2); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("{ 1 }", "{ 0 }")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["direct", "dynamic", "mutating", "regression"],
            "supertrait method collisions must retain tests for every receiver mutability"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_retains_parent_method_under_reverse_supertrait_collision() {
        let source = r#"
            trait Parent { fn check(&mut self) -> u32; }
            trait Child: Parent { fn check(&self) -> u32; }
            struct A;
            impl Parent for A { fn check(&mut self) -> u32 { 1 } }
            impl Child for A { fn check(&self) -> u32 { 2 } }
            fn via_ref<T: Child>(x: &T) -> u32 { x.check() }
            fn via_mut<T: Child>(x: &mut T) -> u32 { x.check() }
            #[test] fn direct() { assert_eq!(Parent::check(&mut A), 1); }
            #[test] fn immutable() { assert_eq!(via_ref(&A), 2); }
            #[test] fn regression() { let mut a = A; assert_eq!(via_mut(&mut a), 1); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("{ 1 }", "{ 0 }")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["direct", "immutable", "regression"],
            "reverse child &self and parent &mut self collisions must retain tests"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_bounds_dense_supertrait_graph_traversal() {
        let part = format!("m{}", "a".repeat(200));
        let module = format!("{part}::{part}::{part}");
        let mut source = format!("mod {part} {{ mod {part} {{ mod {part} {{\n");
        source.push_str("pub struct A;\n");
        source.push_str("pub trait T0 { fn check(&self) -> u32; fn changed(&self) -> u32; }\n");
        for i in 1..100 {
            let parents = (0..i)
                .map(|j| format!("T{j}"))
                .collect::<Vec<_>>()
                .join(" + ");
            source.push_str(&format!("pub trait T{i}: {parents} {{}}\n"));
        }
        source.push_str("pub trait Unrelated { fn check(&self) -> u32; }\n");
        source.push_str(
            "impl T0 for A { fn check(&self) -> u32 { 2 } fn changed(&self) -> u32 { 1 } }\n",
        );
        for i in 1..100 {
            source.push_str(&format!("impl T{i} for A {{}}\n"));
        }
        source.push_str("impl Unrelated for A { fn check(&self) -> u32 { 3 } }\n");
        source.push_str("fn call<T: T99>(x: &T) -> u32 { x.check() }\n");
        source.push_str("#[test] fn direct() { assert_eq!(T0::changed(&A), 1); }\n");
        source.push_str("#[test] fn unrelated() { 4; }\n");
        source.push_str("#[test] fn dense() { ");
        for _ in 0..1000 {
            source.push_str("call(&A); ");
        }
        source.push_str("}\n}\n}\n}\n");
        let Some(plan) = edit(&source, &source.replace("{ 1 }", "{ 0 }")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            [format!("{module}::dense"), format!("{module}::direct")],
            "dense supertrait walks must charge the shared evaluation budget"
        );
        assert_eq!(plan.skip, [format!("{module}::unrelated")].into());
    }

    #[test]
    fn dispatch_clears_default_trait_interfaces_from_concrete_returns() {
        let source = r#"
            trait OutOfScope {
                fn me_ref(&self) -> &Self { self }
                fn me_value(self) -> Self { self }
                fn check(&self) -> u32 { 2 }
            }
            trait Imported { fn check(&self) -> u32; }
            struct A;
            impl OutOfScope for A {}
            impl Imported for A { fn check(&self) -> u32 { 1 } }
            mod hidden {
                use super::{A, OutOfScope};
                pub fn via_ref(a: &A) -> &A { a.me_ref() }
                pub fn via_value(a: A) -> A { a.me_value() }
            }
            mod tests {
                use super::{A, Imported, hidden};
                #[test] fn by_ref() { let value = hidden::via_ref(&A); assert_eq!(value.check(), 1); }
                #[test] fn by_value() { let value = hidden::via_value(A); assert_eq!(value.check(), 1); }
                #[test] fn direct() { assert_eq!(Imported::check(&A), 1); }
                #[test] fn unrelated() { 4; }
            }
        "#;
        let Some(plan) = edit(source, &source.replace("1 }", "0 }")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["tests::by_ref", "tests::by_value", "tests::direct"],
            "default Self/&Self returns must not leak the declaring trait interface"
        );
        assert_eq!(plan.skip, ["tests::unrelated".into()].into());
    }

    #[test]
    fn dispatch_tracks_trait_interface_through_trait_object_upcasts() {
        let source = r#"
            trait Parent { fn check(&self) -> u32; }
            trait Child: Parent { fn check(&self) -> u32; }
            struct A;
            impl Parent for A { fn check(&self) -> u32 { 1 } }
            impl Child for A { fn check(&self) -> u32 { 2 } }
            fn upcast(x: &dyn Child) -> &dyn Parent { x }
            fn from_child(child: &dyn Child) -> u32 {
                let parent: &dyn Parent = child;
                parent.check()
            }
            fn from_parent(parent: &dyn Parent) -> u32 { parent.check() }
            #[test] fn smoke() { assert_eq!(from_parent(&A), 1); }
            #[test] fn typed_local() { assert_eq!(from_child(&A), 1); }
            #[test] fn returned() { assert_eq!(upcast(&A).check(), 1); }
            #[test] fn child_ok() { let child: &dyn Child = &A; assert_eq!(child.check(), 2); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("{ 1 }", "{ 0 }")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["child_ok", "returned", "smoke", "typed_local"],
            "supertrait method collisions must retain affected tests"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_resolves_self_calls_in_trait_defaults() {
        let source = r#"
            trait Store {
                fn save(&self) -> u32 { 11 }
                fn check(&self) -> u32 { Self::save(self) }
            }
            struct A;
            impl A { fn save(_: &Self) -> u32 { 99 } }
            impl Store for A {}
            #[test] fn check() { assert_eq!(A.check(), 11); }
            #[test] fn explicit() { assert_eq!(Store::save(&A), 11); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("{ 11 }", "{ 0 }")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["check", "explicit"],
            "Self::method in a trait default must resolve to the trait method"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_retains_associated_calls_shadowed_by_generic_parameters() {
        let source = r#"
            trait Check { fn check(&self); }
            struct T;
            impl T { fn check(value: &T) {} }
            impl Check for T { fn check(&self) {} }
            struct Db;
            impl Check for Db { fn check(&self) { 1; } }
            fn run<T: Check>(x: &T) { T::check(x); }
            #[test] fn direct() { Db.check(); }
            #[test] fn affected() { run(&Db); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["affected", "direct"],
            "shadowed generic associated calls must retain their test"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_clears_generic_trait_bounds_from_returned_values() {
        let source = r#"
            trait Read { fn check(&self); }
            mod write { pub trait Write { fn check(self); } }
            struct Db;
            impl Read for Db { fn check(&self) { 1; } }
            impl write::Write for Db { fn check(self) { 2; } }
            fn pass<T: write::Write>(db: T) -> T { db }
            fn pass_ref<T: write::Write>(db: &T) -> &T { db }
            fn read(db: &dyn Read) { db.check(); }
            mod tests {
                use super::{Db, Read, pass, pass_ref, read};
                #[test] fn direct() { read(&Db); }
                #[test] fn returned_by_value() { let db = pass(Db); db.check(); }
                #[test] fn returned_by_reference() { let db = Db; let db = pass_ref(&db); db.check(); }
                #[test] fn unrelated() { 4; }
            }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "3;")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            [
                "tests::direct",
                "tests::returned_by_reference",
                "tests::returned_by_value"
            ],
            "returned concrete values must not keep helper-local generic bounds"
        );
        assert_eq!(plan.skip, ["tests::unrelated".into()].into());
    }

    #[test]
    fn dispatch_retains_calls_after_reference_clone_dispatch() {
        let source = r#"
            trait CloneInto { fn clone(self) -> Other; }
            struct Db;
            struct Other;
            impl CloneInto for Db { fn clone(self) -> Other { Other } }
            impl Other { fn check(&self) {} }
            impl Db { fn check(&self) { 1; } }
            #[test] fn direct() { Db.check(); }
            #[test] fn affected() { let db = &Db; let cloned = db.clone(); cloned.check(); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["affected", "direct"],
            "reference Clone calls must keep the test selected"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_retains_calls_after_ref_pattern_clone_dispatch() {
        let source = r#"
            trait CloneInto { fn clone(self) -> Other; }
            struct Db;
            struct Other;
            impl CloneInto for Db { fn clone(self) -> Other { Other } }
            impl Other { fn check(&self) {} }
            impl Db { fn check(&self) { 1; } }
            #[test] fn direct() { Db.check(); }
            #[test] fn affected() { let ref db = Db; let cloned = db.clone(); cloned.check(); }
            #[test] fn typed() { let db: &Db = &Db; let cloned = db.clone(); cloned.check(); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["affected", "direct", "typed"],
            "ref and typed reference bindings must keep clone tests selected"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_retains_calls_after_typed_receiver_clone_dispatch() {
        let source = r#"
            trait CloneInto { fn clone(self) -> Other; }
            struct Db;
            struct Other;
            impl CloneInto for Db { fn clone(self) -> Other { Other } }
            impl Other { fn check(&self) {} }
            impl Db {
                fn check(&self) { 1; }
                fn run(self: &Self) { let cloned = self.clone(); cloned.check(); }
            }
            #[test] fn direct() { Db.check(); }
            #[test] fn affected() { Db.run(); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["affected", "direct"],
            "typed &Self receivers must keep clone tests selected"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_retains_calls_after_prelude_conversion_trait_candidates() {
        let source = r#"
            trait Convert { fn into(self) -> Other; }
            struct Db;
            struct Other;
            impl Convert for Db { fn into(self) -> Other { Other } }
            impl Other { fn check(&self) {} }
            impl Db { fn check(&self) { 1; } }
            mod tests {
                use super::Db;
                #[test] fn affected() { let db: Db = Db.into(); db.check(); }
            }
            #[test] fn direct() { Db.check(); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["direct", "tests::affected"],
            "prelude conversion names must not use unrelated local trait candidates"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_retains_identity_conversion_after_borrowed_inherent_into() {
        let source = r#"
            trait Check { fn check(&self); }
            struct Db;
            struct Other;
            impl Check for Db { fn check(&self) { 1; } }
            impl Other { fn check(&self) {} }
            impl Db { fn into(&self) -> Other { Other } }
            #[test] fn direct() { Db.check(); }
            #[test] fn affected() { let db: Db = Db.into(); db.check(); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["affected", "direct"],
            "borrowed inherent into must not model the standard by-value identity conversion"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_retains_downstream_test_only_inherent_collision() {
        let source = r#"
            trait Make { fn make(&self) -> Db; }
            struct Db;
            struct Other;
            impl Make for Db { fn make(&self) -> Db { Db } }
            impl Db {
                fn check(&self) { 1; }
                #[cfg(test)]
                fn make(_db: &Db) -> Other { Other }
            }
            impl Other { fn check(&self) {} }
            #[test] fn direct() { Db.check(); }
            #[test] fn affected() { Db::make(&Db).check(); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["affected", "direct"],
            "test-only inherent collisions must retain downstream affected tests"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_retains_unit_test_shadowing_of_trait_method() {
        let source = r#"
            trait Make { fn make(&self) -> Db; }
            struct Db;
            struct Other;
            impl Make for Db { fn make(&self) -> Db { Db } }
            impl Db {
                fn check(&self) {}
                #[cfg(test)]
                fn make(&self) -> Other { Other }
            }
            impl Other { fn check(&self) { 1; } }
            #[test] fn direct() { Other.check(); }
            #[test] fn affected() { Db.make().check(); }
            #[test] fn unrelated() { 4; }
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["lib.rs"],
            ["affected", "direct"],
            "cfg(test) inherent methods active in unit-test builds must retain affected tests"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_propagates_out_of_line_cfg_test_module_ancestry() {
        let lib_before = r#"
            pub trait Make { fn make(&self) -> Db; }
            pub struct Db;
            pub struct Other;
            impl Make for Db { fn make(&self) -> Db { Db } }
            impl Db { pub fn check(&self) { 1; } }
            #[cfg(test)] mod tests;
        "#;
        let lib_after = lib_before.replace("1;", "2;");
        let tests = r#"
            use super::{Db, Other};
            impl Db { pub fn make(_db: &Db) -> Other { Other } }
            impl Other { pub fn check(&self) {} }
        "#;
        let app = r#"
            use backend::{Db, Make};
            #[test] fn direct() { Db.check(); }
            #[test] fn affected() { Db::make(&Db).check(); }
            #[test] fn unrelated() { 4; }
        "#;
        let mut index = Index::default();
        index.add_dependency("app.rs", "backend", "lib.rs");
        let children = index
            .add_with_cfg_test("lib.rs", "", &lib_after, Some(lib_before), false)
            .expect("add library root");
        let tests_module = children
            .into_iter()
            .find(|module| module.name == "tests")
            .expect("out-of-line module");
        assert!(
            tests_module.cfg_test,
            "out-of-line cfg(test) modules must carry parent ancestry"
        );
        assert!(
            index
                .add_with_cfg_test(
                    "lib.rs",
                    &tests_module.name,
                    tests,
                    None,
                    tests_module.cfg_test,
                )
                .is_some()
        );
        assert!(index.add("app.rs", "", app, None).is_some());
        let Some(plan) = index.finish(&BTreeSet::from(["app.rs"])) else {
            panic!("missing dispatch plan")
        };
        assert_eq!(
            plan.selected["app.rs"],
            ["affected", "direct"],
            "downstream tests must be retained when cfg(test) ancestry crosses files"
        );
        assert_eq!(plan.skip, ["unrelated".into()].into());
    }

    #[test]
    fn dispatch_offsets_are_local_to_each_file() {
        let mut index = Index::default();
        let root = "trait Save {fn save(&self);} mod a; mod b; #[test] fn one() { a::Db.save(); } \
                    #[test] fn two() { b::Db.save(); }";
        let body = "use super::Save; pub struct Db; impl Save for Db {fn save(&self){1;}}";
        assert!(index.add("lib.rs", "", root, None).is_some());
        assert!(index.add("lib.rs", "b", body, None).is_some());
        assert!(
            index
                .add("lib.rs", "a", &body.replace("1;", "2;"), Some(body))
                .is_some()
        );
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs"])) else {
            panic!("missing plan")
        };
        assert_eq!(plan.selected["lib.rs"], ["one"]);
        assert_eq!(plan.skip, ["two".into()].into());
    }

    #[test]
    fn signature_scoped_drop_impl_disables_dispatch() {
        let source = r#"
            trait Store { fn save(&self); }
            struct A; struct B;
            impl Store for A { fn save(&self) { 1; } }
            impl Store for B { fn save(&self) { A.save(); } }
            fn helper(x: [u8; { struct Guard; impl Drop for Guard { fn drop(&mut self) { A.save(); } } 0 }]) -> u8 { x[0] }
            #[test] fn smoke() { A.save(); }
            #[test] fn destructor() { let _ = B; }
        "#;
        assert!(
            edit(source, &source.replace("1;", "2;")).is_none(),
            "signature-scoped Drop implementations must retain the whole harness"
        );
    }

    #[test]
    fn dispatch_rejects_where_clause_supertraits() {
        let source = r#"
            trait Parent { fn check(&self); }
            trait Child where Self: Parent { fn check(self); }
            struct A;
            impl Parent for A { fn check(&self) { 1; } }
            impl Child for A { fn check(self) {} }
            fn direct<T: Parent>(x: &T) { x.check(); }
            fn inherited<T: Child>(x: &T) { x.check(); }
            #[test] fn smoke() { direct(&A); }
            #[test] fn regression() { inherited(&A); }
        "#;
        assert!(
            edit(source, &source.replace("1;", "2;")).is_none(),
            "where-clause supertraits must retain the whole harness"
        );
    }

    #[test]
    fn rust_2015_ambiguous_import_roots_disable_dispatch() {
        let root = r#"
            trait Save { fn check(&self); }
            struct Db;
            impl Save for Db { fn check(&self) { 1; } }
            mod checks;
            #[test] fn root() { Db.check(); }
        "#;
        let checks = r#"
            use Db as Other;
            use super::Save;
            struct Db;
            impl Save for Db { fn check(&self) { 3; } }
            #[test] fn affected() { Other.check(); }
        "#;
        let mut index = Index::default();
        assert!(
            index
                .add("lib.rs", "", &root.replace("1;", "2;"), Some(root))
                .is_some()
        );
        assert!(index.add("lib.rs", "checks", checks, None).is_some());
        assert!(
            index.finish(&BTreeSet::from(["lib.rs"])).is_none(),
            "ambiguous edition import roots must retain the harness"
        );
    }

    #[test]
    fn rust_2015_inline_module_ambiguous_import_roots_disable_dispatch() {
        let source = r#"
            trait Save { fn check(&self); }
            struct Db;
            impl Save for Db { fn check(&self) { 1; } }
            mod checks {
                use Db as Other;
                use super::Save;
                struct Db;
                impl Save for Db { fn check(&self) { 3; } }
                #[test] fn affected() { Other.check(); }
            }
            #[test] fn root() { Db.check(); }
        "#;
        assert!(
            edit(source, &source.replace("1;", "2;")).is_none(),
            "ambiguous 2015 inline-module import roots must retain the harness"
        );
    }

    #[test]
    fn rust_2015_imported_root_alias_ambiguity_disables_dispatch() {
        let source = r#"
            trait Save { fn check(&self); }
            mod model {
                use super::Save;
                pub struct Db;
                impl Save for Db { fn check(&self) { 1; } }
            }
            use model::Db;
            mod checks {
                use Db as Other;
                use super::Save;
                struct Db;
                impl Save for Db { fn check(&self) { 3; } }
                #[test] fn affected() { Other.check(); }
            }
            #[test] fn root() { Db.check(); }
        "#;
        assert!(
            edit(source, &source.replace("1;", "2;")).is_none(),
            "ambiguous 2015 imported-root aliases must retain the harness"
        );
    }

    #[test]
    fn dispatch_rejects_generic_type_shadowing_qualified_calls() {
        let source = r#"
            trait Save { fn check(&self); }
            mod T {
                pub fn check(_: &u8) -> u32 { 3; }
            }
            struct A;
            impl Save for A { fn check(&self) { 1; } }
            fn direct<T: Save>(x: &T) { x.check(); }
            fn helper<T: Save>(db: &T) { T::check(db); }
            #[test] fn smoke() { direct(&A); }
            #[test] fn regression() { helper(&A); }
            #[test] fn unrelated() {}
        "#;
        let Some(plan) = edit(source, &source.replace("1;", "2;")) else {
            panic!("expected selection")
        };
        assert!(
            plan.selected["lib.rs"]
                .iter()
                .any(|function| function == "regression"),
            "{plan:?}"
        );
        assert!(!plan.skip.contains("regression"), "{plan:?}");
        assert_eq!(plan.skip, ["unrelated".to_string()].into());
    }

    #[test]
    fn type_position_keywords_preserve_narrowing() {
        let source = r#"
            fn unused(_: impl Sized) {}
            fn pointer(_: fn() -> ()) {}
            fn generic<const N: usize>() {}
            fn return_impl() -> impl Sized { () }
            fn lifetime(_: &'static impl Sized) {}
            fn raw(_: *const u8) {}
            fn price() -> u32 { 1 }
            #[test] fn hit() { price(); }
            #[test] fn other() {}
        "#;
        let Some(plan) = edit(source, &source.replace("{ 1 }", "{ 2 }")) else {
            panic!("type-position keywords must not disable refinement")
        };
        assert_eq!(plan.skip, ["other".to_string()].into());
        assert_eq!(plan.selected["lib.rs"], ["hit"]);
    }

    #[test]
    fn raw_identifier_function_and_module_match_ordinary_selection() {
        let ordinary = r#"
            mod gen_mod {
                pub fn match_fn() -> u32 { 1 }
            }
            fn price() -> u32 { 10 }
            fn cost() -> u32 { 20 }
            #[cfg(test)]
            mod tests {
                use super::*;
                #[test] fn calls_match() { crate::gen_mod::match_fn(); }
                #[test] fn calls_price() { price(); }
                #[test] fn calls_cost() { cost(); }
                #[test] fn sibling() {}
            }
        "#;
        let raw = r#"
            mod r#gen {
                pub fn r#match() -> u32 { 1 }
            }
            fn r#price() -> u32 { 10 }
            fn cost() -> u32 { 20 }
            #[cfg(test)]
            mod tests {
                use super::*;
                #[test] fn calls_match() { crate::r#gen::r#match(); }
                #[test] fn calls_price() { price(); }
                #[test] fn calls_cost() { r#cost(); }
                #[test] fn sibling() {}
            }
        "#;

        for (from, to, expected_kept) in [
            ("{ 1 }", "{ 2 }", "tests::calls_match"),
            ("{ 10 }", "{ 11 }", "tests::calls_price"),
            ("{ 20 }", "{ 21 }", "tests::calls_cost"),
        ] {
            let Some(ord_plan) = edit(ordinary, &ordinary.replace(from, to)) else {
                panic!("expected ordinary selection for {from} -> {to}");
            };
            let Some(raw_plan) = edit(raw, &raw.replace(from, to)) else {
                panic!("expected raw-identifier selection for {from} -> {to}");
            };
            assert_eq!(raw_plan.selected, ord_plan.selected);
            assert_eq!(raw_plan.skip, ord_plan.skip);
            assert_eq!(raw_plan.selected["lib.rs"], [expected_kept]);
            assert!(raw_plan.skip.contains("tests::sibling"));
        }
    }

    #[test]
    fn raw_identifier_imports_and_ambiguous_references_fail_open() {
        let ordinary = r#"
            use schemars::gen_mod::SchemaGenerator;
            fn price() -> u32 { 1 }
            #[test] fn caller() { price(); }
            #[test] fn uses_import() { SchemaGenerator; }
            #[test] fn qualified_external() { dep::gen_mod::check(); }
            #[test] fn turbofish_external() { gen_mod::<u32>(); }
            #[test] fn sibling() {}
        "#;
        let raw = r#"
            use schemars::r#gen::SchemaGenerator;
            fn price() -> u32 { 1 }
            #[test] fn caller() { price(); }
            #[test] fn uses_import() { SchemaGenerator; }
            #[test] fn qualified_external() { dep::r#gen::check(); }
            #[test] fn turbofish_external() { r#gen::<u32>(); }
            #[test] fn sibling() {}
        "#;
        let Some(ord_plan) = edit(ordinary, &ordinary.replace("{ 1 }", "{ 2 }")) else {
            panic!("expected ordinary selection with external import");
        };
        let Some(raw_plan) = edit(raw, &raw.replace("{ 1 }", "{ 2 }")) else {
            panic!("expected raw-identifier selection with external import");
        };
        assert_eq!(raw_plan.selected, ord_plan.selected);
        assert_eq!(raw_plan.skip, ord_plan.skip);
        assert_eq!(raw_plan.skip, ["sibling".to_owned()].into());
        assert_eq!(
            raw_plan.selected["lib.rs"],
            ["caller", "qualified_external", "turbofish_external", "uses_import"]
        );

        let read_alias = r#"
            use std::fs::r#read as r#load;
            fn price() -> u32 { 1 }
            #[test] fn caller() { price(); }
            #[test] fn reader() { r#load("a"); }
            #[test] fn sibling() {}
        "#;
        let Some(read_plan) = edit(read_alias, &read_alias.replace("{ 1 }", "{ 2 }")) else {
            panic!("expected selection with raw-ident fs alias");
        };
        assert_eq!(read_plan.skip, ["sibling".to_owned()].into());
        assert_eq!(read_plan.selected["lib.rs"], ["caller", "reader"]);

        for fail_open in [
            "fn price() -> u32 { 1 } #[test] fn caller() { price(); r#match!(); } #[test] fn sibling() {}",
            "fn price() -> u32 { 1 } #[test] fn caller() { price(); r#gen!(); } #[test] fn sibling() {}",
            "use custom::r#assert; fn price() -> u32 { 1 } #[test] fn caller() { price(); } #[test] fn sibling() {}",
            "use custom::foo as r#test; fn price() -> u32 { 1 } #[test] fn caller() { price(); } #[test] fn sibling() {}",
            "fn price() -> u32 { 1 } #[test] fn r#gen() { price(); } #[test] fn sibling() {}",
            "fn price() -> u32 { 1 } #[test] fn r#normal() { price(); } #[test] fn sibling() {}",
            "fn price() -> u32 { 1 } mod r#gen { use super::*; #[test] fn inner() { price(); } } #[test] fn sibling() {}",
            "fn r#λ() -> u32 { 1 } #[test] fn caller() { r#λ(); } #[test] fn sibling() {}",
        ] {
            assert!(
                edit(fail_open, &fail_open.replace("{ 1 }", "{ 2 }")).is_none(),
                "expected fail-open for: {fail_open}"
            );
        }
    }

    #[test]
    fn raw_identifier_out_of_line_module_uses_unraw_path_and_guards_raw_test_names() {
        let root = r#"
            pub mod r#gen;
            #[test] fn caller() { crate::r#gen::helper(); }
            #[test] fn sibling() {}
        "#;
        let child = "pub fn helper() -> u32 { 1 }";
        let mut index = Index::default();
        let Some(children) = index.add("lib.rs", "", root, None) else {
            panic!("expected root with `pub mod r#gen;` to parse");
        };
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].path, ["gen"]);
        assert_eq!(children[0].name, "r#gen");
        assert!(
            index
                .add(
                    "lib.rs",
                    &children[0].name,
                    &child.replace("{ 1 }", "{ 2 }"),
                    Some(child)
                )
                .is_some()
        );
        let Some(plan) = index.finish(&BTreeSet::from(["lib.rs"])) else {
            panic!("expected exact selection across out-of-line `mod r#gen;`");
        };
        assert_eq!(plan.skip, ["sibling".to_owned()].into());
        assert_eq!(plan.selected["lib.rs"], ["caller"]);

        let child_with_test = "pub fn helper() -> u32 { 1 } #[test] fn inner() { helper(); }";
        let mut with_test = Index::default();
        let Some(children) = with_test.add("lib.rs", "", root, None) else {
            panic!("expected root to parse");
        };
        assert!(
            with_test
                .add(
                    "lib.rs",
                    &children[0].name,
                    &child_with_test.replace("{ 1 }", "{ 2 }"),
                    Some(child_with_test),
                )
                .is_none(),
            "tests under a raw-identifier module must fail open due to edition-dependent libtest naming"
        );
    }

    #[test]
    fn raw_identifier_trait_dispatch_matches_ordinary_selection() {
        let source = r#"
            mod r#gen {
                pub trait r#Rule {
                    fn r#match(&self) -> u32;
                }
                pub struct r#Type;
                pub struct Other;
                impl r#Rule for r#Type {
                    fn r#match(&self) -> u32 { 1 }
                }
                impl r#Rule for Other {
                    fn r#match(&self) -> u32 { 2 }
                }
            }
            use r#gen::{r#Rule, r#Type, Other};
            fn run<r#T: r#Rule>(r#in: &r#T) -> u32 { r#in.r#match() }
            #[test] fn hit() { let r#type = r#Type; r#assert_eq!(run(&r#type), 1); }
            #[test] fn sibling() { let other = Other; assert_eq!(run(&other), 2); }
        "#;
        let Some(plan) = edit(source, &source.replace("{ 1 }", "{ 3 }")) else {
            panic!("expected trait dispatch selection with raw identifiers");
        };
        assert_eq!(plan.skip, ["sibling".to_owned()].into());
        assert_eq!(plan.selected["lib.rs"], ["hit"]);

        let raw_test = source.replace("fn hit()", "fn r#gen()");
        assert!(
            edit(&raw_test, &raw_test.replace("{ 1 }", "{ 3 }")).is_none(),
            "raw-identifier test name in trait dispatch must fail open"
        );
    }

    #[test]
    fn raw_identifier_attributes_and_builtin_macros_match_ordinary_behavior() {
        let source = r#"
            #![r#allow(unused)]
            fn price() -> u32 { 1 }
            #[r#cfg(r#test)]
            mod tests {
                use super::*;
                #[r#cfg_attr(r#test, r#allow(dead_code))]
                fn helper() -> u32 { price() }
                #[r#test] fn caller() { r#assert_eq!(helper(), 1); }
                #[r#test] fn sibling() {}
            }
        "#;
        let Some(plan) = edit(source, &source.replace("{ 1 }", "{ 2 }")) else {
            panic!("expected selection with raw-identifier ordinary attributes");
        };
        assert_eq!(plan.skip, ["tests::sibling".to_owned()].into());
        assert_eq!(plan.selected["lib.rs"], ["tests::caller"]);

        let unknown_attr = r#"
            #[r#custom]
            fn price() -> u32 { 1 }
            #[test] fn caller() { price(); }
            #[test] fn sibling() {}
        "#;
        assert!(edit(unknown_attr, &unknown_attr.replace("{ 1 }", "{ 2 }")).is_none());

        let raw_keyword_fns = r#"
            use schemars::{JsonSchema, r#gen::SchemaGenerator, schema::Schema};
            fn r#use() -> u32 { 1 }
            fn r#for() -> u32 { 2 }
            #[test] fn calls_use() { r#use(); }
            #[test] fn calls_for() { r#for(); }
            #[test] fn sibling() {}
        "#;
        let Some(use_plan) = edit(raw_keyword_fns, &raw_keyword_fns.replace("{ 1 }", "{ 3 }"))
        else {
            panic!("expected selection with raw keyword function names");
        };
        assert_eq!(use_plan.selected["lib.rs"], ["calls_use"]);
        assert_eq!(
            use_plan.skip,
            ["calls_for".to_owned(), "sibling".to_owned()].into()
        );
        assert!(only_test_bodies_changed(
            raw_keyword_fns,
            &raw_keyword_fns.replace("sibling() {}", "sibling() { let _ = 1; }")
        ));

        let colliding_unraw = r#"
            mod a { pub fn r#price() -> u32 { 1 } }
            mod b { pub fn price() -> u32 { 2 } }
            #[test] fn calls_a() { crate::a::r#price(); }
            #[test] fn calls_b() { crate::b::price(); }
            #[test] fn sibling() {}
        "#;
        let Some(collision_plan) = edit(
            colliding_unraw,
            &colliding_unraw.replace("{ 1 }", "{ 3 }"),
        ) else {
            panic!("expected conservative selection for colliding raw/ordinary names");
        };
        assert_eq!(collision_plan.selected["lib.rs"], ["calls_a", "calls_b"]);
        assert_eq!(collision_plan.skip, ["sibling".to_owned()].into());
    }
}
