//! Refine a Cargo harness without executing the compiler or expanding macros.
//! The graph deliberately merges equal spellings: an ambiguous reference can
//! keep extra tests, but must never pick just one of several possible callees.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Range,
};

use syn::{Attribute, Item, UseTree};

use crate::lexer::{Tok, TokKind, tokenize};

/// A module declaration whose source is in another file.
#[derive(Debug)]
pub struct Module {
    /// Conventional path components relative to this file's module directory.
    pub path: Vec<String>,
    /// Full module name relative to the harness root.
    pub name: String,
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

/// One invocation, including all harnesses that share its filter arguments.
#[derive(Default)]
pub struct Index {
    tokens: usize,
    callers: HashMap<String, Vec<String>>,
    definitions: HashSet<String>,
    calls: HashSet<String>,
    unresolved: HashSet<String>,
    changed: HashSet<String>,
    isolated_test: bool,
    fixture_reads: BTreeSet<u32>,
    read_aliases: HashSet<String>,
    qualifier_aliases: HashSet<String>,
    process_aliases: HashSet<String>,
    opaque: HashSet<String>,
    tests: BTreeMap<String, Vec<(String, String)>>,
}

struct Function {
    name: String,
    test: Option<String>,
    body: Range<usize>,
}

#[derive(Default)]
struct File {
    functions: Vec<Function>,
    modules: Vec<Module>,
    local_imports: HashSet<usize>,
    aliases: Vec<(String, String)>,
    imports: Vec<(String, String)>,
    read_aliases: HashSet<String>,
    qualifier_aliases: HashSet<String>,
    process_aliases: HashSet<String>,
    tokens: Vec<Tok>,
}

fn qualify(module: &str, name: &str) -> String {
    if module.is_empty() {
        name.to_owned()
    } else {
        format!("{module}::{name}")
    }
}

fn is_read_api(name: &str) -> bool {
    matches!(
        name,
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

fn ordinary(attrs: &[Attribute]) -> Option<()> {
    attrs
        .iter()
        .all(|a| {
            if a.path().is_ident("cfg") {
                return a
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|ident| ident == "test");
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
            .any(|key| a.path().is_ident(key))
        })
        .then_some(())
}

impl File {
    fn parse(text: &str, module: &str) -> Option<Self> {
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
            // Reject ambiguous spellings rather than guess at rustc's raw
            // identifier handling or Unicode normalization.
            if matches!(token.kind, TokKind::RawIdent)
                || (matches!(token.kind, TokKind::Ident)
                    && (token.bytes(text.as_bytes()).len() > 256
                        || !token.bytes(text.as_bytes()).is_ascii()))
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
        let mut observer = false;
        crate::equivalent::observers(text.as_bytes(), &file.tokens, |_| observer = true);
        if observer {
            return None;
        }
        ordinary(&parsed.attrs)?;
        file.items(&parsed.items, module, &mut Vec::new())?;
        file.resolve_imports();
        // An impl nested in a block is visible outside that function. A
        // body edit could therefore affect callers with no reference to it.
        let mut functions = file.functions.iter().peekable();
        for (index, token) in file.tokens.iter().enumerate() {
            let offset = token.start as usize;
            while functions.peek().is_some_and(|f| f.body.end <= offset) {
                functions.next();
            }
            if !functions.peek().is_some_and(|f| f.body.start <= offset) {
                continue;
            }
            if token.is_punct(b'#')
                || (token.is_ident(text.as_bytes(), "use") && !file.local_imports.contains(&offset))
                || ["impl", "macro_rules", "unsafe"]
                    .iter()
                    .any(|word| token.is_ident(text.as_bytes(), word))
            {
                return None;
            }
            if matches!(token.kind, TokKind::Ident)
                && file.tokens.get(index + 1).is_some_and(|t| t.is_punct(b'!'))
                && !file.tokens.get(index + 2).is_some_and(|t| t.is_punct(b'='))
            {
                let word = std::str::from_utf8(token.bytes(text.as_bytes())).ok()?;
                // An opaque macro can expand to a non-local implementation or
                // otherwise reference code outside this function. Without
                // expanding it, no exact test exclusion is safe.
                if !builtin_macro(word)
                    || index
                        .checked_sub(1)
                        .is_some_and(|n| file.tokens[n].is_punct(b':'))
                {
                    return None;
                }
            }
        }
        Some(file)
    }

    fn items(&mut self, items: &[Item], module: &str, path: &mut Vec<String>) -> Option<()> {
        for item in items {
            match item {
                Item::Fn(f) => self.function(&f.sig, &f.attrs, &f.block, module)?,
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
                    let part = m.ident.to_string();
                    let name = qualify(module, &part);
                    path.push(part);
                    if let Some((_, content)) = &m.content {
                        self.items(content, &name, path)?;
                    } else {
                        self.modules.push(Module {
                            path: path.clone(),
                            name,
                        });
                    }
                    path.pop();
                }
                Item::Impl(i) if i.trait_.is_none() => {
                    ordinary(&i.attrs)?;
                    for member in &i.items {
                        let syn::ImplItem::Fn(f) = member else {
                            return None;
                        };
                        self.function(&f.sig, &f.attrs, &f.block, module)?;
                    }
                }
                // A literal fixture cannot hide a function pointer.
                Item::Const(c) if matches!(*c.expr, syn::Expr::Lit(_)) => ordinary(&c.attrs)?,
                Item::Struct(s) => ordinary(&s.attrs)?,
                Item::Type(t) => ordinary(&t.attrs)?,
                // Trait dispatch, generated items, statics and constants may
                // reference functions without an ordinary call expression.
                _ => return None,
            }
        }
        Some(())
    }

    fn import(&mut self, tree: &UseTree) -> Option<()> {
        let mut path = Vec::new();
        self.import_tree(tree, &mut path)
    }

    fn import_tree(&mut self, tree: &UseTree, path: &mut Vec<String>) -> Option<()> {
        let name = match tree {
            UseTree::Rename(r) => {
                let imported = r.ident.to_string();
                let local = r.rename.to_string();
                if imported == "self" {
                    if let Some(terminal) = path.last() {
                        self.imports.push((terminal.clone(), local.clone()));
                    }
                } else {
                    self.imports.push((imported.clone(), local.clone()));
                }
                self.aliases.push((imported, local));
                &r.rename
            }
            UseTree::Group(group) => {
                return group
                    .items
                    .iter()
                    .try_for_each(|tree| self.import_tree(tree, path));
            }
            UseTree::Path(p) => {
                path.push(p.ident.to_string());
                let result = self.import_tree(&p.tree, path);
                path.pop();
                return result;
            }
            UseTree::Glob(_) => return None,
            UseTree::Name(n) => {
                let imported = n.ident.to_string();
                let terminal = if imported == "self" {
                    path.last().cloned()
                } else {
                    Some(imported.clone())
                };
                if let Some(terminal) = terminal {
                    let local = if imported == "self" {
                        terminal.clone()
                    } else {
                        imported
                    };
                    self.imports.push((terminal, local));
                }
                &n.ident
            }
        };
        (name != "test" && !builtin_macro(&name.to_string())).then_some(())
    }

    fn resolve_imports(&mut self) {
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        for (terminal, local) in &self.imports {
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
            if let syn::Stmt::Item(Item::Use(u)) = stmt {
                ordinary(&u.attrs)?;
                self.import(&u.tree)?;
                self.local_imports
                    .insert(u.use_token.span.byte_range().start);
            }
        }
        let name = sig.ident.to_string();
        let test = attrs
            .iter()
            .any(|a| a.path().is_ident("test"))
            .then(|| qualify(module, &name));
        let span: proc_macro2::Span = block.brace_token.span.join();
        let body = span.byte_range();
        self.functions.push(Function { name, test, body });
        Some(())
    }

    fn changed(
        &self,
        text: &str,
        before: &str,
        module: &str,
        changed: &mut HashSet<String>,
    ) -> Option<bool> {
        let mut only_tests = true;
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
                only_tests &= right.test.is_some();
                changed.insert(right.name.clone());
            }
            (a, b) = (left.body.end, right.body.end);
        }
        (before.get(a..)? == text.get(b..)?).then_some(only_tests)
    }
}

/// Rust removes `#[test]` functions from the production build. Only
/// classify edits to their bodies, never attributes, signatures or helpers.
pub fn only_test_bodies_changed(before: &str, after: &str) -> bool {
    let mut changed = HashSet::new();
    File::parse(after, "").and_then(|file| file.changed(after, before, "", &mut changed))
        == Some(true)
        && !changed.is_empty()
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

    /// Add one harness module. Discard the entire index on `None`. If the
    /// module changed, `before` must be its contents from the same SCM base.
    pub fn add(
        &mut self,
        target: &str,
        module: &str,
        text: &str,
        before: Option<&str>,
    ) -> Option<Vec<Module>> {
        let file = File::parse(text, module)?;
        self.tokens += file.tokens.len();
        if self.tokens > 262_144 {
            return None;
        }
        if let Some(old) = before {
            self.isolated_test &= file.changed(text, old, module, &mut self.changed)?;
        }
        for (from, alias) in file.aliases {
            self.calls.insert(from.clone());
            self.definitions.insert(alias.clone());
            self.callers.entry(from).or_default().push(alias);
        }
        self.read_aliases.extend(file.read_aliases);
        self.qualifier_aliases.extend(file.qualifier_aliases);
        self.process_aliases.extend(file.process_aliases);
        let bytes = text.as_bytes();
        let mut start = 0;
        for function in file.functions {
            let name = function.name;
            self.definitions.insert(name.clone());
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
            // Offsets belong to this harness root, never its submodules.
            let fixture = self.isolated_test
                && module.is_empty()
                && !body.iter().any(|t| t.is_ident(bytes, "mut"))
                && self
                    .fixture_reads
                    .range(function.body.start as u32..function.body.end as u32)
                    .next()
                    .is_some();
            for (i, token) in body.iter().enumerate() {
                let next = body.get(i + 1);
                if !matches!(token.kind, TokKind::Ident) {
                    if matches!(token.kind, TokKind::Punct(b')' | b']' | b'?' | b'}'))
                        && next.is_some_and(|t| t.is_punct(b'('))
                    {
                        self.opaque.insert(name.clone());
                    }
                    continue;
                }
                let word = std::str::from_utf8(token.bytes(bytes)).ok()?;
                // Check each read separately. A resolved fixture alongside
                // a dynamic read or a read of the changed test isn't enough.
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
                            | "read_vectored"
                            | "read_buf"
                            | "fill_buf"
                            | "OpenOptions"
                            | "Read"
                            | "BufRead"
                            | "BufReader"
                    );
                let opaque = match word {
                    "current_exe" | "Command" => true,
                    "use" => !fixture,
                    "env" => {
                        !fixture
                            || !body.get(i + 1..i + 5).is_some_and(|args| {
                                args[0].is_punct(b'!')
                                    && args[1].is_punct(b'(')
                                    && matches!(args[2].kind, TokKind::Str(_))
                                    && args[2].bytes(bytes) == b"CARGO_MANIFEST_DIR"
                                    && args[3].is_punct(b')')
                            })
                    }
                    "process" | "spawn" | "status" | "output" | "exec" | "execv" | "execvp"
                    | "execve" | "CommandExt" => true,
                    _ if process_alias => true,
                    _ if read_qualifier => {
                        !fixture
                            || !body.get(i + 1..i + 4).is_some_and(|path| {
                                path[0].is_punct(b':')
                                    && path[1].is_punct(b':')
                                    && self.fixture_reads.contains(&path[2].start)
                            })
                    }
                    _ if read_direct => !fixture || !self.fixture_reads.contains(&token.start),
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
                let qualified = i.checked_sub(1).is_some_and(|n| body[n].is_punct(b':'))
                    && i.checked_sub(2).is_some_and(|n| body[n].is_punct(b':'));
                // Turbofish calls like `value::<u32>()` do not have `(` right
                // after the identifier, so detect the `::<` spelling too.
                let generic = next.is_some_and(|t| t.is_punct(b':'))
                    && body.get(i + 2).is_some_and(|t| t.is_punct(b':'))
                    && body.get(i + 3).is_some_and(|t| t.is_punct(b'<'));
                let mut root = i;
                while root >= 3
                    && body[root - 1].is_punct(b':')
                    && body[root - 2].is_punct(b':')
                    && matches!(body[root - 3].kind, TokKind::Ident)
                {
                    root -= 3;
                }
                let local = root != i
                    && ["crate", "self", "Self", "super"]
                        .iter()
                        .any(|keyword| body[root].is_ident(bytes, keyword));
                if called {
                    self.calls.insert(word.into());
                }
                // A qualified or generic call can target an unindexed crate even
                // when an unrelated indexed file defines the same bare name.
                if ((called && qualified) || generic) && !local {
                    self.unresolved.insert(word.into());
                }
            }
        }
        Some(file.modules)
    }

    /// Close the reverse call graph. A candidate exclusion is invalid if the
    /// same exact name must run in even one other harness.
    pub fn finish(self, targets: &BTreeSet<&str>) -> Option<Selection> {
        if self.changed.is_empty() {
            return None;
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
        // A dependency cannot link back to a test-only function. Calls
        // between tests and callbacks still have explicit reference edges.
        if !self.isolated_test {
            live.extend(self.calls.difference(&self.definitions).cloned());
            live.extend(self.unresolved);
        }
        close(&mut live);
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
        let bytes = result
            .skip
            .iter()
            .map(|s| s.len() + " --skip=".len())
            .sum::<usize>();
        if result.skip.is_empty() || bytes + " -- --exact".len() > 8192 {
            return None;
        }
        Some(result)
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
                #[test] fn recursive() { assert_eq!(total(2), 1); }
                #[test] fn callback() { let f = Price::tax; assert_eq!(f(&Price), 1); }
                #[test] fn opaque() { subtotal()(); }
                #[test] fn independent() { assert_eq!("tax()", "tax()"); }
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
    fn unrecognized_and_qualified_macros_keep_the_original_plan() {
        let source = "fn price() { 1; } #[test] fn one() { price(); } #[test] fn two() {}";
        for macro_call in ["external!();", "custom::external!();"] {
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
    fn qualified_and_generic_calls_stay_unresolved_when_names_collide() {
        let mut index = Index::default();
        let library = "pub fn tax() -> u32 { 1 } pub fn value() -> u32 { 0 } #[test] fn direct() \
                       { assert_eq!(tax(), 1); }";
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
            #[test] fn qualified() { assert_eq!(lib_b::value(), 1); }
            #[test] fn generic() { assert_eq!(lib_b::value::<u32>(), 1); }
            #[test] fn local() { assert_eq!(super::helper(), 0); }
            #[test] fn unrelated() { assert_eq!(2 + 2, 4); }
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
    let source = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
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
    let source = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/reads.rs");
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
}
