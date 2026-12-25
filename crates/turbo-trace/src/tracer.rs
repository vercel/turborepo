use std::{
    collections::HashMap,
    fmt,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use camino::{Utf8Path, Utf8PathBuf};
use globwalk::{ValidatedGlob, WalkType};
use miette::{Diagnostic, Report, SourceSpan};
use oxc_allocator::Allocator;
use oxc_estree::{CompactSerializer, ESTree};
use oxc_parser::Parser;
use oxc_span::SourceType;
use thiserror::Error;
use tokio::task::JoinSet;
use tracing::debug;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, MAX_METADATA_FILE_BYTES, PathError,
    read_regular_file_bounded,
};
use unrs_resolver::{
    EnforceExtension, Resolution, ResolveError, ResolveOptions, Resolver, TsconfigOptions,
    TsconfigReferences,
};

use crate::import_finder::{self, ImportResult};

#[derive(Debug, Default)]
pub struct SeenFile {
    // We have to add these because of a Rust bug where dead code analysis
    // doesn't work properly in multi-target crates
    // (i.e. crates with both a binary and library)
    // https://github.com/rust-lang/rust/issues/95513
    #[allow(dead_code)]
    pub ast: Option<serde_json::Value>,
}

pub struct Tracer {
    files: Vec<(AbsoluteSystemPathBuf, usize)>,
    ts_config: Option<AbsoluteSystemPathBuf>,
    cwd: AbsoluteSystemPathBuf,
    errors: Vec<TraceError>,
    import_type: ImportTraceType,
    include_ast: bool,
}

#[derive(Clone, Debug, Error, Diagnostic)]
pub enum TraceError {
    #[error("failed to parse file {0}: {1}")]
    ParseError(AbsoluteSystemPathBuf, String),
    #[error("failed to read file: {0}")]
    FileNotFound(AbsoluteSystemPathBuf),
    #[error(transparent)]
    PathError(Arc<PathError>),
    #[error("tracing a root file `{0}`, no parent found")]
    RootFile(AbsoluteSystemPathBuf),
    #[error("failed to resolve import to `{import}` in `{file_path}`")]
    Resolve {
        import: String,
        file_path: String,
        #[label("import here")]
        span: SourceSpan,
        #[source_code]
        text: Arc<str>,
        #[help]
        reason: String,
    },
    #[error("failed to walk files")]
    GlobError(Arc<globwalk::WalkError>),
    #[error("failed to parse trace glob: {0}")]
    InvalidTraceGlob(String),
    #[error("trace task failed to complete: {0}")]
    TaskJoinError(String),
}

impl TraceResult {
    #[allow(dead_code)]
    pub fn emit_errors(&self) {
        // Stderr is unbuffered and miette renders a report as many small
        // fragments (often single characters), so formatting directly into
        // stderr costs one write syscall per fragment. Render reports first
        // and write each rendered chunk with a single call instead.
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        for chunk in render_errors(&self.errors, threads) {
            turborepo_stdio::stderr!("{chunk}");
        }
    }
}

/// Small error lists are rendered on the calling thread; spawning render
/// threads isn't worth it for them.
const PARALLEL_RENDER_THRESHOLD: usize = 256;

/// Renders `errors` as miette reports, in order.
///
/// Rendering is independent per report, so large error lists (a reverse trace
/// can report tens of thousands) are split into contiguous chunks rendered on
/// up to `threads` threads. Concatenating the returned chunks gives the same
/// output as rendering the reports one by one.
fn render_errors(errors: &[TraceError], threads: usize) -> Vec<String> {
    if threads <= 1 || errors.len() < PARALLEL_RENDER_THRESHOLD {
        return errors.iter().map(render_error).collect();
    }

    let chunk_size = errors.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let handles: Vec<_> = errors
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(move || chunk.iter().map(render_error).collect::<String>()))
            .collect();
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(rendered) => rendered,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    })
}

fn render_error(error: &TraceError) -> String {
    format!("{:?}\n", Report::new(error.clone()))
}

pub struct TraceResult {
    pub errors: Vec<TraceError>,
    pub files: HashMap<AbsoluteSystemPathBuf, SeenFile>,
}

impl fmt::Debug for TraceResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TraceResult")
            .field("files", &self.files)
            .field("errors", &self.errors)
            .finish()
    }
}

/// The type of imports to trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ImportTraceType {
    /// Trace all imports.
    All,
    /// Trace only `import type` imports
    Types,
    /// Trace only `import` imports and not `import type` imports
    Values,
}

/// Parse a file with oxc and extract imports.
///
/// Returns the list of found imports and optionally the serialized AST (as
/// ESTree JSON). The AST is serialized eagerly while the oxc allocator is
/// alive, since the parsed `Program<'a>` cannot outlive it.
pub fn parse_file(
    file_path: &AbsoluteSystemPath,
    file_content: &str,
    import_type: ImportTraceType,
    include_ast: bool,
) -> Result<(Vec<ImportResult>, Option<serde_json::Value>), String> {
    let mut source_type = SourceType::from_path(file_path.as_std_path()).unwrap_or_default();
    // JSX is also valid in JavaScript files without a .jsx extension.
    if source_type.is_javascript() {
        source_type = source_type.with_jsx(true);
    }

    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, file_content, source_type).parse();

    if ret.fatal_error {
        let messages: Vec<String> = ret.diagnostics.iter().map(|e| e.to_string()).collect();
        return Err(messages.join(", "));
    }

    let imports = import_finder::find_imports(&ret.module_record, &ret.program.body, import_type);

    let ast_json = if include_ast {
        let mut serializer = CompactSerializer::new(true, false);
        ret.program.serialize(&mut serializer);
        let json_string = serializer.into_string();
        serde_json::from_str(&json_string).ok()
    } else {
        None
    };

    Ok((imports, ast_json))
}

/// The file [`Tracer::trace`] follows for one import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedImport {
    /// The file the trace follows.
    File(AbsoluteSystemPathBuf),
    /// A Node builtin module: there is nothing to follow.
    Builtin,
    /// Nothing resolves.
    Unresolved,
}

/// What one import of a file resolves to, as [`Tracer::trace`] follows it.
enum TracedImport {
    /// The file the trace follows.
    File(AbsoluteSystemPathBuf),
    /// A Node builtin module: there is nothing to follow.
    Builtin,
    /// Nothing resolves. The error is the one `trace` reports for the
    /// specifier as written.
    Unresolved(ResolveError),
    /// The specifier resolved to a path that is not valid UTF-8.
    InvalidPath(Arc<PathError>),
}

/// Resolves `import` the way [`Tracer::trace`] does: through `resolve`, then,
/// for a specifier that is not relative and does not resolve, through
/// `@types/<import>`, and then through the specifier without its extension.
fn resolve_traced_import(
    resolve: &dyn Fn(&str) -> Result<Resolution, ResolveError>,
    import: &str,
) -> TracedImport {
    let to_path = |resolved: Resolution| match resolved.into_path_buf().try_into().map_err(Arc::new)
    {
        Ok(path) => TracedImport::File(path),
        Err(err) => TracedImport::InvalidPath(err),
    };
    // A fallback that resolves to a path that is not UTF-8 is not a fallback:
    // the import is left unresolved, as it was before the fallbacks existed.
    let fallback = |specifier: &str| -> Option<TracedImport> {
        resolve(specifier)
            .ok()
            .and_then(|resolved| resolved.into_path_buf().try_into().ok())
            .map(TracedImport::File)
    };

    match resolve(import) {
        Ok(resolved) => {
            debug!("resolved {:?}", resolved);
            to_path(resolved)
        }
        Err(err @ ResolveError::Builtin { .. }) => {
            debug!("built in: {:?}", err);
            TracedImport::Builtin
        }
        Err(err) => {
            if !import.starts_with('.') {
                let type_package = format!("@types/{import}");
                debug!("trying to resolve type import: {type_package}");
                if let Some(resolved) = fallback(&type_package) {
                    debug!("resolved type import succeeded");
                    return resolved;
                }
            }

            let without_extension = Utf8Path::new(import).with_extension("");
            debug!(
                "trying to resolve extensionless import: {}",
                without_extension
            );
            if let Some(resolved) = fallback(without_extension.as_str()) {
                debug!("resolved extensionless import succeeded");
                return resolved;
            }

            debug!("failed to resolve: {:?}", err);
            TracedImport::Unresolved(err)
        }
    }
}

/// Memoizes resolver inference per source directory for the duration of a
/// single trace.
///
/// [`Tracer::infer_resolver_with_ts_config`] walks a file's ancestor
/// directories looking for the closest `tsconfig.json` and `node_modules`,
/// and its result depends only on the file's directory. Sibling files
/// therefore perform identical filesystem probes and resolver construction,
/// so a trace reuses the first inference for each directory instead of
/// repeating it for every file.
#[derive(Default)]
struct ResolverInferenceCache {
    resolvers: HashMap<AbsoluteSystemPathBuf, Option<Arc<TraceResolver>>>,
    /// The load result of each tsconfig a resolver was created with, shared by
    /// every resolver that uses it.
    tsconfig_loads: HashMap<PathBuf, Arc<TsconfigLoad>>,
}

impl ResolverInferenceCache {
    /// Wraps `resolver`, loading its tsconfig at most once per trace.
    fn wrap(&mut self, resolver: Resolver) -> TraceResolver {
        TraceResolver::new(resolver, &mut self.tsconfig_loads)
    }

    /// Returns the memoized inference for `file_path`'s directory, computing
    /// it on first sight.
    fn infer_entry(
        &mut self,
        file_path: &AbsoluteSystemPath,
        resolver: &TraceResolver,
    ) -> Option<&Option<Arc<TraceResolver>>> {
        // A file without a parent directory has no ancestors to walk, so
        // inference would find neither a tsconfig nor a node_modules
        // directory and fall back to the trace's resolver.
        let directory = file_path.parent()?;

        if !self.resolvers.contains_key(directory) {
            let inferred = Tracer::infer_resolver_with_ts_config(file_path, &resolver.resolver)
                .map(|inferred| Arc::new(TraceResolver::new(inferred, &mut self.tsconfig_loads)));
            self.resolvers.insert(directory.to_owned(), inferred);
        }
        self.resolvers.get(directory)
    }

    /// Borrows the resolver inferred for `file_path`'s directory, if any.
    fn infer(
        &mut self,
        file_path: &AbsoluteSystemPath,
        resolver: &TraceResolver,
    ) -> Option<&TraceResolver> {
        self.infer_entry(file_path, resolver)?.as_deref()
    }

    /// Returns a shared handle to the resolver inferred for `file_path`'s
    /// directory, for spawned tasks that cannot borrow from the cache.
    fn infer_shared(
        &mut self,
        file_path: &AbsoluteSystemPath,
        resolver: &TraceResolver,
    ) -> Option<Arc<TraceResolver>> {
        self.infer_entry(file_path, resolver)?.clone()
    }
}

/// The result of loading one tsconfig: the load error, or `None` if it loads.
/// Computed on first use.
type TsconfigLoad = OnceLock<Option<ResolveError>>;

/// A resolver together with the load result of its tsconfig.
///
/// The resolver caches a tsconfig only after it loads successfully. When it
/// can't be loaded (for example, because it `extends` a package that isn't
/// installed), every `resolve` call would read and parse it again, retry the
/// `extends` resolution, and fail with the same error. The tsconfig is loaded
/// once instead, the first time a resolution needs it, and a load error is
/// reused for every resolution it would decide.
#[derive(Debug)]
struct TraceResolver {
    resolver: Resolver,
    tsconfig_load: Option<Arc<TsconfigLoad>>,
}

impl TraceResolver {
    /// Wraps `resolver`, sharing the load result of its tsconfig through
    /// `tsconfig_loads` (keyed by tsconfig path), so each tsconfig is loaded at
    /// most once per trace. The result only depends on the tsconfig file: its
    /// `extends` are resolved with default options.
    fn new(resolver: Resolver, tsconfig_loads: &mut HashMap<PathBuf, Arc<TsconfigLoad>>) -> Self {
        let tsconfig_load = resolver.options().tsconfig.as_ref().map(|tsconfig| {
            tsconfig_loads
                .entry(tsconfig.config_file.clone())
                .or_default()
                .clone()
        });
        Self {
            resolver,
            tsconfig_load,
        }
    }

    /// The error the resolver's tsconfig fails to load with, if any.
    fn tsconfig_error(&self) -> Option<&ResolveError> {
        let load = self.tsconfig_load.as_ref()?;
        let tsconfig = self.resolver.options().tsconfig.as_ref()?;
        // This is the same load `resolve` performs. On success the resolver
        // caches the tsconfig, so later resolutions reuse it as before.
        load.get_or_init(|| self.resolver.resolve_tsconfig(&tsconfig.config_file).err())
            .as_ref()
    }

    fn resolve(
        &self,
        directory: &AbsoluteSystemPath,
        specifier: &str,
    ) -> Result<Resolution, ResolveError> {
        // `resolve` loads the tsconfig right after canonicalizing `directory`
        // (always the directory of a file that was just read) and parsing the
        // specifier, before any other resolution step. A non-empty specifier
        // without a query or fragment always parses, so its resolution is the
        // tsconfig load error.
        if !specifier.is_empty()
            && !specifier.contains(['?', '#'])
            && let Some(error) = self.tsconfig_error()
        {
            return Err(error.clone());
        }
        self.resolver.resolve(directory, specifier)
    }
}

impl Tracer {
    pub fn new(
        cwd: AbsoluteSystemPathBuf,
        files: Vec<AbsoluteSystemPathBuf>,
        ts_config: Option<Utf8PathBuf>,
    ) -> Self {
        let ts_config =
            ts_config.map(|ts_config| AbsoluteSystemPathBuf::from_unknown(&cwd, ts_config));

        let files = files.into_iter().map(|file| (file, 0)).collect::<Vec<_>>();

        Self {
            files,
            ts_config,
            cwd,
            import_type: ImportTraceType::All,
            errors: Vec::new(),
            include_ast: true,
        }
    }

    #[allow(dead_code)]
    pub fn set_import_type(&mut self, import_type: ImportTraceType) {
        self.import_type = import_type;
    }

    /// Controls whether every traced file's AST is serialized to JSON.
    ///
    /// Defaults to true. Callers that only need dependency *paths* should set
    /// this to false: serializing the parsed program and decoding it into
    /// `serde_json::Value` is by far the most expensive part of tracing a
    /// file, and path-only consumers discard the result.
    #[allow(dead_code)]
    pub fn set_include_ast(&mut self, include_ast: bool) {
        self.include_ast = include_ast;
    }

    #[tracing::instrument(skip(errors))]
    async fn get_imports_from_file(
        errors: &mut Vec<TraceError>,
        resolver: &TraceResolver,
        file_path: &AbsoluteSystemPath,
        import_type: ImportTraceType,
        include_ast: bool,
    ) -> Option<(Vec<AbsoluteSystemPathBuf>, SeenFile)> {
        // Every candidate the reverse trace enumerates is read here, so the read
        // runs off the async runtime and refuses anything the open did not land
        // on as a regular file: a committed link to a host stream cannot hang the
        // trace or fill memory.
        let candidate = file_path.to_owned();
        let Ok(Ok(file_content)) = tokio::task::spawn_blocking(move || {
            read_regular_file_bounded(&candidate, MAX_METADATA_FILE_BYTES)
        })
        .await
        else {
            errors.push(TraceError::FileNotFound(file_path.to_owned()));
            return None;
        };

        let (imports, ast_json) =
            match parse_file(file_path, &file_content, import_type, include_ast) {
                Ok(result) => result,
                Err(msg) => {
                    errors.push(TraceError::ParseError(file_path.to_owned(), msg));
                    return None;
                }
            };

        // Every unresolved import in this file reports the file's source. Share
        // one copy across those errors instead of copying the whole file into
        // each of them.
        let mut shared_text: Option<Arc<str>> = None;
        let mut files = Vec::new();
        for ImportResult {
            specifier: import,
            span,
            ..
        } in &imports
        {
            debug!("processing {} in {}", import, file_path);
            let Some(file_dir) = file_path.parent() else {
                errors.push(TraceError::RootFile(file_path.to_owned()));
                continue;
            };
            match resolve_traced_import(&|specifier| resolver.resolve(file_dir, specifier), import)
            {
                TracedImport::File(path) => files.push(path),
                TracedImport::Builtin => {}
                TracedImport::InvalidPath(err) => errors.push(TraceError::PathError(err)),
                TracedImport::Unresolved(err) => {
                    let start = span.start as usize;
                    let end = span.end as usize;

                    errors.push(TraceError::Resolve {
                        import: import.to_string(),
                        file_path: file_path.to_string(),
                        span: SourceSpan::new(start.into(), end - start),
                        text: shared_text
                            .get_or_insert_with(|| file_content.as_str().into())
                            .clone(),
                        reason: err.to_string(),
                    });
                }
            }
        }

        Some((files, SeenFile { ast: ast_json }))
    }

    async fn trace_file(
        &mut self,
        resolver: &TraceResolver,
        file_path: AbsoluteSystemPathBuf,
        depth: usize,
        seen: &mut HashMap<AbsoluteSystemPathBuf, SeenFile>,
        resolver_cache: &mut ResolverInferenceCache,
    ) {
        // Files are queued once per importer, so the same file is often
        // popped more than once. Check `seen` first: inference walks the
        // filesystem and constructs a new resolver, which is wasted work
        // when the file itself is skipped.
        if seen.contains_key(&file_path) {
            return;
        }

        let file_resolver = resolver_cache.infer(&file_path, resolver);
        let resolver = file_resolver.unwrap_or(resolver);

        let entry = seen.entry(file_path.clone()).or_default();

        if matches!(file_path.extension(), Some("css") | Some("json")) {
            return;
        }

        let Some((imports, seen_file)) = Self::get_imports_from_file(
            &mut self.errors,
            resolver,
            &file_path,
            self.import_type,
            self.include_ast,
        )
        .await
        else {
            return;
        };

        *entry = seen_file;

        self.files
            .extend(imports.into_iter().map(|import| (import, depth + 1)));
    }

    /// Attempts to find the closest tsconfig and creates a resolver with it,
    /// so alias resolution, e.g. `@/foo/bar`, works.
    fn infer_resolver_with_ts_config(
        root: &AbsoluteSystemPath,
        existing_resolver: &Resolver,
    ) -> Option<Resolver> {
        let tsconfig_dir = root
            .ancestors()
            .skip(1)
            .find(|p| p.join_component("tsconfig.json").exists());

        let node_modules_dir = root
            .ancestors()
            .skip(1)
            .find(|p| p.join_component("node_modules").exists());

        if tsconfig_dir.is_some() || node_modules_dir.is_some() {
            let mut options = existing_resolver.options().clone();
            if let Some(tsconfig_dir) = tsconfig_dir {
                Self::apply_tsconfig_options(
                    &mut options,
                    &tsconfig_dir.join_component("tsconfig.json"),
                );
            }

            if let Some(node_modules_dir) = node_modules_dir {
                options = options
                    .with_module(node_modules_dir.join_component("node_modules").to_string());
            }

            Some(existing_resolver.clone_with_options(options))
        } else {
            None
        }
    }

    fn typescript_extension_aliases() -> Vec<(String, Vec<String>)> {
        vec![
            (
                ".js".to_string(),
                vec![
                    ".ts".to_string(),
                    ".tsx".to_string(),
                    ".d.ts".to_string(),
                    ".js".to_string(),
                    ".jsx".to_string(),
                ],
            ),
            (
                ".mjs".to_string(),
                vec![".mts".to_string(), ".d.mts".to_string(), ".mjs".to_string()],
            ),
            (
                ".cjs".to_string(),
                vec![".cts".to_string(), ".d.cts".to_string(), ".cjs".to_string()],
            ),
        ]
    }

    fn apply_tsconfig_options(options: &mut ResolveOptions, ts_config: &AbsoluteSystemPath) {
        options.tsconfig = Some(TsconfigOptions {
            config_file: ts_config.as_std_path().into(),
            references: TsconfigReferences::Auto,
        });
        options.extension_alias = Self::typescript_extension_aliases();
    }

    pub fn create_resolver(ts_config: Option<&AbsoluteSystemPath>) -> Resolver {
        let mut options = ResolveOptions::default()
            .with_builtin_modules(true)
            .with_force_extension(EnforceExtension::Disabled)
            .with_extension(".ts")
            .with_extension(".tsx")
            .with_extension(".jsx")
            .with_extension(".d.ts")
            .with_extension(".mjs")
            .with_extension(".cjs")
            .with_main_field("module")
            .with_main_field("types")
            .with_condition_names(&["import", "require", "node", "types", "default"]);

        if let Some(ts_config) = ts_config {
            Self::apply_tsconfig_options(&mut options, ts_config);
        }

        Resolver::new(options)
    }

    /// The resolver [`Tracer::trace`] resolves the imports of `file_path`
    /// with: `base` with the nearest `tsconfig.json` and `node_modules` above
    /// the file applied, or `base` when there is neither.
    pub fn infer_resolver(file_path: &AbsoluteSystemPath, base: &Resolver) -> Resolver {
        Self::infer_resolver_with_ts_config(file_path, base).unwrap_or_else(|| {
            // A resolver shares its cache rather than implementing `Clone`.
            base.clone_with_options(base.options().clone())
        })
    }

    /// What [`Tracer::trace`] follows for `specifier`, written in a file in
    /// `file_dir`: `resolver`'s answer, else `@types/<specifier>` for a
    /// specifier that is not relative, else the specifier without its
    /// extension. A Node builtin and a specifier that reaches no file are
    /// [`ResolvedImport::Builtin`] and [`ResolvedImport::Unresolved`].
    ///
    /// `resolver` is the resolver the trace uses for that file
    /// ([`Tracer::infer_resolver`]).
    pub fn resolve_import(
        resolver: &Resolver,
        file_dir: &AbsoluteSystemPath,
        specifier: &str,
    ) -> ResolvedImport {
        match resolve_traced_import(
            &|specifier| resolver.resolve(file_dir, specifier),
            specifier,
        ) {
            TracedImport::File(path) => ResolvedImport::File(path),
            TracedImport::Builtin => ResolvedImport::Builtin,
            // A path that is not UTF-8 cannot be followed either.
            TracedImport::Unresolved(_) | TracedImport::InvalidPath(_) => {
                ResolvedImport::Unresolved
            }
        }
    }

    pub async fn trace(mut self, max_depth: Option<usize>) -> TraceResult {
        let mut seen: HashMap<AbsoluteSystemPathBuf, SeenFile> = HashMap::new();
        let mut resolver_cache = ResolverInferenceCache::default();
        let resolver = resolver_cache.wrap(Self::create_resolver(self.ts_config.as_deref()));

        while let Some((file_path, file_depth)) = self.files.pop() {
            if let Some(max_depth) = max_depth
                && file_depth > max_depth
            {
                continue;
            }
            self.trace_file(
                &resolver,
                file_path,
                file_depth,
                &mut seen,
                &mut resolver_cache,
            )
            .await;
        }

        TraceResult {
            files: seen,
            errors: self.errors,
        }
    }

    fn parse_trace_globs(patterns: &[&str]) -> Result<Vec<ValidatedGlob>, TraceError> {
        patterns
            .iter()
            .map(|pattern| {
                pattern
                    .parse::<ValidatedGlob>()
                    .map_err(|err| TraceError::InvalidTraceGlob(err.to_string()))
            })
            .collect()
    }

    pub async fn reverse_trace(self) -> TraceResult {
        let include_globs =
            match Self::parse_trace_globs(&["**/*.js", "**/*.jsx", "**/*.ts", "**/*.tsx"]) {
                Ok(globs) => globs,
                Err(error) => {
                    return TraceResult {
                        files: HashMap::new(),
                        errors: vec![error],
                    };
                }
            };

        let exclude_globs = match Self::parse_trace_globs(&["**/node_modules/**", "**/.next/**"]) {
            Ok(globs) => globs,
            Err(error) => {
                return TraceResult {
                    files: HashMap::new(),
                    errors: vec![error],
                };
            }
        };

        let files =
            match globwalk::globwalk(&self.cwd, &include_globs, &exclude_globs, WalkType::Files) {
                Ok(files) => files,
                Err(e) => {
                    return TraceResult {
                        files: HashMap::new(),
                        errors: vec![TraceError::GlobError(Arc::new(e))],
                    };
                }
            };

        let mut futures = JoinSet::new();

        let shared_self = Arc::new(self);
        // Inference only depends on each file's directory, so sibling files
        // discovered by the reverse trace reuse the memoized resolver rather
        // than re-walking the same ancestors in every task.
        let mut resolver_cache = ResolverInferenceCache::default();
        let resolver =
            Arc::new(resolver_cache.wrap(Self::create_resolver(shared_self.ts_config.as_deref())));

        for file in files {
            let file_resolver = resolver_cache.infer_shared(&file, &resolver);
            let shared_self = shared_self.clone();
            let resolver = resolver.clone();
            futures.spawn(async move {
                let resolver = file_resolver.as_deref().unwrap_or(&resolver);
                let mut errors = Vec::new();

                let Some((imported_files, seen_file)) = Self::get_imports_from_file(
                    &mut errors,
                    resolver,
                    &file,
                    shared_self.import_type,
                    shared_self.include_ast,
                )
                .await
                else {
                    return (errors, None);
                };

                for mut import in imported_files {
                    if cfg!(windows) {
                        match import.to_realpath() {
                            Ok(path) => {
                                import = path;
                            }
                            Err(err) => {
                                errors.push(TraceError::PathError(Arc::new(err)));
                                return (errors, None);
                            }
                        }
                    }

                    if shared_self
                        .files
                        .iter()
                        .any(|(source, _)| import.as_path() == source.as_path())
                    {
                        return (errors, Some((file, seen_file)));
                    }
                }

                (errors, None)
            });
        }

        let mut usages = HashMap::new();
        let mut errors = Vec::new();

        while let Some(result) = futures.join_next().await {
            let (errs, file) = match result {
                Ok(result) => result,
                Err(err) => {
                    let reason = if err.is_panic() {
                        "trace task panicked"
                    } else if err.is_cancelled() {
                        "trace task was cancelled"
                    } else {
                        "trace task failed"
                    };
                    errors.push(TraceError::TaskJoinError(format!("{reason}: {err}")));
                    continue;
                }
            };
            errors.extend(errs);

            if let Some((path, seen_file)) = file {
                usages.insert(path, seen_file);
            }
        }

        TraceResult {
            files: usages,
            errors,
        }
    }
}

#[cfg(test)]
mod test {
    use std::path::{Path, PathBuf};

    use test_case::test_case;

    use super::*;

    #[test_case("js" ; "javascript")]
    #[test_case("jsx" ; "jsx")]
    #[test_case("mjs" ; "javascript module")]
    #[test_case("cjs" ; "commonjs")]
    #[test_case("tsx" ; "typescript jsx")]
    #[tokio::test]
    async fn trace_jsx_imports(extension: &str) {
        let (_tmp, root) = canonical_tempdir();
        let source = if extension == "cjs" {
            "const { helper } = require('./helper.js');\nexports.Greeting = () => \
             <div>{helper()}</div>;"
        } else {
            "import { helper } from './helper.js';\nexport const Greeting = () => \
             <div>{helper()}</div>;"
        };
        let entry = write_source(&root, &format!("greeting.{extension}"), source);
        let helper = write_source(&root, "helper.js", "export const helper = () => 'hi';");

        let result = trace_root(&root, vec![entry]).trace(None).await;

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.files.len(), 2);
        assert!(result.files.contains_key(absolute_path(&helper)));
    }

    #[test_case("ts" ; "typescript")]
    #[test_case("mts" ; "typescript module")]
    #[test_case("cts" ; "typescript commonjs")]
    fn parse_typescript_angle_bracket_assertion(extension: &str) {
        let (_tmp, root) = canonical_tempdir();
        let file = root.join(format!("index.{extension}"));
        let source = "import { value } from './helper.js'; export const result = <number>value;";
        let (imports, ast) = parse_file(absolute_path(&file), source, ImportTraceType::All, true)
            .unwrap_or_else(|error| panic!("failed to parse TypeScript: {error}"));

        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].specifier, "./helper.js");
        assert_eq!(
            ast.unwrap()["body"][1]["declaration"]["declarations"][0]["init"]["type"],
            "TSTypeAssertion"
        );
    }

    #[test]
    fn parallel_error_rendering_matches_serial_rendering() {
        let errors: Vec<TraceError> = (0..PARALLEL_RENDER_THRESHOLD * 2 + 3)
            .map(|i| TraceError::InvalidTraceGlob(format!("pattern {i}")))
            .collect();

        let serial = render_errors(&errors, 1);
        let parallel = render_errors(&errors, 8);

        assert_eq!(serial.len(), errors.len());
        assert_eq!(parallel.len(), 8);
        assert_eq!(parallel.concat(), serial.concat());
    }

    fn canonical_tempdir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("create temp project");
        let root = dunce::canonicalize(tmp.path()).expect("canonicalize temp project");
        (tmp, root)
    }

    fn absolute_path(path: &Path) -> &AbsoluteSystemPath {
        AbsoluteSystemPath::new(path.to_str().expect("test path is utf-8"))
            .expect("test path is absolute")
    }

    fn write_tsconfig(root: &Path) -> PathBuf {
        let tsconfig = root.join("tsconfig.json");
        std::fs::write(
            &tsconfig,
            r#"{ "compilerOptions": { "module": "nodenext", "moduleResolution": "nodenext" } }"#,
        )
        .expect("write tsconfig");
        tsconfig
    }

    fn write_fixture(root: &Path, relative: &str) -> PathBuf {
        write_source(root, relative, "export const value = 1;")
    }

    fn write_source(root: &Path, relative: &str, contents: &str) -> PathBuf {
        let path = root.join(relative);
        let parent = path.parent().expect("fixture path has parent");
        std::fs::create_dir_all(parent).expect("create fixture directory");
        std::fs::write(&path, contents).expect("write fixture file");
        path
    }

    fn absolute_system_path_buf(path: &Path) -> AbsoluteSystemPathBuf {
        AbsoluteSystemPathBuf::new(path.to_str().expect("test path is utf-8"))
            .expect("test path is absolute")
    }

    fn trace_root(root: &Path, files: Vec<PathBuf>) -> Tracer {
        Tracer::new(
            absolute_system_path_buf(root),
            files
                .iter()
                .map(|file| absolute_system_path_buf(file))
                .collect(),
            None,
        )
    }

    fn resolved_path(resolver: &Resolver, root: &Path, import: &str) -> PathBuf {
        resolver
            .resolve(absolute_path(root), import)
            .expect("resolve import")
            .into_path_buf()
    }

    #[test_case("./foo.js", &["foo.ts"], "foo.ts" ; "js to ts")]
    #[test_case("./foo.js", &["foo.tsx"], "foo.tsx" ; "js to tsx")]
    #[test_case("./foo.js", &["foo.d.ts"], "foo.d.ts" ; "js to dts")]
    #[test_case("./foo.mjs", &["foo.mts"], "foo.mts" ; "mjs to mts")]
    #[test_case("./foo.mjs", &["foo.d.mts"], "foo.d.mts" ; "mjs to dmts")]
    #[test_case("./foo.cjs", &["foo.cts"], "foo.cts" ; "cjs to cts")]
    #[test_case("./foo.cjs", &["foo.d.cts"], "foo.d.cts" ; "cjs to dcts")]
    fn create_resolver_with_tsconfig_resolves_typescript_extension_aliases(
        import: &str,
        candidates: &[&str],
        expected: &str,
    ) {
        let (_tmp, root) = canonical_tempdir();
        let tsconfig = write_tsconfig(&root);
        for candidate in candidates {
            write_fixture(&root, candidate);
        }

        let resolver = Tracer::create_resolver(Some(absolute_path(&tsconfig)));

        assert_eq!(resolved_path(&resolver, &root, import), root.join(expected));
    }

    #[test_case(&["foo.ts", "foo.js"], "foo.ts" ; "ts before js")]
    #[test_case(&["foo.d.ts", "foo.js"], "foo.d.ts" ; "dts before js")]
    #[test_case(&["foo.jsx", "foo.js"], "foo.js" ; "js before jsx")]
    fn create_resolver_with_tsconfig_uses_typescript_alias_precedence(
        candidates: &[&str],
        expected: &str,
    ) {
        let (_tmp, root) = canonical_tempdir();
        let tsconfig = write_tsconfig(&root);
        for candidate in candidates {
            write_fixture(&root, candidate);
        }

        let resolver = Tracer::create_resolver(Some(absolute_path(&tsconfig)));

        assert_eq!(
            resolved_path(&resolver, &root, "./foo.js"),
            root.join(expected)
        );
    }

    fn write_alias_fixture(root: &Path, tsconfig: &str) -> PathBuf {
        let tsconfig_path = root.join("tsconfig.json");
        std::fs::write(&tsconfig_path, tsconfig).expect("write tsconfig");
        write_fixture(root, "utils/helper.ts");
        tsconfig_path
    }

    #[test_case("react" ; "bare package")]
    #[test_case("@types/react" ; "types package")]
    #[test_case("@scope/pkg/sub" ; "scoped subpath")]
    #[test_case("fs" ; "node builtin")]
    #[test_case("node:path" ; "prefixed node builtin")]
    #[test_case("@/utils/helper" ; "path alias")]
    #[test_case("./utils/helper" ; "relative")]
    #[test_case("/utils/helper" ; "absolute")]
    #[test_case("#internal" ; "subpath import")]
    #[test_case("pkg?query" ; "query")]
    #[test_case("pkg#fragment" ; "fragment")]
    #[test_case("?query" ; "query only")]
    #[test_case("" ; "empty")]
    fn trace_resolver_matches_resolver_when_tsconfig_fails_to_load(specifier: &str) {
        let (_tmp, root) = canonical_tempdir();
        // `extends` names a package that isn't installed, so the tsconfig
        // never loads.
        let tsconfig = write_alias_fixture(
            &root,
            r#"{ "extends": "@repo/tsconfig/base.json", "compilerOptions": { "paths": { "@/*": ["./*"] } } }"#,
        );
        let tsconfig = absolute_path(&tsconfig);

        let mut tsconfig_errors = HashMap::new();
        let trace_resolver = TraceResolver::new(
            Tracer::create_resolver(Some(tsconfig)),
            &mut tsconfig_errors,
        );
        assert!(trace_resolver.tsconfig_error().is_some());

        let expected = Tracer::create_resolver(Some(tsconfig))
            .resolve(&root, specifier)
            .map(Resolution::into_path_buf);
        let actual = trace_resolver
            .resolve(absolute_path(&root), specifier)
            .map(Resolution::into_path_buf);
        assert_eq!(actual, expected);
    }

    #[test]
    fn trace_resolver_loads_each_tsconfig_once() {
        let (_tmp, root) = canonical_tempdir();
        let tsconfig = write_alias_fixture(
            &root,
            r#"{ "compilerOptions": { "paths": { "@/*": ["./*"] } } }"#,
        );
        let tsconfig = absolute_path(&tsconfig);

        let mut tsconfig_errors = HashMap::new();
        let first = TraceResolver::new(
            Tracer::create_resolver(Some(tsconfig)),
            &mut tsconfig_errors,
        );
        let second = TraceResolver::new(
            Tracer::create_resolver(Some(tsconfig)),
            &mut tsconfig_errors,
        );
        assert!(first.tsconfig_error().is_none());
        assert!(second.tsconfig_error().is_none());
        assert_eq!(tsconfig_errors.len(), 1);
        assert!(matches!(
            (&first.tsconfig_load, &second.tsconfig_load),
            (Some(a), Some(b)) if Arc::ptr_eq(a, b)
        ));

        let resolved = second
            .resolve(absolute_path(&root), "@/utils/helper")
            .map(Resolution::into_path_buf);
        assert_eq!(resolved, Ok(root.join("utils").join("helper.ts")));
    }

    #[test]
    fn create_resolver_without_tsconfig_does_not_apply_typescript_aliases() {
        let (_tmp, root) = canonical_tempdir();
        write_fixture(&root, "source-only.ts");
        write_fixture(&root, "foo.ts");
        write_fixture(&root, "foo.js");

        let resolver = Tracer::create_resolver(None);

        assert!(
            resolver
                .resolve(absolute_path(&root), "./source-only.js")
                .is_err()
        );
        assert_eq!(
            resolved_path(&resolver, &root, "./foo.js"),
            root.join("foo.js")
        );
    }

    #[test]
    fn inferred_tsconfig_resolver_applies_typescript_aliases() {
        let (_tmp, root) = canonical_tempdir();
        write_tsconfig(&root);
        write_fixture(&root, "index.ts");
        write_fixture(&root, "foo.ts");

        let file_path = root.join("index.ts");
        let resolver = Tracer::create_resolver(None);
        let inferred_resolver =
            Tracer::infer_resolver_with_ts_config(absolute_path(&file_path), &resolver)
                .expect("infer resolver from tsconfig");

        assert_eq!(
            resolved_path(&inferred_resolver, &root, "./foo.js"),
            root.join("foo.ts")
        );
    }

    #[tokio::test]
    async fn trace_resolves_each_directory_through_its_closest_tsconfig() {
        let (_tmp, root) = canonical_tempdir();
        write_source(
            &root,
            "tsconfig.json",
            r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["root-map/*"] } } }"#,
        );
        write_source(
            &root,
            "nested/tsconfig.json",
            r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["../nested-map/*"] } } }"#,
        );
        write_source(&root, "root-map/x.ts", "export const x = 1;");
        write_source(&root, "nested-map/x.ts", "export const x = 1;");
        // Siblings in the same directory share one inferred resolver.
        write_source(&root, "nested/a.ts", "import \"@/x.ts\";");
        write_source(&root, "nested/b.ts", "import \"@/x.ts\";");
        write_source(&root, "c.ts", "import \"@/x.ts\";");

        let result = trace_root(
            &root,
            vec![
                root.join("nested/a.ts"),
                root.join("nested/b.ts"),
                root.join("c.ts"),
            ],
        )
        .trace(None)
        .await;

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        // Files under `nested/` resolve through the nested tsconfig...
        assert!(
            result
                .files
                .contains_key(absolute_path(&root.join("nested-map/x.ts")))
        );
        // ...while the file at the root resolves through the root tsconfig.
        assert!(
            result
                .files
                .contains_key(absolute_path(&root.join("root-map/x.ts")))
        );
        assert_eq!(result.files.len(), 5);
    }

    #[tokio::test]
    async fn trace_traces_shared_imports_once() {
        let (_tmp, root) = canonical_tempdir();
        write_tsconfig(&root);
        write_source(&root, "entry.ts", "import \"./a.ts\";\nimport \"./b.ts\";");
        write_source(&root, "a.ts", "import \"./shared.ts\";");
        write_source(&root, "b.ts", "import \"./shared.ts\";\nimport \"./a.ts\";");
        write_source(&root, "shared.ts", "export const shared = 1;");

        let result = trace_root(&root, vec![root.join("entry.ts")])
            .trace(None)
            .await;

        // `shared.ts` is imported by both `a.ts` and `b.ts`, and `a.ts` is
        // queued by both `entry.ts` and `b.ts`; each file is traced once.
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.files.len(), 4);
        assert!(
            result
                .files
                .contains_key(absolute_path(&root.join("shared.ts")))
        );
    }

    #[tokio::test]
    async fn trace_without_tsconfig_reports_unresolved_imports() {
        let (_tmp, root) = canonical_tempdir();
        // No tsconfig or node_modules anywhere above the traced file.
        write_source(&root, "a.ts", "import \"./missing.ts\";");

        let result = trace_root(&root, vec![root.join("a.ts")]).trace(None).await;

        assert_eq!(result.errors.len(), 1);
        assert!(
            result.errors[0]
                .to_string()
                .contains("failed to resolve import to `./missing.ts`")
        );
        assert_eq!(result.files.len(), 1);
    }

    #[tokio::test]
    async fn trace_with_custom_ts_config_resolves_imports() {
        let (_tmp, root) = canonical_tempdir();
        write_tsconfig(&root);
        write_source(&root, "src/a.ts", "import \"./b.js\";");
        write_source(&root, "src/b.ts", "export const b = 1;");

        let tracer = Tracer::new(
            absolute_system_path_buf(&root),
            vec![absolute_system_path_buf(&root.join("src/a.ts"))],
            Some(Utf8PathBuf::from("tsconfig.json")),
        );
        let result = tracer.trace(None).await;

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        // The custom tsconfig enables TypeScript extension aliases, so the
        // `.js` import resolves to the `.ts` file.
        assert!(
            result
                .files
                .contains_key(absolute_path(&root.join("src/b.ts")))
        );
        assert_eq!(result.files.len(), 2);
    }

    #[tokio::test]
    async fn reverse_trace_finds_dependents_sharing_directories() {
        let (_tmp, root) = canonical_tempdir();
        write_tsconfig(&root);
        write_source(&root, "target.ts", "export const target = 1;");
        write_source(&root, "dirA/x.ts", "import \"../target.ts\";");
        write_source(&root, "dirA/y.ts", "import \"../target.ts\";");
        write_source(&root, "dirB/z.ts", "import \"../target.ts\";");

        let result = trace_root(&root, vec![root.join("target.ts")])
            .reverse_trace()
            .await;

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        // The `dirA` siblings share a directory and therefore an inferred
        // resolver.
        assert_eq!(result.files.len(), 3);
        assert!(
            result
                .files
                .contains_key(absolute_path(&root.join("dirA/x.ts")))
        );
        assert!(
            result
                .files
                .contains_key(absolute_path(&root.join("dirA/y.ts")))
        );
        assert!(
            result
                .files
                .contains_key(absolute_path(&root.join("dirB/z.ts")))
        );
    }
}
