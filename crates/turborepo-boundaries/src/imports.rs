use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex},
};

use camino::Utf8Path;
use miette::{NamedSource, SourceSpan};
use oxc_ast::ast::Statement;
use oxc_resolver::{
    EnforceExtension, Resolution, ResolveError, ResolveOptions, Resolver, TsconfigDiscovery,
    TsconfigOptions, TsconfigReferences,
};
use tracing::debug;
use turbopath::{AbsoluteSystemPath, AnchoredSystemPathBuf, PathRelation, RelativeUnixPath};
use turborepo_repository::{
    external_resolution::PackageExternalDeclarations,
    package_graph::{PackageName, PackageNode},
};
use turborepo_spanned::Spanned;
use turborepo_trace_core::Span;
use turborepo_trace_lang_js::Comment;

use crate::{BoundariesChecker, BoundariesDiagnostic, Error, line_number};

/// Resolves imports for one package, using the package's tsconfig if it has
/// one.
///
/// The resolver caches a tsconfig only after it loads successfully. When it
/// can't be loaded (for example, because it `extends` a package that isn't
/// installed), every `resolve` call would read and parse it again, retry the
/// `extends` resolution, and fail with the same error. The tsconfig is loaded
/// once up front instead, and a load error is reused for every resolution it
/// would decide.
pub(crate) struct PackageResolver<'a> {
    is_gitignored: &'a (dyn Fn(&Path) -> bool + Sync),
    resolver: Resolver,
    tsconfig_error: Option<ResolveError>,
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

fn resolver_options(tsconfig: Option<&AbsoluteSystemPath>) -> ResolveOptions {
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
    if let Some(tsconfig) = tsconfig {
        options.tsconfig = Some(TsconfigDiscovery::Manual(TsconfigOptions {
            config_file: tsconfig.as_std_path().to_path_buf(),
            references: TsconfigReferences::Auto,
        }));
        options.extension_alias = typescript_extension_aliases();
    }
    options
}

impl<'a> PackageResolver<'a> {
    pub(crate) fn new(
        tsconfig: Option<&AbsoluteSystemPath>,
        is_gitignored: &'a (dyn Fn(&Path) -> bool + Sync),
    ) -> Self {
        let resolver = Resolver::new(resolver_options(tsconfig));
        // This is the same load `resolve` performs. On success the resolver
        // caches the tsconfig, so later resolutions reuse it as before.
        let tsconfig_error =
            tsconfig.and_then(|tsconfig| resolver.resolve_tsconfig(tsconfig.as_std_path()).err());
        Self {
            resolver,
            tsconfig_error,
            is_gitignored,
        }
    }

    pub(crate) fn resolve(
        &self,
        directory: &AbsoluteSystemPath,
        specifier: &str,
    ) -> Result<Resolution, ResolveError> {
        match &self.tsconfig_error {
            // `resolve` loads the tsconfig right after canonicalizing
            // `directory` (always the directory of a file that was just read)
            // and parsing the specifier, before any other resolution step. A
            // non-empty specifier without a query or fragment always parses,
            // so its resolution is the tsconfig load error.
            Some(error) if !specifier.is_empty() && !specifier.contains(['?', '#']) => {
                Err(error.clone())
            }
            _ => self.resolver.resolve(directory, specifier),
        }
    }
}

// Bound byte comparisons and hashing across all files in a package, not just
// the number of patterns: long shared prefixes/suffixes are also attacker
// input.
const AMBIENT_MATCH_WORK_LIMIT: usize = 8 * 1024 * 1024;

struct AmbientMatchState {
    remaining_work: usize,
    exhausted: bool,
    cache: HashMap<String, bool>,
}

impl Default for AmbientMatchState {
    fn default() -> Self {
        Self {
            remaining_work: AMBIENT_MATCH_WORK_LIMIT,
            exhausted: false,
            cache: HashMap::new(),
        }
    }
}

impl AmbientMatchState {
    fn charge(&mut self, bytes: usize) -> bool {
        if let Some(remaining) = self.remaining_work.checked_sub(bytes.max(1)) {
            self.remaining_work = remaining;
            true
        } else {
            self.exhausted = true;
            false
        }
    }
}

#[derive(Default)]
pub(crate) struct AmbientModules {
    exact: HashSet<String>,
    // Index by the literal prefix and deduplicate suffixes, including patterns
    // repeated across declaration files. Lookups visit only prefixes of the import.
    wildcards: HashMap<String, HashSet<String>>,
    max_prefix_len: usize,
    // Files are checked in parallel, but the budget and positive/negative cache
    // must be shared by the whole package. Hold the lock through a cache miss so
    // concurrent repeated specifiers cannot multiply matching work.
    state: Mutex<AmbientMatchState>,
}

impl AmbientModules {
    pub(crate) fn collect_from(&mut self, source: &str) {
        self.state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cache
            .clear();
        let allocator = oxc_allocator::Allocator::default();
        let parsed =
            oxc_parser::Parser::new(&allocator, source, oxc_span::SourceType::d_ts()).parse();
        // Per TypeScript's spec, a declaration file with top-level imports or
        // exports contains module augmentations rather than standalone ambient
        // module declarations.
        let is_module_file = parsed.program.body.iter().any(|statement| {
            matches!(
                statement,
                Statement::ImportDeclaration(_)
                    | Statement::ExportAllDeclaration(_)
                    | Statement::ExportDefaultDeclaration(_)
                    | Statement::ExportNamedDeclaration(_)
                    | Statement::TSExportAssignment(_)
            ) || matches!(
                statement,
                Statement::TSImportEqualsDeclaration(decl)
                    if matches!(
                        decl.module_reference,
                        oxc_ast::ast::TSModuleReference::ExternalModuleReference(_)
                    )
            )
        });
        if is_module_file {
            return;
        }
        for statement in &parsed.program.body {
            if let Statement::TSExternalModuleDeclaration(decl) = statement
                && decl.declare
                && let Some(pattern) = decl.id.value.as_str()
                && !pattern.starts_with(['.', '/'])
            {
                match pattern.split_once('*') {
                    None => {
                        self.exact.insert(pattern.to_owned());
                    }
                    Some((prefix, suffix))
                        if !suffix.contains('*') && (!prefix.is_empty() || !suffix.is_empty()) =>
                    {
                        self.max_prefix_len = self.max_prefix_len.max(prefix.len());
                        self.wildcards
                            .entry(prefix.to_owned())
                            .or_default()
                            .insert(suffix.to_owned());
                    }
                    Some(_) => {}
                }
            }
        }
    }

    pub(crate) fn matching_limit_exceeded(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .exhausted
    }

    fn matches(&self, import: &str) -> bool {
        if self.exact.contains(import) {
            return true;
        }
        if self.wildcards.is_empty() {
            return false;
        }

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&matched) = state.cache.get(import) {
            return matched;
        }
        // Covers hashing/copying the specifier for the bounded cache as well.
        if state.exhausted || !state.charge(import.len()) {
            return false;
        }

        let mut matched = false;
        for end in import
            .char_indices()
            .map(|(i, _)| i)
            .chain([import.len()])
            .take_while(|&end| end <= self.max_prefix_len)
        {
            if !state.charge(end) {
                return false;
            }
            if let Some(suffixes) = self.wildcards.get(&import[..end]) {
                let rest = &import[end..];
                for suffix in suffixes {
                    if !state.charge(suffix.len()) {
                        return false;
                    }
                    if rest.ends_with(suffix) {
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                break;
            }
        }
        state.cache.insert(import.to_owned(), matched);
        matched
    }
}

/// All the places a dependency can be declared
#[derive(Clone, Copy)]
pub(crate) struct DependencyLocations<'a> {
    // The containing package's name. We allow a package to import itself per JavaScript convention
    pub(crate) package: &'a str,
    pub(crate) workspace_packages: &'a HashSet<PackageName>,
    pub(crate) ambient_modules: &'a AmbientModules,
    pub(crate) internal_dependencies: &'a HashSet<&'a str>,
    pub(crate) external_declarations: PackageExternalDeclarations<'a>,
    pub(crate) implicit_dependencies: &'a HashMap<String, Spanned<()>>,
    pub(crate) global_implicit_dependencies: &'a HashMap<String, Spanned<()>>,
}

impl<'a> DependencyLocations<'a> {
    /// Go through all the possible places a package could be declared to see if
    /// it's a valid import. We don't use `oxc_resolver` because there are some
    /// cases where you can resolve a package that isn't declared properly.
    fn is_dependency(&self, package_name: &PackageNode) -> bool {
        // The containing package's name. We allow a package to import itself per
        // JavaScript convention
        let name = package_name.as_package_name().as_str();
        self.package == name
            || self.internal_dependencies.contains(name)
            || self.external_declarations.iter().any(|declaration| {
                declaration.declaration_name() == name || declaration.package_name() == name
            })
            || self.implicit_dependencies.contains_key(name)
            || self.global_implicit_dependencies.contains_key(name)
    }
}

fn is_declaration_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.ends_with(".d.ts") || name.ends_with(".d.mts") || name.ends_with(".d.cts")
        })
}

/// Checks if the given import can be resolved as a tsconfig path alias via the
/// resolver, e.g. `@/types/foo` -> `./src/foo` or `features/foo` ->
/// `./src/features/foo`, and if so, checks the resolved path against package
/// boundaries.
///
/// Called for all non-relative imports in `check_import`. This allows tsconfig
/// `paths` entries — whether they shadow package-name-shaped specifiers or use
/// non-package-name patterns like `!` or `@/foo` — to be recognised as local
/// imports instead of being incorrectly flagged as undeclared dependencies.
///
/// Returns `Ok((true, diag))` if the import was resolved as a tsconfig path
/// alias (local or cross-package — the latter produces an
/// `ImportLeavesPackage` diagnostic via [`check_file_import`]).
///
/// Returns `Ok((false, None))` if the resolved path goes through
/// `node_modules`, points to a gitignored declaration, or cannot be resolved.
/// The caller should then fall through to `check_package_import`.
#[expect(clippy::too_many_arguments)]
fn check_import_as_tsconfig_path_alias(
    resolver: &PackageResolver<'_>,
    package_name: &PackageName,
    package_root: &AbsoluteSystemPath,
    span: SourceSpan,
    statement_span: SourceSpan,
    file_path: &AbsoluteSystemPath,
    file_content: &Arc<str>,
    import: &str,
) -> Result<(bool, Option<BoundariesDiagnostic>), Error> {
    // Safety guard — relative imports are resolved as file imports elsewhere.
    if import.starts_with('.') {
        return Ok((false, None));
    }

    let dir = file_path
        .parent()
        .ok_or_else(|| Error::NoParentDir(file_path.to_owned()))?;

    match resolver.resolve(dir, import) {
        Ok(resolution) => {
            // If the resolved path goes through node_modules, the import
            // resolved to a real npm package rather than a tsconfig path alias
            // pointing to a local file.  Return false so the caller falls
            // through to `check_package_import`.
            let path = resolution.path();
            if path.components().any(|c| c.as_os_str() == "node_modules") {
                return Ok((false, None));
            }
            // Workspace packages are symlinked in node_modules, so the
            // resolved path won't contain `node_modules` after symlink
            // resolution. Detect these by checking if the resolution's
            // package.json name matches the import's package name — if so,
            // the resolver found the actual package, not a tsconfig alias.
            if BoundariesChecker::is_potential_package_name(import) {
                let import_pkg_name = get_package_name(import);
                if let Some(pkg_json) = resolution.package_json()
                    && pkg_json.name() == Some(import_pkg_name)
                {
                    return Ok((false, None));
                }
            }
            let Some(utf8_path) = Utf8Path::from_path(path) else {
                return Ok((
                    true,
                    Some(BoundariesDiagnostic::InvalidPath {
                        path: path.to_string_lossy().to_string(),
                    }),
                ));
            };
            let resolved_import_path = AbsoluteSystemPath::new(utf8_path)?;
            let canonical_root;
            let package_root = if is_declaration_file(path) {
                // A generated declaration must produce the same dependency check
                // before and after it appears on disk.
                if (resolver.is_gitignored)(path) {
                    return Ok((false, None));
                }
                canonical_root = package_root.to_realpath()?;
                &canonical_root
            } else {
                package_root
            };
            let diag = check_file_import(
                file_path,
                package_root,
                package_name,
                import,
                resolved_import_path,
                span,
                statement_span,
                file_content,
            )?;
            Ok((true, diag))
        }
        // Expected resolution failures — the import isn't a tsconfig alias.
        Err(
            ResolveError::NotFound(_)
            | ResolveError::MatchedAliasNotFound(_, _)
            | ResolveError::Builtin { .. }
            | ResolveError::Ignored(_)
            | ResolveError::Specifier(_),
        ) => Ok((false, None)),
        // Unexpected errors (I/O, broken tsconfig, etc.) — log for debugging
        // but still fall through to check_package_import.
        Err(e) => {
            debug!(
                import = %import,
                error = %e,
                "tsconfig path alias resolution failed unexpectedly, \
                 falling through to package import check"
            );
            Ok((false, None))
        }
    }
}

/// Validates a single import statement against package boundaries.
///
/// Dispatches to one of three paths:
/// 1. Relative imports (`./`, `../`) — validates the resolved path stays within
///    the package via [`check_file_import`].
/// 2. Non-relative imports — first tries
///    [`check_import_as_tsconfig_path_alias`] to resolve tsconfig `paths`
///    entries, then for package-name-shaped imports falls through to
///    [`check_package_import`] (validates the import is a declared dependency).
/// 3. Non-relative, non-package-name imports that don't resolve as tsconfig
///    aliases — skipped (no diagnostic).
///
/// Respects `@boundaries-ignore` comments placed above the import statement.
#[expect(clippy::too_many_arguments)]
pub(crate) fn check_import(
    comments: &[Comment],
    source_text: &str,
    newline_offsets: &[usize],
    diagnostics: &mut Vec<BoundariesDiagnostic>,
    warnings: &mut Vec<String>,
    package_name: &PackageName,
    package_root: &AbsoluteSystemPath,
    import: &str,
    is_type_only: bool,
    span: &Span,
    statement_span: &Span,
    file_path: &AbsoluteSystemPath,
    file_content: &Arc<str>,
    dependency_locations: DependencyLocations<'_>,
    resolver: &PackageResolver<'_>,
) -> Result<(), Error> {
    // If the import is prefixed with `@boundaries-ignore`, we ignore it, but print
    // a warning
    match BoundariesChecker::get_ignored_comment(comments, source_text, *statement_span) {
        Some(reason) if reason.is_empty() => {
            warnings.push(
                "@boundaries-ignore requires a reason, e.g. `// @boundaries-ignore implicit \
                 dependency`"
                    .to_string(),
            );
        }
        Some(_) => {
            let line = line_number(newline_offsets, span.start as usize);
            warnings.push(format!("ignoring import on line {line} in {file_path}"));

            return Ok(());
        }
        None => {}
    }

    let start = span.start as usize;
    let end = span.end as usize;

    let span = SourceSpan::new(start.into(), end - start);
    // Where an `@boundaries-ignore` comment goes: the statement's own span, not
    // the specifier's, which can sit on a later line of the statement.
    let statement = SourceSpan::new(
        (statement_span.start as usize).into(),
        (statement_span.end - statement_span.start) as usize,
    );

    let check_result = if import.starts_with(".") {
        // Relative file import
        let import_path = RelativeUnixPath::new(import)?;
        let dir_path = file_path
            .parent()
            .ok_or_else(|| Error::NoParentDir(file_path.to_owned()))?;
        let resolved_import_path = dir_path.join_unix_path(import_path).clean()?;
        check_file_import(
            file_path,
            package_root,
            package_name,
            import,
            &resolved_import_path,
            span,
            statement,
            file_content,
        )?
    } else {
        // Non-relative import: try tsconfig alias resolution first. This
        // handles both package-name-shaped imports (where the alias may
        // shadow a package name) and non-package-name imports (like `!` or
        // `@/foo`) that can only be tsconfig aliases.
        let (resolved, diag) = check_import_as_tsconfig_path_alias(
            resolver,
            package_name,
            package_root,
            span,
            statement,
            file_path,
            file_content,
            import,
        )?;
        if resolved {
            diagnostics.extend(diag);
            return Ok(());
        }
        if BoundariesChecker::is_potential_package_name(import) {
            check_package_import(
                import,
                is_type_only,
                span,
                statement,
                file_path,
                file_content,
                dependency_locations,
                resolver,
            )
        } else {
            None
        }
    };

    diagnostics.extend(check_result);

    Ok(())
}

/// Checks whether a resolved file import stays within the package boundary.
///
/// Returns `Some(BoundariesDiagnostic::ImportLeavesPackage)` if the resolved
/// path falls outside `package_path`, `None` otherwise.
#[expect(clippy::too_many_arguments)]
pub(crate) fn check_file_import(
    file_path: &AbsoluteSystemPath,
    package_path: &AbsoluteSystemPath,
    package_name: &PackageName,
    import: &str,
    resolved_import_path: &AbsoluteSystemPath,
    source_span: SourceSpan,
    statement_span: SourceSpan,
    file_content: &Arc<str>,
) -> Result<Option<BoundariesDiagnostic>, Error> {
    // We have to check for this case because `relation_to_path` returns `Parent` if
    // the paths are equal and there's nothing wrong with importing the
    // package you're in.
    if resolved_import_path.as_str() == package_path.as_str() {
        return Ok(None);
    }
    // Imports that resolve into `node_modules` point at vendored
    // dependencies, not at another workspace package's source. Generated
    // code (e.g. SvelteKit's `.svelte-kit` output) commonly imports
    // dependencies via long relative paths like
    // `../../../node_modules/@sveltejs/kit/...`, which should not be
    // flagged as leaving the package.
    if resolved_import_path
        .components()
        .any(|c| c.as_str() == "node_modules")
    {
        return Ok(None);
    }
    // We use `relation_to_path` and not `contains` because `contains`
    // panics on invalid paths with too many `..` components
    if !matches!(
        package_path.relation_to_path(resolved_import_path),
        PathRelation::Parent
    ) {
        let resolved_import_path =
            AnchoredSystemPathBuf::relative_path_between(package_path, resolved_import_path)
                .to_string();

        Ok(Some(BoundariesDiagnostic::ImportLeavesPackage {
            path: file_path.to_owned(),
            import: import.to_string(),
            resolved_import_path,
            package_name: package_name.to_owned(),
            span: source_span,
            statement_span,
            text: NamedSource::new(file_path.as_str(), file_content.clone()),
        }))
    } else {
        Ok(None)
    }
}

/// Returns true if the import specifier refers to a Bun runtime builtin module.
///
/// Bun provides its own built-in modules (`bun`, `bun:test`, `bun:sqlite`,
/// etc.) that are available at runtime but are not Node.js builtins. Without
/// this check, a project with `@types/bun` in devDependencies would incorrectly
/// flag `import { $ } from "bun"` as a type-only import.
fn is_bun_builtin(import: &str) -> bool {
    import == "bun" || import.starts_with("bun:")
}

/// Returns true if the import specifier refers to the VS Code extension host
/// module. The `vscode` module is injected by the VS Code runtime and doesn't
/// exist on npm — extensions only have `@types/vscode` in devDependencies for
/// type-checking. Without this check, `import { window } from "vscode"` would
/// be incorrectly flagged as needing a type-only import.
fn is_vscode_module(import: &str) -> bool {
    import == "vscode"
}

/// Extracts the npm package name from an import specifier.
///
/// For scoped packages (`@scope/name/path`), returns `@scope/name`.
/// For unscoped packages (`name/path`), returns `name`.
/// For bare imports without subpaths, returns the import as-is.
pub(crate) fn get_package_name(import: &str) -> &str {
    if import.starts_with("@") {
        // Find the second '/' for scoped packages: @scope/name/path -> @scope/name
        match import.find('/') {
            Some(first_slash) => match import[first_slash + 1..].find('/') {
                Some(second_slash) => &import[..first_slash + 1 + second_slash],
                None => import,
            },
            None => import,
        }
    } else {
        import
            .split_once("/")
            .map(|(name, _)| name)
            .unwrap_or(import)
    }
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn check_package_import(
    import: &str,
    is_type_only: bool,
    span: SourceSpan,
    statement_span: SourceSpan,
    file_path: &AbsoluteSystemPath,
    file_content: &Arc<str>,
    dependency_locations: DependencyLocations<'_>,
    resolver: &PackageResolver<'_>,
) -> Option<BoundariesDiagnostic> {
    let package_name = get_package_name(import);

    if package_name.starts_with("@types/") && !is_type_only {
        return Some(BoundariesDiagnostic::NotTypeOnlyImport {
            path: file_path.to_owned(),
            import: import.to_string(),
            span,
            statement_span,
            text: NamedSource::new(file_path.as_str(), file_content.clone()),
        });
    }
    let package_node = PackageNode::Workspace(PackageName::Other(package_name.to_string()));
    let folder = file_path.parent()?;
    let is_valid_dependency = dependency_locations.is_dependency(&package_node);

    if !is_valid_dependency
        && !is_bun_builtin(import)
        && !is_vscode_module(import)
        && !matches!(
            resolver.resolve(folder, import),
            Err(ResolveError::Builtin { .. })
        )
    {
        // Check the @types package
        let types_package_node =
            PackageNode::Workspace(PackageName::Other(format!("@types/{}", package_name)));
        let is_types_dependency = dependency_locations.is_dependency(&types_package_node);

        if is_types_dependency {
            return (!is_type_only).then(|| BoundariesDiagnostic::NotTypeOnlyImport {
                path: file_path.to_owned(),
                import: import.to_string(),
                span,
                statement_span,
                text: NamedSource::new(file_path.as_str(), file_content.clone()),
            });
        }

        // A workspace package is declared, not an ambient one: check that first
        // so an import of it does not spend the ambient matcher's budget.
        if !dependency_locations
            .workspace_packages
            .contains(package_node.as_package_name())
            && dependency_locations.ambient_modules.matches(import)
        {
            return None;
        }

        return Some(BoundariesDiagnostic::PackageNotFound {
            path: file_path.to_owned(),
            name: package_node.to_string(),
            span,
            statement_span,
            text: NamedSource::new(file_path.as_str(), file_content.clone()),
        });
    }

    None
}

#[cfg(test)]
mod test {
    use std::collections::BTreeMap;

    use test_case::test_case;
    use turborepo_repository::{
        external_resolution::ExternalDeclaration, package_json::PackageJson,
    };

    use super::*;
    use crate::BoundariesResult;

    fn test_resolver(tsconfig: Option<&AbsoluteSystemPath>) -> PackageResolver<'static> {
        PackageResolver::new(tsconfig, &|_| false)
    }

    #[test_case("remote/*", "remote/Card", true ; "prefix")]
    #[test_case("*Card", "remote/Card", true ; "suffix")]
    #[test_case("remote/*Card", "remote/Card", true ; "empty wildcard")]
    #[test_case("remote/*Card", "remote/Other", false ; "suffix mismatch")]
    #[test_case("remote/*Card", "other/Card", false ; "prefix mismatch")]
    #[test_case("abc*bcd", "abcd", false ; "overlapping literals")]
    #[test_case("ré/*卡", "ré/片卡", true ; "unicode boundaries")]
    #[test_case("*", "remote/Card", false ; "catch all ignored")]
    #[test_case("a*b*c", "a/b/c", false ; "multiple wildcards ignored")]
    fn indexed_ambient_matching(pattern: &str, import: &str, expected: bool) {
        let mut modules = AmbientModules::default();
        modules.collect_from(&format!("declare module {pattern:?};"));
        assert_eq!(modules.matches(import), expected);
        assert!(!modules.matching_limit_exceeded());
    }

    #[test]
    fn import_equals_declaration_makes_a_declaration_file_a_module() {
        let mut modules = AmbientModules::default();
        modules.collect_from(
            "import fs = require('node:fs');\ndeclare module 'react' { interface Attributes { \
             custom?: string } }",
        );
        assert!(!modules.matches("react"));

        // An unexported internal namespace alias does not make a declaration
        // file an external module.
        modules.collect_from(
            "declare namespace N { namespace Nested {} }\nimport Alias = N.Nested;\ndeclare \
             module \"virtual\";",
        );
        assert!(modules.matches("virtual"));
    }

    #[test]
    fn ambient_matching_deduplicates_and_caches_hits_and_misses() {
        let mut modules = AmbientModules::default();
        let declaration = r#"declare module "remote/*Card";"#;
        modules.collect_from(&declaration.repeat(1000));
        modules.collect_from(declaration);
        assert_eq!(modules.wildcards.len(), 1);
        assert_eq!(modules.wildcards["remote/"].len(), 1);
        assert!(modules.matches("remote/Card"));
        assert!(!modules.matches("remote/Missing"));
        let work = modules.state.lock().unwrap().remaining_work;
        // The original attack multiplied repeated declarations by imports.
        for _ in 0..1000 {
            assert!(modules.matches("remote/Card"));
            assert!(!modules.matches("remote/Missing"));
        }
        assert_eq!(modules.state.lock().unwrap().remaining_work, work);
        // Collection invalidates negative cache entries.
        modules.collect_from(r#"declare module "remote/Missing*";"#);
        assert!(modules.matches("remote/Missing"));
    }

    #[test]
    fn ambient_matching_bounds_distinct_patterns_and_specifiers() {
        let mut modules = AmbientModules::default();
        modules.collect_from(
            &(0..1000)
                .map(|i| format!(r#"declare module "remote/*suffix{i}";"#))
                .collect::<String>(),
        );
        assert!(!modules.matches("remote/missing0"));
        let work = modules.state.lock().unwrap().remaining_work;
        // Proves the package-wide budget is shared with parallel file checks.
        std::thread::scope(|scope| {
            for i in 1..100 {
                let modules = &modules;
                scope.spawn(move || assert!(!modules.matches(&format!("remote/missing{i}"))));
            }
        });
        // Exhaust the production budget with distinct imports, not cache hits.
        for i in 100..2000 {
            assert!(!modules.matches(&format!("remote/missing{i}")));
        }
        assert!(modules.matching_limit_exceeded());
        assert!(modules.state.lock().unwrap().remaining_work < work);
        let remaining = modules.state.lock().unwrap().remaining_work;
        assert!(!modules.matches("remote/new"));
        assert_eq!(modules.state.lock().unwrap().remaining_work, remaining);
    }

    #[test]
    fn ambient_matching_charges_bytes_and_fails_closed() {
        let mut modules = AmbientModules::default();
        modules.collect_from(&format!(r#"declare module "{}*suffix";"#, "a".repeat(5000)));
        // No candidate prefix is found, but hashing progressively longer
        // prefixes must still be bounded, not quadratic in specifier length.
        assert!(!modules.matches(&"a".repeat(5000)));
        assert!(modules.matching_limit_exceeded());

        let mut modules = AmbientModules::default();
        modules.collect_from(r#"declare module "remote/*Card"; declare module "exact";"#);
        assert!(modules.matches("remote/Card"));
        assert!(!modules.matches(&"x".repeat(AMBIENT_MATCH_WORK_LIMIT + 1)));
        assert!(modules.matching_limit_exceeded());
        assert!(!modules.matches("remote/NewCard"));
        assert!(modules.matches("remote/Card"));
        assert!(modules.matches("exact"));
    }

    fn declarations(package_json: &PackageJson) -> Vec<ExternalDeclaration> {
        package_json
            .dependencies_with_kind()
            .map(|(name, specifier, kind)| {
                ExternalDeclaration::new("my-app", name, name, specifier, kind)
            })
            .collect()
    }

    #[test]
    fn declaration_projection_accepts_alias_targets_and_all_dependency_kinds() {
        let package = PackageName::from("my-app");
        let declarations = vec![
            ExternalDeclaration::new(
                "my-app",
                "alias",
                "target",
                "npm:target@1",
                turborepo_repository::relationships::DependencyKind::Production,
            ),
            ExternalDeclaration::new(
                "my-app",
                "optional",
                "optional",
                "1",
                turborepo_repository::relationships::DependencyKind::Optional,
            ),
            ExternalDeclaration::new(
                "my-app",
                "peer",
                "peer",
                "1",
                turborepo_repository::relationships::DependencyKind::Peer { optional: false },
            ),
        ];
        let locations = DependencyLocations {
            package: package.as_str(),
            workspace_packages: &HashSet::new(),
            ambient_modules: &AmbientModules::default(),
            internal_dependencies: &HashSet::new(),
            external_declarations: PackageExternalDeclarations::new(&declarations, "my-app"),
            implicit_dependencies: &HashMap::new(),
            global_implicit_dependencies: &HashMap::new(),
        };

        for dependency in ["alias", "target", "optional", "peer"] {
            assert!(
                locations.is_dependency(&PackageNode::Workspace(PackageName::from(dependency)))
            );
        }
    }

    #[test_case("bun", true ; "bun bare import")]
    #[test_case("bun:test", true ; "bun test module")]
    #[test_case("bun:sqlite", true ; "bun sqlite module")]
    #[test_case("bun:ffi", true ; "bun ffi module")]
    #[test_case("bun:jsc", true ; "bun jsc module")]
    #[test_case("bunny", false ; "package starting with bun")]
    #[test_case("bun-framework", false ; "package with bun prefix")]
    #[test_case("@types/bun", false ; "types for bun")]
    #[test_case("react", false ; "unrelated package")]
    fn test_is_bun_builtin(import: &str, expected: bool) {
        assert_eq!(is_bun_builtin(import), expected);
    }

    #[test_case("vscode", true ; "vscode module")]
    #[test_case("vscode-languageclient", false ; "vscode prefixed package")]
    #[test_case("@types/vscode", false ; "types for vscode")]
    fn test_is_vscode_module(import: &str, expected: bool) {
        assert_eq!(is_vscode_module(import), expected);
    }

    #[test_case("", ""; "empty")]
    #[test_case("ship", "ship"; "basic")]
    #[test_case("@types/ship", "@types/ship"; "types")]
    #[test_case("@scope/ship", "@scope/ship"; "scoped")]
    #[test_case("@scope/foo/bar", "@scope/foo"; "scoped with path")]
    #[test_case("foo/bar", "foo"; "regular with path")]
    #[test_case("foo/", "foo"; "trailing slash")]
    #[test_case("foo/bar/baz", "foo"; "multiple slashes")]
    fn test_get_package_name(import: &str, expected: &str) {
        assert_eq!(get_package_name(import), expected);
    }

    fn make_tsconfig_alias_test_args(
        import: &str,
    ) -> (
        PackageResolver<'static>,
        PackageName,
        SourceSpan,
        Arc<str>,
        BoundariesResult,
    ) {
        let resolver = test_resolver(None);
        let package_name = PackageName::from("test-pkg");
        let span = SourceSpan::new(0.into(), 0);
        let file_content: Arc<str> = format!("import {{ x }} from \"{import}\";").into();
        let result = BoundariesResult::default();
        (resolver, package_name, span, file_content, result)
    }

    // Package-name-shaped imports that have no matching tsconfig alias and no
    // corresponding file on disk should still return `false` so that the caller
    // can fall through to `check_package_import`.
    #[test_case("react" ; "bare package name")]
    #[test_case("lodash" ; "bare package name lodash")]
    #[test_case("@scope/package" ; "scoped package name")]
    #[test_case("@types/node" ; "types package name")]
    #[test_case("lodash/fp" ; "subpath import")]
    #[test_case("@scope/package/sub" ; "scoped subpath import")]
    #[test_case("@scope/package/deeply/nested" ; "scoped deeply nested subpath import")]
    fn tsconfig_alias_check_returns_false_for_unresolvable_package_imports(import: &str) {
        let (resolver, package_name, span, file_content, _result) =
            make_tsconfig_alias_test_args(import);
        let tmp = tempfile::tempdir().unwrap();
        let package_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let file_path = package_root.join_component("index.ts");
        std::fs::write(file_path.as_std_path(), file_content.as_bytes()).unwrap();

        let (resolved, diag) = check_import_as_tsconfig_path_alias(
            &resolver,
            &package_name,
            package_root,
            span,
            span,
            &file_path,
            &file_content,
            import,
        )
        .unwrap();

        assert!(
            !resolved,
            "package import {import:?} with no tsconfig alias should not be resolved"
        );
        assert!(diag.is_none());
    }

    #[test_case("./foo" ; "relative current dir")]
    #[test_case("../bar" ; "relative parent dir")]
    #[test_case("./deeply/nested/module" ; "relative deeply nested")]
    fn tsconfig_alias_check_skips_relative_imports(import: &str) {
        let (resolver, package_name, span, file_content, _result) =
            make_tsconfig_alias_test_args(import);
        let tmp = tempfile::tempdir().unwrap();
        let package_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let file_path = package_root.join_component("index.ts");
        std::fs::write(file_path.as_std_path(), file_content.as_bytes()).unwrap();

        let (resolved, diag) = check_import_as_tsconfig_path_alias(
            &resolver,
            &package_name,
            package_root,
            span,
            span,
            &file_path,
            &file_content,
            import,
        )
        .unwrap();

        assert!(
            !resolved,
            "relative import {import:?} should not be resolved as tsconfig alias"
        );
        assert!(diag.is_none());
    }

    #[test]
    fn bun_import_not_flagged_as_type_only_when_types_bun_is_dependency() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let file_path = root.join_component("index.ts");
        let file_content: Arc<str> = "import { $, which } from \"bun\";".into();
        std::fs::write(file_path.as_std_path(), file_content.as_bytes()).unwrap();

        let resolver = test_resolver(None);
        let package_name = PackageName::from("my-app");

        // `@types/bun` is listed as a devDependency, but `bun` itself is not
        let mut dev_deps = BTreeMap::new();
        dev_deps.insert("@types/bun".to_string(), "latest".to_string());
        let package_json = PackageJson {
            dev_dependencies: Some(dev_deps),
            ..Default::default()
        };

        let internal_deps = HashSet::new();
        let implicit_deps = HashMap::new();
        let global_implicit_deps = HashMap::new();
        let declarations = declarations(&package_json);

        let dependency_locations = DependencyLocations {
            package: package_name.as_str(),
            workspace_packages: &HashSet::new(),
            ambient_modules: &AmbientModules::default(),
            internal_dependencies: &internal_deps,
            external_declarations: PackageExternalDeclarations::new(&declarations, "my-app"),
            implicit_dependencies: &implicit_deps,
            global_implicit_dependencies: &global_implicit_deps,
        };

        let span = SourceSpan::new(0.into(), file_content.len());
        let result = check_package_import(
            "bun",
            false,
            span,
            span,
            &file_path,
            &file_content,
            dependency_locations,
            &resolver,
        );

        assert!(
            result.is_none(),
            "import from 'bun' should not be flagged even when @types/bun is a devDependency"
        );
    }

    #[test]
    fn vscode_import_not_flagged_as_type_only_when_types_vscode_is_dependency() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let file_path = root.join_component("extension.ts");
        let file_content: Arc<str> = "import { window, commands } from \"vscode\";".into();
        std::fs::write(file_path.as_std_path(), file_content.as_bytes()).unwrap();

        let resolver = test_resolver(None);
        let package_name = PackageName::from("my-vscode-ext");

        let mut dev_deps = BTreeMap::new();
        dev_deps.insert("@types/vscode".to_string(), "1.85.0".to_string());
        let package_json = PackageJson {
            dev_dependencies: Some(dev_deps),
            ..Default::default()
        };

        let internal_deps = HashSet::new();
        let implicit_deps = HashMap::new();
        let global_implicit_deps = HashMap::new();
        let declarations = declarations(&package_json);

        let dependency_locations = DependencyLocations {
            package: package_name.as_str(),
            workspace_packages: &HashSet::new(),
            ambient_modules: &AmbientModules::default(),
            internal_dependencies: &internal_deps,
            external_declarations: PackageExternalDeclarations::new(&declarations, "my-app"),
            implicit_dependencies: &implicit_deps,
            global_implicit_dependencies: &global_implicit_deps,
        };

        let span = SourceSpan::new(0.into(), file_content.len());
        let result = check_package_import(
            "vscode",
            false,
            span,
            span,
            &file_path,
            &file_content,
            dependency_locations,
            &resolver,
        );

        assert!(
            result.is_none(),
            "import from 'vscode' should not be flagged even when @types/vscode is a devDependency"
        );
    }

    #[test_case("ship" ; "only types package is a dependency")]
    #[test_case("@types/ship" ; "direct value import from an ambient types package")]
    fn types_package_requires_type_only_import(import: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let file_path = root.join_component("index.ts");
        let file_content: Arc<str> = format!("import {{ Ship }} from '{import}';").into();
        std::fs::write(file_path.as_std_path(), file_content.as_bytes()).unwrap();

        let resolver = test_resolver(None);
        let package_name = PackageName::from("my-app");

        // Only @types/ship exists, not ship itself
        let mut dev_deps = BTreeMap::new();
        dev_deps.insert("@types/ship".to_string(), "*".to_string());
        let package_json = PackageJson {
            dev_dependencies: Some(dev_deps),
            ..Default::default()
        };

        let internal_deps = HashSet::new();
        let implicit_deps = HashMap::new();
        let global_implicit_deps = HashMap::new();
        let declarations = declarations(&package_json);

        let mut ambient_modules = AmbientModules::default();
        ambient_modules.collect_from(r#"declare module "@types/ship";"#);
        let dependency_locations = DependencyLocations {
            package: package_name.as_str(),
            workspace_packages: &HashSet::new(),
            ambient_modules: &ambient_modules,
            internal_dependencies: &internal_deps,
            external_declarations: PackageExternalDeclarations::new(&declarations, "my-app"),
            implicit_dependencies: &implicit_deps,
            global_implicit_dependencies: &global_implicit_deps,
        };

        let span = SourceSpan::new(0.into(), file_content.len());
        for (is_type_only, expect_diagnostic) in [(false, true), (true, false)] {
            let result = check_package_import(
                import,
                is_type_only,
                span,
                span,
                &file_path,
                &file_content,
                dependency_locations,
                &resolver,
            );

            if expect_diagnostic {
                assert!(
                    matches!(result, Some(BoundariesDiagnostic::NotTypeOnlyImport { .. })),
                    "{import} as type_only={is_type_only}"
                );
            } else {
                assert!(result.is_none(), "{import} as type_only={is_type_only}");
            }
        }
    }

    fn write_alias_fixture(root: &AbsoluteSystemPath, tsconfig: &str) {
        std::fs::write(root.join_component("tsconfig.json").as_std_path(), tsconfig).unwrap();
        std::fs::create_dir_all(root.join_component("utils").as_std_path()).unwrap();
        std::fs::write(
            root.join_components(&["utils", "helper.ts"]).as_std_path(),
            "export const x = 1;",
        )
        .unwrap();
    }

    #[test_case("react" ; "bare package")]
    #[test_case("@scope/pkg/sub" ; "scoped subpath")]
    #[test_case("fs" ; "node builtin")]
    #[test_case("node:path" ; "prefixed node builtin")]
    #[test_case("bun" ; "bun runtime module")]
    #[test_case("@/utils/helper" ; "path alias")]
    #[test_case("./utils/helper" ; "relative")]
    #[test_case("/utils/helper" ; "absolute")]
    #[test_case("#internal" ; "subpath import")]
    #[test_case("pkg?query" ; "query")]
    #[test_case("pkg#fragment" ; "fragment")]
    #[test_case("?query" ; "query only")]
    #[test_case("" ; "empty")]
    fn package_resolver_matches_resolver_when_tsconfig_fails_to_load(specifier: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        // `extends` names a package that isn't installed, so the tsconfig
        // never loads.
        write_alias_fixture(
            root,
            r#"{ "extends": "@repo/tsconfig/base.json", "compilerOptions": { "paths": { "@/*": ["./*"] } } }"#,
        );
        let tsconfig = root.join_component("tsconfig.json");

        let package_resolver = test_resolver(Some(&tsconfig));
        assert!(package_resolver.tsconfig_error.is_some());

        let expected = Resolver::new(resolver_options(Some(&tsconfig)))
            .resolve(root, specifier)
            .map(Resolution::into_path_buf);
        let actual = package_resolver
            .resolve(root, specifier)
            .map(Resolution::into_path_buf);
        assert_eq!(actual, expected);
    }

    #[test]
    fn package_resolver_uses_a_tsconfig_that_loads() {
        let tmp = tempfile::tempdir().unwrap();
        // Canonicalize to match the resolver's symlink-resolved paths
        // (e.g. /var → /private/var on macOS).
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let root = AbsoluteSystemPath::from_std_path(&root).unwrap();
        write_alias_fixture(
            root,
            r#"{ "compilerOptions": { "paths": { "@/*": ["./*"] } } }"#,
        );
        let tsconfig = root.join_component("tsconfig.json");

        let package_resolver = test_resolver(Some(&tsconfig));
        assert!(package_resolver.tsconfig_error.is_none());

        let expected = Resolver::new(resolver_options(Some(&tsconfig)))
            .resolve(root, "@/utils/helper")
            .map(Resolution::into_path_buf);
        assert_eq!(
            expected.as_deref(),
            Ok(root.join_components(&["utils", "helper.ts"]).as_std_path())
        );
        let actual = package_resolver
            .resolve(root, "@/utils/helper")
            .map(Resolution::into_path_buf);
        assert_eq!(actual, expected);
    }

    #[test_case("./@mf-types", "Button", "d.ts", false ; "local declarations")]
    #[test_case("./@mf-types", "Button", "d.ts", true ; "package gitignore declarations")]
    #[test_case("../../apps/remote/@mf-types", "Button", "d.ts", false ; "cross-package declarations")]
    #[test_case("./@mf-types", "Button.mjs", "d.mts", false ; "esm declarations")]
    #[test_case("./@mf-types", "Button.cjs", "d.cts", false ; "commonjs declarations")]
    fn ignored_declarations_check_dependencies_before_and_after_generation(
        alias: &str,
        module: &str,
        extension: &str,
        package_gitignore: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let root = AbsoluteSystemPath::from_std_path(&root).unwrap();
        let app = root.join_components(&["apps", "host"]);
        app.create_dir_all().unwrap();
        let gitignore_dir = if package_gitignore { &app } else { root };
        gitignore_dir
            .join_component(".gitignore")
            .create_with_contents("@mf-types/\n")
            .unwrap();
        let tsconfig = app.join_component("tsconfig.json");
        tsconfig
            .create_with_contents(format!(
                r#"{{"compilerOptions":{{"paths":{{"*":["{alias}/*"]}}}}}}"#
            ))
            .unwrap();
        let source = app.join_component("index.ts");
        source
            .create_with_contents(format!("import 'remote/{module}';"))
            .unwrap();
        let target_dir = app.as_std_path().join(alias).join("remote");
        let target = target_dir.join(format!("Button.{extension}"));

        let package = PackageName::from("host");
        for warm in [false, true] {
            if warm {
                std::fs::create_dir_all(&target_dir).unwrap();
                std::fs::write(&target, "export {};").unwrap();
            }
            let is_gitignored = crate::declaration_gitignore(root).unwrap();
            let resolver = PackageResolver::new(Some(&tsconfig), &is_gitignored);
            assert_eq!(
                resolver.resolve(&app, &format!("remote/{module}")).is_ok(),
                warm
            );
            for (declared, implicit) in [(false, false), (true, false), (false, true)] {
                let locations = DependencyLocations {
                    package: package.as_str(),
                    workspace_packages: &HashSet::new(),
                    ambient_modules: &AmbientModules::default(),
                    internal_dependencies: &declared.then_some("remote").into_iter().collect(),
                    external_declarations: PackageExternalDeclarations::new(&[], "host"),
                    implicit_dependencies: &implicit
                        .then(|| ("remote".into(), Spanned::new(())))
                        .into_iter()
                        .collect(),
                    global_implicit_dependencies: &HashMap::new(),
                };
                let (diagnostics, _) =
                    BoundariesChecker::process_file(&package, &app, &source, locations, &resolver)
                        .unwrap();
                if declared || implicit {
                    assert!(diagnostics.is_empty());
                } else {
                    assert!(matches!(diagnostics.as_slice(),
                        [BoundariesDiagnostic::PackageNotFound {name, ..}] if name == "remote"
                    ));
                }
            }
        }
    }

    #[test_case("./src/types.d.ts", "@mf-types/", false ; "local tracked declaration")]
    #[test_case("./src/types.d.ts", "*.d.ts\n!app/src/types.d.ts\n", false ; "negated declaration ignore rule")]
    #[test_case("../src/types.d.ts", "@mf-types/", true ; "cross-package tracked declaration")]
    #[test_case("../src/types.ts", "*.ts", true ; "cross-package source")]
    fn tracked_alias_still_checks_package_boundaries(
        alias: &str,
        ignore_rule: &str,
        crosses_boundary: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let root = AbsoluteSystemPath::from_std_path(&root).unwrap();
        let app = root.join_component("app");
        app.create_dir_all().unwrap();
        let target = app.as_std_path().join(alias);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "export {};").unwrap();
        root.join_component(".gitignore")
            .create_with_contents(ignore_rule)
            .unwrap();

        let tsconfig = app.join_component("tsconfig.json");
        tsconfig
            .create_with_contents(format!(
                r#"{{"compilerOptions":{{"paths":{{"@/types":["{alias}"]}}}}}}"#
            ))
            .unwrap();
        let is_gitignored = crate::declaration_gitignore(root).unwrap();
        let resolver = PackageResolver::new(Some(&tsconfig), &is_gitignored);
        let (resolved, diagnostic) = check_import_as_tsconfig_path_alias(
            &resolver,
            &PackageName::from("app"),
            &app,
            (0, 0).into(),
            (0, 0).into(),
            &app.join_component("index.ts"),
            &"import '@/types';".into(),
            "@/types",
        )
        .unwrap();
        assert!(resolved);
        if crosses_boundary {
            assert!(matches!(
                diagnostic,
                Some(BoundariesDiagnostic::ImportLeavesPackage { .. })
            ));
        } else {
            assert!(diagnostic.is_none());
        }
    }

    #[test]
    fn tsconfig_alias_resolves_path_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Create a tsconfig with a path alias
        let tsconfig = root.join("tsconfig.json");
        std::fs::write(
            &tsconfig,
            r#"{ "compilerOptions": { "paths": { "@/*": ["./*"] } } }"#,
        )
        .unwrap();

        // Create the target file the alias should resolve to
        std::fs::create_dir_all(root.join("utils")).unwrap();
        std::fs::write(root.join("utils").join("helper.ts"), "export const x = 1;").unwrap();

        // Create the source file
        let file_content: Arc<str> = "import { x } from \"@/utils/helper\";".into();
        std::fs::write(root.join("index.ts"), file_content.as_bytes()).unwrap();

        let package_root = AbsoluteSystemPath::new(root.to_str().unwrap()).unwrap();
        let tsconfig_path = AbsoluteSystemPath::new(tsconfig.to_str().unwrap()).unwrap();
        let file_path = package_root.join_component("index.ts");
        let package_name = PackageName::from("test-pkg");
        let span = SourceSpan::new(0.into(), 0);

        let resolver = test_resolver(Some(tsconfig_path));

        let (resolved, _diag) = check_import_as_tsconfig_path_alias(
            &resolver,
            &package_name,
            package_root,
            span,
            span,
            &file_path,
            &file_content,
            "@/utils/helper",
        )
        .unwrap();

        assert!(
            resolved,
            "@/utils/helper should be resolved as a tsconfig path alias"
        );
    }

    /// Regression test: an import whose specifier looks like a bare package
    /// name (e.g. `features/feature-a`) but is actually a tsconfig `paths`
    /// alias pointing to a local source file must be resolved as a tsconfig
    /// alias (returning `true`) rather than being incorrectly forwarded to
    /// `check_package_import` and flagged as an undeclared dependency.
    ///
    /// See: <https://github.com/vercel/turborepo/issues/11906>
    #[test]
    fn tsconfig_alias_resolves_package_name_shaped_path_alias() {
        let tmp = tempfile::tempdir().unwrap();
        // Canonicalize to match the resolver's symlink-resolved paths
        // (e.g. /tmp → /private/tmp on macOS). Uses dunce to avoid
        // \\?\ prefix on Windows which breaks path comparison.
        let root = dunce::canonicalize(tmp.path()).unwrap();

        // Mimic a tsconfig that maps `*` to `./src/*`, turning bare specifiers
        // like `features/feature-a` into local imports.
        let tsconfig = root.join("tsconfig.json");
        std::fs::write(
            &tsconfig,
            r#"{ "compilerOptions": { "paths": { "*": ["./src/*"] } } }"#,
        )
        .unwrap();

        // Create the target file the alias should resolve to
        std::fs::create_dir_all(root.join("src").join("features")).unwrap();
        std::fs::write(
            root.join("src").join("features").join("feature-a.ts"),
            "export const featureA = true;",
        )
        .unwrap();

        // Create the source file that imports via the alias
        let file_content: Arc<str> = "import { featureA } from \"features/feature-a\";".into();
        std::fs::write(root.join("index.ts"), file_content.as_bytes()).unwrap();

        let package_root = AbsoluteSystemPath::new(root.to_str().unwrap()).unwrap();
        let tsconfig_path = AbsoluteSystemPath::new(tsconfig.to_str().unwrap()).unwrap();
        let file_path = package_root.join_component("index.ts");
        let package_name = PackageName::from("test-pkg");
        let span = SourceSpan::new(0.into(), 0);

        let resolver = test_resolver(Some(tsconfig_path));

        let (resolved, diag) = check_import_as_tsconfig_path_alias(
            &resolver,
            &package_name,
            package_root,
            span,
            span,
            &file_path,
            &file_content,
            "features/feature-a",
        )
        .unwrap();

        assert!(
            resolved,
            "features/feature-a with a tsconfig `*` alias should be resolved as a local import"
        );
        assert!(
            diag.is_none(),
            "expected no boundary violations for a locally-aliased import"
        );
    }

    /// Regression test: a tsconfig path alias must still be resolved as a local
    /// import even when the package root contains a `package.json` file.
    ///
    /// Previously, using `resolution.package_json().is_some()` caused the check
    /// to incorrectly treat tsconfig aliases as npm packages in any real
    /// project that has a `package.json` in its root directory.
    #[test]
    fn tsconfig_alias_resolves_with_package_json_present() {
        let tmp = tempfile::tempdir().unwrap();
        // Canonicalize to match the resolver's symlink-resolved paths
        // (e.g. /tmp → /private/tmp on macOS). Uses dunce to avoid
        // \\?\ prefix on Windows which breaks path comparison.
        let root = dunce::canonicalize(tmp.path()).unwrap();

        // Create a package.json so oxc_resolver can find it during resolution
        std::fs::write(
            root.join("package.json"),
            r#"{ "name": "test-pkg", "version": "1.0.0" }"#,
        )
        .unwrap();

        let tsconfig = root.join("tsconfig.json");
        std::fs::write(
            &tsconfig,
            r#"{ "compilerOptions": { "paths": { "@/*": ["./*"] } } }"#,
        )
        .unwrap();

        std::fs::create_dir_all(root.join("utils")).unwrap();
        std::fs::write(root.join("utils").join("helper.ts"), "export const x = 1;").unwrap();

        let file_content: Arc<str> = "import { x } from \"@/utils/helper\";".into();
        std::fs::write(root.join("index.ts"), file_content.as_bytes()).unwrap();

        let package_root = AbsoluteSystemPath::new(root.to_str().unwrap()).unwrap();
        let tsconfig_path = AbsoluteSystemPath::new(tsconfig.to_str().unwrap()).unwrap();
        let file_path = package_root.join_component("index.ts");
        let package_name = PackageName::from("test-pkg");
        let span = SourceSpan::new(0.into(), 0);

        let resolver = test_resolver(Some(tsconfig_path));

        let (resolved, diag) = check_import_as_tsconfig_path_alias(
            &resolver,
            &package_name,
            package_root,
            span,
            span,
            &file_path,
            &file_content,
            "@/utils/helper",
        )
        .unwrap();

        assert!(
            resolved,
            "@/utils/helper should be resolved as a tsconfig path alias even when package.json is \
             present"
        );
        assert!(
            diag.is_none(),
            "expected no boundary violations for a locally-aliased import"
        );
    }

    /// When the resolver resolves an import to a path inside `node_modules`,
    /// the function must return `false` so the caller falls through to
    /// `check_package_import` for dependency-declaration validation.
    #[test]
    fn tsconfig_alias_check_returns_false_for_node_modules_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Wildcard alias that could match anything
        let tsconfig = root.join("tsconfig.json");
        std::fs::write(
            &tsconfig,
            r#"{ "compilerOptions": { "paths": { "*": ["./src/*"] } } }"#,
        )
        .unwrap();

        // Create a real node_modules package so the resolver can find it
        std::fs::create_dir_all(root.join("node_modules").join("some-pkg")).unwrap();
        std::fs::write(
            root.join("node_modules").join("some-pkg").join("index.js"),
            "module.exports = {};",
        )
        .unwrap();
        std::fs::write(
            root.join("node_modules")
                .join("some-pkg")
                .join("package.json"),
            r#"{ "name": "some-pkg", "main": "index.js" }"#,
        )
        .unwrap();

        let file_content: Arc<str> = r#"import { x } from "some-pkg";"#.into();
        std::fs::write(root.join("index.ts"), file_content.as_bytes()).unwrap();

        let package_root = AbsoluteSystemPath::new(root.to_str().unwrap()).unwrap();
        let tsconfig_path = AbsoluteSystemPath::new(tsconfig.to_str().unwrap()).unwrap();
        let file_path = package_root.join_component("index.ts");
        let package_name = PackageName::from("test-pkg");
        let span = SourceSpan::new(0.into(), 0);

        let resolver = test_resolver(Some(tsconfig_path));

        let (resolved, diag) = check_import_as_tsconfig_path_alias(
            &resolver,
            &package_name,
            package_root,
            span,
            span,
            &file_path,
            &file_content,
            "some-pkg",
        )
        .unwrap();

        assert!(
            !resolved,
            "import resolving to node_modules must not be treated as a tsconfig alias"
        );
        assert!(diag.is_none());
    }

    /// A tsconfig alias that resolves to a file outside the package root should
    /// still be treated as a resolved alias (returns `true`), but produce an
    /// `ImportLeavesPackage` diagnostic.
    #[test]
    fn tsconfig_alias_flags_boundary_violation_for_out_of_package_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Shared file outside the package root
        let shared_dir = root.join("shared");
        std::fs::create_dir_all(&shared_dir).unwrap();
        std::fs::write(shared_dir.join("utils.ts"), "export const x = 1;").unwrap();

        // Package directory with a tsconfig alias pointing outside
        let pkg_dir = root.join("packages").join("my-app");
        std::fs::create_dir_all(&pkg_dir).unwrap();

        let tsconfig = pkg_dir.join("tsconfig.json");
        std::fs::write(
            &tsconfig,
            r#"{ "compilerOptions": { "paths": { "@shared/*": ["../../shared/*"] } } }"#,
        )
        .unwrap();

        let file_content: Arc<str> = r#"import { x } from "@shared/utils";"#.into();
        std::fs::write(pkg_dir.join("index.ts"), file_content.as_bytes()).unwrap();

        let package_root = AbsoluteSystemPath::new(pkg_dir.to_str().unwrap()).unwrap();
        let tsconfig_path = AbsoluteSystemPath::new(tsconfig.to_str().unwrap()).unwrap();
        let file_path = package_root.join_component("index.ts");
        let package_name = PackageName::from("my-app");
        let span = SourceSpan::new(0.into(), 0);

        let resolver = test_resolver(Some(tsconfig_path));

        let (resolved, diag) = check_import_as_tsconfig_path_alias(
            &resolver,
            &package_name,
            package_root,
            span,
            span,
            &file_path,
            &file_content,
            "@shared/utils",
        )
        .unwrap();

        assert!(
            resolved,
            "@shared/utils should be resolved as a tsconfig path alias"
        );
        assert!(
            diag.is_some(),
            "expected an ImportLeavesPackage diagnostic for an out-of-package alias"
        );
    }

    #[test_case("test/*", "./test/*", "test/factories/item.factory.ts", "test/factories/item.factory.js" ; "js to ts")]
    #[test_case("@/*", "./src/*", "src/helper.mts", "@/helper.mjs" ; "mjs to mts")]
    #[test_case("@/*", "./src/*", "src/helper.cts", "@/helper.cjs" ; "cjs to cts")]
    fn tsconfig_alias_resolves_typescript_extension_aliases(
        alias_key: &str,
        alias_target: &str,
        target_file: &str,
        import: &str,
    ) {
        let tmp = tempfile::tempdir().expect("create temp project");
        let root = dunce::canonicalize(tmp.path()).expect("canonicalize temp project");

        let tsconfig = root.join("tsconfig.json");
        let tsconfig_content = format!(
            r#"{{ "compilerOptions": {{ "module": "nodenext", "moduleResolution": "nodenext", "paths": {{ "{alias_key}": ["{alias_target}"] }} }} }}"#
        );
        std::fs::write(&tsconfig, tsconfig_content).expect("write tsconfig");

        let target_path = root.join(target_file);
        std::fs::create_dir_all(target_path.parent().expect("target file has parent"))
            .expect("create target directory");
        std::fs::write(&target_path, "export const x = 1;").expect("write target file");

        let file_content: Arc<str> = format!(r#"import {{ x }} from "{import}";"#).into();
        std::fs::write(root.join("index.ts"), file_content.as_bytes()).expect("write source file");

        let package_root = AbsoluteSystemPath::new(root.to_str().expect("root path is utf-8"))
            .expect("root path is absolute");
        let tsconfig_path =
            AbsoluteSystemPath::new(tsconfig.to_str().expect("tsconfig path is utf-8"))
                .expect("tsconfig path is absolute");
        let file_path = package_root.join_component("index.ts");
        let package_name = PackageName::from("test-pkg");
        let span = SourceSpan::new(0.into(), 0);

        let resolver = test_resolver(Some(tsconfig_path));

        let (resolved, diag) = check_import_as_tsconfig_path_alias(
            &resolver,
            &package_name,
            package_root,
            span,
            span,
            &file_path,
            &file_content,
            import,
        )
        .expect("check tsconfig path alias");

        assert!(
            resolved,
            "{import} should resolve through the tsconfig alias"
        );
        assert!(diag.is_none());
    }

    /// Relative imports that resolve into `node_modules` (e.g. SvelteKit's
    /// generated `../../../node_modules/@sveltejs/kit/...` imports) must not
    /// be flagged as leaving the package.
    #[test]
    fn file_import_into_node_modules_is_not_a_violation() {
        let tmp = tempfile::tempdir().expect("create temp project");
        let root = dunce::canonicalize(tmp.path()).expect("canonicalize temp project");

        let repo_root = AbsoluteSystemPath::new(root.to_str().expect("root path is utf-8"))
            .expect("root path is absolute");
        let package_root = repo_root.join_components(&["apps", "web"]);
        let file_path =
            package_root.join_components(&[".svelte-kit", "generated", "nodes", "1.js"]);
        let resolved_import_path = repo_root.join_components(&[
            "node_modules",
            "@sveltejs",
            "kit",
            "src",
            "runtime",
            "components",
            "error.svelte",
        ]);

        let diag = check_file_import(
            &file_path,
            &package_root,
            &PackageName::from("web"),
            "../../../../node_modules/@sveltejs/kit/src/runtime/components/error.svelte",
            &resolved_import_path,
            SourceSpan::new(0.into(), 0),
            SourceSpan::new(0.into(), 0),
            &Arc::from(""),
        )
        .expect("check file import");

        assert!(
            diag.is_none(),
            "imports resolving into node_modules should not be flagged"
        );
    }

    /// Relative imports that resolve outside the package (and not into
    /// `node_modules`) must still be flagged as leaving the package.
    #[test]
    fn file_import_outside_package_is_still_a_violation() {
        let tmp = tempfile::tempdir().expect("create temp project");
        let root = dunce::canonicalize(tmp.path()).expect("canonicalize temp project");

        let repo_root = AbsoluteSystemPath::new(root.to_str().expect("root path is utf-8"))
            .expect("root path is absolute");
        let package_root = repo_root.join_components(&["apps", "web"]);
        let file_path = package_root.join_component("index.ts");
        let resolved_import_path = repo_root.join_components(&["apps", "docs", "utils.ts"]);

        let diag = check_file_import(
            &file_path,
            &package_root,
            &PackageName::from("web"),
            "../docs/utils",
            &resolved_import_path,
            SourceSpan::new(0.into(), 0),
            SourceSpan::new(0.into(), 0),
            &Arc::from(""),
        )
        .expect("check file import");

        assert!(
            matches!(diag, Some(BoundariesDiagnostic::ImportLeavesPackage { .. })),
            "imports resolving outside the package should still be flagged"
        );
    }

    /// Every diagnostic produced for a file must share the same source
    /// allocation, so retaining N errors costs one copy of the file, not N.
    #[test]
    fn diagnostics_share_file_source() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let file_path = root.join_component("index.ts");
        let file_content: Arc<str> =
            "import { a } from \"undeclared-a\"; import { b } from \"undeclared-b\";".into();

        let resolver = test_resolver(None);
        let package_name = PackageName::from("my-app");
        let package_json = PackageJson::default();
        let internal_deps = HashSet::new();
        let implicit_deps = HashMap::new();
        let global_implicit_deps = HashMap::new();
        let declarations = declarations(&package_json);
        let dependency_locations = DependencyLocations {
            package: package_name.as_str(),
            workspace_packages: &HashSet::new(),
            ambient_modules: &AmbientModules::default(),
            internal_dependencies: &internal_deps,
            external_declarations: PackageExternalDeclarations::new(&declarations, "my-app"),
            implicit_dependencies: &implicit_deps,
            global_implicit_dependencies: &global_implicit_deps,
        };

        let mut sources = Vec::new();
        for import in ["undeclared-a", "undeclared-b"] {
            if let Some(diag) = check_package_import(
                import,
                false,
                SourceSpan::new(0.into(), 0),
                SourceSpan::new(0.into(), 0),
                &file_path,
                &file_content,
                dependency_locations,
                &resolver,
            ) {
                let BoundariesDiagnostic::PackageNotFound { text, .. } = diag else {
                    panic!("expected PackageNotFound");
                };
                sources.push(text);
            }
        }

        assert_eq!(sources.len(), 2);
        assert!(Arc::ptr_eq(sources[0].inner(), sources[1].inner()));
    }

    #[test]
    fn every_ignored_import_warns_with_its_own_line() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let package = PackageName::from("app");
        // A contributor can repeat an ignored import as much as a file holds,
        // so each warning has to locate its line without rescanning the file.
        let count = 2_000;
        let source: String = (0..count)
            .map(|i| format!("// @boundaries-ignore reason {i}\nimport 'pkg{i}';\n"))
            .collect();
        let source_path = root.join_component("index.ts");
        source_path.create_with_contents(&source).unwrap();

        let resolver = test_resolver(None);
        let locations = DependencyLocations {
            package: package.as_str(),
            workspace_packages: &HashSet::new(),
            ambient_modules: &AmbientModules::default(),
            internal_dependencies: &HashSet::new(),
            external_declarations: PackageExternalDeclarations::new(&[], "app"),
            implicit_dependencies: &HashMap::new(),
            global_implicit_dependencies: &HashMap::new(),
        };
        let (diagnostics, mut warnings) =
            BoundariesChecker::process_file(&package, root, &source_path, locations, &resolver)
                .unwrap();

        assert!(diagnostics.is_empty());
        let mut expected: Vec<String> = (0..count)
            .map(|i| format!("ignoring import on line {} in {source_path}", 2 * i + 1))
            .collect();
        // Imports arrive in module record order rather than source order.
        warnings.sort();
        expected.sort();
        assert_eq!(warnings, expected);
    }
}
