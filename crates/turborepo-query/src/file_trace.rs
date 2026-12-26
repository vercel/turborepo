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
use oxc_resolver::{
    EnforceExtension, Resolution, ResolveError, ResolveOptions, Resolver, TsconfigDiscovery,
    TsconfigOptions, TsconfigReferences,
};
use oxc_span::SourceType;
use thiserror::Error;
use tokio::task::JoinSet;
use tracing::debug;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, MAX_METADATA_FILE_BYTES, PathError,
    read_regular_file_bounded,
};
use turborepo_trace_core::{Base, Language, Span};
use turborepo_trace_lang_js::{Import, Imports, JsLanguage, imports};

#[derive(Debug, Default)]
pub(crate) struct SeenFile {
    pub ast: Option<serde_json::Value>,
}

pub(crate) struct Tracer {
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
    pub(crate) fn emit_errors(&self) {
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

pub(crate) struct TraceResult {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportTraceType {
    All,
    Types,
    Values,
}

fn parse_program(
    file_path: &AbsoluteSystemPath,
    file_content: &str,
    include_ast: bool,
) -> Result<Option<serde_json::Value>, String> {
    let mut source_type = SourceType::from_path(file_path.as_std_path()).unwrap_or_default();
    if source_type.is_javascript() {
        source_type = source_type.with_jsx(true);
    }

    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, file_content, source_type).parse();

    if ret.fatal_error {
        let messages: Vec<String> = ret.diagnostics.iter().map(|e| e.to_string()).collect();
        return Err(messages.join(", "));
    }

    if !include_ast {
        return Ok(None);
    }

    let mut serializer = CompactSerializer::new(true, false);
    ret.program.serialize(&mut serializer);
    let json_string = serializer.into_string();
    Ok(serde_json::from_str(&json_string).ok())
}

pub(crate) fn parse_ast(
    file_path: &AbsoluteSystemPath,
    file_content: &str,
) -> Result<serde_json::Value, String> {
    parse_program(file_path, file_content, true)?
        .ok_or_else(|| "AST serialization failed".to_string())
}

struct TracedImport {
    specifier: String,
    span: Span,
    base: Base,
}

fn import_matches(import_type: ImportTraceType, import: &Import<'_>) -> bool {
    match import_type {
        ImportTraceType::All => true,
        ImportTraceType::Types => import.is_type_only(),
        ImportTraceType::Values => !import.is_type_only(),
    }
}

fn import_specifiers(
    file_path: &AbsoluteSystemPath,
    file_content: &str,
    import_type: ImportTraceType,
) -> Vec<TracedImport> {
    let Imports { imports, .. } = imports(file_content.as_bytes(), file_path.as_std_path());
    imports
        .into_iter()
        .filter(|import| import_matches(import_type, import))
        .filter_map(|import| {
            import.specifier.as_literal().map(|specifier| TracedImport {
                specifier: specifier.to_owned(),
                span: import.specifier_span,
                base: import.base,
            })
        })
        .collect()
}

/// What one import of a file resolves to, as [`Tracer::trace`] follows it.
enum TracedImportOutcome {
    File(AbsoluteSystemPathBuf),
    Builtin,
    Unresolved(ResolveError),
    InvalidPath(Arc<PathError>),
}

/// Resolves `import` the way [`Tracer::trace`] does: through `resolve`, then,
/// for a specifier that is not relative and does not resolve, through
/// `@types/<import>`, and then through the specifier without its extension.
fn resolve_traced_import(
    resolve: &dyn Fn(&str) -> Result<Resolution, ResolveError>,
    import: &str,
) -> TracedImportOutcome {
    let to_path = |resolved: Resolution| match resolved.into_path_buf().try_into().map_err(Arc::new)
    {
        Ok(path) => TracedImportOutcome::File(path),
        Err(err) => TracedImportOutcome::InvalidPath(err),
    };
    let fallback = |specifier: &str| -> Option<TracedImportOutcome> {
        resolve(specifier)
            .ok()
            .and_then(|resolved| resolved.into_path_buf().try_into().ok())
            .map(TracedImportOutcome::File)
    };

    match resolve(import) {
        Ok(resolved) => {
            debug!("resolved {:?}", resolved);
            to_path(resolved)
        }
        Err(err @ ResolveError::Builtin { .. }) => {
            debug!("built in: {:?}", err);
            TracedImportOutcome::Builtin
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
            TracedImportOutcome::Unresolved(err)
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
    tsconfig_loads: HashMap<PathBuf, Arc<TsconfigLoad>>,
}

impl ResolverInferenceCache {
    fn wrap(&mut self, resolver: Resolver) -> TraceResolver {
        TraceResolver::new(resolver, &mut self.tsconfig_loads)
    }

    fn infer_entry(
        &mut self,
        file_path: &AbsoluteSystemPath,
        resolver: &TraceResolver,
    ) -> Option<&Option<Arc<TraceResolver>>> {
        let directory = file_path.parent()?;

        if !self.resolvers.contains_key(directory) {
            let inferred = Tracer::infer_resolver_with_ts_config(file_path, &resolver.resolver)
                .map(|inferred| Arc::new(TraceResolver::new(inferred, &mut self.tsconfig_loads)));
            self.resolvers.insert(directory.to_owned(), inferred);
        }
        self.resolvers.get(directory)
    }

    fn infer(
        &mut self,
        file_path: &AbsoluteSystemPath,
        resolver: &TraceResolver,
    ) -> Option<&TraceResolver> {
        self.infer_entry(file_path, resolver)?.as_deref()
    }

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

fn tsconfig_file(resolver: &Resolver) -> Option<PathBuf> {
    match resolver.options().tsconfig.as_ref()? {
        TsconfigDiscovery::Manual(options) => Some(options.config_file.clone()),
        TsconfigDiscovery::Auto => None,
    }
}

impl TraceResolver {
    /// Wraps `resolver`, sharing the load result of its tsconfig through
    /// `tsconfig_loads` (keyed by tsconfig path), so each tsconfig is loaded at
    /// most once per trace. The result only depends on the tsconfig file: its
    /// `extends` are resolved with default options.
    fn new(resolver: Resolver, tsconfig_loads: &mut HashMap<PathBuf, Arc<TsconfigLoad>>) -> Self {
        let tsconfig_load = tsconfig_file(&resolver)
            .map(|config_file| tsconfig_loads.entry(config_file).or_default().clone());
        Self {
            resolver,
            tsconfig_load,
        }
    }

    /// The error the resolver's tsconfig fails to load with, if any.
    fn tsconfig_error(&self) -> Option<&ResolveError> {
        let load = self.tsconfig_load.as_ref()?;
        let config_file = tsconfig_file(&self.resolver)?;
        // This is the same load `resolve` performs. On success the resolver
        // caches the tsconfig, so later resolutions reuse it as before.
        load.get_or_init(|| self.resolver.resolve_tsconfig(&config_file).err())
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
    pub(crate) fn new(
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

    pub(crate) fn set_import_type(&mut self, import_type: ImportTraceType) {
        self.import_type = import_type;
    }

    pub(crate) fn set_include_ast(&mut self, include_ast: bool) {
        self.include_ast = include_ast;
    }

    #[tracing::instrument(skip(errors))]
    async fn get_imports_from_file(
        errors: &mut Vec<TraceError>,
        resolver: &TraceResolver,
        file_path: &AbsoluteSystemPath,
        import_type: ImportTraceType,
        include_ast: bool,
        cwd: &AbsoluteSystemPath,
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

        let ast_json = match parse_program(file_path, &file_content, include_ast) {
            Ok(ast_json) => ast_json,
            Err(msg) => {
                errors.push(TraceError::ParseError(file_path.to_owned(), msg));
                return None;
            }
        };

        let imports = import_specifiers(file_path, &file_content, import_type);

        // Every unresolved import in this file reports the file's source. Share
        // one copy across those errors instead of copying the whole file into
        // each of them.
        let mut shared_text: Option<Arc<str>> = None;
        let mut files = Vec::new();
        for TracedImport {
            specifier: import,
            span,
            base,
        } in &imports
        {
            debug!("processing {} in {}", import, file_path);
            let resolve_dir = match base {
                Base::FileDir => {
                    let Some(file_dir) = file_path.parent() else {
                        errors.push(TraceError::RootFile(file_path.to_owned()));
                        continue;
                    };
                    file_dir
                }
                Base::ProjectRoot => cwd,
                _ => {
                    // `Base::Cwd` depends on the runtime working directory and
                    // language anchors such as `require.resolve('pkg')` need
                    // resolver-specific handling; neither maps to a path from
                    // the repository root.
                    debug!(
                        "skipping {} in {} with anchor {:?}",
                        import, file_path, base
                    );
                    continue;
                }
            };
            match resolve_traced_import(
                &|specifier| resolver.resolve(resolve_dir, specifier),
                import,
            ) {
                TracedImportOutcome::File(path) => files.push(path),
                TracedImportOutcome::Builtin => {}
                TracedImportOutcome::InvalidPath(err) => errors.push(TraceError::PathError(err)),
                TracedImportOutcome::Unresolved(err) => {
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
            &self.cwd,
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
        options.tsconfig = Some(TsconfigDiscovery::Manual(TsconfigOptions {
            config_file: ts_config.as_std_path().into(),
            references: TsconfigReferences::Auto,
        }));
        options.extension_alias = Self::typescript_extension_aliases();
    }

    fn create_resolver(ts_config: Option<&AbsoluteSystemPath>) -> Resolver {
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
            .with_condition_names(&["import", "require", "node", "types", "default"])
            // A dependency of the tree is declared in package.json, not in the
            // machine's NODE_PATH.
            .with_node_path(false);

        if let Some(ts_config) = ts_config {
            Self::apply_tsconfig_options(&mut options, ts_config);
        }

        Resolver::new(options)
    }

    pub(crate) async fn trace(mut self, max_depth: Option<usize>) -> TraceResult {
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

    fn parse_trace_globs<S: AsRef<str>>(patterns: &[S]) -> Result<Vec<ValidatedGlob>, TraceError> {
        patterns
            .iter()
            .map(|pattern| {
                pattern
                    .as_ref()
                    .parse::<ValidatedGlob>()
                    .map_err(|err| TraceError::InvalidTraceGlob(err.to_string()))
            })
            .collect()
    }

    pub(crate) async fn reverse_trace(self) -> TraceResult {
        let include_patterns: Vec<String> = JsLanguage
            .extensions()
            .iter()
            .map(|extension| format!("**/*.{extension}"))
            .collect();
        let include_globs = match Self::parse_trace_globs(&include_patterns) {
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
        let target_paths: Arc<Vec<AbsoluteSystemPathBuf>> = Arc::new(
            shared_self
                .files
                .iter()
                .map(|(path, _)| path.to_realpath().unwrap_or_else(|_| path.to_owned()))
                .collect(),
        );
        let mut resolver_cache = ResolverInferenceCache::default();
        let resolver =
            Arc::new(resolver_cache.wrap(Self::create_resolver(shared_self.ts_config.as_deref())));

        for file in files {
            let file_resolver = resolver_cache.infer_shared(&file, &resolver);
            let shared_self = shared_self.clone();
            let target_paths = target_paths.clone();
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
                    &shared_self.cwd,
                )
                .await
                else {
                    return (errors, None);
                };

                for import in imported_files {
                    match import.to_realpath() {
                        Ok(import) => {
                            if target_paths
                                .iter()
                                .any(|source| import.as_path() == source.as_path())
                            {
                                return (errors, Some((file, seen_file)));
                            }
                        }
                        Err(err) => {
                            errors.push(TraceError::PathError(Arc::new(err)));
                            return (errors, None);
                        }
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
mod tests {
    use turbopath::AbsoluteSystemPathBuf;

    use super::{ImportTraceType, TraceError, Tracer};

    fn temp_root() -> (tempfile::TempDir, AbsoluteSystemPathBuf, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::new(tmp.path().to_str().unwrap()).unwrap();
        let path = tmp.path().to_path_buf();
        (tmp, root, path)
    }

    fn write(path: &std::path::Path, relative: &str, contents: &str) -> AbsoluteSystemPathBuf {
        let file = path.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, contents).unwrap();
        AbsoluteSystemPathBuf::new(file.to_str().unwrap()).unwrap()
    }

    fn paths(result: &super::TraceResult) -> Vec<String> {
        let mut paths: Vec<_> = result.files.keys().map(ToString::to_string).collect();
        paths.sort();
        paths
    }

    #[tokio::test]
    async fn import_type_filters_every_import_kind_by_type_only() {
        let (_tmp, root, dir) = temp_root();
        write(&dir, "value.ts", "export const value = 1;\n");
        write(&dir, "types.ts", "export type Value = number;\n");
        write(&dir, "dynamic.ts", "export const dynamic = 1;\n");
        write(&dir, "cjs.ts", "export const cjs = 1;\n");
        let entry = write(
            &dir,
            "entry.ts",
            "import type { Value } from \"./types\";\nimport { value } from \"./value\";\nconst \
             lazy = import(\"./dynamic\");\nconst cjs = require(\"./cjs\");\n",
        );

        let mut tracer = Tracer::new(root.clone(), vec![entry.clone()], None);
        tracer.set_import_type(ImportTraceType::All);
        tracer.set_include_ast(false);
        let all = tracer.trace(None).await;
        assert!(all.errors.is_empty(), "{:?}", all.errors);
        assert!(paths(&all).iter().any(|p| p.ends_with("value.ts")));
        assert!(paths(&all).iter().any(|p| p.ends_with("types.ts")));
        assert!(paths(&all).iter().any(|p| p.ends_with("dynamic.ts")));
        assert!(paths(&all).iter().any(|p| p.ends_with("cjs.ts")));

        let mut tracer = Tracer::new(root.clone(), vec![entry.clone()], None);
        tracer.set_import_type(ImportTraceType::Types);
        tracer.set_include_ast(false);
        let types = tracer.trace(None).await;
        assert!(types.errors.is_empty(), "{:?}", types.errors);
        assert!(paths(&types).iter().any(|p| p.ends_with("types.ts")));
        assert!(!paths(&types).iter().any(|p| p.ends_with("value.ts")));
        assert!(!paths(&types).iter().any(|p| p.ends_with("dynamic.ts")));
        assert!(!paths(&types).iter().any(|p| p.ends_with("cjs.ts")));

        let mut tracer = Tracer::new(root.clone(), vec![entry], None);
        tracer.set_import_type(ImportTraceType::Values);
        tracer.set_include_ast(false);
        let values = tracer.trace(None).await;
        assert!(values.errors.is_empty(), "{:?}", values.errors);
        assert!(!paths(&values).iter().any(|p| p.ends_with("types.ts")));
        assert!(paths(&values).iter().any(|p| p.ends_with("value.ts")));
        assert!(paths(&values).iter().any(|p| p.ends_with("dynamic.ts")));
        assert!(paths(&values).iter().any(|p| p.ends_with("cjs.ts")));
    }

    #[tokio::test]
    async fn dependents_scan_uses_the_shared_javascript_extensions() {
        let (_tmp, root, dir) = temp_root();
        let target = write(&dir, "lib.ts", "export const value = 1;\n");
        write(
            &dir,
            "app.mts",
            "import { value } from \"./lib\";\nconsole.log(value);\n",
        );
        write(&dir, "app.cts", "const { value } = require(\"./lib\");\n");
        write(
            &dir,
            "node_modules/ignored/index.mts",
            "import { value } from \"../../lib\";\n",
        );

        let tracer = Tracer::new(root.clone(), vec![target], None);
        let result = tracer.reverse_trace().await;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let found = paths(&result);
        assert!(found.iter().any(|p| p.ends_with("app.mts")), "{found:?}");
        assert!(found.iter().any(|p| p.ends_with("app.cts")), "{found:?}");
        assert!(
            !found.iter().any(|p| p.contains("node_modules")),
            "{found:?}"
        );
    }

    #[tokio::test]
    async fn anchored_literals_are_not_resolved_as_plain_specifiers() {
        let (_tmp, root, dir) = temp_root();
        write(
            &dir,
            "node_modules/dep/package.json",
            "{\"name\":\"dep\",\"main\":\"index.js\"}\n",
        );
        write(&dir, "node_modules/dep/index.js", "module.exports = 1;\n");
        let entry = write(&dir, "index.js", "require.resolve('dep', {});\n");
        let target = write(&dir, "target.ts", "export const value = 1;\n");

        let tracer = Tracer::new(root.clone(), vec![entry], None);
        let traced = tracer.trace(None).await;
        assert!(traced.errors.is_empty(), "{:?}", traced.errors);
        assert_eq!(paths(&traced).len(), 1, "{:?}", paths(&traced));

        let tracer = Tracer::new(root, vec![target], None);
        let dependents = tracer.reverse_trace().await;
        assert!(dependents.errors.is_empty(), "{:?}", dependents.errors);
    }

    #[tokio::test]
    async fn cwd_dependent_imports_are_not_resolved_from_the_repository_root() {
        let (_tmp, root, dir) = temp_root();
        let target = write(&dir, "src/routes.js", "module.exports = 1;\n");
        let existing = write(
            &dir,
            "packages/api/index.js",
            "require(process.cwd() + '/src/routes');\n",
        );
        let missing = write(
            &dir,
            "packages/api/missing.js",
            "require(process.cwd() + '/src/missing');\n",
        );

        let tracer = Tracer::new(root.clone(), vec![existing], None);
        let traced = tracer.trace(None).await;
        assert!(traced.errors.is_empty(), "{:?}", traced.errors);
        assert_eq!(paths(&traced).len(), 1, "{:?}", paths(&traced));

        let tracer = Tracer::new(root.clone(), vec![missing], None);
        let traced = tracer.trace(None).await;
        assert!(traced.errors.is_empty(), "{:?}", traced.errors);

        let tracer = Tracer::new(root, vec![target], None);
        let dependents = tracer.reverse_trace().await;
        assert!(dependents.errors.is_empty(), "{:?}", dependents.errors);
        assert!(dependents.files.is_empty(), "{:?}", paths(&dependents));
    }

    #[tokio::test]
    async fn malformed_files_report_parse_errors() {
        let (_tmp, root, dir) = temp_root();
        let file = write(&dir, "index.js", "const value = `unterminated");

        let tracer = Tracer::new(root, vec![file], None);
        let result = tracer.trace(None).await;

        assert!(
            result
                .errors
                .iter()
                .any(|error| matches!(error, TraceError::ParseError(_, _))),
            "{:?}",
            result.errors
        );
    }
}
