use std::sync::Arc;

use async_graphql::{Enum, Object, SimpleObject};
use camino::Utf8PathBuf;
use miette::SourceSpan;
use turbo_trace::Tracer;
use turbopath::AbsoluteSystemPathBuf;

use crate::{Array, Diagnostic, Error, QueryRun, confine_file_path};

pub struct File {
    run: Arc<dyn QueryRun>,
    path: AbsoluteSystemPathBuf,
    ast: Option<serde_json::Value>,
}

impl File {
    pub fn new(run: Arc<dyn QueryRun>, path: AbsoluteSystemPathBuf) -> Result<Self, Error> {
        let path = confine_file_path(&run.repo_context().repo_root, path)?;

        Ok(Self {
            run,
            path,
            ast: None,
        })
    }

    pub fn with_ast(mut self, ast: Option<serde_json::Value>) -> Self {
        self.ast = ast;
        self
    }

    fn parse_file(&self) -> Result<serde_json::Value, Error> {
        let contents = self.path.read_to_string()?;
        let (_, ast_json) = turbo_trace::parse_file(
            &self.path,
            &contents,
            turbo_trace::ImportTraceType::All,
            true,
        )
        .map_err(Error::Parse)?;
        ast_json.ok_or_else(|| Error::Parse("AST serialization failed".to_string()))
    }
}

/// The text `span` covers, and nothing around it.
///
/// Every unresolved import in a file is a diagnostic of its own, and one line
/// can hold thousands of imports, so a snippet that carries the line the span
/// sits on is copied once per import: a line of `n` bytes then costs `n²`
/// bytes across a file's diagnostics. The span alone keeps what they retain in
/// proportion to the file they come from.
fn span_snippet(text: &str, span: &SourceSpan) -> Option<String> {
    text.get(span.offset()..span.offset() + span.len())
        .map(str::to_string)
}

impl From<turbo_trace::TraceError> for Diagnostic {
    fn from(error: turbo_trace::TraceError) -> Self {
        let message = error.to_string();
        match error {
            turbo_trace::TraceError::FileNotFound(file) => Diagnostic {
                message,
                path: Some(file.to_string()),
                ..Default::default()
            },
            turbo_trace::TraceError::PathError(_) => Diagnostic {
                message,
                ..Default::default()
            },
            turbo_trace::TraceError::RootFile(path) => Diagnostic {
                message,
                path: Some(path.to_string()),
                ..Default::default()
            },
            turbo_trace::TraceError::ParseError(path, msg) => Diagnostic {
                message: format!("failed to parse file: {msg}"),
                path: Some(path.to_string()),
                ..Default::default()
            },
            turbo_trace::TraceError::GlobError(err) => Diagnostic {
                message: format!("failed to glob files: {err}"),
                ..Default::default()
            },
            turbo_trace::TraceError::InvalidTraceGlob(_) => Diagnostic {
                message,
                ..Default::default()
            },
            turbo_trace::TraceError::TaskJoinError(_) => Diagnostic {
                message,
                ..Default::default()
            },
            turbo_trace::TraceError::Resolve {
                span,
                text,
                file_path,
                reason,
                ..
            } => {
                let import = span_snippet(&text, &span);

                Diagnostic {
                    message,
                    import,
                    reason: Some(reason.to_string()),
                    path: Some(file_path),
                    start: Some(span.offset()),
                    end: Some(span.offset() + span.len()),
                }
            }
        }
    }
}

#[derive(SimpleObject)]
struct TraceResult {
    files: Array<File>,
    errors: Array<Diagnostic>,
}

impl TraceResult {
    fn new(
        result: turbo_trace::TraceResult,
        run: Arc<dyn QueryRun>,
        include_errors: bool,
    ) -> Result<Self, Error> {
        let mut files = result
            .files
            .into_iter()
            .map(|(path, file)| Ok(File::new(run.clone(), path)?.with_ast(file.ast)))
            .collect::<Result<Vec<_>, Error>>()?;
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let errors = if include_errors {
            result.errors.into_iter().map(Diagnostic::from).collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            files: Array::from(files),
            errors: Array::from(errors),
        })
    }
}

/// The type of imports to trace.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Enum)]
pub enum ImportType {
    /// Trace all imports.
    All,
    /// Trace only `import type` imports
    Types,
    /// Trace only `import` imports and not `import type` imports
    Values,
}

impl From<ImportType> for turbo_trace::ImportTraceType {
    fn from(import_type: ImportType) -> Self {
        match import_type {
            ImportType::All => turbo_trace::ImportTraceType::All,
            ImportType::Types => turbo_trace::ImportTraceType::Types,
            ImportType::Values => turbo_trace::ImportTraceType::Values,
        }
    }
}

#[Object]
impl File {
    async fn contents(&self) -> Result<String, Error> {
        let contents = self.path.read_to_string()?;
        Ok(contents)
    }

    async fn path(&self) -> Result<String, Error> {
        Ok(self
            .run
            .repo_context()
            .repo_root
            .anchor(&self.path)
            .map(|path| path.to_string())?)
    }

    async fn absolute_path(&self) -> Result<String, Error> {
        Ok(self.path.to_string())
    }

    async fn dependencies(
        &self,
        ctx: &async_graphql::Context<'_>,
        depth: Option<usize>,
        ts_config: Option<String>,
        import_type: Option<ImportType>,
        emit_errors: Option<bool>,
    ) -> Result<TraceResult, Error> {
        let mut tracer = Tracer::new(
            self.run.repo_context().repo_root.clone(),
            vec![self.path.clone()],
            ts_config.map(Utf8PathBuf::from),
        );

        // Only serialize every traced file's AST when the query actually
        // selects it; path-only selections skip the most expensive part of
        // tracing entirely.
        tracer.set_include_ast(
            ctx.look_ahead()
                .field("files")
                .field("items")
                .field("ast")
                .exists(),
        );

        if let Some(import_type) = import_type {
            tracer.set_import_type(import_type.into());
        }

        // A trace can report an error per unresolved import, and every error
        // costs a diagnostic of its own; a selection that does not ask for
        // them skips building them.
        let include_errors = ctx.look_ahead().field("errors").exists();

        let mut result = tracer.trace(depth).await;
        if emit_errors.unwrap_or(true) {
            result.emit_errors();
        }
        result.files.remove(&self.path);
        TraceResult::new(result, self.run.clone(), include_errors)
    }

    async fn dependents(
        &self,
        ctx: &async_graphql::Context<'_>,
        ts_config: Option<String>,
        import_type: Option<ImportType>,
    ) -> Result<TraceResult, Error> {
        let mut tracer = Tracer::new(
            self.run.repo_context().repo_root.clone(),
            vec![self.path.clone()],
            ts_config.map(Utf8PathBuf::from),
        );

        // Reverse tracing parses every candidate file; only pay for AST
        // serialization when the selection asks for it.
        tracer.set_include_ast(
            ctx.look_ahead()
                .field("files")
                .field("items")
                .field("ast")
                .exists(),
        );

        if let Some(import_type) = import_type {
            tracer.set_import_type(import_type.into());
        }

        let include_errors = ctx.look_ahead().field("errors").exists();

        let mut result = tracer.reverse_trace().await;
        result.emit_errors();
        result.files.remove(&self.path);
        TraceResult::new(result, self.run.clone(), include_errors)
    }

    async fn ast(&self) -> Option<serde_json::Value> {
        if let Some(ast) = &self.ast {
            Some(ast.clone())
        } else {
            self.parse_file().ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use turbo_trace::Tracer;
    use turbopath::AbsoluteSystemPath;

    use super::Diagnostic;

    /// One line holding `imports` unresolved side-effect imports, and no other
    /// source.
    fn one_line_of_imports(imports: usize) -> String {
        (0..imports)
            .map(|import| format!("import \"./missing-{import}\";"))
            .collect()
    }

    #[tokio::test]
    async fn unresolved_imports_retain_their_own_snippet_and_not_their_line() {
        let tmp = tempfile::tempdir().unwrap();
        let source = one_line_of_imports(200);
        let file = tmp.path().join("index.js");
        std::fs::write(&file, &source).unwrap();

        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let path = AbsoluteSystemPath::from_std_path(&file).unwrap().to_owned();
        let tracer = Tracer::new(root.to_owned(), vec![path], None);
        let result = tracer.trace(None).await;
        assert_eq!(result.errors.len(), 200);

        let retained: usize = result
            .errors
            .into_iter()
            .map(|error| {
                Diagnostic::from(error)
                    .import
                    .map_or(0, |import| import.len())
            })
            .sum();

        assert!(
            retained < 2 * source.len(),
            "diagnostics retained {retained} snippet bytes for a {} byte file",
            source.len()
        );
    }

    #[tokio::test]
    async fn a_require_diagnostic_names_the_specifier_it_could_not_resolve() {
        let tmp = tempfile::tempdir().unwrap();
        let source = "const missing = require(\"./missing\");\n";
        let file = tmp.path().join("index.js");
        std::fs::write(&file, source).unwrap();

        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let path = AbsoluteSystemPath::from_std_path(&file).unwrap().to_owned();
        let tracer = Tracer::new(root.to_owned(), vec![path], None);
        let result = tracer.trace(None).await;

        let diagnostics: Vec<_> = result.errors.into_iter().map(Diagnostic::from).collect();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].import.as_deref(), Some("\"./missing\""));
        assert_eq!(
            &source[diagnostics[0].start.unwrap()..diagnostics[0].end.unwrap()],
            "\"./missing\""
        );
    }
}
