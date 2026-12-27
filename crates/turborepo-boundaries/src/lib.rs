// miette's derive macro causes false positives for these lints
#![allow(unused_assignments)]

mod imports;
mod tags;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::OpenOptions,
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use globwalk::{Settings, ValidatedGlob};
use indicatif::ProgressBar;
use miette::{Diagnostic, NamedSource, Report, SourceSpan};
use oxc_ast::ast::{Argument, Expression, Statement};
use rayon::prelude::*;
pub use tags::{ProcessedPermissions, ProcessedRule, ProcessedRulesMap};
use thiserror::Error;
use tracing::{debug_span, info_span};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_log::Subsystem;
use turborepo_repository::{
    external_resolution::PackageExternalDeclarations,
    package_graph::{PackageGraph, PackageGraphNodeKind, PackageName, PackageNode},
    task_contracts::ScopeTaskContract,
};
use turborepo_scm::{GitCli, IgnoreSnapshot};
use turborepo_spanned::Spanned;
use turborepo_style::{BOLD_GREEN, BOLD_RED, ColorConfig, color};
use turborepo_trace_core::{Language, RefKind, Span};
use turborepo_trace_lang_js::{Comment, Imports, JsLanguage};
pub use turborepo_turbo_json::{BoundariesConfig, Permissions, Rule, RulesMap};

use crate::imports::{AmbientModules, DependencyLocations, PackageResolver};

fn load_ignore_snapshot(
    root: &AbsoluteSystemPath,
) -> Result<(AbsoluteSystemPathBuf, Arc<IgnoreSnapshot>), Error> {
    let root = root.to_realpath()?;
    let git = GitCli::new(root.as_std_path()).ok();
    let snapshot = IgnoreSnapshot::load(git.as_ref(), root.as_std_path());
    Ok((root, Arc::new(snapshot)))
}

fn gitignore_check(
    root: AbsoluteSystemPathBuf,
    snapshot: Arc<IgnoreSnapshot>,
) -> impl Fn(&Path) -> bool + Sync {
    // The resolver returns canonical paths, including for cross-package aliases.
    move |path: &Path| path.starts_with(root.as_std_path()) && snapshot.is_ignored_path(path, false)
}

#[cfg(test)]
fn declaration_gitignore(
    root: &AbsoluteSystemPath,
) -> Result<impl Fn(&Path) -> bool + Sync, Error> {
    let (root, snapshot) = load_ignore_snapshot(root)?;
    Ok(gitignore_check(root, snapshot))
}

#[derive(Clone)]
pub struct PackageScope<'a> {
    pub name: PackageName,
    pub name_source: Option<&'a Spanned<()>>,
    pub directory: &'a turbopath::AnchoredSystemPath,
    pub kind: PackageGraphNodeKind,
    pub task_contract: &'a ScopeTaskContract,
}

impl PackageScope<'_> {
    fn is_boundary_checkable(&self) -> bool {
        // Boundary analysis consumes JavaScript package import semantics;
        // the scope's contract owns that classification.
        self.kind == PackageGraphNodeKind::Package && self.task_contract.is_package_json_scope()
    }
}

pub trait PackageGraphProvider: Send + Sync {
    /// Name used in JavaScript imports and package-name permissions. Graph
    /// traversal and configuration lookups still require the concrete identity.
    fn javascript_name<'a>(&'a self, name: &'a PackageName) -> &'a str {
        name.as_str()
    }
    /// Authoritative scopes. Implementations must not derive these facts from
    /// compatibility manifests.
    fn package_scopes(&self) -> Box<dyn Iterator<Item = PackageScope<'_>> + '_>;
    fn external_declarations<'a>(
        &'a self,
        name: &'a PackageName,
    ) -> PackageExternalDeclarations<'a> {
        PackageExternalDeclarations::new(&[], name.as_str())
    }
    fn immediate_dependencies(&self, package: &PackageName) -> Option<HashSet<PackageName>>;
    fn dependencies(&self, package: &PackageName) -> Box<dyn Iterator<Item = PackageName> + '_>;
    fn ancestors(&self, package: &PackageName) -> Box<dyn Iterator<Item = PackageName> + '_>;
    /// Returns strongly connected components with more than one member,
    /// representing circular dependency chains in the package graph.
    /// Each inner Vec is ordered to form a cycle path.
    fn find_cycles(&self) -> Vec<Vec<PackageName>>;
}

impl PackageGraphProvider for PackageGraph {
    fn javascript_name<'a>(&'a self, name: &'a PackageName) -> &'a str {
        if name.as_str().contains(':')
            && self
                .package_task_context(name)
                .is_some_and(|context| context.task_contract().is_package_json_scope())
            && let Some((bare, _)) = self.package_selectors(name)
        {
            return bare;
        }
        name.as_str()
    }

    fn package_scopes(&self) -> Box<dyn Iterator<Item = PackageScope<'_>> + '_> {
        Box::new(self.node_views().filter_map(|(node, view)| match node {
            PackageNode::Workspace(name) => Some(PackageScope {
                name,
                name_source: view.name_source(),
                directory: view.directory()?,
                kind: view.kind(),
                task_contract: view.task_contract()?,
            }),
            PackageNode::Root => None,
        }))
    }

    fn external_declarations<'a>(
        &'a self,
        name: &'a PackageName,
    ) -> PackageExternalDeclarations<'a> {
        PackageGraph::external_declarations(self, name)
    }

    fn immediate_dependencies(&self, package: &PackageName) -> Option<HashSet<PackageName>> {
        self.relationships()
            .ordering()
            .direct_dependencies(package)
            .ok()
            .map(|dependencies| dependencies.cloned().collect())
    }

    fn dependencies(&self, package: &PackageName) -> Box<dyn Iterator<Item = PackageName> + '_> {
        Box::new(
            self.relationships()
                .filtering()
                .transitive_dependencies(package)
                .unwrap_or_default()
                .into_iter(),
        )
    }

    fn ancestors(&self, package: &PackageName) -> Box<dyn Iterator<Item = PackageName> + '_> {
        Box::new(
            self.relationships()
                .filtering()
                .transitive_dependents(package)
                .unwrap_or_default()
                .into_iter(),
        )
    }

    fn find_cycles(&self) -> Vec<Vec<PackageName>> {
        self.find_cycles()
    }
}

pub trait TurboJsonProvider: Send + Sync {
    /// Returns true if turbo.json exists and can be loaded for this package
    fn has_turbo_json(&self, pkg: &PackageName) -> bool;
    fn boundaries_config(&self, pkg: &PackageName) -> Option<&BoundariesConfig>;
    fn package_tags(&self, pkg: &PackageName) -> Option<&Spanned<Vec<Spanned<String>>>>;
    fn implicit_dependencies(&self, pkg: &PackageName) -> HashMap<String, Spanned<()>>;
}

pub struct BoundariesContext<'a, G: PackageGraphProvider, T: TurboJsonProvider> {
    pub repo_root: &'a AbsoluteSystemPath,
    pub pkg_dep_graph: &'a G,
    pub turbo_json_provider: &'a T,
    pub root_boundaries_config: Option<&'a BoundariesConfig>,
    pub filtered_pkgs: &'a HashSet<PackageName>,
}

/// Converts an owned `String`-backed source (produced by
/// `Spanned::span_and_text` for configuration files) into the shared
/// `Arc<str>`-backed representation used by all diagnostics, so retaining N
/// diagnostics never retains N copies of the text.
pub(crate) fn into_shared_source(source: NamedSource<String>) -> NamedSource<Arc<str>> {
    let name = source.name().to_string();
    let text: Arc<str> = source.inner().as_str().into();
    NamedSource::new(name, text)
}

#[derive(Clone, Debug, Error, Diagnostic)]
pub enum SecondaryDiagnostic {
    #[error("package `{package} is defined here")]
    PackageDefinedHere {
        package: String,
        #[label]
        package_span: Option<SourceSpan>,
        #[source_code]
        package_text: NamedSource<Arc<str>>,
    },
    #[error("consider adding one of the following tags listed here")]
    Allowlist {
        #[label]
        span: Option<SourceSpan>,
        #[source_code]
        text: NamedSource<Arc<str>>,
    },
    #[error("denylist defined here")]
    Denylist {
        #[label]
        span: Option<SourceSpan>,
        #[source_code]
        text: NamedSource<Arc<str>>,
    },
}

#[derive(Clone, Debug, Error, Diagnostic)]
pub enum BoundariesDiagnostic {
    #[error("Package boundaries rules cannot have `tags` key")]
    PackageBoundariesHasTags {
        #[label("tags defined here")]
        span: Option<SourceSpan>,
        #[source_code]
        text: NamedSource<Arc<str>>,
    },
    #[error("Tag `{tag}` cannot share the same name as package `{package}`")]
    TagSharesPackageName {
        tag: String,
        package: String,
        #[label("tag defined here")]
        tag_span: Option<SourceSpan>,
        #[source_code]
        tag_text: NamedSource<Arc<str>>,
        #[related]
        secondary: [SecondaryDiagnostic; 1],
    },
    #[error("Path `{path}` is not valid UTF-8. Turborepo only supports UTF-8 paths.")]
    InvalidPath { path: String },
    #[error(
        "Package `{package_name}` found without any tag listed in allowlist for \
         `{source_package_name}`"
    )]
    NoTagInAllowlist {
        // The package that is declaring the allowlist
        source_package_name: PackageName,
        // The package that is either a dependency or dependent of the source package
        package_name: PackageName,
        #[label("tag not found here")]
        span: Option<SourceSpan>,
        #[help]
        help: Option<String>,
        #[source_code]
        text: NamedSource<Arc<str>>,
        #[related]
        secondary: [SecondaryDiagnostic; 1],
    },
    #[error(
        "Package `{package_name}` found with tag listed in denylist for `{source_package_name}`: \
         `{tag}`"
    )]
    DeniedTag {
        source_package_name: PackageName,
        package_name: PackageName,
        tag: String,
        #[label("tag found here")]
        span: Option<SourceSpan>,
        #[source_code]
        text: NamedSource<Arc<str>>,
        #[related]
        secondary: [SecondaryDiagnostic; 1],
    },
    #[error(
        "importing from a type declaration package, but import is not declared as a type-only \
         import"
    )]
    #[help("add `type` to the import declaration")]
    NotTypeOnlyImport {
        path: AbsoluteSystemPathBuf,
        import: String,
        #[label("package imported here")]
        span: SourceSpan,
        /// The import statement, where an `@boundaries-ignore` comment goes.
        statement_span: SourceSpan,
        #[source_code]
        text: NamedSource<Arc<str>>,
    },
    #[error("cannot import package `{name}` because it is not a dependency")]
    PackageNotFound {
        path: AbsoluteSystemPathBuf,
        name: String,
        #[label("package imported here")]
        span: SourceSpan,
        /// The import statement, where an `@boundaries-ignore` comment goes.
        statement_span: SourceSpan,
        #[source_code]
        text: NamedSource<Arc<str>>,
    },
    #[error("import `{import}` leaves the package")]
    #[diagnostic(help(
        "`{import}` resolves to path `{resolved_import_path}` which is outside of `{package_name}`"
    ))]
    ImportLeavesPackage {
        path: AbsoluteSystemPathBuf,
        import: String,
        resolved_import_path: String,
        package_name: PackageName,
        #[label("file imported here")]
        span: SourceSpan,
        /// The import statement, where an `@boundaries-ignore` comment goes.
        statement_span: SourceSpan,
        #[source_code]
        text: NamedSource<Arc<str>>,
    },
    #[error("ambient module matching work limit exceeded in package `{package}`")]
    #[help(
        "reduce wildcard declarations or import specifiers; unchecked wildcard matches are \
         treated as undeclared dependencies"
    )]
    AmbientMatchingLimit { package: PackageName },
    #[error("failed to parse file {0}: {1}")]
    ParseError(AbsoluteSystemPathBuf, String),
    #[error("Circular package dependency detected: {cycle_path}")]
    CircularDependency { cycle_path: String },
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("file `{0}` does not have a parent directory")]
    NoParentDir(AbsoluteSystemPathBuf),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
    #[error(transparent)]
    Lockfiles(#[from] turborepo_lockfiles::Error),
    #[error(transparent)]
    Glob(#[from] globwalk::GlobError),
    #[error(transparent)]
    GlobWalk(#[from] globwalk::WalkError),
    #[error("failed to apply gitignore rules: {0}")]
    GitIgnore(#[from] ignore::Error),
    #[error("failed to read file: {0}")]
    FileNotFound(AbsoluteSystemPathBuf),
    #[error("failed to write to file: {0}")]
    FileWrite(AbsoluteSystemPathBuf),
}

impl BoundariesDiagnostic {
    /// Returns the file path and statement start span used when inserting
    /// `@boundaries-ignore` comments for this diagnostic.
    pub fn path_and_span(&self) -> Option<(&AbsoluteSystemPath, SourceSpan)> {
        match self {
            Self::ImportLeavesPackage {
                path,
                statement_span,
                ..
            } => Some((path, *statement_span)),
            Self::PackageNotFound {
                path,
                statement_span,
                ..
            } => Some((path, *statement_span)),
            Self::NotTypeOnlyImport {
                path,
                statement_span,
                ..
            } => Some((path, *statement_span)),
            Self::CircularDependency { .. } => None,
            _ => None,
        }
    }
}

fn is_valid_package_name_segment(segment: &str) -> bool {
    let Some((first, rest)) = segment.as_bytes().split_first() else {
        return false;
    };

    matches!(*first, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'~')
        && rest
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~'))
}

fn is_valid_package_name(package_name: &str) -> bool {
    if let Some(scoped_name) = package_name.strip_prefix('@') {
        let Some((scope, name)) = scoped_name.split_once('/') else {
            return false;
        };

        is_valid_package_name_segment(scope) && is_valid_package_name_segment(name)
    } else {
        is_valid_package_name_segment(package_name)
    }
}

/// Maximum number of warnings to show
const MAX_WARNINGS: usize = 16;

// Report completed work in batches so worker threads do not synchronize with
// the progress bar after every package. This retains frequent visible feedback
// while making progress reporting proportional to batches rather than package
// count.
const PROGRESS_UPDATE_BATCH_SIZE: usize = 16;

#[derive(Default)]
pub struct BoundariesResult {
    pub files_checked: usize,
    pub packages_checked: usize,
    pub warnings: Vec<String>,
    pub diagnostics: Vec<BoundariesDiagnostic>,
}

impl BoundariesResult {
    pub fn is_ok(&self) -> bool {
        self.diagnostics.is_empty()
    }

    fn merge(&mut self, other: BoundariesResult) {
        self.files_checked += other.files_checked;
        self.packages_checked += other.packages_checked;
        self.warnings.extend(other.warnings);
        self.diagnostics.extend(other.diagnostics);
    }

    pub fn emit(&self, color_config: ColorConfig) {
        for diagnostic in &self.diagnostics {
            // Stderr is unbuffered and miette renders a report as many small
            // fragments (often single characters), so formatting directly into
            // stderr costs one write syscall per fragment. Render each report
            // first and write it with a single call instead.
            let rendered = format!("{:?}\n", Report::new(diagnostic.clone()));
            turborepo_stdio::stderr!("{rendered}");
        }
        let result_message = match self.diagnostics.len() {
            0 => color!(color_config, BOLD_GREEN, "no issues found"),
            1 => color!(color_config, BOLD_RED, "1 issue found"),
            _ => color!(
                color_config,
                BOLD_RED,
                "{} issues found",
                self.diagnostics.len()
            ),
        };

        for warning in self.warnings.iter().take(MAX_WARNINGS) {
            turborepo_log::warn(
                turborepo_log::Source::turbo(Subsystem::Boundaries),
                warning.to_string(),
            )
            .emit();
        }
        if !self.warnings.is_empty() {
            turborepo_stdio::stderrln!();
        }

        turborepo_stdio::stdoutln!(
            "Checked {} files in {} packages, {}",
            self.files_checked,
            self.packages_checked,
            result_message
        );
    }
}

/// Extracts a file's imports and comments with the shared import model.
///
/// Imports whose specifier is not a literal (a pattern, alternatives or
/// unknown) are left out: a boundaries rule checks a concrete specifier.
fn extract_imports<'a>(
    file_path: &AbsoluteSystemPath,
    source: &'a str,
) -> Result<Imports<'a>, String> {
    let _span = debug_span!("extract_imports", path = %file_path).entered();
    let allocator = oxc_allocator::Allocator::default();
    let mut source_type =
        oxc_span::SourceType::from_path(file_path.as_std_path()).unwrap_or_default();
    if source_type.is_javascript() {
        source_type = source_type.with_jsx(true);
    }
    let parsed = oxc_parser::Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error {
        let messages: Vec<String> = parsed.diagnostics.iter().map(ToString::to_string).collect();
        return Err(if messages.is_empty() {
            "parser panicked".to_string()
        } else {
            messages.join(", ")
        });
    }

    let mut found = turborepo_trace_lang_js::imports(source.as_bytes(), file_path.as_std_path());
    found
        .imports
        .retain(|import| import.specifier.as_literal().is_some());

    // A CommonJS `require` belongs to its enclosing variable declaration for
    // `@boundaries-ignore`: a comment above a multiline declaration must attach
    // to the declaration, not to the call on its last line.
    let require_spans = require_statement_spans(&parsed.program.body);
    for import in &mut found.imports {
        if import.kind == RefKind::Require
            && let Some(statement_span) = require_spans.get(&import.statement_span.start)
        {
            import.statement_span = *statement_span;
        }
    }
    Ok(found)
}

fn require_statement_spans(statements: &[Statement]) -> HashMap<u32, Span> {
    let mut spans = HashMap::new();
    collect_require_statement_spans(statements, &mut spans);
    spans
}

fn collect_require_statement_spans(statements: &[Statement], spans: &mut HashMap<u32, Span>) {
    for statement in statements {
        match statement {
            Statement::VariableDeclaration(declaration) => {
                for declarator in &declaration.declarations {
                    let Some(Expression::CallExpression(call)) = &declarator.init else {
                        continue;
                    };
                    let Expression::Identifier(callee) = &call.callee else {
                        continue;
                    };
                    if callee.name != "require"
                        || !matches!(call.arguments.first(), Some(Argument::StringLiteral(_)))
                    {
                        continue;
                    }
                    spans.insert(
                        call.span.start,
                        Span::new(declaration.span.start, declaration.span.end),
                    );
                }
            }
            Statement::BlockStatement(block) => {
                collect_require_statement_spans(&block.body, spans);
            }
            Statement::IfStatement(if_statement) => {
                collect_require_statement_spans(
                    std::slice::from_ref(&if_statement.consequent),
                    spans,
                );
                if let Some(alternate) = &if_statement.alternate {
                    collect_require_statement_spans(std::slice::from_ref(alternate), spans);
                }
            }
            Statement::TryStatement(try_statement) => {
                collect_require_statement_spans(&try_statement.block.body, spans);
                if let Some(handler) = &try_statement.handler {
                    collect_require_statement_spans(&handler.body.body, spans);
                }
                if let Some(finalizer) = &try_statement.finalizer {
                    collect_require_statement_spans(&finalizer.body, spans);
                }
            }
            Statement::ForStatement(for_statement) => {
                collect_require_statement_spans(std::slice::from_ref(&for_statement.body), spans);
            }
            Statement::ForInStatement(for_in) => {
                collect_require_statement_spans(std::slice::from_ref(&for_in.body), spans);
            }
            Statement::ForOfStatement(for_of) => {
                collect_require_statement_spans(std::slice::from_ref(&for_of.body), spans);
            }
            Statement::WhileStatement(while_statement) => {
                collect_require_statement_spans(std::slice::from_ref(&while_statement.body), spans);
            }
            Statement::DoWhileStatement(do_while) => {
                collect_require_statement_spans(std::slice::from_ref(&do_while.body), spans);
            }
            Statement::SwitchStatement(switch) => {
                for case in &switch.cases {
                    collect_require_statement_spans(&case.consequent, spans);
                }
            }
            Statement::LabeledStatement(labeled) => {
                collect_require_statement_spans(std::slice::from_ref(&labeled.body), spans);
            }
            _ => {}
        }
    }
}

pub struct BoundariesChecker;

/// The byte offset of every newline in `contents`.
///
/// Built once per file so that the line a span sits on costs a binary search
/// instead of rescanning the file from its start for each span.
fn newline_offsets(contents: &str) -> Vec<usize> {
    contents
        .match_indices('\n')
        .map(|(offset, _)| offset)
        .collect()
}

/// The number of newlines before `offset`, which is the zero-based line that
/// holds it.
fn line_number(newline_offsets: &[usize], offset: usize) -> usize {
    newline_offsets.partition_point(|&newline| newline < offset)
}

/// The number of newlines in `source_text[start..end]`.
fn newlines_in(newline_offsets: &[usize], start: usize, end: usize) -> usize {
    newline_offsets.partition_point(|&newline| newline < end)
        - newline_offsets.partition_point(|&newline| newline < start)
}

/// The offset of the first character of the line that holds `offset`.
fn line_start(contents: &str, offset: usize) -> usize {
    contents.as_bytes()[..offset.min(contents.len())]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |newline| newline + 1)
}

/// The `@boundaries-ignore` reason reachable from each comment in a file.
///
/// A comment inherits an earlier comment's reason when the gap between them
/// has no blank line, matching stacked comments above an import. Precomputing
/// this once per file means each import only checks its nearest comment
/// instead of walking the chain again.
pub(crate) struct IgnoredComments<'a> {
    comments: &'a [Comment],
    reasons: Vec<Option<&'a str>>,
    newline_offsets: &'a [usize],
}

impl<'a> IgnoredComments<'a> {
    pub(crate) fn new(
        comments: &'a [Comment],
        source_text: &'a str,
        newline_offsets: &'a [usize],
    ) -> Self {
        // Comments are collected in source order, so each comment's reason
        // only depends on the previous one.
        let mut reasons: Vec<Option<&'a str>> = Vec::with_capacity(comments.len());
        for (index, comment) in comments.iter().enumerate() {
            let content = &source_text
                [comment.content_span.start as usize..comment.content_span.end as usize];
            let reason = content.trim().strip_prefix("@boundaries-ignore");
            let reachable = if reason.is_some() {
                reason
            } else if index > 0
                && newlines_in(
                    newline_offsets,
                    comments[index - 1].span.end as usize,
                    comment.span.start as usize,
                ) < 2
            {
                reasons[index - 1]
            } else {
                None
            };
            reasons.push(reachable);
        }
        Self {
            comments,
            reasons,
            newline_offsets,
        }
    }

    /// Returns the underlying reason if an import has been marked as ignored.
    ///
    /// Looks at the nearest comment that ends before the import span, then the
    /// reason it inherits from stacked comments when no blank line separates
    /// them.
    pub(crate) fn reason(&self, import_span: Span) -> Option<&'a str> {
        let leading = self
            .comments
            .partition_point(|comment| comment.span.end <= import_span.start);
        let nearest = leading.checked_sub(1)?;
        let comment = &self.comments[nearest];
        if newlines_in(
            self.newline_offsets,
            comment.span.end as usize,
            import_span.start as usize,
        ) >= 2
        {
            return None;
        }
        self.reasons[nearest]
    }
}

impl BoundariesChecker {
    /// Returns `true` if the import specifier looks like it could be an npm
    /// package name (e.g. `react`, `@scope/pkg`, `lodash/fp`).
    ///
    /// Used in [`imports::check_import`] to decide whether a non-relative
    /// import that didn't resolve as a tsconfig alias should be checked
    /// against declared dependencies.
    fn is_potential_package_name(import: &str) -> bool {
        let base = imports::get_package_name(import);
        is_valid_package_name(base)
    }

    /// Patch a file with boundaries-ignore comments
    pub fn patch_file(
        file_path: &AbsoluteSystemPath,
        file_patches: Vec<(SourceSpan, String)>,
    ) -> Result<(), Error> {
        if file_patches.is_empty() {
            return Ok(());
        }

        let contents = file_path
            .read_to_string()
            .map_err(|_| Error::FileNotFound(file_path.to_owned()))?;
        let bytes = contents.as_bytes();

        // A diagnostic span can start anywhere on its line (an import's
        // specifier, the `require` of a call), but a comment can only go on a
        // line of its own. Map each patch to the start of the line containing
        // its span, sorting in source order and keeping one ignore comment per
        // line.
        let mut patches_by_line = BTreeMap::new();
        for (span, reason) in file_patches {
            let start = line_start(&contents, span.offset());
            patches_by_line.entry(start).or_insert_with(|| {
                reason
                    .chars()
                    .map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c })
                    .collect::<String>()
            });
        }

        let mut options = OpenOptions::new();
        options.read(true).write(true).truncate(true);
        let mut file = file_path
            .open_with_options(options)
            .map_err(|_| Error::FileNotFound(file_path.to_owned()))?;

        let mut last_idx = 0;
        for (line_start, reason) in patches_by_line {
            // Everything up to the start of the line, including the newline
            // that ends the previous one.
            file.write_all(&bytes[last_idx..line_start])
                .map_err(|_| Error::FileWrite(file_path.to_owned()))?;

            let indent_len = bytes[line_start..]
                .iter()
                .take_while(|&&b| b == b' ' || b == b'\t')
                .count();
            file.write_all(&bytes[line_start..line_start + indent_len])
                .map_err(|_| Error::FileWrite(file_path.to_owned()))?;

            file.write_all(b"// @boundaries-ignore ")
                .map_err(|_| Error::FileWrite(file_path.to_owned()))?;
            file.write_all(reason.as_bytes())
                .map_err(|_| Error::FileWrite(file_path.to_owned()))?;

            let line_ending: &[u8] = if bytes[line_start..]
                .split(|&b| b == b'\n')
                .next()
                .is_some_and(|line| line.ends_with(b"\r"))
                || (line_start >= 2 && &bytes[line_start - 2..line_start] == b"\r\n")
            {
                b"\r\n"
            } else {
                b"\n"
            };
            file.write_all(line_ending)
                .map_err(|_| Error::FileWrite(file_path.to_owned()))?;

            last_idx = line_start;
        }

        file.write_all(&bytes[last_idx..])
            .map_err(|_| Error::FileWrite(file_path.to_owned()))?;

        Ok(())
    }

    /// Check boundaries for all filtered package.json scopes.
    pub fn check_boundaries<G, T>(
        ctx: &BoundariesContext<'_, G, T>,
        show_progress: bool,
    ) -> Result<BoundariesResult, Error>
    where
        G: PackageGraphProvider,
        T: TurboJsonProvider,
    {
        let _span = info_span!("check_boundaries").entered();
        let rules_map = Self::get_processed_rules_map(ctx.root_boundaries_config);
        let packages: Vec<_> = ctx.pkg_dep_graph.package_scopes().collect();
        let workspace_packages: HashSet<_> = packages
            .iter()
            .map(|scope| PackageName::from(ctx.pkg_dep_graph.javascript_name(&scope.name)))
            .collect();
        let mut result = BoundariesResult::default();

        {
            let _span = info_span!("find_cycles").entered();
            for cycle in ctx.pkg_dep_graph.find_cycles() {
                let cycle_path = cycle
                    .iter()
                    .map(|name| name.to_string())
                    .chain(std::iter::once(cycle[0].to_string()))
                    .collect::<Vec<_>>()
                    .join(" -> ");
                result
                    .diagnostics
                    .push(BoundariesDiagnostic::CircularDependency { cycle_path });
            }
        }

        let global_implicit_dependencies = ctx
            .turbo_json_provider
            .implicit_dependencies(&PackageName::Root);

        let packages_to_check: Vec<_> = packages
            .into_iter()
            .filter(|scope| {
                matches!(scope.name, PackageName::Other(_))
                    && ctx.filtered_pkgs.contains(&scope.name)
                    && scope.is_boundary_checkable()
            })
            .map(|scope| (scope.name, scope.name_source, scope.directory))
            .collect();

        let (repo_root, ignore_snapshot) = load_ignore_snapshot(ctx.repo_root)?;
        let is_gitignored = gitignore_check(repo_root, ignore_snapshot.clone());
        let progress = if show_progress {
            turborepo_stdio::stdoutln!("Checking packages...");
            ProgressBar::new(packages_to_check.len() as u64)
        } else {
            ProgressBar::hidden()
        };

        let package_results: Vec<Result<BoundariesResult, Error>> = {
            let _span = info_span!("check_all_packages", count = packages_to_check.len()).entered();
            // Packages are checked independently so Rayon can balance them
            // across all workers. Progress is still reported per batch: the
            // package that completes a batch (or the last package) advances
            // the bar, so the final position is exactly the package count.
            let total = packages_to_check.len();
            let completed = AtomicUsize::new(0);
            turborepo_blocking::block_in_place(|| {
                packages_to_check
                    .par_iter()
                    .map(|(package_name, package_name_source, package_directory)| {
                        let result = Self::check_package(
                            ctx,
                            package_name,
                            *package_name_source,
                            package_directory,
                            &rules_map,
                            &is_gitignored,
                            ignore_snapshot.as_ref(),
                            &global_implicit_dependencies,
                            &workspace_packages,
                        );
                        let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                        if done.is_multiple_of(PROGRESS_UPDATE_BATCH_SIZE) {
                            progress.inc(PROGRESS_UPDATE_BATCH_SIZE as u64);
                        } else if done == total {
                            progress.inc((total % PROGRESS_UPDATE_BATCH_SIZE) as u64);
                        }
                        result
                    })
                    .collect()
            })
        };

        for pkg_result in package_results {
            result.merge(pkg_result?);
        }

        Ok(result)
    }

    fn get_processed_rules_map(
        root_boundaries_config: Option<&BoundariesConfig>,
    ) -> Option<ProcessedRulesMap> {
        root_boundaries_config
            .and_then(|boundaries| boundaries.tags.as_ref())
            .map(|tags| {
                tags.as_inner()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone().into()))
                    .collect()
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn check_package<G, T>(
        ctx: &BoundariesContext<'_, G, T>,
        package_name: &PackageName,
        package_name_source: Option<&Spanned<()>>,
        package_directory: &turbopath::AnchoredSystemPath,
        tag_rules: &Option<ProcessedRulesMap>,
        is_gitignored: &(dyn Fn(&Path) -> bool + Sync),
        ignore_snapshot: &IgnoreSnapshot,
        global_implicit_dependencies: &HashMap<String, Spanned<()>>,
        workspace_packages: &HashSet<PackageName>,
    ) -> Result<BoundariesResult, Error>
    where
        G: PackageGraphProvider,
        T: TurboJsonProvider,
    {
        let _span = info_span!("check_package", package = %package_name).entered();
        let mut result = BoundariesResult::default();

        let implicit_dependencies = ctx.turbo_json_provider.implicit_dependencies(package_name);
        let file_result = Self::check_package_files(
            ctx,
            package_name,
            package_directory,
            is_gitignored,
            ignore_snapshot,
            &implicit_dependencies,
            global_implicit_dependencies,
            workspace_packages,
        )?;
        result.merge(file_result);

        // Only check package tags if turbo.json exists for this package
        if ctx.turbo_json_provider.has_turbo_json(package_name) {
            let _span = info_span!("check_package_tags", package = %package_name).entered();
            let package_tags = ctx.turbo_json_provider.package_tags(package_name);
            result.diagnostics.extend(tags::check_package_tags(
                ctx,
                PackageNode::Workspace(package_name.clone()),
                package_name_source,
                package_tags,
                tag_rules.as_ref(),
            )?);
        }

        result.packages_checked = 1;

        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_package_files<G, T>(
        ctx: &BoundariesContext<'_, G, T>,
        package_name: &PackageName,
        package_directory: &turbopath::AnchoredSystemPath,
        is_gitignored: &(dyn Fn(&Path) -> bool + Sync),
        ignore_snapshot: &IgnoreSnapshot,
        implicit_dependencies: &HashMap<String, Spanned<()>>,
        global_implicit_dependencies: &HashMap<String, Spanned<()>>,
        workspace_packages: &HashSet<PackageName>,
    ) -> Result<BoundariesResult, Error>
    where
        G: PackageGraphProvider,
        T: TurboJsonProvider,
    {
        let _span = info_span!("check_package_files", package = %package_name).entered();
        let package_root = ctx.repo_root.resolve(package_directory);
        let internal_dependency_names: Vec<_> = ctx
            .pkg_dep_graph
            .immediate_dependencies(package_name)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let internal_dependencies: HashSet<&str> = internal_dependency_names
            .iter()
            .map(|name| ctx.pkg_dep_graph.javascript_name(name))
            .collect();

        let mut files = {
            let _span = info_span!("globwalk", package = %package_name).entered();
            let mut include_patterns: Vec<ValidatedGlob> = Vec::new();
            for extension in JsLanguage.extensions() {
                include_patterns.push(format!("**/*.{extension}").parse()?);
            }
            include_patterns.push("**/*.svelte".parse()?);
            include_patterns.push("**/*.vue".parse()?);
            let exclude_patterns: [ValidatedGlob; 2] =
                ["node_modules/**".parse()?, "**/node_modules/**".parse()?];

            globwalk::globwalk_with_settings(
                &package_root,
                &include_patterns,
                &exclude_patterns,
                globwalk::WalkType::Files,
                Settings::default().ignore_nested_packages(),
            )?
        };

        if !files.is_empty() {
            let unignored_files = ignore_snapshot
                .walk(package_root.as_std_path())
                .build()
                .filter_map(|entry| match entry {
                    Ok(entry) if entry.file_type().is_some_and(|kind| kind.is_file()) => {
                        Some(Ok(entry.into_path()))
                    }
                    Ok(_) => None,
                    Err(error) => Some(Err(error)),
                })
                .collect::<Result<HashSet<_>, ignore::Error>>()?;
            files.retain(|file| unignored_files.contains(file.as_std_path()));
        }

        // We assume the tsconfig.json is at the root of the package
        let tsconfig_path = package_root.join_component("tsconfig.json");
        let resolver = PackageResolver::new(
            tsconfig_path.exists().then(|| tsconfig_path.as_ref()),
            is_gitignored,
        );

        let mut not_supported_extensions = HashSet::new();

        let (js_ts_files, other_files): (Vec<_>, Vec<_>) = files
            .iter()
            .partition(|f| !matches!(f.extension(), Some("svelte" | "vue")));

        for file_path in &other_files {
            if let Some(ext @ ("svelte" | "vue")) = file_path.extension() {
                not_supported_extensions.insert(ext.to_string());
            }
        }

        let mut ambient_modules = AmbientModules::default();
        for file in &files {
            if [".d.ts", ".d.mts", ".d.cts"]
                .iter()
                .any(|ext| file.as_str().ends_with(ext))
            {
                let source = file
                    .read_to_string()
                    .map_err(|_| Error::FileNotFound(file.clone()))?;
                ambient_modules.collect_from(&source);
            }
        }

        let dependency_locations = DependencyLocations {
            workspace_packages,
            ambient_modules: &ambient_modules,
            package: ctx.pkg_dep_graph.javascript_name(package_name),
            internal_dependencies: &internal_dependencies,
            external_declarations: ctx.pkg_dep_graph.external_declarations(package_name),
            implicit_dependencies,
            global_implicit_dependencies,
        };

        type FileResult = Result<(Vec<BoundariesDiagnostic>, Vec<String>), Error>;
        let file_results: Vec<FileResult> = {
            let _span = info_span!(
                "process_files",
                package = %package_name,
                count = js_ts_files.len()
            )
            .entered();
            js_ts_files
                .par_iter()
                .map(|file_path| {
                    Self::process_file(
                        package_name,
                        &package_root,
                        file_path,
                        dependency_locations,
                        &resolver,
                    )
                })
                .collect()
        };

        let mut result = BoundariesResult::default();
        for file_result in file_results {
            let (diagnostics, warnings) = file_result?;
            result.diagnostics.extend(diagnostics);
            result.warnings.extend(warnings);
        }

        if ambient_modules.matching_limit_exceeded() {
            result
                .diagnostics
                .push(BoundariesDiagnostic::AmbientMatchingLimit {
                    package: package_name.clone(),
                });
        }

        for ext in &not_supported_extensions {
            result.warnings.push(format!(
                "{ext} files are currently not supported, boundaries checks will not apply to them"
            ));
        }

        result.files_checked = files.len();

        Ok(result)
    }

    fn process_file(
        package_name: &PackageName,
        package_root: &AbsoluteSystemPath,
        file_path: &AbsoluteSystemPath,
        dependency_locations: DependencyLocations<'_>,
        resolver: &PackageResolver<'_>,
    ) -> Result<(Vec<BoundariesDiagnostic>, Vec<String>), Error> {
        // Read the file once and share it across every diagnostic it
        // produces. Each emitted error keeps an Arc clone instead of a fresh
        // copy of the whole source, so retained memory scales with the file
        // size rather than file size times error count.
        let file_content: Arc<str> = file_path
            .read_to_string()
            .map_err(|_| Error::FileNotFound(file_path.to_owned()))?
            .into();

        let Imports {
            imports: file_imports,
            comments,
        } = match extract_imports(file_path, &file_content) {
            Ok(imports) => imports,
            Err(message) => {
                return Ok((
                    vec![BoundariesDiagnostic::ParseError(
                        file_path.to_owned(),
                        message,
                    )],
                    Vec::new(),
                ));
            }
        };

        let mut diagnostics = Vec::new();
        let mut warnings = Vec::new();
        let newline_offsets = newline_offsets(&file_content);
        let ignored_comments = IgnoredComments::new(&comments, &file_content, &newline_offsets);

        for import in &file_imports {
            let Some(specifier) = import.specifier.as_literal() else {
                continue;
            };
            imports::check_import(
                &ignored_comments,
                &newline_offsets,
                &mut diagnostics,
                &mut warnings,
                package_name,
                package_root,
                specifier,
                import.is_type_only(),
                &import.specifier_span,
                &import.statement_span,
                file_path,
                &file_content,
                dependency_locations,
                resolver,
            )?;
        }

        Ok((diagnostics, warnings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case::test_case("js" ; "javascript")]
    #[test_case::test_case("jsx" ; "jsx")]
    #[test_case::test_case("mjs" ; "javascript module")]
    #[test_case::test_case("cjs" ; "commonjs")]
    #[test_case::test_case("tsx" ; "typescript jsx")]
    fn parses_jsx_imports_and_comments(extension: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPath::new(tmp.path().to_str().unwrap())
            .unwrap()
            .join_component(&format!("greeting.{extension}"));
        let source = if extension == "cjs" {
            "// @boundaries-ignore example\nconst { helper } = \
             require('./helper.js');\nexports.Greeting = () => <div>{helper()}</div>;"
        } else {
            "// @boundaries-ignore example\nimport { helper } from './helper.js';\nexport const \
             Greeting = () => <div>{helper()}</div>;"
        };

        let imports = extract_imports(&path, source).unwrap();

        assert_eq!(imports.imports.len(), 1);
        let import = &imports.imports[0];
        assert_eq!(import.specifier.as_literal(), Some("./helper.js"));
        assert_eq!(
            &source[import.specifier_span.start as usize..import.specifier_span.end as usize],
            "'./helper.js'",
            "a diagnostic labels the specifier, whether it arrived by import or by require"
        );
        let newline_offsets = newline_offsets(source);
        let ignored = IgnoredComments::new(&imports.comments, source, &newline_offsets);
        assert_eq!(ignored.reason(import.statement_span), Some(" example"));
    }

    #[test]
    fn multiline_commonjs_declaration_keeps_its_leading_ignore_comment() {
        let source = "// @boundaries-ignore implicit dependency\nconst {\n  foo,\n} = \
                      require('undeclared');\n";
        let imports = extract_at(source);
        assert_eq!(imports.imports.len(), 1);
        let newline_offsets = newline_offsets(source);
        let ignored = IgnoredComments::new(&imports.comments, source, &newline_offsets);
        let reason = ignored.reason(imports.imports[0].statement_span);
        assert_eq!(reason, Some(" implicit dependency"));
    }

    #[test]
    fn fatal_parse_errors_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPath::new(tmp.path().to_str().unwrap())
            .unwrap()
            .join_component("index.ts");
        let error = extract_imports(&path, "const value = `unterminated").unwrap_err();
        assert!(!error.is_empty());
    }

    #[test]
    fn malformed_files_report_a_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let package_name = PackageName::Other("app".into());
        let package_directory = repo_root.join_components(&["packages", "app"]);
        package_directory.create_dir_all().unwrap();
        let index_path = package_directory.join_component("index.ts");
        index_path
            .create_with_contents("const value = `unterminated")
            .unwrap();

        let graph = MockGraph::new(vec![package_name.clone()]);
        let filtered = HashSet::from([package_name]);
        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            false,
        )
        .unwrap();

        assert!(matches!(
            result.diagnostics.as_slice(),
            [BoundariesDiagnostic::ParseError(path, _)] if *path == index_path
        ));
    }

    #[test_case::test_case("./helper.js", false ; "local import")]
    #[test_case::test_case("undeclared-dependency", true ; "undeclared dependency")]
    fn check_boundaries_in_jsx_javascript(import: &str, expect_violation: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let package_name = PackageName::Other("app".into());
        let package_directory = repo_root.join_components(&["packages", "app"]);
        package_directory.create_dir_all().unwrap();
        package_directory
            .join_component("greeting.js")
            .create_with_contents(format!(
                "import {{ helper }} from '{import}';\nexport const Greeting = () => \
                 <div>{{helper()}}</div>;"
            ))
            .unwrap();
        package_directory
            .join_component("helper.js")
            .create_with_contents("export const helper = () => 'hi';")
            .unwrap();

        let graph = MockGraph::new(vec![package_name.clone()]);
        let filtered = HashSet::from([package_name]);
        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            false,
        )
        .unwrap();

        assert_eq!(result.files_checked, 2);
        assert!(result.warnings.is_empty());
        if expect_violation {
            assert!(matches!(
                result.diagnostics.as_slice(),
                [BoundariesDiagnostic::PackageNotFound { name, .. }] if name == import
            ));
        } else {
            assert!(result.diagnostics.is_empty());
        }
    }

    #[test_case::test_case("mts" ; "typescript module")]
    #[test_case::test_case("cts" ; "typescript commonjs")]
    fn check_boundaries_checks_the_shared_javascript_extensions(extension: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let package_name = PackageName::Other("app".into());
        let package_directory = repo_root.join_components(&["packages", "app"]);
        package_directory.create_dir_all().unwrap();
        package_directory
            .join_component(&format!("greeting.{extension}"))
            .create_with_contents("import { helper } from 'undeclared-dependency';")
            .unwrap();

        let graph = MockGraph::new(vec![package_name.clone()]);
        let filtered = HashSet::from([package_name]);
        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            false,
        )
        .unwrap();

        assert_eq!(result.files_checked, 1);
        assert!(matches!(
            result.diagnostics.as_slice(),
            [BoundariesDiagnostic::PackageNotFound { name, .. }]
                if name == "undeclared-dependency"
        ));
    }

    #[test_case::test_case("ts" ; "typescript")]
    #[test_case::test_case("mts" ; "typescript module")]
    #[test_case::test_case("cts" ; "typescript commonjs")]
    fn parses_typescript_angle_bracket_assertion(extension: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPath::new(tmp.path().to_str().unwrap())
            .unwrap()
            .join_component(&format!("index.{extension}"));
        let source = "import { value } from './helper.js'; export const result = <number>value;";

        let imports = extract_imports(&path, source).unwrap();

        assert_eq!(imports.imports.len(), 1);
        assert_eq!(
            imports.imports[0].specifier.as_literal(),
            Some("./helper.js")
        );
    }

    #[test]
    fn finds_string_literal_dynamic_imports() {
        let source = r#"
            import("../package-b/index.ts");
            import('@repo/package-b');
            import(packageName);
        "#;
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPath::new(tmp.path().to_str().unwrap())
            .unwrap()
            .join_component("index.ts");

        let imports = extract_imports(&path, source).unwrap();
        let specifiers: HashSet<_> = imports
            .imports
            .iter()
            .filter_map(|import| import.specifier.as_literal())
            .collect();

        assert_eq!(imports.imports.len(), 2);
        assert!(specifiers.contains("../package-b/index.ts"));
        assert!(specifiers.contains("@repo/package-b"));
        assert!(
            imports
                .imports
                .iter()
                .all(|import| import.kind == turborepo_trace_core::RefKind::DynamicImport)
        );
    }

    fn extract_at(source: &str) -> Imports<'_> {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPath::new(tmp.path().to_str().unwrap())
            .unwrap()
            .join_component("index.ts");
        extract_imports(&path, source).unwrap()
    }

    #[test]
    fn stacked_comments_before_an_import_are_walked_backwards() {
        let source = "// @ts-ignore\n// @boundaries-ignore implicit dependency\nimport { foo } \
                      from \"bar\";\n";
        let imports = extract_at(source);
        assert_eq!(imports.imports.len(), 1);
        let newline_offsets = newline_offsets(source);
        let ignored = IgnoredComments::new(&imports.comments, source, &newline_offsets);
        let reason = ignored.reason(imports.imports[0].statement_span);
        assert_eq!(reason, Some(" implicit dependency"));
    }

    #[test]
    fn blank_line_between_comment_and_import_stops_the_walk() {
        let source =
            "// @boundaries-ignore separated by a blank line\n\nimport { foo } from \"bar\";\n";
        let imports = extract_at(source);
        assert_eq!(imports.imports.len(), 1);
        let newline_offsets = newline_offsets(source);
        let ignored = IgnoredComments::new(&imports.comments, source, &newline_offsets);
        let reason = ignored.reason(imports.imports[0].statement_span);
        assert_eq!(reason, None);
    }

    #[test]
    fn comments_after_the_import_are_not_considered() {
        // An import at the top of a file with many trailing comments must
        // only inspect the comments that precede it.
        let trailing: String = (0..50)
            .map(|i| format!("// trailing comment {i}\n"))
            .collect();
        let source = format!(
            "// @boundaries-ignore nearest comment\nimport {{ foo }} from \"bar\";\n{trailing}"
        );
        let imports = extract_at(&source);
        assert_eq!(imports.imports.len(), 1);
        assert_eq!(imports.comments.len(), 51);
        let newline_offsets = newline_offsets(&source);
        let ignored = IgnoredComments::new(&imports.comments, &source, &newline_offsets);
        let reason = ignored.reason(imports.imports[0].statement_span);
        assert_eq!(reason, Some(" nearest comment"));
    }

    #[test]
    fn blank_line_between_stacked_comments_stops_the_walk() {
        let source = "// @boundaries-ignore too far away\n// stacked comment\n\nimport { foo } \
                      from \"bar\";\n";
        let imports = extract_at(source);
        assert_eq!(imports.imports.len(), 1);
        let newline_offsets = newline_offsets(source);
        let ignored = IgnoredComments::new(&imports.comments, source, &newline_offsets);
        let reason = ignored.reason(imports.imports[0].statement_span);
        assert_eq!(reason, None);
    }

    #[test]
    fn header_comment_does_not_quadratically_rescan_same_line_imports() {
        let count = 10_000;
        let body: String = (0..count).map(|i| format!("import 'pkg{i}'; ")).collect();
        let source = format!("// header comment\n{body}");
        let imports = extract_at(&source);
        assert_eq!(imports.imports.len(), count);
        let newline_offsets = newline_offsets(&source);
        let ignored = IgnoredComments::new(&imports.comments, &source, &newline_offsets);
        for import in &imports.imports {
            assert_eq!(ignored.reason(import.statement_span), None);
        }
    }

    #[test]
    fn test_potential_package_name() {
        assert!(BoundariesChecker::is_potential_package_name("lodash"));
        assert!(BoundariesChecker::is_potential_package_name(
            "@scope/package"
        ));
        assert!(BoundariesChecker::is_potential_package_name("my-package"));
        assert!(BoundariesChecker::is_potential_package_name("lodash/fp"));
        assert!(BoundariesChecker::is_potential_package_name(
            "@scope/package/sub"
        ));
        assert!(BoundariesChecker::is_potential_package_name(
            "@scope/package/deeply/nested"
        ));
        assert!(!BoundariesChecker::is_potential_package_name("./relative"));
        assert!(!BoundariesChecker::is_potential_package_name("../parent"));
        assert!(!BoundariesChecker::is_potential_package_name("/absolute"));
    }

    #[test]
    fn merge_accumulates_all_fields() {
        let mut a = BoundariesResult {
            files_checked: 5,
            packages_checked: 2,
            warnings: vec!["warn-a".into()],
            diagnostics: vec![BoundariesDiagnostic::CircularDependency {
                cycle_path: "a -> b -> a".into(),
            }],
        };
        let b = BoundariesResult {
            files_checked: 3,
            packages_checked: 1,
            warnings: vec!["warn-b1".into(), "warn-b2".into()],
            diagnostics: vec![BoundariesDiagnostic::InvalidPath {
                path: "/bad".into(),
            }],
        };

        a.merge(b);

        assert_eq!(a.files_checked, 8);
        assert_eq!(a.packages_checked, 3);
        assert_eq!(a.warnings.len(), 3);
        assert_eq!(a.diagnostics.len(), 2);
    }

    #[test]
    fn merge_with_empty_is_identity() {
        let mut result = BoundariesResult {
            files_checked: 10,
            packages_checked: 4,
            warnings: vec!["w".into()],
            diagnostics: vec![BoundariesDiagnostic::CircularDependency {
                cycle_path: "x -> y -> x".into(),
            }],
        };

        result.merge(BoundariesResult::default());

        assert_eq!(result.files_checked, 10);
        assert_eq!(result.packages_checked, 4);
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(result.diagnostics.len(), 1);
    }

    // Minimal mock providers for integration tests
    struct MockGraph {
        packages: Vec<PackageName>,
        aggregates: HashSet<PackageName>,
        authoritative_directories: HashMap<PackageName, turbopath::AnchoredSystemPathBuf>,
        contracts: HashMap<PackageName, ScopeTaskContract>,
    }

    impl MockGraph {
        fn new(packages: Vec<PackageName>) -> Self {
            let authoritative_directories = packages
                .iter()
                .map(|name| {
                    (
                        name.clone(),
                        turbopath::AnchoredSystemPathBuf::try_from(format!(
                            "packages/{}",
                            name.as_str()
                        ))
                        .unwrap(),
                    )
                })
                .collect();
            let contracts = packages
                .iter()
                .map(|name| (name.clone(), ScopeTaskContract::javascript()))
                .collect();
            Self {
                packages,
                aggregates: HashSet::new(),
                authoritative_directories,
                contracts,
            }
        }

        fn with_aggregate(mut self, name: PackageName) -> Self {
            self.aggregates.insert(name);
            self
        }

        fn with_directory(mut self, name: PackageName, directory: &str) -> Self {
            self.authoritative_directories.insert(
                name,
                turbopath::AnchoredSystemPathBuf::try_from(directory).unwrap(),
            );
            self
        }

        fn without_package_json_scope(mut self, name: PackageName) -> Self {
            self.contracts.insert(name, ScopeTaskContract::empty());
            self
        }
    }

    impl PackageGraphProvider for MockGraph {
        fn package_scopes(&self) -> Box<dyn Iterator<Item = PackageScope<'_>> + '_> {
            Box::new(self.packages.iter().map(|name| {
                PackageScope {
                    name: name.clone(),
                    name_source: None,
                    directory: self
                        .authoritative_directories
                        .get(name)
                        .map(|path| path.as_ref())
                        .expect("mock package must have an authoritative directory"),
                    kind: if self.aggregates.contains(name) {
                        PackageGraphNodeKind::Aggregate
                    } else {
                        PackageGraphNodeKind::Package
                    },
                    task_contract: self
                        .contracts
                        .get(name)
                        .expect("mock package must have a task contract"),
                }
            }))
        }

        fn immediate_dependencies(&self, _: &PackageName) -> Option<HashSet<PackageName>> {
            Some(HashSet::new())
        }

        fn dependencies(&self, _: &PackageName) -> Box<dyn Iterator<Item = PackageName> + '_> {
            Box::new(std::iter::empty())
        }

        fn ancestors(&self, _: &PackageName) -> Box<dyn Iterator<Item = PackageName> + '_> {
            Box::new(std::iter::empty())
        }

        fn find_cycles(&self) -> Vec<Vec<PackageName>> {
            Vec::new()
        }
    }

    struct MockTurboJson;

    impl TurboJsonProvider for MockTurboJson {
        fn has_turbo_json(&self, _: &PackageName) -> bool {
            false
        }

        fn boundaries_config(&self, _: &PackageName) -> Option<&BoundariesConfig> {
            None
        }

        fn package_tags(&self, _: &PackageName) -> Option<&Spanned<Vec<Spanned<String>>>> {
            None
        }

        fn implicit_dependencies(&self, _: &PackageName) -> HashMap<String, Spanned<()>> {
            HashMap::new()
        }
    }

    #[test]
    fn check_boundaries_runs_through_rayon() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();

        // Create two packages, each with one JS file containing a local import
        for pkg in &["pkg-a", "pkg-b"] {
            let pkg_dir = repo_root.join_components(&["packages", pkg]);
            std::fs::create_dir_all(pkg_dir.as_std_path()).unwrap();
            std::fs::create_dir_all(
                pkg_dir
                    .join_components(&["node_modules", "dep"])
                    .as_std_path(),
            )
            .unwrap();
            std::fs::write(
                pkg_dir.join_component("package.json").as_std_path(),
                format!(r#"{{"name": "{pkg}"}}"#),
            )
            .unwrap();
            std::fs::write(
                pkg_dir.join_component("index.ts").as_std_path(),
                "import './local';\n",
            )
            .unwrap();
            std::fs::write(
                pkg_dir
                    .join_components(&["node_modules", "dep", "index.ts"])
                    .as_std_path(),
                "import 'missing';\n",
            )
            .unwrap();
        }

        let packages = vec![
            PackageName::Other("pkg-a".into()),
            PackageName::Other("pkg-b".into()),
        ];

        let graph = MockGraph::new(packages);
        let turbo_json = MockTurboJson;
        let filtered: HashSet<PackageName> = ["pkg-a", "pkg-b"]
            .iter()
            .map(|&n| PackageName::Other(n.into()))
            .collect();

        let ctx = BoundariesContext {
            repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };

        let result = BoundariesChecker::check_boundaries(&ctx, false).unwrap();

        assert_eq!(result.packages_checked, 2);
        assert_eq!(result.files_checked, 2);
        // Local imports (./local) should not produce diagnostics
        assert!(
            result.diagnostics.is_empty(),
            "local imports should not produce diagnostics, got: {:?}",
            result.diagnostics.len()
        );
    }

    #[test_case::test_case("env.d.ts", r#"declare module "remote_calendar/Calendar" {}"#,
        "remote_calendar/Calendar", true ; "block declaration")]
    #[test_case::test_case("env.d.ts", r#"declare module "remote_calendar/BookingCard";"#,
        "remote_calendar/BookingCard", true ; "shorthand declaration")]
    #[test_case::test_case("env.d.ts", r#"declare module "remote_calendar/BookingCard";"#,
        "remote_calendar/Calendar", false ; "undeclared subpath")]
    #[test_case::test_case("env.d.mts", r#"declare module "remote_calendar/*";"#,
        "remote_calendar/DayPreview", true ; "wildcard declaration")]
    #[test_case::test_case("env.d.mts", r#"declare module "remote_calendar/*";"#,
        "other_remote/Card", false ; "different remote")]
    #[test_case::test_case("env.d.cts", r#"declare module "remote_calendar/*Card";"#,
        "remote_calendar/BookingCard", true ; "wildcard with suffix")]
    #[test_case::test_case("env.d.ts", r#"declare module "internal-lib";"#,
        "internal-lib", false ; "undeclared workspace dependency")]
    #[test_case::test_case("env.d.ts", r#"declare module "*";"#,
        "remote_calendar/Calendar", false ; "bare catch-all wildcard")]
    #[test_case::test_case("env.d.ts", r#"export {}; declare module "remote_calendar/Calendar" {}"#,
        "remote_calendar/Calendar", false ; "module augmentation file")]
    #[test_case::test_case("@mf-types/remote.d.ts", r#"declare module "remote_calendar/*";"#,
        "remote_calendar/Calendar", false ; "gitignored declaration")]
    fn check_ambient_module(
        declaration_file: &str,
        declaration: &str,
        import: &str,
        allowed: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let src = repo_root.join_components(&["packages", "app", "src"]);
        let path = src.as_std_path().join(declaration_file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, declaration).unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("@mf-types/\n")
            .unwrap();
        src.join_component("index.ts")
            .create_with_contents(format!("import('{import}');"))
            .unwrap();

        let app = PackageName::from("app");
        let graph = MockGraph::new(vec![app.clone(), PackageName::from("internal-lib")]);
        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &HashSet::from([app]),
            },
            false,
        )
        .unwrap();

        if allowed {
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        } else {
            assert!(matches!(result.diagnostics.as_slice(),
                [BoundariesDiagnostic::PackageNotFound { name, .. }] if name == imports::get_package_name(import)
            ));
        }
    }

    #[test]
    fn ambient_matching_limit_is_one_recoverable_diagnostic_per_package() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let src = repo_root.join_components(&["packages", "app", "src"]);
        src.create_dir_all().unwrap();
        let prefix = "a".repeat(5000);
        src.join_component("env.d.ts")
            .create_with_contents(format!(r#"declare module "{prefix}*suffix";"#))
            .unwrap();
        for i in 0..2 {
            src.join_component(&format!("attack{i}.ts"))
                .create_with_contents(format!("import '{prefix}/missing{i}';"))
                .unwrap();
        }
        src.join_component("valid.ts")
            .create_with_contents("import './local';")
            .unwrap();
        let app = PackageName::from("app");
        let graph = MockGraph::new(vec![app.clone()]);
        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &HashSet::from([app.clone()]),
            },
            false,
        )
        .unwrap();

        assert_eq!(result.files_checked, 4);
        assert_eq!(result.diagnostics.len(), 3);
        assert_eq!(
            result.diagnostics.iter().filter(|diagnostic| matches!(
                diagnostic, BoundariesDiagnostic::AmbientMatchingLimit { package } if package == &app
            )).count(),
            1,
        );
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| matches!(
                    diagnostic,
                    BoundariesDiagnostic::PackageNotFound { .. }
                ))
                .count(),
            2,
        );
    }

    #[test]
    fn check_boundaries_ignores_gitignored_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let package_name = PackageName::Other("app".into());
        let package_directory = repo_root.join_components(&["packages", "app"]);

        package_directory.create_dir_all().unwrap();
        package_directory
            .join_component("dist")
            .create_dir_all()
            .unwrap();
        repo_root
            .join_component(".gitignore")
            .create_with_contents("dist/\n")
            .unwrap();
        package_directory
            .join_component("package.json")
            .create_with_contents(r#"{"name":"app"}"#)
            .unwrap();
        package_directory
            .join_component("index.ts")
            .create_with_contents("export {};\n")
            .unwrap();
        package_directory
            .join_components(&["dist", "bundle.js"])
            .create_with_contents("import 'undeclared-dependency';\n")
            .unwrap();

        let graph = MockGraph::new(vec![package_name.clone()]);
        let filtered = HashSet::from([package_name]);
        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            false,
        )
        .unwrap();

        assert_eq!(result.files_checked, 1);
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn check_boundaries_reports_every_package_across_progress_batches() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let packages: Vec<_> = (0..=PROGRESS_UPDATE_BATCH_SIZE)
            .map(|index| PackageName::Other(format!("pkg-{index}")))
            .collect();

        for package in &packages {
            let package_directory = repo_root.join_components(&["packages", package.as_str()]);
            package_directory.create_dir_all().unwrap();
            package_directory
                .join_component("package.json")
                .create_with_contents(format!(r#"{{"name":"{package}"}}"#))
                .unwrap();
            package_directory
                .join_component("index.ts")
                .create_with_contents("export {};\n")
                .unwrap();
        }

        let graph = MockGraph::new(packages.clone());
        let filtered = packages.into_iter().collect();
        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            true,
        )
        .unwrap();

        assert_eq!(result.packages_checked, PROGRESS_UPDATE_BATCH_SIZE + 1);
        assert_eq!(result.files_checked, PROGRESS_UPDATE_BATCH_SIZE + 1);
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn check_boundaries_excludes_aggregate_scopes() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let aggregate_name = PackageName::Other("cargo-workspace".into());
        let graph =
            MockGraph::new(vec![aggregate_name.clone()]).with_aggregate(aggregate_name.clone());
        let filtered = HashSet::from([aggregate_name]);
        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            false,
        )
        .unwrap();

        assert_eq!(result.packages_checked, 0);
        assert_eq!(result.files_checked, 0);
    }

    #[test]
    fn check_boundaries_excludes_non_package_json_definitions() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let package_name = PackageName::Other("rust-crate".into());
        let graph = MockGraph::new(vec![package_name.clone()])
            .without_package_json_scope(package_name.clone());
        let filtered = HashSet::from([package_name]);

        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            false,
        )
        .unwrap();

        assert_eq!(result.packages_checked, 0);
        assert_eq!(result.files_checked, 0);
    }

    #[test]
    fn check_boundaries_selects_package_json_in_mixed_definitions() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let web_name = PackageName::Other("web".into());
        let rust_name = PackageName::Other("rust-crate".into());
        let web_directory = repo_root.join_components(&["packages", "web"]);
        web_directory.create_dir_all().unwrap();
        web_directory
            .join_component("index.ts")
            .create_with_contents("export {};\n")
            .unwrap();

        let graph = MockGraph::new(vec![web_name.clone(), rust_name.clone()])
            .without_package_json_scope(rust_name.clone());
        let filtered = HashSet::from([web_name, rust_name]);

        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            false,
        )
        .unwrap();

        assert_eq!(result.packages_checked, 1);
        assert_eq!(result.files_checked, 1);
    }

    #[test]
    fn authoritative_package_does_not_require_compatibility_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let package_name = PackageName::Other("authoritative-web".into());
        let graph = MockGraph::new(vec![package_name.clone()]);
        let filtered = HashSet::from([package_name.clone()]);

        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            false,
        )
        .unwrap();

        assert_eq!(result.packages_checked, 1);
    }

    #[test]
    fn check_boundaries_scans_authoritative_package_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let package_name = PackageName::Other("web".into());
        repo_root
            .join_components(&["actual", "web"])
            .create_dir_all()
            .unwrap();
        repo_root
            .join_components(&["actual", "web", "index.ts"])
            .create_with_contents("export {};\n")
            .unwrap();
        let graph = MockGraph::new(vec![package_name.clone()])
            .with_directory(package_name.clone(), "actual/web");
        let filtered = HashSet::from([package_name]);

        let result = BoundariesChecker::check_boundaries(
            &BoundariesContext {
                repo_root,
                pkg_dep_graph: &graph,
                turbo_json_provider: &MockTurboJson,
                root_boundaries_config: None,
                filtered_pkgs: &filtered,
            },
            false,
        )
        .unwrap();

        assert_eq!(result.packages_checked, 1);
        assert_eq!(result.files_checked, 1);
    }

    #[test]
    fn merge_preserves_ordering() {
        let mut a = BoundariesResult {
            diagnostics: vec![BoundariesDiagnostic::CircularDependency {
                cycle_path: "first".into(),
            }],
            ..Default::default()
        };
        let b = BoundariesResult {
            diagnostics: vec![BoundariesDiagnostic::CircularDependency {
                cycle_path: "second".into(),
            }],
            ..Default::default()
        };

        a.merge(b);

        match (&a.diagnostics[0], &a.diagnostics[1]) {
            (
                BoundariesDiagnostic::CircularDependency { cycle_path: first },
                BoundariesDiagnostic::CircularDependency { cycle_path: second },
            ) => {
                assert_eq!(first, "first");
                assert_eq!(second, "second");
            }
            _ => panic!("expected CircularDependency variants"),
        }
    }

    #[test]
    fn patch_file_preserves_statements_across_positions_and_rechecks_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = AbsoluteSystemPath::new(tmp.path().to_str().unwrap()).unwrap();
        let package_name = PackageName::Other("app".into());
        let package_directory = repo_root.join_components(&["packages", "app"]);
        package_directory.create_dir_all().unwrap();
        let index_path = package_directory.join_component("index.ts");
        let original = concat!(
            "import { a } from \"undeclared-a\";\n",
            "const x = 1;\n",
            "import { b } from \"undeclared-b\";\n",
            "if (x > 0) {\n",
            "  const c = require(\"undeclared-c\");\n",
            "}\n",
            "const d = import(\n",
            "  \"undeclared-d\"\n",
            ");\n",
            "import {\n",
            "  e,\n",
            "} from \"undeclared-e\";\n",
            "import { f } from \"undeclared-f\"; import { g } from \"undeclared-g\";\n",
            "import { h } from \"../../outside\";\n",
        );
        index_path.create_with_contents(original).unwrap();

        let graph = MockGraph::new(vec![package_name.clone()]);
        let filtered = HashSet::from([package_name]);
        let ctx = BoundariesContext {
            repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &MockTurboJson,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };
        let result = BoundariesChecker::check_boundaries(&ctx, false).unwrap();
        let patches: Vec<_> = result
            .diagnostics
            .iter()
            .filter_map(|d| {
                d.path_and_span()
                    .map(|(_, span)| (span, "needed".to_string()))
            })
            .collect();
        assert_eq!(patches.len(), 8);

        BoundariesChecker::patch_file(&index_path, patches).unwrap();
        let patched = index_path.read_to_string().unwrap();
        let expected = concat!(
            "// @boundaries-ignore needed\n",
            "import { a } from \"undeclared-a\";\n",
            "const x = 1;\n",
            "// @boundaries-ignore needed\n",
            "import { b } from \"undeclared-b\";\n",
            "if (x > 0) {\n",
            "  // @boundaries-ignore needed\n",
            "  const c = require(\"undeclared-c\");\n",
            "}\n",
            "// @boundaries-ignore needed\n",
            "const d = import(\n",
            "  \"undeclared-d\"\n",
            ");\n",
            "// @boundaries-ignore needed\n",
            "import {\n",
            "  e,\n",
            "} from \"undeclared-e\";\n",
            "// @boundaries-ignore needed\n",
            "import { f } from \"undeclared-f\"; import { g } from \"undeclared-g\";\n",
            "// @boundaries-ignore needed\n",
            "import { h } from \"../../outside\";\n",
        );
        assert_eq!(patched, expected);

        let recheck = BoundariesChecker::check_boundaries(&ctx, false).unwrap();
        assert!(
            recheck.diagnostics.is_empty(),
            "patched imports should be ignored on re-check: {:?}",
            recheck.diagnostics
        );
    }

    #[test]
    fn patch_file_preserves_prefix_with_specifier_span_and_crlf() {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPath::new(tmp.path().to_str().unwrap())
            .unwrap()
            .join_component("index.ts");
        let original = "const x = 1;\r\n  import { foo } from \"undeclared\";\r\n";
        path.create_with_contents(original).unwrap();

        // Span pointing to the specifier `"undeclared"` mid-line.
        let offset = original.find("\"undeclared\"").unwrap();
        let span = SourceSpan::new(offset.into(), "\"undeclared\"".len());
        BoundariesChecker::patch_file(&path, vec![(span, "line1\nline2".into())]).unwrap();

        assert_eq!(
            path.read_to_string().unwrap(),
            "const x = 1;\r\n  // @boundaries-ignore line1 line2\r\n  import { foo } from \
             \"undeclared\";\r\n"
        );
    }

    #[test]
    fn patch_file_empty_patches_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPath::new(tmp.path().to_str().unwrap())
            .unwrap()
            .join_component("index.ts");
        let original = "import { foo } from \"undeclared\";\n";
        path.create_with_contents(original).unwrap();

        BoundariesChecker::patch_file(&path, Vec::new()).unwrap();
        assert_eq!(path.read_to_string().unwrap(), original);
    }

    #[test]
    fn a_diagnostic_patches_at_its_statement_not_its_specifier() {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let file = path.join_component("a.ts");
        let d = BoundariesDiagnostic::PackageNotFound {
            path: file,
            name: "missing".into(),
            span: SourceSpan::new(24.into(), 9),
            statement_span: SourceSpan::new(0.into(), 40),
            text: NamedSource::new("a.ts", Arc::from("")),
        };
        let (_, span) = d.path_and_span().expect("a patchable diagnostic");
        assert_eq!(span.offset(), 0, "{span:?}");
        assert_eq!(span.len(), 40, "{span:?}");
    }

    #[test]
    fn patch_file_keeps_the_text_before_a_span_on_its_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPath::new(tmp.path().to_str().unwrap())
            .unwrap()
            .join_component("a.js");
        path.create_with_contents(
            "const first = 1;\nconst missing = require(\"undeclared-dependency\");\n",
        )
        .unwrap();

        // A require() diagnostic points at the specifier, which starts partway
        // through its line.
        let specifier = "const first = 1;\nconst missing = require(".len();
        BoundariesChecker::patch_file(
            &path,
            vec![(
                SourceSpan::new(specifier.into(), "\"undeclared-dependency\"".len()),
                "reason".to_string(),
            )],
        )
        .unwrap();

        assert_eq!(
            path.read_to_string().unwrap(),
            "const first = 1;\n// @boundaries-ignore reason\nconst missing = \
             require(\"undeclared-dependency\");\n"
        );
    }

    #[test]
    fn patch_file_writes_one_comment_for_several_spans_on_a_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPath::new(tmp.path().to_str().unwrap())
            .unwrap()
            .join_component("a.js");
        let line = "import \"one\"; import \"two\";\n";
        path.create_with_contents(line).unwrap();

        let first = "import ".len();
        let second = line.find("import \"two\"").unwrap() + "import ".len();
        BoundariesChecker::patch_file(
            &path,
            vec![
                (
                    SourceSpan::new(first.into(), "\"one\"".len()),
                    "reason".to_string(),
                ),
                (
                    SourceSpan::new(second.into(), "\"two\"".len()),
                    "reason".to_string(),
                ),
            ],
        )
        .unwrap();

        assert_eq!(
            path.read_to_string().unwrap(),
            format!("// @boundaries-ignore reason\n{line}")
        );
    }

    #[test]
    fn line_number_counts_newlines_before_the_offset() {
        let source = "one\r\ntwo\n\nfour";
        let newlines = newline_offsets(source);

        assert_eq!(line_number(&newlines, 0), 0);
        assert_eq!(
            line_number(&newlines, 4),
            0,
            "a newline ends the line it sits on"
        );
        assert_eq!(
            line_number(&newlines, 5),
            1,
            "the first byte of the second line"
        );
        assert_eq!(line_number(&newlines, 9), 2, "an empty line still counts");
        assert_eq!(line_number(&newlines, source.len()), 3);
        assert_eq!(line_number(&[], 7), 0, "a file with no newline is one line");
    }
}
