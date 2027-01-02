//! Cross-file tracing for Rust root-location helpers.
//!
//! When a Rust module defines a zero-argument helper that computes a workspace
//! or manifest root (such as `workspace_root() -> Result<PathBuf>`), callers in
//! sibling modules or dependent crates typically join a concrete subdirectory
//! or fixture path onto the returned root, or pass it to a spawned process.
//! This module parses `use` / `pub use` imports and re-exports and traces how
//! consumer files actually use imported root helpers so bounded reads can be
//! attributed to their concrete targets while unbounded scans, unknown paths,
//! and opaque processes stay conservative.

use std::collections::{HashMap, HashSet};

use crate::{
    lexer::{TokKind, tokenize},
    names::{ExternalBinding, FILE, Function, Scan, Use, join},
};

/// A `use` or `pub use` binding extracted from a Rust source file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UseBinding {
    /// Leading path segments before the imported item (e.g. `["crate",
    /// "setup"]`).
    pub path: Vec<String>,
    /// Name in the source module, or `"*"` for a glob import.
    pub imported: String,
    /// Local name bound in the current module (or `"*"` for a glob import).
    pub local: String,
    /// Whether the `use` item has a `pub` visibility modifier.
    pub is_pub: bool,
    /// Whether this is a glob import (`use path::*`).
    pub is_glob: bool,
}

/// An external zero-argument helper known to return a repo-relative path.
#[derive(Clone, Debug)]
pub struct ExternalHelper<'a> {
    /// Local bare identifier if imported into this file's scope (including
    /// aliases).
    pub bare: Option<&'a str>,
    /// Leading or immediately preceding path qualifiers that can reach this
    /// helper (e.g. `["crate", "setup", "turborepo_testkit"]`).
    pub qualified_roots: &'a [&'a str],
    /// Exported function name (e.g. `"workspace_root"`).
    pub fn_name: &'a str,
    /// Repo-relative path returned by the helper (`""` for the repository
    /// root).
    pub rel: &'a str,
}

/// How a consumer file uses an external root helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootUse {
    /// A concrete bounded repo-relative file or subtree path.
    Path {
        /// Repo-relative path to the file or directory subtree.
        rel: Box<str>,
        /// 1-based source line of the use.
        line: u32,
        /// True when the use is inside test-only code.
        test_only: bool,
        /// True when passed directly to `fs::read_dir`.
        dir_read: bool,
        /// True when passed directly to a terminal `fs`/`File` read/copy/open
        /// call.
        terminal_fs: bool,
    },
    /// A `Command::new(cargo).current_dir(&root)` build/check/metadata
    /// invocation.
    SpawnedCargo {
        /// Repo-relative workspace root passed to `.current_dir(...)`.
        root_rel: Box<str>,
        /// Target package when `--package <name>` / `-p <name>` is statically
        /// literal.
        package: Option<Box<str>>,
        /// 1-based source line of the invocation.
        line: u32,
        /// True when the invocation is inside test-only code.
        test_only: bool,
    },
    /// A non-private helper in this file that returns a path derived from an
    /// external root helper (e.g. `pub fn fixtures_dir() -> PathBuf`).
    ReexportedHelper {
        /// Exported helper function name.
        name: Box<str>,
        /// Repo-relative path returned by the helper.
        rel: Box<str>,
        /// 1-based source line of the helper definition.
        line: u32,
        /// True when the helper is defined inside test-only code.
        test_only: bool,
    },
    /// An unbounded use of the root (e.g. whole-repo scan, opaque process,
    /// parent climb above the root).
    Unbounded {
        /// 1-based source line of the unbounded use.
        line: u32,
        /// True when the use is inside test-only code.
        test_only: bool,
    },
}

/// Result of tracing external root helpers in one consumer file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalRootUses {
    /// Classified uses of external root helpers in this file.
    pub uses: Vec<RootUse>,
    /// True when the file mentions a helper in a form we could not soundly
    /// follow (function pointer, macro token, path depth overflow, etc.).
    pub has_unmatched_mention: bool,
    /// True when tracing hit a work or size budget. The file's inputs are then
    /// unknown and may lie anywhere in the repository; `uses` is empty.
    pub exhausted: bool,
}

/// Result of extracting `use` and `pub use` bindings from a Rust source file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UseBindings {
    /// Extracted `use` and `pub use` bindings.
    pub bindings: Vec<UseBinding>,
    /// True when parsing hit a nesting or size budget and may have omitted
    /// bindings.
    pub incomplete: bool,
}

const MAX_USE_GROUP_DEPTH: usize = 64;
const MAX_USE_BINDINGS: usize = 4096;
const MAX_USE_PATH_SEGMENTS: usize = 16_384;
/// Cumulative identifier bytes retained by one file's bindings. Grouped
/// imports copy their shared prefix into every binding, so counts alone do not
/// bound memory.
const MAX_USE_BYTES: usize = 256 * 1024;

/// Extract all `use` and `pub use` bindings from `src`.
pub fn extract_use_bindings(src: &[u8]) -> UseBindings {
    if memchr::memmem::find(src, b"use").is_none() {
        return UseBindings::default();
    }
    let mut toks = Vec::new();
    let mut issues = Vec::new();
    tokenize(src, &mut toks, &mut issues);
    let scan = Scan::new(src, &toks);
    extract_use_bindings_of(&scan)
}

fn extract_use_bindings_of(scan: &Scan<'_>) -> UseBindings {
    let mut out = UseBindings::default();
    let mut budget = UseBudget::default();
    let mut i = 0;
    while i < scan.toks.len() {
        let mut is_pub = false;
        let use_tok = if scan.ident(i) == Some("pub") {
            let mut next = i + 1;
            if scan.punct(next, b'(') {
                next = scan.matching(next) + 1;
            }
            if scan.ident(next) == Some("use") {
                is_pub = true;
                next
            } else {
                i += 1;
                continue;
            }
        } else if scan.ident(i) == Some("use") {
            i
        } else {
            i += 1;
            continue;
        };

        let mut end = use_tok + 1;
        while end < scan.toks.len() && !scan.punct(end, b';') {
            end += 1;
        }
        if end < scan.toks.len()
            && !parse_use_tree(
                scan,
                use_tok + 1,
                end,
                is_pub,
                &mut out.bindings,
                &mut budget,
            )
        {
            return UseBindings {
                bindings: Vec::new(),
                incomplete: true,
            };
        }
        i = end + 1;
    }
    out
}

#[derive(Default)]
struct UseBudget {
    segments: usize,
    bytes: usize,
}

/// Retain one binding, charging its segments and bytes before copying them.
fn push_use_binding(
    out: &mut Vec<UseBinding>,
    budget: &mut UseBudget,
    path: &[&str],
    imported: &str,
    local: &str,
    is_pub: bool,
    is_glob: bool,
) -> bool {
    let segments = budget.segments.saturating_add(path.len()).saturating_add(1);
    let bytes = path
        .iter()
        .fold(imported.len().saturating_add(local.len()), |sum, seg| {
            sum.saturating_add(seg.len())
        })
        .saturating_add(budget.bytes);
    if out.len() >= MAX_USE_BINDINGS || segments > MAX_USE_PATH_SEGMENTS || bytes > MAX_USE_BYTES {
        return false;
    }
    budget.segments = segments;
    budget.bytes = bytes;
    out.push(UseBinding {
        path: path.iter().map(|&seg| seg.to_owned()).collect(),
        imported: imported.to_owned(),
        local: local.to_owned(),
        is_pub,
        is_glob,
    });
    true
}

fn parse_use_tree(
    scan: &Scan<'_>,
    start: usize,
    end: usize,
    is_pub: bool,
    out: &mut Vec<UseBinding>,
    budget: &mut UseBudget,
) -> bool {
    let mut prefix: Vec<&str> = Vec::new();
    let mut group_lens: Vec<usize> = Vec::new();
    let mut at = start;

    while at < end {
        if at + 1 < end && scan.punct(at, b':') && scan.punct(at + 1, b':') {
            at += 2;
            continue;
        }
        if at + 1 < end && scan.punct(at, b'#') && scan.punct(at + 1, b'[') {
            at = scan.matching(at + 1).min(end) + 1;
            continue;
        }
        if scan.punct(at, b',') {
            prefix.truncate(group_lens.last().copied().unwrap_or(0));
            at += 1;
            continue;
        }
        if scan.punct(at, b'{') {
            if group_lens.len() >= MAX_USE_GROUP_DEPTH {
                return false;
            }
            group_lens.push(prefix.len());
            at += 1;
            continue;
        }
        if scan.punct(at, b'}') {
            group_lens.pop();
            prefix.truncate(group_lens.last().copied().unwrap_or(0));
            at += 1;
            continue;
        }
        if scan.punct(at, b'*') {
            if !push_use_binding(out, budget, &prefix, "*", "*", is_pub, true) {
                return false;
            }
            at += 1;
            continue;
        }
        if let Some(seg) = scan.ident(at) {
            if at + 2 < end && scan.punct(at + 1, b':') && scan.punct(at + 2, b':') {
                if prefix.len() >= MAX_USE_GROUP_DEPTH {
                    return false;
                }
                prefix.push(seg);
                at += 3;
                continue;
            }
            let (local, next_at) = if at + 2 < end && scan.ident(at + 1) == Some("as") {
                if let Some(alias) = scan.ident(at + 2) {
                    (alias, at + 3)
                } else {
                    (seg, at + 2)
                }
            } else {
                (seg, at + 1)
            };
            if seg == "self" {
                if let Some((&last, rest)) = prefix.split_last() {
                    let local_name = if local == "self" { last } else { local };
                    if !push_use_binding(out, budget, rest, last, local_name, is_pub, false) {
                        return false;
                    }
                }
            } else if !push_use_binding(out, budget, &prefix, seg, local, is_pub, false) {
                return false;
            }
            at = next_at;
            continue;
        }
        if matches!(scan.toks[at].kind, TokKind::Punct(b'(' | b'[')) {
            at = scan.matching(at).min(end) + 1;
        } else {
            at += 1;
        }
    }
    true
}

/// Trace how `src` consumes the given external root helpers.
pub fn trace_external_root_uses(
    src: &[u8],
    test_file: bool,
    helpers: &[ExternalHelper<'_>],
) -> ExternalRootUses {
    if helpers.is_empty() {
        return ExternalRootUses::default();
    }
    let mentions_any = helpers.iter().any(|h| {
        memchr::memmem::find(src, h.fn_name.as_bytes()).is_some()
            || h.bare
                .is_some_and(|b| memchr::memmem::find(src, b.as_bytes()).is_some())
    });
    if !mentions_any {
        return ExternalRootUses::default();
    }

    let mut toks = Vec::new();
    let mut issues = Vec::new();
    tokenize(src, &mut toks, &mut issues);
    let scan = Scan::new(src, &toks);
    let bindings: Vec<ExternalBinding<'_>> = helpers
        .iter()
        .map(|h| ExternalBinding {
            bare: h.bare,
            qualified_roots: h.qualified_roots,
            fn_name: h.fn_name,
            rel: h.rel,
        })
        .collect();
    let parts = scan.parts_with_external(&bindings);
    let followed = &parts.followed;
    let found = &parts.found;
    let tests = scan.test_only(test_file);
    let in_tests = |k: usize| tests.get(k).copied().unwrap_or(false);

    let exhausted = || ExternalRootUses {
        uses: Vec::new(),
        has_unmatched_mention: true,
        exhausted: true,
    };
    if followed.exhausted {
        return exhausted();
    }
    let mut out = ExternalRootUses {
        uses: Vec::new(),
        has_unmatched_mention: !followed.overflow.is_empty(),
        exhausted: false,
    };

    let Some(modules) = &followed.modules else {
        out.has_unmatched_mention |= has_unmatched_helper_mention(&scan, helpers, &HashSet::new());
        return out;
    };

    let mut raises: HashMap<u32, u32> = HashMap::new();
    let mut matched_sites: HashSet<usize> = followed.sites.iter().copied().collect();
    for h in &followed.exported_helpers {
        if h.from_external {
            let module = modules.of.get(h.tok).copied().unwrap_or(FILE);
            let raise = *raises
                .entry(module)
                .or_insert_with(|| scan.reach(modules.range(module), followed, found));
            let line = scan.toks.get(h.tok).map_or(0, |t| scan.line(t.start));
            let test_only = in_tests(h.tok);
            if raise > 0 || h.rel.starts_with("..") {
                out.uses.push(RootUse::Unbounded { line, test_only });
            } else {
                out.uses.push(RootUse::ReexportedHelper {
                    name: h.name.as_str().into(),
                    rel: h.rel.as_str().into(),
                    line,
                    test_only,
                });
            }
        }
    }

    let mut cargo_budget = CargoBudget::default();
    for u in followed.uses.iter().filter(|u| u.from_external) {
        let line = scan.toks.get(u.tok).map_or(0, |t| scan.line(t.start));
        let test_only = in_tests(u.tok);
        let cargo = classify_spawned_cargo(
            &scan,
            u,
            &followed.functions,
            line,
            test_only,
            &mut cargo_budget,
        );
        // A working directory does not bound what Cargo builds, so an
        // unclassified command must not fall through to a bounded path.
        if cargo_budget.exhausted {
            return exhausted();
        }
        if let Some(cargo) = cargo {
            out.uses.push(cargo);
            continue;
        }
        let raise = if u.terminal_fs {
            0
        } else {
            let module = modules.of.get(u.tok).copied().unwrap_or(FILE);
            *raises
                .entry(module)
                .or_insert_with(|| scan.reach(modules.range(module), followed, found))
        };
        let rel = join(&u.rel, &"../".repeat(raise as usize));
        if rel.is_empty() || rel == ".." || rel.starts_with("../") {
            out.uses.push(RootUse::Unbounded { line, test_only });
        } else {
            out.uses.push(RootUse::Path {
                rel: rel.into(),
                line,
                test_only,
                dir_read: u.dir_read,
                terminal_fs: u.terminal_fs,
            });
        }
    }

    // Any matched helper call inside a path expression (`let x =
    // crate::workspace_root()?`) spans `site..`; collect the function-name
    // token of every matched external call.
    for &site in &followed.sites {
        let mut k = site;
        while scan.punct(k, b'&') || scan.punct(k, b'(') {
            k += 1;
        }
        let mut last = k;
        while scan.punct(last + 1, b':')
            && scan.punct(last + 2, b':')
            && scan.ident(last + 3).is_some()
        {
            last += 3;
        }
        matched_sites.insert(last);
        // Also cover `Ok(workspace_root()?...)` / `PathBuf::from(workspace_root()?)`
        // where the external call starts slightly after the outer wrapper token.
        let limit = (site + 12).min(scan.toks.len());
        for j in site..limit {
            if scan.ident(j).is_some() && scan.punct(j + 1, b'(') && scan.punct(j + 2, b')') {
                matched_sites.insert(j);
            }
        }
    }

    out.has_unmatched_mention |= has_unmatched_helper_mention(&scan, helpers, &matched_sites);
    out
}

fn has_unmatched_helper_mention(
    scan: &Scan<'_>,
    helpers: &[ExternalHelper<'_>],
    matched_sites: &HashSet<usize>,
) -> bool {
    let mut i = 0;
    let mut in_use = false;
    while i < scan.toks.len() {
        if scan.ident(i) == Some("use") {
            in_use = true;
            i += 1;
            continue;
        }
        if in_use {
            if scan.punct(i, b';') {
                in_use = false;
            }
            i += 1;
            continue;
        }
        let Some(word) = scan.ident(i) else {
            i += 1;
            continue;
        };
        if matched_sites.contains(&i) {
            i += 1;
            continue;
        }
        // Method call or field access on a receiver (`x.workspace_root()`).
        if i > 0 && scan.punct(i - 1, b'.') {
            i += 1;
            continue;
        }
        // Declaration or binding (`fn workspace_root`, `let workspace_root`, etc.).
        if i > 0
            && matches!(
                scan.ident(i - 1),
                Some(
                    "fn" | "let"
                        | "mut"
                        | "const"
                        | "static"
                        | "struct"
                        | "enum"
                        | "trait"
                        | "type"
                        | "mod"
                )
            )
        {
            i += 1;
            continue;
        }
        // Struct literal field or parameter name (`workspace_root: ...`).
        if scan.punct(i + 1, b':') && !scan.punct(i + 2, b':') {
            i += 1;
            continue;
        }
        let is_qualified = i >= 3 && scan.punct(i - 1, b':') && scan.punct(i - 2, b':');
        let matches_helper = if is_qualified {
            let mut first = i - 3;
            while first >= 3 && scan.punct(first - 1, b':') && scan.punct(first - 2, b':') {
                first -= 3;
            }
            let prev = scan.ident(i - 3);
            let lead = scan.ident(first);
            helpers.iter().any(|h| {
                h.fn_name == word
                    && h.qualified_roots
                        .iter()
                        .any(|&root| Some(root) == prev || Some(root) == lead)
            })
        } else {
            helpers.iter().any(|h| h.bare == Some(word))
        };
        if matches_helper {
            return true;
        }
        i += 1;
    }
    false
}

/// Detect `Command::new(cargo).current_dir(&root).args(&args)` where `cargo` is
/// Cargo and the invocation runs a build/check/metadata subcommand inside
/// `root`.
fn classify_spawned_cargo(
    scan: &Scan<'_>,
    u: &Use,
    functions: &[Function],
    line: u32,
    test_only: bool,
    budget: &mut CargoBudget,
) -> Option<RootUse> {
    if u.rel.starts_with("..") {
        return None;
    }
    // Check that `u` is the sole argument of `.current_dir(&root)`.
    if !scan.punct(u.end, b')') {
        return None;
    }
    let mut at = u.tok;
    while at > 0 && scan.punct(at - 1, b'&') {
        at -= 1;
    }
    if at < 3
        || !scan.punct(at - 1, b'(')
        || scan.ident(at - 2) != Some("current_dir")
        || !scan.punct(at - 3, b'.')
    {
        return None;
    }
    let cur_dir_dot = at - 3;
    if budget.commands >= MAX_CARGO_COMMANDS {
        budget.exhausted = true;
        return None;
    }
    budget.commands += 1;

    // Locate the enclosing function so we can resolve local `cargo` and `args`
    // variables soundly within the same function body.
    let enclosing = functions
        .iter()
        .find(|f| f.open < u.tok && u.end < f.close)?;

    // Walk backwards from `.current_dir(` to find `Command::new(cargo_arg)`.
    let cmd_new = find_command_new_before(scan, enclosing.open + 1, cur_dir_dot)?;
    let cmd_open = cmd_new + 1;
    if !scan.punct(cmd_open, b'(') {
        return None;
    }
    let cmd_close = scan.matching(cmd_open);
    if cmd_close >= cur_dir_dot {
        return None;
    }
    if !is_cargo_executable(scan, cmd_open + 1, cmd_close, enclosing) {
        return None;
    }

    // Walk forward from `cmd_close + 1` along the method chain to the statement
    // terminator, collecting `.arg(...)` / `.args(...)` calls.
    let mut chain_end = u.end + 1;
    let mut depth = 0usize;
    while chain_end < enclosing.close {
        match scan.toks[chain_end].kind {
            TokKind::Punct(b'(' | b'[' | b'{') => depth += 1,
            TokKind::Punct(b')' | b']' | b'}') => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            TokKind::Punct(b';') if depth == 0 => break,
            _ => {}
        }
        chain_end += 1;
    }

    let mut args = CargoArgs::default();
    let mut k = cmd_close + 1;
    while k < chain_end {
        if scan.punct(k, b'.') && scan.punct(k + 2, b'(') {
            let method = scan.ident(k + 1).unwrap_or("");
            let open = k + 2;
            let close = scan.matching(open);
            let collected = match method {
                "arg" => args.push(single_str_arg(scan, open + 1, close).unwrap_or_default()),
                "args" => collect_args_expr(scan, open + 1, close, enclosing, &mut args),
                _ => Some(()),
            };
            if collected.is_none() {
                budget.exhausted = args.exhausted;
                return None;
            }
            k = close + 1;
            continue;
        }
        k += 1;
    }

    let args = args.items;
    let subcommand = args.first()?.as_str();
    if !matches!(subcommand, "build" | "check" | "metadata") {
        return None;
    }
    if args
        .iter()
        .any(|a| a == "--manifest-path" || a.starts_with("--manifest-path="))
    {
        return None;
    }

    let mut package: Option<String> = None;
    let mut workspace_wide = false;
    let mut idx = 1;
    while idx < args.len() {
        let a = args[idx].as_str();
        if matches!(a, "--workspace" | "--all") {
            workspace_wide = true;
        } else if matches!(a, "--package" | "-p") {
            if let Some(pkg) = args.get(idx + 1).filter(|s| !s.is_empty()) {
                if package.is_some() {
                    workspace_wide = true;
                } else {
                    package = Some(pkg.clone());
                }
                idx += 1;
            } else {
                workspace_wide = true;
            }
        } else if let Some(pkg) = a.strip_prefix("--package=").filter(|s| !s.is_empty()) {
            if package.is_some() {
                workspace_wide = true;
            } else {
                package = Some(pkg.to_owned());
            }
        }
        idx += 1;
    }

    Some(RootUse::SpawnedCargo {
        root_rel: u.rel.as_str().into(),
        package: if workspace_wide {
            None
        } else {
            package.map(Into::into)
        },
        line,
        test_only,
    })
}

fn find_command_new_before(scan: &Scan<'_>, min: usize, before: usize) -> Option<usize> {
    // Walk backwards to the start of the current expression (statement boundary).
    let mut stmt_start = before;
    let mut depth = 0usize;
    while stmt_start > min {
        stmt_start -= 1;
        match scan.toks[stmt_start].kind {
            TokKind::Punct(b')' | b']' | b'}') => depth += 1,
            TokKind::Punct(b'(' | b'[' | b'{') => {
                if depth == 0 {
                    stmt_start += 1;
                    break;
                }
                depth -= 1;
            }
            TokKind::Punct(b';' | b'=') if depth == 0 => {
                stmt_start += 1;
                break;
            }
            _ => {}
        }
    }
    for k in stmt_start..before {
        if scan.ident(k) == Some("Command")
            && scan.punct(k + 1, b':')
            && scan.punct(k + 2, b':')
            && scan.ident(k + 3) == Some("new")
        {
            return Some(k + 3);
        }
    }
    None
}

fn is_cargo_executable(scan: &Scan<'_>, start: usize, end: usize, enclosing: &Function) -> bool {
    if let Some(lit) = single_str_arg(scan, start, end) {
        return lit == "cargo";
    }
    let mut at = start;
    while at < end && scan.punct(at, b'&') {
        at += 1;
    }
    let Some(var) = scan.ident(at) else {
        return false;
    };
    if at + 1 != end {
        return false;
    }
    // Check `let <var> = ...` inside the enclosing function reads `"CARGO"` env
    // var.
    let mut k = enclosing.open + 1;
    while k < start {
        if scan.ident(k) == Some("let") {
            let name_at = if scan.ident(k + 1) == Some("mut") {
                k + 2
            } else {
                k + 1
            };
            if scan.ident(name_at) == Some(var) {
                let mut eq = name_at + 1;
                while eq < start && !scan.punct(eq, b'=') && !scan.punct(eq, b';') {
                    eq += 1;
                }
                if scan.punct(eq, b'=') {
                    let mut semi = eq + 1;
                    while semi < start && !scan.punct(semi, b';') {
                        semi += 1;
                    }
                    let has_cargo_env = (eq + 1..semi).any(|j| {
                        matches!(scan.ident(j), Some("var" | "var_os"))
                            && scan.punct(j + 1, b'(')
                            && scan.text(j + 2).as_deref() == Some("CARGO")
                    });
                    if has_cargo_env {
                        return true;
                    }
                }
            }
        }
        k += 1;
    }
    false
}

fn single_str_arg(scan: &Scan<'_>, start: usize, end: usize) -> Option<String> {
    if end == start + 1 && scan.is_str(start) {
        return scan.text(start);
    }
    None
}

const MAX_CARGO_ARGS: usize = 256;
const MAX_CARGO_ARG_BYTES: usize = 16 * 1024;
/// Spawned Cargo commands classified per file; each one rescans its function.
const MAX_CARGO_COMMANDS: usize = 256;

/// Per-file budget for classifying spawned Cargo commands.
#[derive(Default)]
struct CargoBudget {
    commands: usize,
    exhausted: bool,
}

/// Arguments collected for one spawned Cargo command. Repeated `.args(&v)`
/// calls copy the same vector, so both count and bytes are bounded.
#[derive(Default)]
struct CargoArgs {
    items: Vec<String>,
    bytes: usize,
    lists: usize,
    exhausted: bool,
}

impl CargoArgs {
    fn push(&mut self, arg: String) -> Option<()> {
        self.bytes = self.bytes.saturating_add(arg.len());
        if self.items.len() >= MAX_CARGO_ARGS || self.bytes > MAX_CARGO_ARG_BYTES {
            self.exhausted = true;
            return None;
        }
        self.items.push(arg);
        Some(())
    }
}

fn collect_args_expr(
    scan: &Scan<'_>,
    mut start: usize,
    end: usize,
    enclosing: &Function,
    out: &mut CargoArgs,
) -> Option<()> {
    out.lists += 1;
    if out.lists > MAX_CARGO_ARGS {
        out.exhausted = true;
        return None;
    }
    while start < end && scan.punct(start, b'&') {
        start += 1;
    }
    if scan.punct(start, b'[') {
        let close = scan.matching(start);
        return extract_vec_literals(scan, start + 1, close, out);
    }
    let var = scan.ident(start)?;
    if start + 1 != end {
        return None;
    }
    // Look up `let [mut] <var> = vec![ ... ];` and any `<var>.push(...)` before
    // `start`.
    let mut found_init = false;
    let mut k = enclosing.open + 1;
    while k < start {
        if scan.ident(k) == Some("let") {
            let name_at = if scan.ident(k + 1) == Some("mut") {
                k + 2
            } else {
                k + 1
            };
            if scan.ident(name_at) == Some(var) {
                let mut eq = name_at + 1;
                while eq < start && !scan.punct(eq, b'=') && !scan.punct(eq, b';') {
                    eq += 1;
                }
                if scan.punct(eq, b'=') {
                    let rhs = eq + 1;
                    if scan.ident(rhs) == Some("vec")
                        && scan.punct(rhs + 1, b'!')
                        && scan.punct(rhs + 2, b'[')
                    {
                        let close = scan.matching(rhs + 2);
                        extract_vec_literals(scan, rhs + 3, close, out)?;
                        found_init = true;
                        k = close + 1;
                        continue;
                    } else if scan.punct(rhs, b'[') {
                        let close = scan.matching(rhs);
                        extract_vec_literals(scan, rhs + 1, close, out)?;
                        found_init = true;
                        k = close + 1;
                        continue;
                    }
                }
            }
        }
        // Reject destructive mutations on `var` (`var.clear()`, `var.remove()`,
        // `var.pop()`, `var[0] =`).
        if scan.ident(k) == Some(var) && found_init {
            if scan.punct(k + 1, b'[') {
                return None;
            }
            if scan.punct(k + 1, b'.') {
                let method = scan.ident(k + 2).unwrap_or("");
                match method {
                    "push" if scan.punct(k + 3, b'(') => {
                        let close = scan.matching(k + 3);
                        out.push(leading_str_expr(scan, k + 4, close).unwrap_or_default())?;
                    }
                    "extend" => {
                        // Extending appends additional flags (e.g. `--features ...`);
                        // keep any literal flags already collected, but check the
                        // argument doesn't mention `--manifest-path`.
                        if scan.punct(k + 3, b'(') {
                            let close = scan.matching(k + 3);
                            for j in k + 4..close {
                                if let Some(s) = scan.text(j)
                                    && s.contains("manifest-path")
                                {
                                    return None;
                                }
                            }
                        }
                    }
                    "clear" | "remove" | "pop" | "truncate" | "insert" | "splice" | "swap" => {
                        return None;
                    }
                    _ => {}
                }
            }
        }
        k += 1;
    }
    found_init.then_some(())
}

fn extract_vec_literals(
    scan: &Scan<'_>,
    start: usize,
    end: usize,
    out: &mut CargoArgs,
) -> Option<()> {
    let mut item_start = start;
    let mut depth = 0usize;
    let mut k = start;
    while k <= end {
        let at_sep = k == end || (depth == 0 && scan.punct(k, b','));
        if at_sep {
            if item_start < k {
                out.push(leading_str_expr(scan, item_start, k).unwrap_or_default())?;
            }
            item_start = k + 1;
        } else {
            match scan.toks[k].kind {
                TokKind::Punct(b'(' | b'[' | b'{') => depth += 1,
                TokKind::Punct(b')' | b']' | b'}') => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        k += 1;
    }
    Some(())
}

/// Extract the string literal from `"foo"`, `"foo".to_owned()`,
/// `"foo".to_string()`, or `"foo".into()`.
fn leading_str_expr(scan: &Scan<'_>, start: usize, end: usize) -> Option<String> {
    if !scan.is_str(start) {
        return None;
    }
    if start + 1 == end {
        return scan.text(start);
    }
    if start + 5 == end
        && scan.punct(start + 1, b'.')
        && matches!(
            scan.ident(start + 2),
            Some("to_owned" | "to_string" | "into")
        )
        && scan.punct(start + 3, b'(')
        && scan.punct(start + 4, b')')
    {
        return scan.text(start);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_use_and_pub_use_bindings() {
        let src = br#"
            pub use setup::{
                copy_fixture, workspace_root,
                nested::{self, helper as h, *},
            };
            use crate::setup::workspace_root as ws_root;
            use turborepo_testkit::*;
        "#;
        let extracted = extract_use_bindings(src);
        assert!(!extracted.incomplete);
        let uses = &extracted.bindings;
        assert!(uses.iter().any(|u| u.is_pub
            && u.path == ["setup"]
            && u.imported == "workspace_root"
            && u.local == "workspace_root"));
        assert!(uses.iter().any(|u| !u.is_pub
            && u.path == ["crate", "setup"]
            && u.imported == "workspace_root"
            && u.local == "ws_root"));
        assert!(
            uses.iter()
                .any(|u| !u.is_pub && u.path == ["turborepo_testkit"] && u.is_glob)
        );
        assert!(uses.iter().any(|u| u.is_pub
            && u.path == ["setup", "nested"]
            && u.imported == "helper"
            && u.local == "h"));
        assert!(uses.iter().any(|u| u.is_pub
            && u.path == ["setup"]
            && u.imported == "nested"
            && u.local == "nested"));
    }

    #[test]
    fn traces_bounded_joins_and_loops() {
        let src = br#"
            use std::fs;
            fn check() {
                let root = turborepo_testkit::workspace_root().unwrap();
                let _fixtures = fs::read_dir(root.join("turborepo-tests/integration/fixtures")).unwrap();
                for dir in ["crates", "scripts", "packages"] {
                    let d = root.join(dir);
                    collect_source_text(&d);
                }
                for file in ["turbo.json", "package.json"] {
                    let _c = fs::read_to_string(root.join(file)).unwrap();
                }
            }
        "#;
        let res = trace_external_root_uses(
            src,
            true,
            &[ExternalHelper {
                bare: None,
                qualified_roots: &["turborepo_testkit"],
                fn_name: "workspace_root",
                rel: "",
            }],
        );
        assert!(!res.has_unmatched_mention);
        let paths: Vec<&str> = res
            .uses
            .iter()
            .filter_map(|u| match u {
                RootUse::Path { rel, .. } => Some(rel.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            vec![
                "turborepo-tests/integration/fixtures",
                "crates",
                "scripts",
                "packages",
                "turbo.json",
                "package.json",
            ]
        );
    }

    #[test]
    fn classifies_spawned_cargo_build() {
        let src = br#"
            use std::process::Command;
            use crate::setup::workspace_root;
            fn build_turbo(name: &str) {
                let root = workspace_root().unwrap();
                let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
                let mut args = vec![
                    "build".to_owned(),
                    "--locked".to_owned(),
                    "--package".to_owned(),
                    "turbo".to_owned(),
                    "--bin".to_owned(),
                    name.to_owned(),
                ];
                args.push("--message-format=json".to_owned());
                let _ = Command::new(cargo).current_dir(&root).args(&args).output();
            }
        "#;
        let res = trace_external_root_uses(
            src,
            false,
            &[ExternalHelper {
                bare: Some("workspace_root"),
                qualified_roots: &["crate", "setup"],
                fn_name: "workspace_root",
                rel: "",
            }],
        );
        assert!(!res.has_unmatched_mention);
        assert_eq!(
            res.uses,
            vec![RootUse::SpawnedCargo {
                root_rel: "".into(),
                package: Some("turbo".into()),
                line: 16,
                test_only: false,
            }]
        );
    }

    #[test]
    fn opaque_spawned_process_and_fn_pointer_stay_conservative() {
        let src = br#"
            use std::process::Command;
            use crate::setup::workspace_root;
            fn run_script() {
                let root = workspace_root().unwrap();
                let _ = Command::new("sh").current_dir(&root).arg("check.sh").status();
            }
        "#;
        let res = trace_external_root_uses(
            src,
            false,
            &[ExternalHelper {
                bare: Some("workspace_root"),
                qualified_roots: &["crate", "setup"],
                fn_name: "workspace_root",
                rel: "",
            }],
        );
        assert!(matches!(res.uses.as_slice(), [RootUse::Unbounded { .. }]));

        let escaped = br#"
            use crate::setup::workspace_root;
            fn pass_fn() {
                take(workspace_root);
            }
        "#;
        let res2 = trace_external_root_uses(
            escaped,
            false,
            &[ExternalHelper {
                bare: Some("workspace_root"),
                qualified_roots: &["crate", "setup"],
                fn_name: "workspace_root",
                rel: "",
            }],
        );
        assert!(res2.has_unmatched_mention);
    }

    #[test]
    fn unrelated_parent_does_not_raise_terminal_fs_reads() {
        let src = br#"
            use std::fs;
            fn install(root: &std::path::Path) {
                let source = crate::workspace_root().expect("root").join("packages/turbo");
                let _m = fs::read(source.join("package.json")).unwrap();
                let wrapper = root.join("node_modules/turbo/bin/turbo");
                fs::create_dir_all(wrapper.parent().unwrap()).unwrap();
                fs::copy(source.join("bin/turbo"), &wrapper).unwrap();
            }
        "#;
        let res = trace_external_root_uses(
            src,
            false,
            &[ExternalHelper {
                bare: None,
                qualified_roots: &["crate"],
                fn_name: "workspace_root",
                rel: "",
            }],
        );
        assert!(!res.has_unmatched_mention);
        let paths: Vec<&str> = res
            .uses
            .iter()
            .filter_map(|u| match u {
                RootUse::Path { rel, .. } => Some(rel.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            vec!["packages/turbo/package.json", "packages/turbo/bin/turbo"]
        );
    }

    #[test]
    fn deeply_nested_use_groups_are_bounded_and_marked_incomplete() {
        let depth = 10_000;
        let src = format!("pub use a::{}b{};\n", "{".repeat(depth), "}".repeat(depth));
        let res = extract_use_bindings(src.as_bytes());
        assert!(res.incomplete);
    }

    #[test]
    fn oversized_use_binding_bytes_are_bounded_and_marked_incomplete() {
        let long = "a".repeat(16 * 1024);
        // Shared prefix copied into plain, renamed, `self`, and glob bindings.
        for item in ["b,", "b as c,", "self,", "self as c,", "*,"] {
            let src = format!("use {long}::{{{}}};\n", item.repeat(64));
            let res = extract_use_bindings(src.as_bytes());
            assert!(res.incomplete, "{item}");
            assert!(res.bindings.is_empty());
        }
        // The budget spans separate `use` items and counts imported and local
        // names.
        let src = format!("use a::b as {long};\n").repeat(32);
        assert!(extract_use_bindings(src.as_bytes()).incomplete);
        let src = format!("use a::{long} as b;\n").repeat(32);
        assert!(extract_use_bindings(src.as_bytes()).incomplete);

        let src = format!("use {}::{{{}}};\n", "a".repeat(64), "b,".repeat(256));
        let res = extract_use_bindings(src.as_bytes());
        assert!(!res.incomplete);
        assert_eq!(res.bindings.len(), 256);
    }

    #[test]
    fn exhausted_cargo_budgets_are_not_bounded_paths() {
        let trace = |body: &str| {
            let src = format!(
                "fn f() {{ let d = workspace_root().join(\"crates/app\"); let a = vec![\"build\", \
                 \"-p\", \"app\", \"{}\"]; let e = vec![]; {body} }}\n",
                "a".repeat(1024)
            );
            trace_external_root_uses(
                src.as_bytes(),
                false,
                &[ExternalHelper {
                    bare: Some("workspace_root"),
                    qualified_roots: &["crate"],
                    fn_name: "workspace_root",
                    rel: "",
                }],
            )
        };
        let cmd = "Command::new(\"cargo\").current_dir(&d)";
        let ok = trace(&format!("{cmd}.args(&a).status();"));
        assert!(!ok.exhausted);
        assert!(matches!(ok.uses.as_slice(), [RootUse::SpawnedCargo { .. }]));

        for body in [
            // Argument bytes, argument count, list count, command count.
            format!("{cmd}{}.status();", ".args(&a)".repeat(64)),
            format!("{cmd}.args(&a){}.status();", ".arg(\"x\")".repeat(300)),
            format!("{cmd}.args(&a){}.status();", ".args(&e)".repeat(300)),
            format!("{cmd}.args(&a).status();").repeat(300),
        ] {
            let res = trace(&body);
            assert!(res.exhausted);
            assert!(res.uses.is_empty());
        }
    }

    #[test]
    fn whitespace_separated_pub_use_reexports_are_extracted() {
        let src = b"pub\nuse\ncrate::setup::workspace_root as ws_root;\npub(crate)\nuse\ncrate::setup::\n*;\n";
        let res = extract_use_bindings(src);
        assert!(!res.incomplete);
        assert!(res.bindings.iter().any(|u| u.is_pub
            && u.path == ["crate", "setup"]
            && u.imported == "workspace_root"
            && u.local == "ws_root"));
        assert!(
            res.bindings
                .iter()
                .any(|u| u.is_pub && u.path == ["crate", "setup"] && u.is_glob)
        );
    }

    #[test]
    fn oversized_constant_joins_mark_unmatched_mention() {
        let seg = "a".repeat(512);
        let joins = ".join(BIG)".repeat(32);
        let src = format!(
            "use crate::setup::workspace_root;\nconst BIG: &str = \"{seg}\";\nfn f() {{ let p = \
             workspace_root(){joins}; std::fs::read(p); }}\n"
        );
        let res = trace_external_root_uses(
            src.as_bytes(),
            false,
            &[ExternalHelper {
                bare: Some("workspace_root"),
                qualified_roots: &["crate", "setup"],
                fn_name: "workspace_root",
                rel: "",
            }],
        );
        assert!(res.has_unmatched_mention);
    }
}
