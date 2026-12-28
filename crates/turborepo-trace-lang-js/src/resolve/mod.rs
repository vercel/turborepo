//! JS / TS resolution.
//!
//! Module references (`import`, `export ... from`, `import()`, `require()`) are
//! resolved with [`oxc_resolver`] running on the tracer's shared fs cache
//! ([`CachedFs`]):
//!
//! - Conditions: [`JsResolveOptions::conditions`], else `--conditions`, else
//!   `node, import, require, default`. ESM references (`Import`,
//!   `DynamicImport`, `ReExport`) drop `require` from the set and CommonJS ones
//!   (`Require`, workers, forks) drop `import`.
//! - Extensions `.js .mjs .cjs .ts .tsx .mts .cts .jsx .json .node`, `index`
//!   files, `main` fields ([`JsResolveOptions::main_fields`]), `exports`,
//!   `imports` (`#internal`) and package self-reference.
//! - TS files get TypeScript's preferences: `.ts` before `.js` and the `.js ->
//!   .ts` extension alias. JS files keep Node's preferences but fall back from
//!   a missing `./x.js` to `./x.ts`.
//! - `tsconfig.json` / `jsconfig.json` `paths` and `baseUrl` apply to JS and TS
//!   files alike, as in Next.js and other bundlers: the config is the one whose
//!   `files`/`include` covers the file (with `allowJs` for JS), through
//!   `references`, else the nearest config in the file's package
//!   ([`JsResolveOptions::tsconfig_fallback`]). See [`tsconfig`]. A project
//!   reference or `extends` that cannot be loaded is skipped and reported once
//!   per config as [`UncertaintyKind::ParseIncomplete`] (the config could not
//!   be read).
//! - Node builtins (`fs`, `node:fs`, `node:test`) become [`Target::Builtin`] as
//!   `node:<name>`.
//! - `module-sync` (Node >= 22 matches it for `import` and `require`, older
//!   versions do not): when the mapping manifest (the package root's for a bare
//!   specifier, the referencing file's scope for `#imports` and
//!   self-references) has the condition, the specifier is resolved once more
//!   with it toggled and both results are kept, as nft does.
//! - With the `browser` condition, the `browser` field object of the target's
//!   package remaps files (`"./lib/node.js": "./lib/browser.js"`); the remapped
//!   file is added next to the original, as nft does.
//! - A path the extractor anchored at a package's resolved file
//!   ([`crate::extract::evaluator::RESOLVED_BASE`],
//!   `path.join(require.resolve('pkg'), '../x.wasm')`, `import(new
//!   URL('./x.js', import.meta.resolve('pkg')))`, `require.resolve('dep', {
//!   paths: [...] })`) resolves the package first, from the file or from the
//!   place the reference names; a read of a directory there is not expanded
//!   (reported as too broad), a module load is the file or a glob below it
//!   (`located`).
//! - An asset path value from the extractor's deep pass that names a directory
//!   expands to every file below it, with a `PartialSpecifier` record (the
//!   whole directory is a guess).
//! - Unless [`JsResolveOptions::exports_only`] is set, a bare specifier into a
//!   package with `exports` also resolves the legacy `main`/file path and emits
//!   both, as nft does (older runtimes and bundlers ignore `exports`).
//! - Failures become [`Target::Unresolved`] with
//!   [`UncertaintyKind::UnresolvedSpecifier`]; relative specifiers that only
//!   match with different casing report [`UncertaintyKind::CaseMismatch`].
//! - `--externals stop|list`: a bare specifier that lands in a third-party
//!   package becomes [`Target::External`] with the package name and is not
//!   traversed. Third party means the package's real path is inside a
//!   `node_modules` directory (pnpm's `node_modules/.pnpm/...`, a hoisted copy)
//!   or outside the workspace (the nearest ancestor with `pnpm-workspace.yaml`
//!   or a `package.json` declaring `workspaces`, else `--base`). Workspace
//!   packages linked into `node_modules` (pnpm `workspace:`, npm, yarn and bun
//!   workspaces) are first party and traversed, as in the store
//!   (`turborepo_trace_store::normalize`).
//!
//! Symlinks are not resolved here (`oxc_resolver`'s `symlinks: false`): core
//! turns every target into its real path and records the links crossed, so pnpm
//! layouts work and there is one canonicalization for all languages.
//!
//! Manifests (nft behavior): every resolution emits the nearest `package.json`
//! of the referencing file (Node reads it for `type`), of the resolved file,
//! and, for bare specifiers, the package root's `package.json` (read for
//! `exports`/`main`). They are computed from the dir cache rather than from
//! oxc's read log, because oxc caches parsed manifests and only reports a read
//! the first time, which would make output depend on thread scheduling.
//!
//! Type-only references never reach the resolver unless `--include-types` is
//! set (core filters them). A target that is a `.d.ts` file is excluded by
//! default and reported as unresolved, since nothing exists at runtime.
//!
//! Non-module references resolve as paths relative to their
//! [`turborepo_trace_core::Base`] (`FileDir`, `Cwd` = `--cwd`, `ProjectRoot` =
//! `--base`, absolute literals), following nft. The logic is shared by all
//! languages ([`turborepo_trace_core::resolve_path::assets`]); JS configures it
//! with [`assets::JS_ASSET_RULES`]:
//!
//! - `FsRead`, `FsReadDir`, `Asset`: an existing file is a leaf with reason
//!   `asset`; an existing directory expands to every file below it (`<dir>/**`,
//!   nested `node_modules` skipped, capped by `--max-glob`) unless it is the
//!   file's own directory (allowed for `FsReadDir`, like nft's
//!   `readdirSync(__dirname)`), the cwd, a `node_modules` directory or an
//!   ancestor. A missing path is normal for probes (`existsSync`): it is kept
//!   as a quiet [`Target::Unresolved`] edge without uncertainty. Files inside
//!   `node_modules` never emit assets outside their `node_modules` tree (nft's
//!   package boundary), also quietly.
//! - Patterns (`'../data/' + x + '.json'`) expand with
//!   [`turborepo_trace_core::eval`] globs against the dir cache: never from a
//!   leading wildcard, capped by `--max-glob`
//!   ([`UncertaintyKind::PatternTooBroad`] when truncated), nested
//!   `node_modules` skipped. `<own dir>/*`, `<cwd>/*` and the like are not
//!   expanded (nft's `validWildcard`) and reported as too broad.
//! - Module kinds with patterns (`require('./locales/' + x)`, like webpack
//!   context modules and nft wildcard requires) glob the same way, also trying
//!   each resolver extension when the pattern does not end in a wildcard; every
//!   match is followed (parsed if code). A bare package prefix (`require('pkg/'
//!   + x)`) globs inside that package. No match is
//!   [`UncertaintyKind::UnresolvedSpecifier`].
//! - `Worker` and `ChildProcess` resolve like `require` from their base (Node
//!   runs them through the CommonJS loader), so extensions and `index` files
//!   are probed.
//! - Alternatives resolve each branch and include every result.
//! - An uncertainty from the extractor (`CwdDependent`, `EnvDependent`, ...) is
//!   kept; a successful glob adds its match count to its detail.
//!
//! Package special cases and native addons: see [`crate::special`]. Every
//! `.node` target also pulls in the shared libraries shipped in its package
//! (reason `sharedlib`, through the shared [`SharedLibs`]).
//!
//! Graph mode ([`turborepo_trace_core::record`]): while a recording frame is
//! open, oxc runs through `resolve_with_context`, whose per-resolution
//! `missing_dependencies` log is complete even when oxc's own caches are warm;
//! it replaces the dir cache's view of the same calls (paused). Paths in that
//! log that exist (a directory probed as a file) are dropped, and so
//! are its `package.json` entries, which oxc only reports on a cold cache.
//! Instead the resolver records `package.json` lookups deterministically: the
//! nearest-manifest chain of the referencing file and of each target, a probed
//! directory's own `package.json`, and the manifest of the package a bare
//! specifier lands in. JS and TS files outside `node_modules` also record their
//! config discovery chain (`tsconfig.json`, else `jsconfig.json`, in every
//! ancestor), `extends` files and project references: what the load of a config
//! read is what the loader asked of the file system, each load in a loader
//! of its own ([`tsconfig`], "What a load is computed from"). Pattern
//! globs record their precise `(static directory, pattern)` memberships instead
//! of every directory the glob listed.
//!
//! With `--all-conditions`
//! ([`turborepo_trace_core::TraceOptions::all_conditions`]), a bare
//! specifier into a package with `exports` additionally resolves under each
//! condition the package defines (alone and in pairs, for nested condition
//! objects) and includes every result.

pub mod assets;
mod fs;
pub mod governance;
mod located;
#[cfg(test)]
mod located_tests;
mod overlay;
mod tsconfig;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use assets::JS_ASSET_RULES;
use dashmap::DashMap;
pub use fs::CachedFs;
use oxc_resolver::{
    ResolveContext, ResolveError, ResolveOptions, ResolverGeneric, TsConfig, TsconfigDiscovery,
};
use tsconfig::Tsconfigs;
use turborepo_trace_core::{
    Base, DirCache, Externals, ExtraEdge, FileId, Part, ProjectCx, RawRef, RefFlags, RefKind,
    Resolution, ResolveCx, Resolver, Specifier, Target, Uncertainty, UncertaintyKind,
    eval::PatPart,
    fs::normalize,
    os::OsStrExt,
    record,
    resolve_path::{
        PathResolver, PathResolverConfig, SharedLibs, SpecKind,
        assets::{
            computed_specifier, dedup_ids as dedup, membership_patterns, refused_module_pattern,
            resolve_value_alternatives, unsupported_base,
        },
        spec_kind,
    },
};

use crate::{
    extract::{MODULE_STRING_BASE, evaluator::RESOLVED_BASE},
    special::{Platform, Special},
};

/// Default `exports` conditions.
pub const DEFAULT_CONDITIONS: &[&str] = &["node", "import", "require", "default"];

const JS_EXTENSIONS: &[&str] = &[
    ".js", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts", ".jsx", ".json", ".node",
];

const TS_EXTENSIONS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json", ".node",
];

/// Options for [`JsResolver`] beyond the tracer-wide
/// [`turborepo_trace_core::TraceOptions`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsResolveOptions {
    /// `exports`/`imports` conditions. `None` uses `--conditions` if given,
    /// else [`DEFAULT_CONDITIONS`].
    pub conditions: Option<Vec<String>>,
    /// `package.json` fields naming the entry point, in order. Default
    /// `["main"]`, as Node.
    pub main_fields: Vec<String>,
    /// Only use `exports` for packages that define it (nft's `exportsOnly`).
    /// Default `false`: the legacy `main`/file resolution is emitted as
    /// well.
    pub exports_only: bool,
    /// Discover `tsconfig.json` / `jsconfig.json` per file (JS and TS) for
    /// `paths`/`baseUrl`. Default `true`.
    pub tsconfig: bool,
    /// When no config covers a file through `files`/`include` (and `allowJs`
    /// for JS files), use the nearest config at or below the file's package
    /// root anyway, as Next.js does for every module of an app. Default
    /// `true`. With `false`, only TypeScript's ownership rules apply (like
    /// vite-tsconfig-paths without `loose`).
    pub tsconfig_fallback: bool,
    /// Platform for native binaries and package special cases. `None` uses the
    /// tracer's
    /// platform ([`turborepo_trace_core::TraceOptions::platform()`]: `--target`
    /// if it parses, else the host).
    pub platform: Option<Platform>,
}

impl Default for JsResolveOptions {
    fn default() -> Self {
        JsResolveOptions {
            conditions: None,
            main_fields: vec!["main".into()],
            exports_only: false,
            tsconfig: true,
            tsconfig_fallback: true,
            platform: None,
        }
    }
}

fn extension_alias(ts: bool) -> Vec<(String, Vec<String>)> {
    let pairs: [(&str, &[&str]); 4] = if ts {
        [
            (".js", &[".ts", ".tsx", ".js", ".jsx"]),
            (".jsx", &[".tsx", ".jsx"]),
            (".mjs", &[".mts", ".mjs"]),
            (".cjs", &[".cts", ".cjs"]),
        ]
    } else {
        [
            (".js", &[".js", ".ts", ".tsx", ".jsx"]),
            (".jsx", &[".jsx", ".tsx"]),
            (".mjs", &[".mjs", ".mts"]),
            (".cjs", &[".cjs", ".cts"]),
        ]
    };
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
        .collect()
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum System {
    Esm,
    Cjs,
}

type Oxc = ResolverGeneric<CachedFs>;

/// The JS / TS resolver. Shares one oxc cache across all variants.
pub struct JsResolver {
    oxc: [[Oxc; 2]; 2],
    legacy: Option<Oxc>,
    case_probe: PathResolver,
    externals: Externals,
    include_types: bool,
    nearest_pkg: DashMap<Box<[u8]>, Option<Arc<Path>>>,
    special: Special,
    sharedlibs: SharedLibs,
    all_conditions: bool,
    tsconfigs: Option<Tsconfigs>,
    reported_configs: DashMap<PathBuf, ()>,
    workspace_roots: DashMap<PathBuf, PathBuf>,
    cond_variants: DashMap<(Vec<String>, bool, bool), Oxc>,
    browser: bool,
}

impl std::fmt::Debug for JsResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsResolver")
            .field("options", self.oxc[0][0].options())
            .finish_non_exhaustive()
    }
}

impl JsResolver {
    /// Creates a resolver for one tracer.
    pub fn new(project: &ProjectCx<'_>, opts: &JsResolveOptions) -> Self {
        let trace = project.options;
        let platform = opts.platform.unwrap_or_else(|| trace.platform());
        let base_conditions: Vec<String> = match &opts.conditions {
            Some(c) => c.clone(),
            None if !trace.conditions.is_empty() => trace.conditions.clone(),
            None => DEFAULT_CONDITIONS.iter().map(|s| s.to_string()).collect(),
        };
        let browser = base_conditions.iter().any(|c| c == "browser");
        let without = |drop: &str| -> Vec<String> {
            base_conditions
                .iter()
                .filter(|c| *c != drop)
                .cloned()
                .collect()
        };
        let exts = |list: &[&str], dts: bool| -> Vec<String> {
            let mut v: Vec<String> = list.iter().map(|s| s.to_string()).collect();
            if dts {
                v.push(".d.ts".into());
            }
            v
        };
        let base = ResolveOptions {
            condition_names: without("import"),
            extensions: exts(JS_EXTENSIONS, false),
            main_fields: opts.main_fields.clone(),
            main_files: vec!["index".into()],
            builtin_modules: true,
            symlinks: false,
            node_path: false,
            tsconfig: None,
            ..ResolveOptions::default()
        };
        let root =
            Oxc::new_with_file_system(CachedFs::new_shared(Arc::clone(project.fs)), base.clone());
        let variant = |system: System, ts: bool| -> Oxc {
            let mut o = base.clone();
            o.condition_names = match system {
                System::Esm => without("require"),
                System::Cjs => without("import"),
            };
            o.extension_alias = extension_alias(ts);
            if ts {
                o.extensions = exts(TS_EXTENSIONS, trace.include_types);
            }
            // `paths` are only applied when a tsconfig option is set; the config itself is
            // discovered by `Tsconfigs` and passed per resolution (`resolve_with_context`).
            // `Auto` makes oxc use the passed config as is, and `resolve()` ignores it.
            if opts.tsconfig {
                o.tsconfig = Some(TsconfigDiscovery::Auto);
            }
            root.clone_with_options(o)
        };
        let tsconfigs = opts.tsconfig.then(|| {
            Tsconfigs::new(
                CachedFs::new_shared(Arc::clone(project.fs)),
                opts.tsconfig_fallback,
            )
        });
        let legacy = (!opts.exports_only).then(|| {
            let mut o = base.clone();
            o.exports_fields = Vec::new();
            root.clone_with_options(o)
        });
        JsResolver {
            oxc: [
                [variant(System::Esm, false), variant(System::Esm, true)],
                [variant(System::Cjs, false), variant(System::Cjs, true)],
            ],
            legacy,
            case_probe: PathResolver::new(PathResolverConfig {
                extensions: JS_EXTENSIONS
                    .iter()
                    .map(|e| e.trim_start_matches('.').to_string())
                    .collect(),
                index_files: JS_EXTENSIONS.iter().map(|e| format!("index{e}")).collect(),
                detect_case_mismatch: true,
                ..Default::default()
            }),
            externals: trace.externals,
            include_types: trace.include_types,
            nearest_pkg: DashMap::new(),
            special: Special::new(platform),
            sharedlibs: SharedLibs::new(&platform, JS_ASSET_RULES),
            all_conditions: trace.all_conditions,
            tsconfigs,
            reported_configs: DashMap::new(),
            workspace_roots: DashMap::new(),
            cond_variants: DashMap::new(),
            browser,
        }
    }

    /// The platform native binaries are selected for.
    pub fn platform(&self) -> &Platform {
        self.special.platform()
    }

    fn oxc(&self, system: System, from: &Path) -> &Oxc {
        let ts = is_ts_file(from);
        &self.oxc[(system == System::Cjs) as usize][ts as usize]
    }

    fn nearest_package_json(&self, fs: &DirCache, dir: &Path) -> Option<Arc<Path>> {
        if !fs.records() || !record::is_recording() {
            return self.nearest_package_json_memo(fs, dir);
        }
        let found = record::pause(|| self.nearest_package_json_memo(fs, dir));
        let stop = found.as_deref().and_then(Path::parent);
        let mut cur = Some(dir);
        while let Some(d) = cur {
            if Some(d) == stop {
                break;
            }
            record::missing(&d.join("package.json"));
            cur = d.parent();
        }
        if let Some(m) = &found {
            record::view_read(m);
        }
        found
    }

    fn nearest_package_json_memo(&self, fs: &DirCache, dir: &Path) -> Option<Arc<Path>> {
        let key = dir.as_os_str().as_bytes();
        if let Some(r) = self.nearest_pkg.get(key) {
            return r.clone();
        }
        let cand = dir.join("package.json");
        let found = if fs.is_file(&cand) {
            Some(Arc::from(cand))
        } else {
            dir.parent()
                .and_then(|p| self.nearest_package_json_memo(fs, p))
        };
        self.nearest_pkg.insert(key.into(), found.clone());
        found
    }

    fn record_tsconfig_chain(
        &self,
        tsconfigs: &Tsconfigs,
        walk: &tsconfig::Walk,
        cx: &ResolveCx<'_>,
    ) {
        let (gov_level, gov_ref) = match walk.governing {
            tsconfig::Governing::Level(l) => (Some(l), None),
            tsconfig::Governing::Reference(l, r) => (Some(l), Some(r)),
            tsconfig::Governing::Fallback(_) | tsconfig::Governing::None => (None, None),
        };
        for (i, (d, dc)) in walk.levels.iter().enumerate() {
            if gov_level.is_some_and(|g| i > g) {
                break;
            }
            let governing = gov_ref.filter(|_| gov_level == Some(i));
            let level = tsconfigs.level_record(d, governing, || {
                let (inputs, key) = level_observations(d, dc.as_deref(), governing, cx);
                tsconfig::LevelRecord {
                    inputs,
                    key: Arc::new(key),
                }
            });
            record::replay(&level.inputs);
            record::key(&level.key);
        }
    }

    fn aliases_not_applied(&self, cx: &ResolveCx<'_>) -> Option<Arc<TsConfig>> {
        if !cx
            .from_dir
            .components()
            .any(|c| c.as_os_str() == "node_modules")
        {
            return None;
        }
        self.aliasing(cx)
    }

    fn aliasing(&self, cx: &ResolveCx<'_>) -> Option<Arc<TsConfig>> {
        if in_node_modules(cx.fs, cx.from_path) {
            return None;
        }
        self.governing(cx).filter(|ts| gives_aliases(ts))
    }

    fn governing(&self, cx: &ResolveCx<'_>) -> Option<Arc<TsConfig>> {
        let t = self.tsconfigs.as_ref()?;
        record::pause(|| {
            let pkg = self.nearest_package_json_memo(cx.fs, cx.from_dir);
            t.governing(cx.fs, cx.from_path, pkg.as_deref().and_then(Path::parent))
        })
    }

    fn config_errors(&self, walk: &tsconfig::Walk, cx: &ResolveCx<'_>, out: &mut Vec<ExtraEdge>) {
        let every_file = cx.fs.records() && record::is_recording();
        for (_, dc) in &walk.levels {
            let Some(dc) = dc else {
                continue;
            };
            if dc.errors.is_empty()
                || (!every_file && self.reported_configs.insert(dc.path.clone(), ()).is_some())
            {
                continue;
            }
            out.push(
                ExtraEdge::new(
                    RefKind::Manifest,
                    Target::Unresolved,
                    dc.path.to_string_lossy().into_owned(),
                )
                .with_uncertainty(Uncertainty::new(
                    if dc.only_missing && tsconfig_probed() {
                        UncertaintyKind::UnresolvedSpecifier
                    } else {
                        UncertaintyKind::ParseIncomplete
                    },
                    turborepo_trace_core::Span::DUMMY,
                    turborepo_trace_core::fs::from_base(
                        &cx.options.base,
                        &format!("tsconfig {}: {}", dc.path.display(), dc.errors.join("; ")),
                    ),
                )),
            );
        }
    }

    fn is_third_party(&self, path: &Path, cx: &ResolveCx<'_>) -> bool {
        if !in_node_modules(cx.fs, path) {
            return false;
        }
        record::pause(|| {
            let real = cx.fs.canonicalize(path).path;
            if in_node_modules(cx.fs, &real) {
                return true;
            }
            let bytes = path.as_os_str().as_bytes();
            let from = cx.fs.local_offset(path);
            let Some(i) = memchr::memmem::find(&bytes[from..], b"/node_modules/") else {
                return true;
            };
            let holder = Path::new(std::ffi::OsStr::from_bytes(&bytes[..(from + i).max(1)]));
            !real.starts_with(self.workspace_root(holder, cx))
        })
    }

    fn workspace_root(&self, dir: &Path, cx: &ResolveCx<'_>) -> PathBuf {
        if let Some(r) = self.workspace_roots.get(dir) {
            return r.clone();
        }
        let fs = cx.fs;
        let root = record::pause(|| {
            dir.ancestors()
                .find(|d| {
                    fs.is_file(&d.join("pnpm-workspace.yaml"))
                        || fs.read_manifest(&d.join("package.json")).is_ok_and(|b| {
                            serde_json::from_slice::<serde_json::Value>(&b)
                                .is_ok_and(|v| v.get("workspaces").is_some())
                        })
                })
                .map_or_else(|| cx.options.base.clone(), Path::to_path_buf)
        });
        self.workspace_roots.insert(dir.to_path_buf(), root.clone());
        root
    }

    fn record_workspace_root(dir: &Path, root: &Path) {
        for d in dir.ancestors().take_while(|d| *d != root) {
            record::missing(&d.join("pnpm-workspace.yaml"));
        }
    }

    fn resolve_spec(&self, r: &RawRef<'_>, spec: &Specifier<'_>, cx: &ResolveCx<'_>) -> Resolution {
        if r.base == Base::Language(RESOLVED_BASE) {
            return self.resolve_next_to_module(r, spec, cx);
        }
        if r.base == Base::Language(MODULE_STRING_BASE) {
            return self.resolve_module_string(spec, cx);
        }
        if let Some(mut res) = self.host_module(r, spec, cx) {
            if let Some(m) = record::pause(|| self.nearest_package_json(cx.fs, cx.from_dir)) {
                res.manifests.insert(0, cx.intern(&m));
            }
            return res;
        }
        match spec {
            Specifier::Literal(s) => match module_system(r) {
                Some(system) => self.resolve_module(r, module_lookup(s), system, cx),
                None => JS_ASSET_RULES.resolve_path(r, s, cx),
            },
            Specifier::Pattern(parts) if cx.fs.records() && record::is_recording() => {
                let module = module_system(r).is_some();
                let frame = record::start();
                let res = match module {
                    true => self.resolve_module_pattern(r, parts, cx),
                    false => JS_ASSET_RULES.resolve_pattern(r, parts, cx),
                };
                let mut obs = frame.finish();
                refine_glob_memberships(&res, &mut obs);
                record::extend(obs);
                res
            }
            Specifier::Pattern(parts) => match module_system(r) {
                Some(_) => self.resolve_module_pattern(r, parts, cx),
                None => JS_ASSET_RULES.resolve_pattern(r, parts, cx),
            },
            Specifier::Alternatives(alts) => {
                resolve_value_alternatives(r, spec, alts, |a| self.resolve_spec(r, a, cx))
            }
            Specifier::Unknown => computed_specifier(r, spec),
        }
    }

    fn resolve_module_string(&self, spec: &Specifier<'_>, cx: &ResolveCx<'_>) -> Resolution {
        let Specifier::Literal(s) = spec else {
            return Resolution::none();
        };
        if !cx.fs.records() || !record::is_recording() || in_node_modules(cx.fs, cx.from_path) {
            return Resolution::none();
        }
        let relative = s.starts_with("./") || s.starts_with("../");
        let mut dirs: Vec<PathBuf> = Vec::new();
        if relative {
            dirs.push(cx.from_dir.to_path_buf());
        } else {
            dirs.push(self.workspace_root(cx.from_dir, cx));
            if let Some(d) = self
                .nearest_package_json(cx.fs, cx.from_dir)
                .as_deref()
                .and_then(Path::parent)
                && !dirs.iter().any(|x| x == d)
            {
                dirs.push(d.to_path_buf());
            }
        }
        let request = if relative {
            s.to_string()
        } else {
            format!("./{s}")
        };
        let oxc = self.oxc(System::Cjs, cx.from_path);
        for (i, dir) in dirs.iter().enumerate() {
            let target = normalize(&dir.join(s.as_ref()));
            let parent = record::pause(|| target.parent().is_some_and(|p| cx.fs.is_dir(p)));
            if !parent {
                continue;
            }
            if !relative && i == 0 {
                Self::record_workspace_root(cx.from_dir, dir);
            }
            if let Ok(found) = oxc_resolve(oxc, At::Dir(dir), &request, cx) {
                let path = normalize(found.path());
                if is_module_source(&path) && !in_node_modules(cx.fs, &path) && path != cx.from_path
                {
                    return Resolution::file(cx.intern(&path));
                }
                if path != cx.from_path
                    && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                {
                    record::listing(parent, &literal_glob(&name.to_string_lossy()));
                }
            }
        }
        Resolution::none()
    }

    fn resolve_module_pattern(
        &self,
        r: &RawRef<'_>,
        parts: &[Part<'_>],
        cx: &ResolveCx<'_>,
    ) -> Resolution {
        let mut parts: Vec<PatPart> = parts.iter().map(PatPart::from).collect();
        let Some(base) = cx.base_dir(&r.base) else {
            return unsupported_base(r);
        };
        let mut anchors: Vec<(Option<String>, PathBuf)> = vec![(None, base.into_owned())];
        if let Some(PatPart::Lit(first)) = parts.first() {
            match spec_kind(first) {
                SpecKind::Relative | SpecKind::Absolute => {}
                _ if ["node:", "data:", "http:", "https:"]
                    .iter()
                    .any(|s| first.starts_with(s)) =>
                {
                    return Resolution::unresolved(Uncertainty::new(
                        UncertaintyKind::PartialSpecifier,
                        r.span,
                        format!("pattern {} names no file", r.spec),
                    ));
                }
                _ if first.starts_with('#') || first.contains(':') => {
                    return Resolution::unresolved(not_expanded(
                        r,
                        format!(
                            "pattern {} with an `imports` or URL prefix is not expanded",
                            r.spec
                        ),
                    ));
                }
                _ => {
                    let name = package_name(first).to_string();
                    let complete = first.len() > name.len() && first.as_bytes()[name.len()] == b'/';
                    if !complete {
                        let what = format!(
                            "pattern {}: package name not known statically; not expanded",
                            r.spec
                        );
                        return Resolution::unresolved(not_expanded(r, what));
                    }
                    anchors.clear();
                    match self.governing(cx).map(|ts| paths_prefix(&ts, first)) {
                        Some(PathsPrefix::Ambiguous(key)) => {
                            return Resolution::unresolved(not_expanded(
                                r,
                                format!(
                                    "pattern {}: the tsconfig `paths` key {key} may or may not \
                                     apply; not expanded",
                                    r.spec
                                ),
                            ));
                        }
                        Some(PathsPrefix::Dirs(dirs)) => {
                            for d in dirs {
                                let p = Path::new(&d);
                                let dir = if d.ends_with('/') {
                                    p.to_path_buf()
                                } else {
                                    p.parent().unwrap_or(p).to_path_buf()
                                };
                                anchors.push((Some(d), dir));
                            }
                        }
                        Some(PathsPrefix::None) | None => {}
                    }
                    if let Some(dir) = assets::find_package_dir(cx, cx.from_dir, &name) {
                        let first = format!("{}{}", dir.display(), &first[name.len()..]);
                        anchors.push((Some(first), dir));
                    }
                    if anchors.is_empty() {
                        return Resolution::unresolved(Uncertainty::new(
                            UncertaintyKind::UnresolvedSpecifier,
                            r.span,
                            format!(
                                "pattern {}: package prefix not found from {}",
                                r.spec,
                                cx.from_path.display()
                            ),
                        ));
                    }
                }
            }
        }
        let exts = if is_ts_file(cx.from_path) {
            TS_EXTENSIONS
        } else {
            JS_EXTENSIONS
        };
        let glob_import = parts.iter().any(
            |p| matches!(p, PatPart::Wild { reason } if **reason == *crate::extract::GLOB_IMPORT),
        );
        let keep: fn(&Path) -> bool = if glob_import {
            |_| true
        } else if self.include_types {
            assets::keep_asset
        } else {
            |p| assets::keep_asset(p) && !is_dts(p)
        };
        let mut out: Option<Resolution> = None;
        for (first, base) in anchors {
            if let Some(first) = first {
                parts[0] = PatPart::Lit(first);
            }
            let Some(res) = JS_ASSET_RULES.resolve_module_pattern(r, &parts, &base, exts, keep, cx)
            else {
                return refused_module_pattern(r);
            };
            out = Some(match out {
                None => res,
                Some(acc) => merge_expansions(acc, res),
            });
        }
        let Some(mut res) = out else {
            return refused_module_pattern(r);
        };
        if let Some(m) = record::pause(|| self.nearest_package_json(cx.fs, cx.from_dir)) {
            res.manifests.push(cx.intern(&m));
        }
        res
    }

    fn resolve_module(
        &self,
        r: &RawRef<'_>,
        spec: &str,
        system: System,
        cx: &ResolveCx<'_>,
    ) -> Resolution {
        let fs = cx.fs;
        let oxc = self.oxc(system, cx.from_path);
        let dotted;
        let spec = if matches!(r.kind, RefKind::Worker | RefKind::ChildProcess)
            && spec_kind(spec) == SpecKind::Bare
            && cx
                .base_dir(&r.base)
                .is_some_and(|b| fs.exists(&normalize(&b.join(spec))))
        {
            dotted = format!("./{spec}");
            dotted.as_str()
        } else {
            spec
        };
        if is_package_spec(spec) {
            record::package(package_name(spec));
        }
        let result = match &r.base {
            Base::FileDir => {
                // An absolute path is not a module name: `paths` and `baseUrl` do not apply
                // to it (oxc would try `<baseUrl>/<absolute path>` and its extensions, probes
                // that hold the checkout's location).
                let governing = match spec_kind(spec) {
                    SpecKind::Absolute => None,
                    _ => self.governing(cx),
                };
                let tsconfig = governing.as_deref();
                if tsconfig.is_some_and(gives_aliases) {
                    record::aliased();
                }
                oxc_resolve(oxc, At::File(cx.from_dir, tsconfig), spec, cx)
            }
            other => match cx.base_dir(other) {
                Some(dir) => oxc_resolve(oxc, At::Dir(&dir), spec, cx),
                None => return unsupported_base(r),
            },
        };
        let mut res = match result {
            Ok(found) => {
                let path = normalize(found.path());
                match self.target_for(r, spec, &path, cx) {
                    Ok(res) => res,
                    Err(u) => Resolution::unresolved(u),
                }
            }
            Err(ResolveError::Builtin { resolved, .. }) => {
                Resolution::target(Target::Builtin(resolved.into()))
            }
            Err(e) => {
                let mut res = self.unresolved(r, spec, &e, cx);
                if matches!(r.base, Base::FileDir)
                    && spec_kind(spec) != SpecKind::Absolute
                    && let Some(ts) = self.aliases_not_applied(cx)
                    && let Some(u) = &mut res.uncertainty
                    && u.kind == UncertaintyKind::UnresolvedSpecifier
                {
                    u.kind = UncertaintyKind::ConditionalResolution;
                    u.detail =
                        format!("{}; {}", u.detail, aliases_not_applied_note(&ts, cx)).into();
                }
                res
            }
        };
        if let Some(legacy) = &self.legacy
            && is_package_spec(spec)
            && res.targets.iter().any(|t| matches!(t, Target::File(_)))
            && let Some(pkg_json) = package_root_json(fs, spec, &res, cx)
            && fs
                .read_manifest(&pkg_json)
                .is_ok_and(|b| memchr::memmem::find(&b, b"\"exports\"").is_some())
            && let Ok(found) = oxc_resolve(legacy, At::Dir(cx.from_dir), spec, cx)
        {
            let path = normalize(found.path());
            let id = cx.intern(&path);
            if !res.targets.contains(&Target::File(id)) && !(is_dts(&path) && !self.include_types) {
                res.targets.push(Target::File(id));
                if let Some(m) = path.parent().and_then(|d| self.nearest_package_json(fs, d)) {
                    res.manifests.push(cx.intern(&m));
                }
            }
            let sub = spec[package_name(spec).len()..].trim_start_matches('/');
            if !sub.is_empty()
                && let Some(root) = pkg_json.parent()
            {
                let sub_path = normalize(&root.join(sub));
                let via_dir = path.starts_with(&sub_path)
                    || !path
                        .as_os_str()
                        .as_bytes()
                        .starts_with(sub_path.as_os_str().as_bytes());
                let dir_pj = sub_path.join("package.json");
                if via_dir && fs.is_file(&dir_pj) {
                    res.manifests.push(cx.intern(&dir_pj));
                }
            }
        }
        if self.all_conditions && is_package_spec(spec) {
            self.other_conditions(spec, system, cx, &mut res);
        }
        if is_package_spec(spec) && is_jsx_runtime_subpath(spec) {
            self.jsx_runtime_variants(spec, system, cx, &mut res);
        }
        if (is_package_spec(spec) || spec.starts_with('#'))
            && res.targets.iter().any(|t| matches!(t, Target::File(_)))
            && self.mentions_module_sync(spec, &res, cx)
        {
            self.module_sync_variant(spec, system, cx, &mut res);
        }
        if self.browser {
            self.browser_remap(cx, &mut res);
        }
        if let Some(m) = record::pause(|| self.nearest_package_json(fs, cx.from_dir)) {
            res.manifests.insert(0, cx.intern(&m));
        }
        dedup(&mut res.manifests);
        res
    }

    fn other_conditions(
        &self,
        spec: &str,
        system: System,
        cx: &ResolveCx<'_>,
        res: &mut Resolution,
    ) {
        let Some(dir) = assets::find_package_dir(cx, cx.from_dir, package_name(spec)) else {
            return;
        };
        let Ok(bytes) = cx.fs.read_manifest(&dir.join("package.json")) else {
            return;
        };
        let Ok(pj) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return;
        };
        let mut conds = Vec::new();
        if let Some(e) = pj.get("exports") {
            collect_conditions(e, &mut conds);
        }
        conds.sort();
        conds.dedup();
        if conds.is_empty() {
            return;
        }
        let mut sets: Vec<Vec<String>> = conds.iter().map(|c| vec![c.clone()]).collect();
        if conds.len() <= 12 {
            for (i, a) in conds.iter().enumerate() {
                for b in &conds[i + 1..] {
                    sets.push(vec![a.clone(), b.clone()]);
                }
            }
        }
        let ts = is_ts_file(cx.from_path);
        let cjs = system == System::Cjs;
        for set in sets {
            let key = (set.clone(), cjs, ts);
            if !self.cond_variants.contains_key(&key) {
                let mut o = self.oxc(system, cx.from_path).options().clone();
                o.condition_names = set;
                let v = self.oxc[0][0].clone_with_options(o);
                self.cond_variants.entry(key.clone()).or_insert(v);
            }
            let Some(oxc) = self.cond_variants.get(&key) else {
                continue;
            };
            let Ok(found) = oxc_resolve(&oxc, At::Dir(cx.from_dir), spec, cx) else {
                continue;
            };
            let path = normalize(found.path());
            if is_dts(&path) && !self.include_types {
                continue;
            }
            let t = Target::File(cx.intern(&path));
            if !res.targets.contains(&t) {
                res.targets.retain(|t| !matches!(t, Target::Unresolved));
                res.targets.push(t);
                if let Some(m) = path
                    .parent()
                    .and_then(|d| self.nearest_package_json(cx.fs, d))
                {
                    res.manifests.push(cx.intern(&m));
                }
            }
        }
    }

    fn mentions_module_sync(&self, spec: &str, res: &Resolution, cx: &ResolveCx<'_>) -> bool {
        record::pause(|| {
            let mut cands: Vec<PathBuf> = Vec::new();
            if is_package_spec(spec)
                && let Some(p) = package_root_json(cx.fs, spec, res, cx)
            {
                cands.push(p);
            }
            if let Some(p) = self.nearest_package_json_memo(cx.fs, cx.from_dir) {
                cands.push(p.to_path_buf());
            }
            cands.iter().any(|p| {
                cx.fs
                    .read_manifest(p)
                    .is_ok_and(|b| memchr::memmem::find(&b, b"\"module-sync\"").is_some())
            })
        })
    }

    /// Node >= 22 matches the `module-sync` condition for both `import` and
    /// `require`; older versions do not. Like nft, resolve once more with
    /// the condition toggled and keep both results.
    fn module_sync_variant(
        &self,
        spec: &str,
        system: System,
        cx: &ResolveCx<'_>,
        res: &mut Resolution,
    ) {
        let mut o = self.oxc(system, cx.from_path).options().clone();
        if o.condition_names.iter().any(|c| c == "module-sync") {
            o.condition_names.retain(|c| c != "module-sync");
        } else {
            o.condition_names.push("module-sync".into());
        }
        let key = (
            o.condition_names.clone(),
            system == System::Cjs,
            is_ts_file(cx.from_path),
        );
        if !self.cond_variants.contains_key(&key) {
            let v = self.oxc[0][0].clone_with_options(o);
            self.cond_variants.entry(key.clone()).or_insert(v);
        }
        let Some(oxc) = self.cond_variants.get(&key) else {
            return;
        };
        let Ok(found) = oxc_resolve(&oxc, At::Dir(cx.from_dir), spec, cx) else {
            return;
        };
        self.add_file_target(&normalize(found.path()), cx, res);
    }

    fn jsx_runtime_variants(
        &self,
        spec: &str,
        system: System,
        cx: &ResolveCx<'_>,
        res: &mut Resolution,
    ) {
        for cond in ["development", "production"] {
            let mut o = self.oxc(system, cx.from_path).options().clone();
            if o.condition_names.iter().any(|c| c == cond) {
                continue;
            }
            o.condition_names.push(cond.into());
            let key = (
                o.condition_names.clone(),
                system == System::Cjs,
                is_ts_file(cx.from_path),
            );
            if !self.cond_variants.contains_key(&key) {
                let v = self.oxc[0][0].clone_with_options(o);
                self.cond_variants.entry(key.clone()).or_insert(v);
            }
            let Some(oxc) = self.cond_variants.get(&key) else {
                continue;
            };
            let Ok(found) = oxc_resolve(&oxc, At::Dir(cx.from_dir), spec, cx) else {
                continue;
            };
            self.add_file_target(&normalize(found.path()), cx, res);
        }
    }

    fn add_file_target(&self, path: &Path, cx: &ResolveCx<'_>, res: &mut Resolution) {
        if is_dts(path) && !self.include_types {
            return;
        }
        let t = Target::File(cx.intern(path));
        if res.targets.contains(&t) {
            return;
        }
        res.targets.retain(|t| !matches!(t, Target::Unresolved));
        res.targets.push(t);
        if let Some(m) = path
            .parent()
            .and_then(|d| self.nearest_package_json(cx.fs, d))
        {
            res.manifests.push(cx.intern(&m));
        }
    }

    fn browser_remap(&self, cx: &ResolveCx<'_>, res: &mut Resolution) {
        let files: Vec<PathBuf> = res
            .targets
            .iter()
            .filter_map(|t| match t {
                Target::File(id) => cx.interner.try_path(*id).map(|p| p.to_path_buf()),
                _ => None,
            })
            .collect();
        for file in files {
            let mut dir = file.parent();
            for _ in 0..8 {
                let Some(d) = dir else { break };
                if d.file_name() == Some(std::ffi::OsStr::new("node_modules")) {
                    break;
                }
                let pj = d.join("package.json");
                let browser = record::pause(|| {
                    let bytes = cx.fs.read_manifest(&pj).ok()?;
                    memchr::memmem::find(&bytes, b"\"browser\"")?;
                    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
                    v.get("browser").filter(|b| b.is_object()).cloned()
                });
                if let Some(map) = browser {
                    let Ok(rel) = file.strip_prefix(d) else { break };
                    let rel = rel.to_string_lossy();
                    let keys = [format!("./{rel}"), rel.to_string()];
                    let mapped = keys
                        .iter()
                        .find_map(|k| map.get(k.as_str()).and_then(|v| v.as_str()));
                    if let Some(to) = mapped {
                        let target = normalize(&d.join(to));
                        if cx.fs.is_file(&target) {
                            self.add_file_target(&target, cx, res);
                        }
                    }
                    break;
                }
                if d.parent()
                    .and_then(Path::file_name)
                    .is_some_and(|n| n == "node_modules")
                {
                    break;
                }
                dir = d.parent();
            }
        }
    }

    fn target_for(
        &self,
        r: &RawRef<'_>,
        spec: &str,
        path: &Path,
        cx: &ResolveCx<'_>,
    ) -> Result<Resolution, Uncertainty> {
        if is_dts(path) && !self.include_types {
            return Err(Uncertainty::new(
                UncertaintyKind::UnresolvedSpecifier,
                r.span,
                format!(
                    "'{spec}' resolves only to the declaration file {} (excluded; use \
                     --include-types)",
                    path.display()
                ),
            ));
        }
        if self.externals != Externals::Follow
            && is_package_spec(spec)
            && self.is_third_party(path, cx)
        {
            return Ok(Resolution::target(Target::External(
                package_name(spec).into(),
            )));
        }
        let id = cx.intern(path);
        let mut res = Resolution::file(id);
        if is_package_spec(spec)
            && let Some(m) = package_root_json(cx.fs, spec, &res, cx)
        {
            record::view_read(&m);
            res.manifests.push(cx.intern(&m));
        }
        if let Some(m) = path
            .parent()
            .and_then(|d| self.nearest_package_json(cx.fs, d))
        {
            res.manifests.push(cx.intern(&m));
        }
        Ok(res)
    }

    fn unresolved(
        &self,
        r: &RawRef<'_>,
        spec: &str,
        e: &ResolveError,
        cx: &ResolveCx<'_>,
    ) -> Resolution {
        // A relative path that exists only with different casing: works on macOS,
        // breaks on Linux. Report it with its target.
        if matches!(spec_kind(spec), SpecKind::Relative | SpecKind::Absolute)
            && let Some(base) = cx.base_dir(&r.base)
        {
            let probe = self.case_probe.resolve_to(spec, &base, cx, r.span);
            if probe
                .uncertainty
                .as_ref()
                .is_some_and(|u| u.kind == UncertaintyKind::CaseMismatch)
                && probe.targets.iter().any(|t| matches!(t, Target::File(_)))
            {
                return probe;
            }
            let dts = normalize(&base.join(format!("{spec}.d.ts")));
            if !self.include_types && cx.fs.is_file(&dts) {
                return Resolution::unresolved(Uncertainty::new(
                    UncertaintyKind::UnresolvedSpecifier,
                    r.span,
                    format!(
                        "'{spec}' resolves only to the declaration file {} (excluded; use \
                         --include-types)",
                        dts.display()
                    ),
                ));
            }
        }
        Resolution::unresolved(Uncertainty::new(
            UncertaintyKind::UnresolvedSpecifier,
            r.span,
            format!(
                "cannot resolve '{spec}' from {}: {e}",
                cx.from_path.display()
            ),
        ))
    }
}

impl JsResolver {
    fn host_module(
        &self,
        r: &RawRef<'_>,
        spec: &Specifier<'_>,
        cx: &ResolveCx<'_>,
    ) -> Option<Resolution> {
        if !cx.fs.confined() {
            return None;
        }
        module_system(r)?;
        let first = match spec {
            Specifier::Literal(s) => &**s,
            Specifier::Pattern(parts) => match parts.first()? {
                Part::Lit(l) => &**l,
                _ => return None,
            },
            _ => return None,
        };
        if !matches!(spec_kind(first), SpecKind::Relative | SpecKind::Absolute) {
            return None;
        }
        let base = cx.base_dir(&r.base)?;
        let located = turborepo_trace_core::resolve_path::assets::located(r);
        JS_ASSET_RULES.host_reference_at(r, spec, &base, located, cx, |at_root| {
            self.resolve_spec(at_root, &at_root.spec, cx)
        })
    }
}

impl Resolver for JsResolver {
    fn resolve(&self, r: &RawRef<'_>, _from: FileId, cx: &ResolveCx<'_>) -> Resolution {
        let mut res = self.resolve_spec(r, &r.spec, cx);
        if r.flags.contains(RefFlags::OPTIONAL)
            && matches!(
                r.kind,
                RefKind::Require | RefKind::Import | RefKind::DynamicImport | RefKind::ReExport
            )
            && matches!(r.spec, Specifier::Literal(_))
            && !res.none
            && res.targets.iter().all(|t| matches!(t, Target::Unresolved))
            && res
                .uncertainty
                .as_ref()
                .is_some_and(|u| u.kind == UncertaintyKind::UnresolvedSpecifier)
        {
            res.uncertainty = None;
            if res.targets.is_empty() {
                res.targets.push(Target::Unresolved);
            }
        }
        if r.kind == RefKind::Asset
            && res.uncertainty.is_none()
            && let Specifier::Literal(s) = &r.spec
            && res.targets.iter().any(|t| matches!(t, Target::Glob { .. }))
        {
            res.uncertainty = Some(Uncertainty::new(
                UncertaintyKind::PartialSpecifier,
                r.span,
                format!(
                    "directory {s} is referenced as a path value, not through a tracked fs call; \
                     every file below it is included"
                ),
            ));
        }
        if module_system(r).is_some() && !r.flags.contains(RefFlags::TYPE_ONLY) {
            let mut loaders = Vec::new();
            literal_package_specs(&r.spec, &mut loaders);
            loaders.sort_unstable();
            loaders.dedup();
            for l in loaders {
                res.extra.extend(self.special.loader_edges(l, cx));
            }
        }
        let targets = res.targets.to_vec();
        self.sharedlibs
            .add_for_targets(&targets, &mut res.extra, is_node_file, cx);
        res
    }

    fn file_edges(&self, _file: FileId, cx: &ResolveCx<'_>) -> Vec<ExtraEdge> {
        let mut out = Vec::new();
        let recording = cx.fs.records() && record::is_recording();
        if let Some(t) = &self.tsconfigs
            && is_js_or_ts_file(cx.from_path)
        {
            let walk = record::pause(|| {
                let pkg = self.nearest_package_json_memo(cx.fs, cx.from_dir);
                t.walk(cx.fs, cx.from_path, pkg.as_deref().and_then(Path::parent))
            });
            if recording {
                self.record_tsconfig_chain(t, &walk, cx);
                if walk.config.as_deref().is_some_and(gives_aliases) {
                    record::aliased();
                }
            }
            self.config_errors(&walk, cx, &mut out);
            if let Some(ts) = self.aliases_not_applied(cx) {
                out.push(
                    ExtraEdge::new(
                        RefKind::Manifest,
                        Target::Unresolved,
                        ts.path().to_string_lossy().into_owned(),
                    )
                    .with_uncertainty(Uncertainty::new(
                        UncertaintyKind::ConditionalResolution,
                        turborepo_trace_core::Span::DUMMY,
                        format!(
                            "what the imports of this file resolve to is not known: {}",
                            aliases_not_applied_note(&ts, cx)
                        ),
                    )),
                );
            }
        }
        if recording
            && self.tsconfigs.is_some()
            && !is_js_or_ts_file(cx.from_path)
            && self.aliasing(cx).is_some()
        {
            record::aliased();
        }
        if let Some(m) = self.nearest_package_json(cx.fs, cx.from_dir) {
            out.push(ExtraEdge::new(
                RefKind::Manifest,
                Target::File(cx.intern(&m)),
                "package.json scope",
            ));
        }
        out.extend(self.special.file_edges(cx));
        self.sharedlibs
            .add_for_targets(&[], &mut out, is_node_file, cx);
        out
    }

    fn clear_cache(&self) {
        self.oxc[0][0].clear_cache();
        self.nearest_pkg.clear();
        self.sharedlibs.clear_cache();
        if let Some(t) = &self.tsconfigs {
            t.clear();
        }
        self.reported_configs.clear();
        self.workspace_roots.clear();
    }
}

#[derive(Copy, Clone)]
enum At<'a> {
    File(&'a Path, Option<&'a TsConfig>),
    Dir(&'a Path),
}

fn module_lookup(spec: &str) -> &str {
    let path = spec.rsplit_once('!').map(|(_, rest)| rest).unwrap_or(spec);
    let path = path.split_once('?').map(|(path, _)| path).unwrap_or(path);
    let path = path.split_once('#').map(|(path, _)| path).unwrap_or(path);
    if path.is_empty() { spec } else { path }
}

fn oxc_resolve(
    oxc: &Oxc,
    at: At<'_>,
    spec: &str,
    cx: &ResolveCx<'_>,
) -> Result<oxc_resolver::Resolution, ResolveError> {
    if !cx.fs.records() || !record::is_recording() {
        return match at {
            At::File(d, Some(t)) => {
                oxc.resolve_with_context(d, spec, Some(t), &mut ResolveContext::default())
            }
            At::File(d, None) | At::Dir(d) => oxc.resolve(d, spec),
        };
    }
    let mut ctx = ResolveContext::default();
    let result = record::pause(|| match at {
        At::File(d, tsconfig) => oxc.resolve_with_context(d, spec, tsconfig, &mut ctx),
        At::Dir(d) => oxc.resolve_with_context(d, spec, None, &mut ctx),
    });
    // `package.json` and `node_modules` lookups are memoized inside oxc and only
    // logged on the first call; both are recorded deterministically here
    // instead.
    let mut missing: Vec<PathBuf> = ctx
        .missing_dependencies
        .into_iter()
        .filter(|p| {
            !matches!(
                p.file_name().and_then(|n| n.to_str()),
                Some("package.json" | "node_modules")
            )
        })
        .map(|p| normalize(&p))
        .collect();
    missing.sort_unstable();
    let fs = cx.fs;
    let base = match at {
        At::File(d, _) | At::Dir(d) => d,
    };
    let asked = matches!(spec_kind(spec), SpecKind::Relative | SpecKind::Absolute)
        .then(|| normalize(&base.join(spec)));
    for m in &missing {
        let Some(there) = record::pause(|| fs.stat(m)) else {
            record::missing(m);
            continue;
        };
        let tried_as_a_file = there.kind == turborepo_trace_core::fs::FileKind::Dir
            && asked
                .as_ref()
                .is_some_and(|a| m != a && m.parent() == a.parent());
        let tried_as_a_file = tried_as_a_file
            || (there.kind == turborepo_trace_core::fs::FileKind::Dir
                && asked.as_ref() != Some(m)
                && candidate_name(m, &missing)
                && !missing.iter().any(|p| p != m && p.starts_with(m))
                && !result
                    .as_ref()
                    .is_ok_and(|found| found.path().starts_with(m)));
        if tried_as_a_file {
            record::missing(m);
        }
    }
    if is_package_spec(spec) {
        let walked = match &result {
            Ok(found) => Walked::Found(found.path()),
            Err(ResolveError::Builtin { .. }) => Walked::Elsewhere,
            Err(_) => Walked::Failed,
        };
        record_node_modules_walk(fs, base, package_name(spec), walked);
    }
    // A request that names a directory: its own `package.json` was read or looked
    // for (oxc reports this only on a cold cache). Resolved through its index
    // or `main`, and also when the directory did not answer (a manifest that
    // names no entry, no index file): what the manifest says decides that, and
    // one that comes to name an entry makes the request resolve. So the
    // manifest (its resolution view) is an input of whoever asked
    // for the directory, whatever the answer was.
    if matches!(spec_kind(spec), SpecKind::Relative | SpecKind::Absolute) {
        let target = normalize(&base.join(spec));
        let through_directory = match &result {
            Ok(found) => found.path() != target,
            Err(_) => unanswered_directory(),
        };
        if through_directory && record::pause(|| fs.is_dir(&target)) {
            let pj = target.join("package.json");
            if record::pause(|| fs.is_file(&pj)) {
                record::view_read(&pj);
            } else {
                record::missing(&pj);
            }
        }
    }
    result
}

fn candidate_name(m: &Path, tried: &[PathBuf]) -> bool {
    let Some(name) = m.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.match_indices('.')
        .filter(|(at, _)| *at > 0 && *at + 1 < name.len())
        .map(|(at, _)| &name[..at])
        .any(|stem| stem == "index" || tried.binary_search(&m.with_file_name(stem)).is_ok())
}

fn unanswered_directory() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        turborepo_trace_core::debug::var_os("UNANSWERED_DIRECTORY").is_none_or(|v| v != "0")
    })
}

#[derive(Clone, Copy)]
enum Walked<'a> {
    Found(&'a Path),
    Failed,
    Elsewhere,
}

fn record_node_modules_walk(fs: &DirCache, start: &Path, name: &str, walked: Walked<'_>) {
    let marker = std::ffi::OsStr::new("node_modules");
    let mut further: Option<bool> = None;
    let mut cur = Some(start);
    while let Some(d) = cur {
        cur = d.parent();
        if d.file_name() == Some(marker) {
            continue;
        }
        let nm = d.join("node_modules");
        if !record::pause(|| fs.is_dir(&nm)) {
            record::missing(&nm);
            continue;
        }
        let pkg = nm.join(name);
        if !record::pause(|| fs.is_dir(&pkg)) {
            record::missing(&pkg);
            continue;
        }
        match walked {
            Walked::Elsewhere => return,
            Walked::Found(found) => {
                if found.starts_with(&pkg) {
                    return;
                }
                let above = *further.get_or_insert_with(|| {
                    cur.into_iter().flat_map(Path::ancestors).any(|d| {
                        found
                            .strip_prefix(d)
                            .ok()
                            .and_then(|rest| rest.strip_prefix(marker).ok())
                            .is_some_and(|rest| rest.starts_with(name))
                    })
                });
                if !above {
                    return;
                }
            }
            Walked::Failed => {}
        }
        if fs.is_above_base(d) {
            continue;
        }
        let manifest = pkg.join("package.json");
        if record::pause(|| fs.is_file(&manifest)) {
            record::view_read(&manifest);
        } else {
            record::missing(&manifest);
        }
    }
}

fn tsconfig_probed() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        turborepo_trace_core::debug::var_os("TSCONFIG_PROBED").is_none_or(|v| v != "0")
    });
    *ON
}

fn level_observations(
    d: &Path,
    dc: Option<&tsconfig::DirConfig>,
    governing: Option<usize>,
    cx: &ResolveCx<'_>,
) -> (record::Observations, record::Observations) {
    let config = tsconfig::CONFIG_NAMES
        .iter()
        .map(|name| d.join(name))
        .find(|cand| record::pause(|| cx.fs.is_file(cand)));
    let refs = dc.map(|dc| dc.ref_paths.as_slice()).unwrap_or(&[]);
    let loaded = |r: &Path| dc.is_none_or(|dc| dc.loaded(r));
    let own = || {
        if let Some(dc) = dc {
            record::extend_from(&dc.observed);
        }
    };
    let reference = |k: usize| {
        if let Some(o) = dc.and_then(|dc| dc.ref_observed.get(k)) {
            record::extend_from(o);
        }
    };
    let probes = |k: usize| {
        let Some(o) = dc.and_then(|dc| dc.ref_observed.get(k)) else {
            return;
        };
        for p in &o.missing {
            record::missing(p);
        }
        for (dir, name) in &o.listings {
            record::listing(dir, name);
        }
    };
    let ((), inputs) = record::capture(|| {
        for name in tsconfig::CONFIG_NAMES {
            let cand = d.join(name);
            if config.as_ref() != Some(&cand) {
                record::missing(&cand);
                continue;
            }
            match governing {
                Some(_) => record::read(&cand),
                None => own(),
            }
            for (k, r) in refs.iter().enumerate() {
                match governing {
                    Some(g) if k == g => reference(k),
                    Some(g) if k > g => break,
                    _ if !loaded(r) => reference(k),
                    _ => probes(k),
                }
            }
            break;
        }
    });
    let ((), key) = record::capture(|| {
        if config.is_none() {
            return;
        }
        if governing.is_some() {
            own();
        }
        for (k, r) in refs.iter().enumerate() {
            match governing {
                Some(g) if k == g => {}
                Some(g) if k > g => reference(k),
                _ if !loaded(r) => {}
                _ => reference(k),
            }
        }
    });
    (
        tsconfig::recorded(cx.fs, inputs),
        tsconfig::recorded(cx.fs, key),
    )
}

fn not_expanded(r: &RawRef<'_>, what: String) -> Uncertainty {
    match &r.uncertainty {
        Some(u) if u.kind != UncertaintyKind::PartialSpecifier => {
            Uncertainty::new(u.kind, u.span, format!("{}; {what}", u.detail))
        }
        Some(u) if !u.detail.is_empty() => Uncertainty::new(
            UncertaintyKind::PatternTooBroad,
            u.span,
            format!("{}; {what}", u.detail),
        ),
        _ => Uncertainty::new(UncertaintyKind::PatternTooBroad, r.span, what),
    }
}

enum PathsPrefix {
    None,
    Dirs(Vec<String>),
    Ambiguous(String),
}

fn paths_prefix(ts: &TsConfig, first: &str) -> PathsPrefix {
    if let Some(paths) = &ts.compiler_options.paths {
        for key in paths.keys() {
            let stem = key.split('*').next().unwrap_or(key);
            if stem.len() > first.len() && stem.starts_with(first) {
                return PathsPrefix::Ambiguous(key.clone());
            }
        }
    }
    const HOLE: &str = "__turbotrace_hole__";
    let mut dirs = Vec::new();
    for p in ts.resolve_path_alias_or_base_url(&format!("{first}{HOLE}")) {
        match p.to_str().and_then(|s| s.strip_suffix(HOLE)) {
            Some(d) => dirs.push(d.to_owned()),
            None => return PathsPrefix::Ambiguous(format!("matching {first}*")),
        }
    }
    if dirs.is_empty() {
        PathsPrefix::None
    } else {
        PathsPrefix::Dirs(dirs)
    }
}

fn merge_expansions(mut a: Resolution, b: Resolution) -> Resolution {
    let found = |r: &Resolution| r.targets.iter().any(|t| !matches!(t, Target::Unresolved));
    if found(&b) && !found(&a) {
        a.targets.clear();
        a.uncertainty = b.uncertainty.clone();
    }
    let keep_unresolved = !found(&a) && !found(&b);
    for t in b.targets {
        if (keep_unresolved || !matches!(t, Target::Unresolved)) && !a.targets.contains(&t) {
            a.targets.push(t);
        }
    }
    a.manifests.extend(b.manifests);
    a.extra.extend(b.extra);
    a
}

fn refine_glob_memberships(res: &Resolution, obs: &mut record::Observations) {
    let globs = res
        .targets
        .iter()
        .chain(res.extra.iter().map(|x| &x.target))
        .filter_map(|t| match t {
            Target::Glob { pattern, .. } => Some(&**pattern),
            _ => None,
        });
    for pattern in globs {
        let (pattern, ext) = match pattern.strip_suffix("?(ext)") {
            Some(p) => (p, true),
            None => (pattern, false),
        };
        let Some(star) = pattern.find('*') else {
            continue;
        };
        let Some(slash) = pattern[..star].rfind('/') else {
            continue;
        };
        let dir = Path::new(if slash == 0 { "/" } else { &pattern[..slash] });
        let rest = &pattern[slash + 1..];
        obs.listings
            .retain(|(d, p)| !(d.starts_with(dir) && p == "**"));
        for p in membership_patterns(rest) {
            if ext {
                obs.listings.push((dir.to_path_buf(), format!("{p}.*")));
            }
            obs.listings.push((dir.to_path_buf(), p));
        }
    }
}

fn is_node_file(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "node")
}

fn literal_package_specs<'a>(spec: &'a Specifier<'_>, out: &mut Vec<&'a str>) {
    match spec {
        Specifier::Literal(s) if is_package_spec(s) => out.push(package_name(s)),
        Specifier::Alternatives(alts) => {
            for a in alts {
                literal_package_specs(a, out);
            }
        }
        _ => {}
    }
}

fn collect_conditions(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, v) in m {
                if !k.starts_with('.') {
                    out.push(k.clone());
                }
                collect_conditions(v, out);
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|v| collect_conditions(v, out)),
        _ => {}
    }
}

fn module_system(r: &RawRef<'_>) -> Option<System> {
    match r.kind {
        RefKind::Import | RefKind::DynamicImport | RefKind::ReExport => Some(System::Esm),
        RefKind::Require => Some(System::Cjs),
        RefKind::Worker | RefKind::ChildProcess => Some(System::Cjs),
        _ => None,
    }
}

fn literal_glob(name: &str) -> String {
    record::literal_pattern(name)
}

fn is_module_source(path: &Path) -> bool {
    !is_dts(path)
        && path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e,
                "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx"
            )
        })
}

fn is_ts_file(path: &Path) -> bool {
    matches!(
        path.extension().map(|e| e.as_bytes()),
        Some(b"ts" | b"tsx" | b"mts" | b"cts")
    )
}

fn is_js_or_ts_file(path: &Path) -> bool {
    matches!(
        path.extension().map(|e| e.as_bytes()),
        Some(b"js" | b"jsx" | b"mjs" | b"cjs" | b"ts" | b"tsx" | b"mts" | b"cts")
    )
}

fn is_dts(path: &Path) -> bool {
    let n = path.file_name().map(|n| n.as_bytes()).unwrap_or_default();
    [&b".d.ts"[..], b".d.mts", b".d.cts"]
        .iter()
        .any(|s| n.ends_with(s))
        || (n.ends_with(b".ts") && memchr::memmem::find(n, b".d.").is_some())
}

fn is_jsx_runtime_subpath(spec: &str) -> bool {
    let sub = spec[package_name(spec).len()..].trim_start_matches('/');
    matches!(sub, "jsx-runtime" | "jsx-dev-runtime")
}

fn is_package_spec(spec: &str) -> bool {
    spec_kind(spec) == SpecKind::Bare
        && !spec.starts_with('#')
        && !spec.starts_with("node:")
        && !spec.contains(':')
}

/// The package name of a bare specifier: `a` for `a/b/c`, `@s/a` for `@s/a/b`.
pub fn package_name(spec: &str) -> &str {
    let mut it = spec.match_indices('/');
    let end = if spec.starts_with('@') {
        it.nth(1)
    } else {
        it.next()
    };
    match end {
        Some((i, _)) => &spec[..i],
        None => spec,
    }
}

fn gives_aliases(ts: &TsConfig) -> bool {
    let o = &ts.compiler_options;
    o.paths.as_ref().is_some_and(|p| !p.is_empty())
        || o.base_url.is_some()
        || o.root_dirs.as_ref().is_some_and(|d| !d.is_empty())
}

fn aliases_not_applied_note(ts: &TsConfig, cx: &ResolveCx<'_>) -> String {
    turborepo_trace_core::fs::from_base(
        &cx.options.base,
        &format!(
            "the paths, baseUrl and rootDirs of {} are not applied to it, because the checkout \
             lies below a directory called node_modules and the resolver takes every file there \
             for a file of an installed package (keep the checkout outside node_modules)",
            ts.path().display()
        ),
    )
}

fn in_node_modules(fs: &DirCache, path: &Path) -> bool {
    fs.local(path)
        .components()
        .any(|c| c.as_os_str() == "node_modules")
}

fn package_root_json(
    fs: &DirCache,
    spec: &str,
    res: &Resolution,
    cx: &ResolveCx<'_>,
) -> Option<PathBuf> {
    let Some(Target::File(id)) = res.targets.first() else {
        return None;
    };
    let path = cx.interner.try_path(*id)?;
    let root = package_root_dir(&path, package_name(spec))?;
    let pj = root.join("package.json");
    fs.is_file(&pj).then_some(pj)
}

fn package_root_dir(path: &Path, pkg: &str) -> Option<PathBuf> {
    let pkg_parts: Vec<&str> = pkg.split('/').filter(|p| !p.is_empty()).collect();
    if pkg_parts.is_empty() {
        return None;
    }
    let components: Vec<std::path::Component<'_>> = path.components().collect();
    let needed = 1 + pkg_parts.len();
    if components.len() <= needed {
        return None;
    }
    let start = (0..components.len() - needed).rev().find(|&i| {
        matches!(components[i], std::path::Component::Normal(s) if s == "node_modules")
            && pkg_parts.iter().enumerate().all(|(j, part)| {
                matches!(components[i + 1 + j], std::path::Component::Normal(s) if s == *part)
            })
    })?;
    Some(components[..start + needed].iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_not_part_of_the_lookup_path() {
        assert_eq!(module_lookup("./file.ts?raw"), "./file.ts");
        assert_eq!(module_lookup("./file.ts?raw&inline"), "./file.ts");
        assert_eq!(module_lookup("!!raw-loader!./file.ts?raw"), "./file.ts");
        assert_eq!(module_lookup("./file.ts"), "./file.ts");
        assert_eq!(module_lookup("pkg/sub?url"), "pkg/sub");
    }

    #[test]
    fn package_names() {
        assert_eq!(package_name("react"), "react");
        assert_eq!(package_name("react-dom/client"), "react-dom");
        assert_eq!(package_name("@scope/pkg"), "@scope/pkg");
        assert_eq!(package_name("@scope/pkg/sub/path"), "@scope/pkg");
        assert!(is_package_spec("react"));
        assert!(!is_package_spec("./a"));
        assert!(!is_package_spec("#internal"));
        assert!(!is_package_spec("node:fs"));
        assert!(!is_package_spec("/abs"));
    }

    #[test]
    fn package_root_dirs() {
        assert_eq!(
            package_root_dir(Path::new("/repo/node_modules/mapped/index.d.ts"), "mapped"),
            Some(PathBuf::from("/repo/node_modules/mapped"))
        );
        assert_eq!(
            package_root_dir(
                Path::new("/repo/node_modules/@scope/pkg/dist/index.js"),
                "@scope/pkg"
            ),
            Some(PathBuf::from("/repo/node_modules/@scope/pkg"))
        );
        assert_eq!(
            package_root_dir(
                Path::new("/repo/node_modules/.pnpm/pkg@1.0.0/node_modules/pkg/index.js"),
                "pkg"
            ),
            Some(PathBuf::from(
                "/repo/node_modules/.pnpm/pkg@1.0.0/node_modules/pkg"
            ))
        );
        assert_eq!(
            package_root_dir(Path::new("/repo/node_modules/mapped"), "mapped"),
            None
        );
    }

    #[test]
    fn glob_membership_patterns() {
        assert_eq!(membership_patterns("*.json"), ["*.json", "*/**/*.json"]);
        assert_eq!(membership_patterns("a*/x/*b"), ["a*/x/*b", "a*/**/*b"]);
        assert_eq!(membership_patterns("x{1}*"), ["x?1?*", "x?1?*/**/*"]);
        assert_eq!(membership_patterns("plain"), ["plain"]);
    }

    #[test]
    fn declaration_files() {
        assert!(is_dts(Path::new("/a/index.d.ts")));
        assert!(is_dts(Path::new("/a/index.d.mts")));
        assert!(!is_dts(Path::new("/a/index.ts")));
        assert!(!is_dts(Path::new("/a/d.ts")));
        assert!(is_ts_file(Path::new("/a/x.mts")));
        assert!(!is_ts_file(Path::new("/a/x.mjs")));
    }
}
