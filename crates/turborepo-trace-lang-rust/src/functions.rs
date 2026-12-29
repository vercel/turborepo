//! Refine a Cargo harness without executing the compiler or expanding macros.
//! The graph deliberately merges equal spellings: an ambiguous reference can
//! keep extra tests, but must never pick just one of several possible callees.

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
    dispatch: Option<Selection>,
    tokens: usize,
    callers: HashMap<String, Vec<String>>,
    definitions: HashSet<String>,
    calls: HashSet<String>,
    unresolved: HashSet<String>,
    changed: HashSet<String>,
    isolated_test: bool,
    fixture_reads: BTreeSet<u32>,
    opaque: HashSet<String>,
    trait_methods: HashSet<String>,
    tests: BTreeMap<String, Vec<(String, String)>>,
}

struct Function {
    name: String,
    test: Option<String>,
    body: Range<usize>,
}

#[derive(Default)]
struct File {
    local_trait: Option<syn::File>,
    functions: Vec<Function>,
    modules: Vec<Module>,
    local_imports: HashSet<usize>,
    trait_methods: HashSet<String>,
    aliases: Vec<(String, String)>,
    tokens: Vec<Tok>,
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
            if a.path().is_ident("cfg_attr") {
                // Only lint allowances, never conditional code generation.
                type Args = syn::punctuated::Punctuated<syn::Meta, syn::Token![,]>;
                let Ok(args) = a.parse_args_with(Args::parse_terminated) else {
                    return false;
                };
                let mut args = args.iter();
                return matches!(args.next(), Some(syn::Meta::Path(path)) if path.is_ident("test"))
                    && args.len() > 0
                    && args.all(
                        |arg| matches!(arg, syn::Meta::List(list) if list.path.is_ident("allow")),
                    );
            }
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
                if !builtin_macro(word) || qualified(&file.tokens, index) {
                    return None;
                }
            }
        }
        if parsed
            .items
            .iter()
            .any(|item| matches!(item, Item::Trait(_)))
        {
            file.local_trait = Some(parsed);
        }
        Some(file)
    }

    fn items(&mut self, items: &[Item], module: &str, path: &mut Vec<String>) -> Option<()> {
        for item in items {
            match item {
                // Local trait declarations require a closed dispatch analysis.
                Item::Trait(_) if module.is_empty() => {}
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
                Item::Impl(i) if i.unsafety.is_none() => {
                    ordinary(&i.attrs)?;
                    for member in &i.items {
                        let syn::ImplItem::Fn(f) = member else {
                            return None;
                        };
                        if i.trait_.is_some() {
                            self.trait_methods.insert(f.sig.ident.to_string());
                        }
                        self.function(&f.sig, &f.attrs, &f.block, module)?;
                    }
                }
                // A literal fixture cannot hide a function pointer.
                Item::Const(c) if matches!(*c.expr, syn::Expr::Lit(_)) => ordinary(&c.attrs)?,
                Item::Struct(s) => ordinary(&s.attrs)?,
                Item::Type(t) => ordinary(&t.attrs)?,
                // Generated items, statics and non-literal constants may
                // reference functions without an ordinary call expression.
                _ => return None,
            }
        }
        Some(())
    }

    fn import(&mut self, tree: &UseTree) -> Option<()> {
        let name = match tree {
            UseTree::Rename(r) => {
                self.aliases
                    .push((r.ident.to_string(), r.rename.to_string()));
                &r.rename
            }
            UseTree::Group(group) => return group.items.iter().try_for_each(|t| self.import(t)),
            UseTree::Path(p) => return self.import(&p.tree),
            UseTree::Glob(_) => return None,
            UseTree::Name(n) => &n.ident,
        };
        (name != "test" && !builtin_macro(&name.to_string())).then_some(())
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
        file.local_trait.is_none()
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

    /// Add one harness module. Discard the entire index on `None`. If the
    /// module changed, `before` must be its contents from the same SCM base.
    pub fn add(
        &mut self,
        target: &str,
        module: &str,
        text: &str,
        before: Option<&str>,
    ) -> Option<Vec<Module>> {
        if self.dispatch.is_some() {
            return None;
        }
        let file = File::parse(text, module)?;
        if let Some(syntax) = &file.local_trait {
            if self.tokens != 0 || !file.modules.is_empty() {
                return None;
            }
            let changed = file.changed(text, before?, module)?;
            self.dispatch = Some(dispatch::select(target, syntax, &changed)?);
            return Some(Vec::new());
        }
        self.tokens += file.tokens.len();
        if self.tokens > 262_144 {
            return None;
        }
        if let Some(old) = before {
            for function in file.changed(text, old, module)? {
                self.isolated_test &= function.test.is_some();
                self.changed.insert(function.name.clone());
            }
        }
        self.trait_methods.extend(file.trait_methods);
        for (from, alias) in file.aliases {
            self.calls.insert(from.clone());
            self.definitions.insert(alias.clone());
            self.callers.entry(from).or_default().push(alias);
        }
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
                    "fs" => {
                        // Creating a directory cannot observe a change to a
                        // test's contents. Calls in its arguments still count.
                        let mkdir = self.isolated_test
                            && i >= 3
                            && qualified(body, i)
                            && body[i - 3].is_ident(bytes, "std")
                            && !qualified(body, i - 3)
                            && body.get(i + 3).is_some_and(|t| {
                                t.is_ident(bytes, "create_dir_all")
                                    || t.is_ident(bytes, "create_dir")
                            })
                            && body.get(i + 4).is_some_and(|t| t.is_punct(b'('));
                        !body.get(i + 1..i + 4).is_some_and(|path| {
                            path[0].is_punct(b':')
                                && path[1].is_punct(b':')
                                && (mkdir
                                    || (fixture && self.fixture_reads.contains(&path[2].start)))
                        })
                    }
                    "read_to_string" | "read" => {
                        !fixture || !self.fixture_reads.contains(&token.start)
                    }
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
        if let Some(result) = self.dispatch {
            if targets.len() != 1 || !result.selected.contains_key(*targets.first()?) {
                return None;
            }
            return result.bounded();
        }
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
        result.bounded()
    }
}

impl Selection {
    fn bounded(self) -> Option<Self> {
        let bytes = self
            .skip
            .iter()
            .map(|s| s.len() + " --skip=".len())
            .sum::<usize>();
        if self.skip.is_empty() || bytes + " -- --exact".len() > 8192 {
            return None;
        }
        Some(self)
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
        let Some(plan) = isolate(source) else {
            panic!("unrelated trait method blocked selection")
        };
        assert_eq!(plan.skip, ["other".to_string()].into());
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
            "fn helper() {} mod tests { #[test] fn helper() { super::A.save(); } }",
        ] {
            let source = format!("{base} {extra}");
            assert!(
                edit(&source, &source.replace("1;", "2;")).is_none(),
                "{extra}"
            );
        }
        let mut index = Index::default();
        assert!(
            index
                .add("lib.rs", "", &base.replace("1;", "2;"), Some(base))
                .is_some()
        );
        assert!(
            index
                .add("other.rs", "", "#[test] fn unrelated() {}", None)
                .is_none()
        );
    }
}
