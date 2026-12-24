//! Import parity between the two JavaScript import tracers.
//!
//! `turbo boundaries` and `turbo query` resolve imports with `turbo_trace`
//! (oxc's parser and `unrs_resolver`); `turbo trace` resolves them with the
//! engine's `turborepo_trace_lang_js::scan` and `JsResolver`. This test runs
//! both over every `.js`, `.mjs`, `.cjs`, `.jsx`, `.ts`, `.mts`, `.cts` and
//! `.tsx` file of this repository's `packages/` and of the three `turbo
//! boundaries` fixtures, and compares what they say a file imports and where
//! each import resolves to.
//!
//! A difference that no listed cause explains fails the test. That is the
//! point: a cause says *why* the two disagree, and each one is a fact about the
//! code, not a tolerance. When the old tracer is deleted, this file goes with
//! it.
//!
//! # Extraction: the old finder sees a subset
//!
//! `parse_file` reads oxc's `ModuleRecord.requested_modules` (static imports,
//! `export ... from`) plus a walk for `require(...)` over variable
//! declarations, blocks and `if` statements. The engine's recognizer reads the
//! token stream. Measured on this repository, the engine finds every reference
//! the old finder finds, and four kinds it cannot:
//!
//! | cause | what the engine finds | why the old finder cannot |
//! |---|---|---|
//! | [`Cause::DynamicImport`] | `import('x')` | dynamic imports are `ModuleRecord.dynamic_imports`, which the finder never reads |
//! | [`Cause::RequireOutsideDeclaration`] | `require('x')` in an expression | the walk visits statements, so a `require` in a call argument, a return or an arrow body is missed |
//! | [`Cause::RequireResolve`] | `require.resolve('x')`, `import.meta.resolve('x')`, `module.require('x')` | the walk matches a call whose callee is exactly `require` |
//! | [`Cause::ModuleStringGuess`] | a string shaped like a module in a route table or a list | a heuristic of the engine's deep pass, not an import statement |
//!
//! # Resolution: one resolver answers at once, the other per module system
//!
//! The old resolver resolves every reference with `import`, `require`, `node`,
//! `types` and `default` in one condition set, so the first `exports` key a
//! package declares in that set decides. `JsResolver` picks the set from the
//! reference kind (an ESM reference drops `require`), as Node and TypeScript
//! do, and resolves a bare specifier twice when the package's map has
//! `module-sync`.
//!
//! | cause | old tracer | engine |
//! |---|---|---|
//! | [`Cause::DeclarationFile`] | `types` is a condition, and its extension alias maps `./x.js` to `./x.d.ts` before `./x.js` | `types` is not in the default conditions, `.d.ts` targets are dropped without `--include-types`, and the alias maps `./x.js` to the runtime file even with it |
//! | [`Cause::ModuleSystem`] | the first matching `exports` key wins, often the CommonJS entry of a dual package | each reference gets the entry its own module system asks for |
//! | [`Cause::TypesPackage`] | `@types/<name>` is tried when a bare specifier fails | no such fallback: a declaration is not a runtime module |
//! | [`Cause::ExtensionlessRetry`] | the specifier without its extension is tried when it fails | no such retry |
//!
//! The engine also emits more than one target for one reference (the `exports`
//! answer and the legacy `main` one, or both sides of a `module-sync` toggle).
//! That is over-approximation, so it is counted rather than treated as a
//! difference: the old tracer's answer is still among the engine's.
//!
//! Symlinks are not a difference. The old resolver follows them and the engine
//! does not (`symlinks: false`), because the trace core turns every target into
//! its real path itself; this test canonicalizes the engine's targets before
//! comparing, as core does.
//!
//! # Modes
//!
//! Two engine modes are compared, and both are pinned by their own test below.
//! [`Mode::Matching`] sets `include_types` and puts `types` in the condition
//! set, which is what the old resolver does. [`Mode::Default`] is what the
//! engine does today and what `turbo trace` stores, where an import answers
//! with the runtime file the old tracer answered for with a declaration. On
//! this repository 159 of 1296 resolutions differ in the default mode and 55 in
//! the matching one.
//!
//! # Running it
//!
//! ```sh
//! cargo test -p turbo-trace --test tracer_parity -- --nocapture
//! ```
//!
//! `TURBO_TRACE_DEBUG_PARITY_ALLOW=N` tolerates up to `N` unexplained
//! differences (default 0), for a corpus the causes do not cover yet.
//! `TURBO_TRACE_DEBUG_PARITY_DIR=path` adds a directory to the corpus.
//!
//! The resolutions compared are the ones the checkout can answer: with
//! `node_modules` installed that is every bare specifier in the corpus, and
//! without it both tracers leave those unresolved and agree.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![allow(clippy::disallowed_methods)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use turbo_trace::{ImportKind, ImportTraceType, ResolvedImport, Tracer, parse_file};
use turbopath::AbsoluteSystemPath;
use turborepo_trace_core::{
    DirCache, Externals, PathInterner, ProjectCx, RawRef, RefFlags, RefKind, ResolveCx,
    Resolver as _, Specifier, Target, TraceOptions, fs::normalize,
};
use turborepo_trace_lang_js::{
    Dialect, ScanOptions,
    resolve::{JsResolveOptions, JsResolver},
    scan,
};

const EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"];

/// The anchor of a reference to a module found by `require.resolve`: its
/// specifier is the text of a `Located`, not a module name.
const RESOLVED_BASE: &str = "require.resolve";

/// The anchor of a module string guessed by the deep pass.
const MODULE_STRING_BASE: &str = "module_string";

/// Why the two tracers disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Cause {
    /// The engine finds `import()`; the old finder never reads dynamic imports.
    DynamicImport,
    /// The engine finds a `require(...)` the old finder's statement walk
    /// misses.
    RequireOutsideDeclaration,
    /// The engine finds `require.resolve(...)`, which is not a `require` call.
    RequireResolve,
    /// The engine keeps a `/// <reference path>` directive as an import.
    ReferenceDirective,
    /// The engine guesses a module string that is not an import statement.
    ModuleStringGuess,
    /// The old finder found a specifier the engine's recognizer does not.
    OldFinderOnly,
    /// The old tracer answered with a declaration file where the engine answers
    /// with the file the declaration describes.
    DeclarationFile,
    /// Both resolved inside one package, to different entry points: the old
    /// resolver applies `import` and `require` at once, the engine per module
    /// system.
    ModuleSystem,
    /// The old tracer resolved through its `@types/<name>` fallback.
    TypesPackage,
    /// The old tracer resolved through the specifier without its extension.
    ExtensionlessRetry,
    /// The engine resolved, the old tracer did not.
    EngineOnly,
}

impl Cause {
    fn as_str(self) -> &'static str {
        match self {
            Cause::DynamicImport => "dynamic import the old finder cannot see",
            Cause::RequireOutsideDeclaration => "require outside a declaration",
            Cause::RequireResolve => "require.resolve",
            Cause::ReferenceDirective => "/// <reference>",
            Cause::ModuleStringGuess => "module string guess",
            Cause::OldFinderOnly => "old finder only",
            Cause::DeclarationFile => "declaration file vs runtime file",
            Cause::ModuleSystem => "entry point of another module system",
            Cause::TypesPackage => "types package fallback",
            Cause::ExtensionlessRetry => "extensionless retry",
            Cause::EngineOnly => "resolved only by the engine",
        }
    }
}

/// The engine's condition set and type handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// `JsResolveOptions::default` and `TraceOptions::default`: what
    /// `turbo trace` runs and stores.
    Default,
    /// `include_types` and the `types` condition, as the old resolver does.
    Matching,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Mode::Default => "default",
            Mode::Matching => "matching",
        }
    }
}

/// How one tracer categorizes a specifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Category {
    Static,
    Type,
    Require,
    Dynamic,
    /// A module found by `require.resolve` or `import.meta.resolve`.
    Located,
    /// A module string guessed by the deep pass.
    Guess,
    /// A `/// <reference path>` directive.
    Reference,
}

impl Category {
    fn as_str(self) -> &'static str {
        match self {
            Category::Static => "static",
            Category::Type => "type",
            Category::Require => "require",
            Category::Dynamic => "dynamic",
            Category::Located => "located",
            Category::Guess => "guess",
            Category::Reference => "reference",
        }
    }

    /// The cause of the engine finding this category and the old finder not.
    ///
    /// A static import or re-export the old finder misses has none: oxc's
    /// `requested_modules` covers them, so such a difference is a surprise the
    /// test should report as unexplained.
    fn engine_only(self) -> Option<Cause> {
        Some(match self {
            Category::Dynamic => Cause::DynamicImport,
            Category::Require => Cause::RequireOutsideDeclaration,
            Category::Located => Cause::RequireResolve,
            Category::Reference => Cause::ReferenceDirective,
            Category::Guess => Cause::ModuleStringGuess,
            Category::Static | Category::Type => return None,
        })
    }

    fn kind(self) -> RefKind {
        match self {
            Category::Require => RefKind::Require,
            Category::Dynamic => RefKind::DynamicImport,
            _ => RefKind::Import,
        }
    }
}

/// A specifier found in a file: how it is used and what it names.
type Spec = (Category, String);

fn repo_root() -> PathBuf {
    normalize(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

/// The corpus: every JavaScript and TypeScript file of `packages/` and of the
/// `turbo boundaries` fixtures.
fn corpus() -> Vec<PathBuf> {
    let root = repo_root();
    let mut stack = vec![root.join("packages")];
    for fixture in ["boundaries", "boundaries_tags", "boundaries_circular"] {
        stack.push(
            root.join("turborepo-tests/integration/fixtures")
                .join(fixture),
        );
    }
    if let Some(dir) = std::env::var_os("TURBO_TRACE_DEBUG_PARITY_DIR") {
        stack.push(PathBuf::from(dir));
    }
    let mut out = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let name = path.file_name().unwrap_or_default();
                if matches!(
                    name.to_string_lossy().as_ref(),
                    "node_modules" | "dist" | "build" | "out" | ".next" | ".turbo" | "target"
                ) {
                    continue;
                }
                stack.push(path);
            } else if path
                .extension()
                .is_some_and(|e| EXTENSIONS.iter().any(|x| e == *x))
            {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn absolute(path: &Path) -> &AbsoluteSystemPath {
    AbsoluteSystemPath::new(path.to_str().expect("a test path is utf-8"))
        .expect("a test path is absolute")
}

fn allowance() -> usize {
    std::env::var("TURBO_TRACE_DEBUG_PARITY_ALLOW")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Whether a call span is `require|require.resolve|module.require|import (
/// <literal>`, the shape the old finder counts. The engine also evaluates
/// `require('u' + 'rl')` and aliases of `require` into literals; those are
/// extras of its own, not specifiers the old finder could have seen.
fn direct_literal_call(text: &[u8]) -> bool {
    let Some(lp) = text.iter().position(|&b| b == b'(') else {
        return false;
    };
    let callee: Vec<u8> = text[..lp]
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let import_equals = callee.starts_with(b"import") && callee.ends_with(b"=require");
    if !import_equals
        && !matches!(
            callee.as_slice(),
            b"require" | b"require.resolve" | b"module.require" | b"import"
        )
    {
        return false;
    }
    text[lp + 1..]
        .iter()
        .find(|b| !b.is_ascii_whitespace() && **b != b'(')
        .is_some_and(|b| *b == b'"' || *b == b'\'' || *b == b'`')
}

/// The specifiers `turbo_trace` finds in `file`, or why it could not parse it.
fn old_specifiers(file: &Path, src: &str) -> Result<Vec<Spec>, String> {
    let (imports, _) = parse_file(absolute(file), src, ImportTraceType::All, false)?;
    Ok(imports
        .into_iter()
        .map(|i| {
            let category = match i.import_kind {
                ImportKind::StaticValue => Category::Static,
                ImportKind::DynamicValue => Category::Dynamic,
                ImportKind::Require => Category::Require,
                ImportKind::TypeOnly => Category::Type,
            };
            (category, i.specifier)
        })
        .collect())
}

#[derive(Default)]
struct Extraction {
    specifiers: Vec<Spec>,
    /// References whose specifier is not a literal (a pattern, alternatives).
    computed: usize,
    /// References that are not module loads (fs reads, assets, manifests).
    other: usize,
}

/// The specifiers the engine finds in `file`, with its non-module references
/// (fs reads, workers, assets) and its computed specifiers counted aside.
fn new_specifiers(file: &Path, bytes: &[u8]) -> Extraction {
    let ex = scan(bytes, Dialect::from_path(file), ScanOptions::default());
    let mut out = Extraction::default();
    for r in &ex.refs {
        if r.base == turborepo_trace_core::Base::Language(RESOLVED_BASE) {
            match r.spec.as_literal().and_then(|text| {
                turborepo_trace_lang_js::extract::evaluator::Located::parse(text)
                    .map(|(located, _)| located.module().to_string())
            }) {
                Some(module) => out.specifiers.push((Category::Located, module)),
                None => out.computed += 1,
            }
            continue;
        }
        if r.base == turborepo_trace_core::Base::Language(MODULE_STRING_BASE) {
            match r.spec.as_literal() {
                Some(spec) => out.specifiers.push((Category::Guess, spec.to_string())),
                None => out.computed += 1,
            }
            continue;
        }
        let category = match r.kind {
            RefKind::Import => {
                let text = r.span.slice(bytes).unwrap_or_default();
                if !text.starts_with(b"import") {
                    Category::Reference
                } else if r.flags.contains(RefFlags::TYPE_ONLY) {
                    Category::Type
                } else {
                    Category::Static
                }
            }
            RefKind::ReExport => {
                if r.flags.contains(RefFlags::TYPE_ONLY) {
                    Category::Type
                } else {
                    Category::Static
                }
            }
            RefKind::Require | RefKind::DynamicImport => {
                if !direct_literal_call(r.span.slice(bytes).unwrap_or_default()) {
                    out.computed += 1;
                    continue;
                }
                if r.kind == RefKind::Require {
                    Category::Require
                } else {
                    Category::Dynamic
                }
            }
            _ => {
                out.other += 1;
                continue;
            }
        };
        match r.spec.as_literal() {
            Some(spec) => out.specifiers.push((category, spec.to_string())),
            None => out.computed += 1,
        }
    }
    out
}

/// Everything one run measured.
#[derive(Default)]
struct Report {
    files: usize,
    parse_failures: Vec<String>,
    non_module_refs: usize,
    computed_refs: usize,
    /// Cause → the differences it explains, as printable lines.
    causes: BTreeMap<Cause, BTreeSet<String>>,
    /// Differences no cause explains.
    unexplained: BTreeSet<String>,
    /// Files with at least one difference.
    files_differing: BTreeSet<String>,
    compared: usize,
    agreed: usize,
    /// Resolutions where the engine found the old tracer's file and more.
    extra_targets: usize,
}

impl Report {
    fn record(&mut self, cause: Option<Cause>, file: &str, detail: String) {
        self.files_differing.insert(file.to_string());
        match cause {
            Some(cause) => {
                self.causes.entry(cause).or_default().insert(detail);
            }
            None => {
                self.unexplained.insert(detail);
            }
        }
    }

    fn of(&self, cause: Cause) -> usize {
        self.causes.get(&cause).map_or(0, BTreeSet::len)
    }

    fn summary(&self, mode: Option<Mode>) -> String {
        let mut out = String::new();
        let _ = write!(
            out,
            "{} files, {} parse failures",
            self.files,
            self.parse_failures.len()
        );
        if mode.is_none() {
            let _ = write!(
                out,
                ", {} non-module references, {} computed specifiers",
                self.non_module_refs, self.computed_refs
            );
        }
        let _ = writeln!(out);
        if let Some(mode) = mode {
            let _ = writeln!(
                out,
                "{} mode: {} of {} resolutions differ ({} where the engine also found more), in \
                 {} files",
                mode.label(),
                self.compared - self.agreed,
                self.compared,
                self.extra_targets,
                self.files_differing.len()
            );
        }
        for (cause, details) in &self.causes {
            let _ = writeln!(out, "  {}: {}", cause.as_str(), details.len());
            for detail in details {
                let _ = writeln!(out, "    {detail}");
            }
        }
        if !self.unexplained.is_empty() {
            let _ = writeln!(out, "  unexplained: {}", self.unexplained.len());
            for detail in &self.unexplained {
                let _ = writeln!(out, "    {detail}");
            }
        }
        out
    }
}

/// The two tracers over a tree, in one engine mode.
struct Parity {
    root: PathBuf,
    old_base: unrs_resolver::Resolver,
    /// One resolver per directory, as [`Tracer::trace`] memoizes its inference.
    old_resolvers: HashMap<PathBuf, unrs_resolver::Resolver>,
    fs: Arc<DirCache>,
    interner: PathInterner,
    options: TraceOptions,
    resolver: JsResolver,
}

impl Parity {
    fn new(root: &Path, mode: Mode) -> Self {
        let options = TraceOptions {
            base: root.to_path_buf(),
            cwd: root.to_path_buf(),
            include_types: mode == Mode::Matching,
            ..TraceOptions::default()
        };
        let js = match mode {
            Mode::Default => JsResolveOptions::default(),
            Mode::Matching => JsResolveOptions {
                conditions: Some(
                    ["import", "require", "node", "types", "default"]
                        .iter()
                        .map(|c| c.to_string())
                        .collect(),
                ),
                ..JsResolveOptions::default()
            },
        };
        let fs = Arc::new(DirCache::new());
        let resolver = JsResolver::new(
            &ProjectCx {
                options: &options,
                fs: &fs,
            },
            &js,
        );
        Parity {
            root: root.to_path_buf(),
            old_base: Tracer::create_resolver(None),
            old_resolvers: HashMap::new(),
            fs,
            interner: PathInterner::new(),
            options,
            resolver,
        }
    }

    fn rel(&self, path: &Path) -> String {
        relative_unix(&self.root, path)
    }

    /// What the engine resolved `spec`, used as `category`, imported from
    /// `file`, to: its targets, canonicalized as the trace core does.
    fn new_targets(&self, file: &Path, category: Category, spec: &str) -> BTreeSet<String> {
        let from_path = file.to_path_buf();
        let cx = ResolveCx {
            from_path: &from_path,
            from_dir: from_path.parent().unwrap(),
            options: &self.options,
            fs: &self.fs,
            interner: &self.interner,
        };
        let id = self.interner.intern(&from_path);
        let mut r = RawRef::new(
            category.kind(),
            Specifier::literal(spec),
            Default::default(),
        );
        if category == Category::Type {
            r.flags = RefFlags::TYPE_ONLY;
        }
        self.resolver
            .resolve(&r, id, &cx)
            .targets
            .iter()
            .map(|t| match t {
                Target::File(f) => self.rel(&canonical(&self.interner.path(*f))),
                Target::Builtin(name) => format!("builtin:{name}"),
                Target::External(name) => format!("external:{name}"),
                Target::Unresolved => "unresolved".into(),
                Target::Dir(_) | Target::Glob { .. } => "many".into(),
            })
            .collect()
    }

    /// The resolver the old tracer uses for the imports of `file`.
    ///
    /// [`Tracer::trace`] infers its resolver per directory, so one resolver
    /// serves every file of a directory and the cache is keyed by one.
    fn old_resolver(&mut self, file: &Path) -> &unrs_resolver::Resolver {
        let dir = file
            .parent()
            .expect("a corpus file has a parent")
            .to_path_buf();
        self.old_resolvers
            .entry(dir)
            .or_insert_with(|| Tracer::infer_resolver(absolute(file), &self.old_base))
    }

    /// What the old tracer resolved `spec` to, imported from `file`.
    fn old_outcome(&mut self, file: &Path, spec: &str) -> ResolvedImport {
        let dir = file.parent().expect("a corpus file has a parent");
        Tracer::resolve_import(self.old_resolver(file), absolute(dir), spec)
    }

    /// Whether `spec`, imported from `file`, resolved without either of the old
    /// tracer's retries.
    fn old_primary_resolves(&mut self, file: &Path, spec: &str) -> bool {
        let dir = file.parent().expect("a corpus file has a parent");
        self.old_resolver(file).resolve(absolute(dir), spec).is_ok()
    }

    /// The cause of a resolution the two answered differently, if a cause
    /// explains it.
    fn resolution_cause(
        &mut self,
        file: &Path,
        old: &ResolvedImport,
        new: &BTreeSet<String>,
        spec: &str,
    ) -> Option<Cause> {
        let ResolvedImport::File(path) = old else {
            // The engine resolving where the old tracer did not loses nothing;
            // a builtin the engine answers with a file would be a bug.
            return match old {
                ResolvedImport::Unresolved => Some(Cause::EngineOnly),
                _ => None,
            };
        };
        let old_rel = self.rel(path.as_std_path());
        // Only the old tracer's `@types/<name>` fallback reaches a types
        // package: the specifier a file writes never names one, and the engine
        // has no such fallback so it must leave the import unresolved.
        if is_types_package(&old_rel) {
            return (new.len() == 1 && new.contains("unresolved")).then_some(Cause::TypesPackage);
        }
        if is_declaration(&old_rel) && self.declaration_matches_engine(&old_rel, new, spec) {
            return Some(Cause::DeclarationFile);
        }
        // Both answers inside one package: an entry point the package's
        // `exports` maps differently per module system.
        if let Some(package) = package_root(&old_rel)
            && !new.is_empty()
            && new.iter().all(|t| {
                is_resolved_file(t) && package_root(t).as_deref() == Some(package.as_str())
            })
        {
            return Some(Cause::ModuleSystem);
        }
        // The specifier names an extension of a file that is not there, and the
        // old tracer found it with the extension stripped; the engine has no
        // such retry so it must leave the import unresolved.
        if new.len() == 1 && new.contains("unresolved") && !self.old_primary_resolves(file, spec) {
            return Some(Cause::ExtensionlessRetry);
        }
        None
    }

    /// Whether `new` is a valid runtime counterpart for a declaration `old_rel`
    /// answered by the old tracer.
    fn declaration_matches_engine(
        &self,
        old_rel: &str,
        new: &BTreeSet<String>,
        spec: &str,
    ) -> bool {
        if new.is_empty() || !new.iter().all(|t| is_resolved_file(t)) {
            return false;
        }
        if !new.iter().any(|t| !is_declaration(t)) {
            return false;
        }
        if new.iter().all(|t| same_stem_runtime(old_rel, t)) {
            return true;
        }
        if spec.starts_with('.') || spec.starts_with('/') {
            return false;
        }
        if let Some(package) = package_root(old_rel) {
            return new
                .iter()
                .all(|t| package_root(t).as_deref() == Some(package.as_str()));
        }
        let Some(old_pkg) = enclosing_package(&self.root, old_rel) else {
            return false;
        };
        new.iter().all(|t| {
            package_root(t).is_none() && enclosing_package(&self.root, t).as_ref() == Some(&old_pkg)
        })
    }
}

fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn is_types_package(path: &str) -> bool {
    path.starts_with("node_modules/@types/") || path.contains("/node_modules/@types/")
}

fn is_resolved_file(target: &str) -> bool {
    !matches!(target, "unresolved" | "many")
        && !target.starts_with("builtin:")
        && !target.starts_with("external:")
}

fn is_declaration(path: &str) -> bool {
    strip_declaration_ext(path).is_some()
}

fn strip_declaration_ext(path: &str) -> Option<&str> {
    [".d.ts", ".d.mts", ".d.cts", ".d.tsx"]
        .iter()
        .find_map(|ext| path.strip_suffix(ext))
}

fn strip_runtime_ext(path: &str) -> Option<&str> {
    if is_declaration(path) {
        return None;
    }
    [".js", ".mjs", ".cjs", ".jsx", ".ts", ".mts", ".cts", ".tsx"]
        .iter()
        .find_map(|ext| path.strip_suffix(ext))
}

fn same_stem_runtime(old_decl: &str, new_target: &str) -> bool {
    match (
        strip_declaration_ext(old_decl),
        strip_runtime_ext(new_target),
    ) {
        (Some(old_stem), Some(new_stem)) => old_stem == new_stem,
        _ => false,
    }
}

fn relative_unix(root: &Path, path: &Path) -> String {
    let stripped = path.strip_prefix(root).unwrap_or(path);
    stripped.to_string_lossy().replace('\\', "/")
}

fn enclosing_package(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut dir = root.to_path_buf();
    for part in rel.split('/') {
        dir.push(part);
    }
    if !dir.pop() {
        return None;
    }
    loop {
        if dir.join("package.json").is_file() {
            return Some(dir);
        }
        if dir == root || !dir.pop() {
            return None;
        }
    }
}

/// The package a resolved path belongs to: everything up to and including the
/// `node_modules/<name>` directory that holds it.
fn package_root(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = path.split('/').collect();
    let at = parts.iter().rposition(|p| *p == "node_modules")?;
    let name = parts.get(at + 1)?;
    let end = if name.starts_with('@') {
        at + 3
    } else {
        at + 2
    };
    parts.truncate(end.min(parts.len()));
    Some(parts.join("/"))
}

#[test]
fn extraction_differs_only_where_the_old_finder_is_blind() {
    let root = repo_root();
    let mut report = Report::default();

    for file in corpus() {
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let Ok(src) = String::from_utf8(bytes.clone()) else {
            continue;
        };
        report.files += 1;
        let rel = relative_unix(&root, &file);

        let old: BTreeSet<Spec> = match old_specifiers(&file, &src) {
            Ok(specifiers) => specifiers.into_iter().collect(),
            Err(err) => {
                report.parse_failures.push(format!("{rel}: {err}"));
                continue;
            }
        };
        let new = new_specifiers(&file, &bytes);
        report.non_module_refs += new.other;
        report.computed_refs += new.computed;
        let new_set: BTreeSet<Spec> = new.specifiers.into_iter().collect();

        for spec in old.symmetric_difference(&new_set) {
            let cause = if new_set.contains(spec) {
                spec.0.engine_only()
            } else {
                Some(Cause::OldFinderOnly)
            };
            report.record(
                cause,
                &rel,
                format!("{rel}  {} {}", spec.0.as_str(), spec.1),
            );
        }
    }

    print!("{}", report.summary(None));
    assert!(
        report.parse_failures.is_empty(),
        "files the old tracer cannot parse:\n{}",
        report.parse_failures.join("\n")
    );
    assert_eq!(
        report.of(Cause::OldFinderOnly),
        0,
        "specifiers only the old finder sees:\n{}",
        report.causes[&Cause::OldFinderOnly]
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(
        report.unexplained.len() <= allowance(),
        "{} differences no cause explains:\n{}",
        report.unexplained.len(),
        report
            .unexplained
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn resolution_differs_only_where_the_tracers_differ_by_policy() {
    let root = repo_root();
    let files = corpus();

    for mode in [Mode::Default, Mode::Matching] {
        let mut parity = Parity::new(&root, mode);
        let mut report = Report {
            files: files.len(),
            ..Report::default()
        };

        for file in &files {
            let Ok(bytes) = std::fs::read(file) else {
                continue;
            };
            let Ok(src) = String::from_utf8(bytes.clone()) else {
                continue;
            };
            let Ok(old) = old_specifiers(file, &src) else {
                continue;
            };
            let new = new_specifiers(file, &bytes);
            let rel = parity.rel(file);
            let shared: BTreeSet<Spec> = old
                .into_iter()
                .collect::<BTreeSet<Spec>>()
                .intersection(&new.specifiers.into_iter().collect())
                .cloned()
                .collect();

            for (category, spec) in shared {
                if matches!(category, Category::Guess | Category::Reference) {
                    continue;
                }
                let old_outcome = parity.old_outcome(file, &spec);
                let new_targets = parity.new_targets(file, category, &spec);
                report.compared += 1;
                let old_line = match &old_outcome {
                    ResolvedImport::File(path) => parity.rel(path.as_std_path()),
                    ResolvedImport::Builtin => "builtin".into(),
                    ResolvedImport::Unresolved => "unresolved".into(),
                };
                let agreed = match &old_outcome {
                    ResolvedImport::File(path) => {
                        new_targets.contains(&parity.rel(path.as_std_path()))
                    }
                    ResolvedImport::Builtin => {
                        new_targets.iter().any(|t| t.starts_with("builtin:"))
                    }
                    ResolvedImport::Unresolved => new_targets.contains("unresolved"),
                };
                if agreed {
                    report.agreed += 1;
                    if new_targets.len() > 1 {
                        report.extra_targets += 1;
                    }
                    continue;
                }
                let cause = parity.resolution_cause(file, &old_outcome, &new_targets, &spec);
                let detail = format!(
                    "{rel}  [{}] {spec}  old={old_line} new={:?}",
                    category.as_str(),
                    new_targets
                );
                report.record(cause, &rel, detail);
            }
        }

        print!("{}", report.summary(Some(mode)));
        assert!(
            report.unexplained.len() <= allowance(),
            "{} {} mode differences no cause explains:\n{}",
            report.unexplained.len(),
            mode.label(),
            report
                .unexplained
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

/// A tree of files written for one test, and the two tracers over it.
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    parity: Parity,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let tmp = tempfile::tempdir().expect("create a temporary directory");
        let root = dunce::canonicalize(tmp.path()).expect("canonicalize the temporary directory");
        for (relative, contents) in files {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).expect("create a fixture directory");
            std::fs::write(&path, contents).expect("write a fixture file");
        }
        let parity = Parity::new(&root, Mode::Default);
        Fixture {
            _tmp: tmp,
            root,
            parity,
        }
    }

    fn file(&self, relative: &str) -> String {
        self.parity.rel(&self.root.join(relative))
    }

    fn old(&mut self, from: &str, spec: &str) -> String {
        match self.parity.old_outcome(&self.root.join(from), spec) {
            ResolvedImport::File(path) => self.parity.rel(path.as_std_path()),
            ResolvedImport::Builtin => "builtin".into(),
            ResolvedImport::Unresolved => "unresolved".into(),
        }
    }

    fn engine(&self, from: &str, category: Category, spec: &str) -> BTreeSet<String> {
        self.parity
            .new_targets(&self.root.join(from), category, spec)
    }
}

#[test]
fn the_types_condition_and_include_types_are_the_declaration_modes() {
    // `types` first in `exports`, and an extension alias that maps `./main.js`
    // to `./main.d.ts` before `./main.js`: the old resolver answers with a
    // declaration in both places.
    let mut fixture = Fixture::new(&[
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        (
            "node_modules/mapped/package.json",
            r#"{"name":"mapped","version":"1.0.0","exports":{".":{"types":"./index.d.ts","default":"./index.js"}}}"#,
        ),
        ("node_modules/mapped/index.d.ts", "export type A = 1;"),
        ("node_modules/mapped/index.js", "export const a = 1;"),
        (
            "node_modules/plain/package.json",
            r#"{"name":"plain","version":"1.0.0","main":"./main.js","types":"./main.d.ts"}"#,
        ),
        ("node_modules/plain/main.d.ts", "export type B = 1;"),
        ("node_modules/plain/main.js", "export const b = 1;"),
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"module":"nodenext","moduleResolution":"nodenext"}}"#,
        ),
        ("src/index.ts", "import 'mapped'; import 'plain';"),
    ]);

    let mapped_dts = fixture.file("node_modules/mapped/index.d.ts");
    let mapped_js = fixture.file("node_modules/mapped/index.js");
    let plain_dts = fixture.file("node_modules/plain/main.d.ts");
    let plain_js = fixture.file("node_modules/plain/main.js");

    assert_eq!(fixture.old("src/index.ts", "mapped"), mapped_dts);
    assert_eq!(fixture.old("src/index.ts", "plain"), plain_dts);

    // Today's engine answers with the runtime file.
    assert_eq!(
        fixture.engine("src/index.ts", Category::Static, "mapped"),
        BTreeSet::from([mapped_js.clone()])
    );
    assert_eq!(
        fixture.engine("src/index.ts", Category::Static, "plain"),
        BTreeSet::from([plain_js.clone()])
    );

    // The matching mode restores the declaration for the mapped entry, and
    // keeps the runtime file for the plain one, whose declaration is only found
    // through the extension alias the engine does not apply.
    let matching = Parity::new(&fixture.root, Mode::Matching);
    let matching_spec = |spec: &str| {
        matching.new_targets(&fixture.root.join("src/index.ts"), Category::Static, spec)
    };
    assert_eq!(
        matching_spec("mapped"),
        BTreeSet::from([mapped_dts.clone(), mapped_js.clone()])
    );
    assert_eq!(matching_spec("plain"), BTreeSet::from([plain_js.clone()]));
}

#[test]
fn a_dual_package_resolves_per_module_system() {
    // `require` before `import` in `exports`: the old resolver, applying both
    // in one condition set, takes the CommonJS entry whatever the importer is.
    let mut fixture = Fixture::new(&[
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        (
            "node_modules/dual/package.json",
            r#"{"name":"dual","version":"1.0.0","exports":{".":{"require":"./index.cjs","import":"./index.mjs"}}}"#,
        ),
        ("node_modules/dual/index.cjs", "module.exports = 1;"),
        ("node_modules/dual/index.mjs", "export default 1;"),
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"module":"nodenext","moduleResolution":"nodenext"}}"#,
        ),
        ("src/index.ts", "import 'dual';"),
        ("src/index.cjs", "require('dual');"),
    ]);

    let cjs = fixture.file("node_modules/dual/index.cjs");
    let mjs = fixture.file("node_modules/dual/index.mjs");

    assert_eq!(fixture.old("src/index.ts", "dual"), cjs);

    // An ESM reference gets the `import` entry, and only it.
    assert_eq!(
        fixture.engine("src/index.ts", Category::Static, "dual"),
        BTreeSet::from([mjs])
    );
    // A CommonJS reference gets the `require` entry. `index.mjs` is there too:
    // the engine also resolves the specifier with `exports` ignored, and that
    // search finds the first extension of the package directory, not the
    // `require` entry. Over-approximation, so the old tracer's answer is kept.
    let required = fixture.engine("src/index.cjs", Category::Require, "dual");
    assert!(required.contains(&cjs), "{required:?}");
}

#[test]
fn the_types_package_fallback_belongs_to_the_old_tracer() {
    // `vscode` is provided by the editor at runtime and only declared by
    // `@types/vscode`: the old tracer's fallback turns it into a file.
    let mut fixture = Fixture::new(&[
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        (
            "node_modules/@types/vscode/package.json",
            r#"{"name":"@types/vscode","version":"1.0.0","types":"./index.d.ts"}"#,
        ),
        (
            "node_modules/@types/vscode/index.d.ts",
            "export declare const a: 1;",
        ),
        ("src/index.ts", "import * as vscode from 'vscode';"),
    ]);

    assert_eq!(
        fixture.old("src/index.ts", "vscode"),
        fixture.file("node_modules/@types/vscode/index.d.ts")
    );
    let engine_targets = fixture.engine("src/index.ts", Category::Static, "vscode");
    assert_eq!(engine_targets, BTreeSet::from(["unresolved".to_string()]));
    let old_outcome = fixture
        .parity
        .old_outcome(&fixture.root.join("src/index.ts"), "vscode");
    assert_eq!(
        fixture.parity.resolution_cause(
            &fixture.root.join("src/index.ts"),
            &old_outcome,
            &engine_targets,
            "vscode",
        ),
        Some(Cause::TypesPackage),
        "hoisted @types package directly under the comparison root must classify as TypesPackage"
    );
    // An unexpected engine file for an @types fallback must not be accepted or
    // misclassified as an extensionless retry.
    assert_eq!(
        fixture.parity.resolution_cause(
            &fixture.root.join("src/index.ts"),
            &old_outcome,
            &BTreeSet::from(["src/other.js".to_string()]),
            "vscode",
        ),
        None
    );
    // Windows backslash separators normalize to `/` so classifier helpers work
    // identically across platforms.
    let windows_rel = relative_unix(
        Path::new("root"),
        Path::new(r"node_modules\@types\vscode\index.d.ts"),
    );
    assert_eq!(windows_rel, "node_modules/@types/vscode/index.d.ts");
    assert!(is_types_package(&windows_rel));
    assert_eq!(
        package_root(&windows_rel).as_deref(),
        Some("node_modules/@types/vscode")
    );
}

#[test]
fn declaration_differences_validate_the_engine_answer() {
    let mut fixture = Fixture::new(&[
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        ("src/x.d.ts", "export declare const x: 1;"),
        ("src/x.js", "export const x = 1;"),
        ("src/other.js", "export const other = 2;"),
        (
            "node_modules/unrelated/package.json",
            r#"{"name":"unrelated","version":"1.0.0","main":"./index.js"}"#,
        ),
        ("node_modules/unrelated/index.js", "module.exports = 1;"),
        (
            "node_modules/pkg/package.json",
            r#"{"name":"pkg","version":"1.0.0","main":"./index.js","types":"./typings/index.d.ts"}"#,
        ),
        ("node_modules/pkg/typings/index.d.ts", "export type P = 1;"),
        ("node_modules/pkg/index.js", "module.exports = 1;"),
        ("src/index.ts", "import './x.js';"),
    ]);

    let importer = fixture.root.join("src/index.ts");
    let local_decl = ResolvedImport::File(absolute(&fixture.root.join("src/x.d.ts")).to_owned());
    let pkg_decl = ResolvedImport::File(
        absolute(&fixture.root.join("node_modules/pkg/typings/index.d.ts")).to_owned(),
    );

    assert_eq!(
        fixture.parity.resolution_cause(
            &importer,
            &local_decl,
            &BTreeSet::from(["src/x.js".to_string()]),
            "./x.js",
        ),
        Some(Cause::DeclarationFile)
    );
    assert_eq!(
        fixture.parity.resolution_cause(
            &importer,
            &pkg_decl,
            &BTreeSet::from(["node_modules/pkg/index.js".to_string()]),
            "pkg",
        ),
        Some(Cause::DeclarationFile)
    );

    // An unrelated package, an unresolved target, or a different local file
    // must never be accepted as a declaration-vs-runtime policy difference.
    assert_eq!(
        fixture.parity.resolution_cause(
            &importer,
            &local_decl,
            &BTreeSet::from(["node_modules/unrelated/index.js".to_string()]),
            "./x.js",
        ),
        None
    );
    assert_eq!(
        fixture.parity.resolution_cause(
            &importer,
            &local_decl,
            &BTreeSet::from(["unresolved".to_string()]),
            "./x.js",
        ),
        None
    );
    assert_eq!(
        fixture.parity.resolution_cause(
            &importer,
            &local_decl,
            &BTreeSet::from(["src/other.js".to_string()]),
            "./x.js",
        ),
        None
    );
    assert_eq!(
        fixture.parity.resolution_cause(
            &importer,
            &pkg_decl,
            &BTreeSet::from(["node_modules/unrelated/index.js".to_string()]),
            "pkg",
        ),
        None
    );
}

#[test]
fn the_extensionless_retry_belongs_to_the_old_tracer() {
    // `./data.js` on disk is `./data`: the old tracer strips the extension and
    // finds it, the engine does not.
    let mut fixture = Fixture::new(&[
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        ("src/data", "module.exports = 1;"),
        ("src/index.js", "const data = require('./data.js');"),
    ]);

    assert_eq!(
        fixture.old("src/index.js", "./data.js"),
        fixture.file("src/data")
    );
    let engine_targets = fixture.engine("src/index.js", Category::Require, "./data.js");
    assert_eq!(engine_targets, BTreeSet::from(["unresolved".to_string()]));

    let importer = fixture.root.join("src/index.js");
    let old_outcome = fixture.parity.old_outcome(&importer, "./data.js");
    assert_eq!(
        fixture
            .parity
            .resolution_cause(&importer, &old_outcome, &engine_targets, "./data.js"),
        Some(Cause::ExtensionlessRetry)
    );
    // An unrelated engine target is not explained by stripping the extension.
    assert_eq!(
        fixture.parity.resolution_cause(
            &importer,
            &old_outcome,
            &BTreeSet::from(["src/other.js".to_string()]),
            "./data.js",
        ),
        None
    );
}

#[test]
fn externals_are_followed_by_default_and_named_when_stopped() {
    let mut fixture = Fixture::new(&[
        ("package.json", r#"{"name":"app","version":"1.0.0"}"#),
        (
            "node_modules/dep/package.json",
            r#"{"name":"dep","version":"1.0.0","main":"./index.js"}"#,
        ),
        ("node_modules/dep/index.js", "module.exports = 1;"),
        ("src/index.ts", "import 'dep';"),
    ]);

    let index = fixture.file("node_modules/dep/index.js");
    assert_eq!(fixture.old("src/index.ts", "dep"), index);
    assert_eq!(
        fixture.engine("src/index.ts", Category::Static, "dep"),
        BTreeSet::from([index])
    );

    // `--externals stop` answers with the package instead, which the old tracer
    // has no equivalent of.
    let mut options = fixture.parity.options.clone();
    options.externals = Externals::Stop;
    let stopped = JsResolver::new(
        &ProjectCx {
            options: &options,
            fs: &fixture.parity.fs,
        },
        &JsResolveOptions::default(),
    );
    let file = fixture.root.join("src/index.ts");
    let interner = PathInterner::new();
    let id = interner.intern(&file);
    let cx = ResolveCx {
        from_path: &file,
        from_dir: file.parent().unwrap(),
        options: &options,
        fs: &fixture.parity.fs,
        interner: &interner,
    };
    let targets = stopped
        .resolve(
            &RawRef::new(
                RefKind::Import,
                Specifier::literal("dep"),
                Default::default(),
            ),
            id,
            &cx,
        )
        .targets
        .to_vec();
    assert_eq!(targets, vec![Target::External("dep".into())]);
}
