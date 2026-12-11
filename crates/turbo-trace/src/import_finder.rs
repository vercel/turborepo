use oxc_ast::ast::{Argument, Expression, Statement};
use oxc_span::Span;
use oxc_syntax::module_record::ModuleRecord;

use crate::tracer::ImportTraceType;

/// How a source file imports a module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImportKind {
    StaticValue,
    DynamicValue,
    Require,
    TypeOnly,
}

impl ImportKind {
    pub fn is_type_only(self) -> bool {
        self == Self::TypeOnly
    }

    pub fn is_value(self) -> bool {
        !self.is_type_only()
    }
}

pub struct ImportResult {
    pub specifier: String,
    /// Span of the specifier string (for error reporting).
    pub span: Span,
    /// Span of the entire import/require statement (for comment detection).
    #[allow(dead_code)]
    pub statement_span: Span,
    pub import_kind: ImportKind,
}

/// Extract imports from a parsed oxc module.
///
/// Uses `ModuleRecord` for ES import/export declarations (which covers
/// `import`, `export { } from`, and `export * from`), and manually walks
/// statements for CommonJS `require()` calls.
pub fn find_imports(
    module_record: &ModuleRecord,
    statements: &[Statement],
    import_trace_type: ImportTraceType,
) -> Vec<ImportResult> {
    let mut results = Vec::new();

    for (specifier, requested_modules) in &module_record.requested_modules {
        let specifier_str: String = specifier.to_string();
        for requested in requested_modules {
            let import_kind = if requested.is_type {
                ImportKind::TypeOnly
            } else {
                ImportKind::StaticValue
            };

            let should_include = match import_trace_type {
                ImportTraceType::All => true,
                ImportTraceType::Types => import_kind.is_type_only(),
                ImportTraceType::Values => import_kind.is_value(),
            };

            if should_include {
                results.push(ImportResult {
                    specifier: specifier_str.clone(),
                    span: requested.span,
                    statement_span: requested.statement_span,
                    import_kind,
                });
            }
        }
    }

    find_require_calls(statements, &mut results);

    results
}

/// Recursively walk statements looking for `const foo = require("./bar")`
/// patterns.
fn find_require_calls(statements: &[Statement], results: &mut Vec<ImportResult>) {
    for stmt in statements {
        match stmt {
            Statement::VariableDeclaration(var_decl) => {
                for decl in &var_decl.declarations {
                    let Some(init) = &decl.init else {
                        continue;
                    };
                    let Expression::CallExpression(call_expr) = init else {
                        continue;
                    };
                    let Expression::Identifier(callee) = &call_expr.callee else {
                        continue;
                    };
                    if callee.name != "require" {
                        continue;
                    }
                    let Some(first_arg) = call_expr.arguments.first() else {
                        continue;
                    };
                    let Argument::StringLiteral(lit) = first_arg else {
                        continue;
                    };
                    results.push(ImportResult {
                        specifier: lit.value.display().to_string(),
                        span: callee.span,
                        statement_span: var_decl.span,
                        import_kind: ImportKind::Require,
                    });
                }
            }
            Statement::BlockStatement(block) => {
                find_require_calls(&block.body, results);
            }
            Statement::IfStatement(if_stmt) => {
                find_require_calls(std::slice::from_ref(&if_stmt.consequent), results);
                if let Some(alt) = &if_stmt.alternate {
                    find_require_calls(std::slice::from_ref(alt), results);
                }
            }
            Statement::TryStatement(try_stmt) => {
                find_require_calls(&try_stmt.block.body, results);
                if let Some(handler) = &try_stmt.handler {
                    find_require_calls(&handler.body.body, results);
                }
                if let Some(finalizer) = &try_stmt.finalizer {
                    find_require_calls(&finalizer.body, results);
                }
            }
            Statement::ForStatement(for_stmt) => {
                find_require_calls(std::slice::from_ref(&for_stmt.body), results);
            }
            Statement::ForInStatement(for_in) => {
                find_require_calls(std::slice::from_ref(&for_in.body), results);
            }
            Statement::ForOfStatement(for_of) => {
                find_require_calls(std::slice::from_ref(&for_of.body), results);
            }
            Statement::WhileStatement(while_stmt) => {
                find_require_calls(std::slice::from_ref(&while_stmt.body), results);
            }
            Statement::DoWhileStatement(do_while) => {
                find_require_calls(std::slice::from_ref(&do_while.body), results);
            }
            Statement::SwitchStatement(switch) => {
                for case in &switch.cases {
                    find_require_calls(&case.consequent, results);
                }
            }
            Statement::LabeledStatement(labeled) => {
                find_require_calls(std::slice::from_ref(&labeled.body), results);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    use super::*;

    #[test]
    fn classifies_imports_in_each_trace_mode() {
        let allocator = Allocator::default();
        let source = "import 'value'; import type { T } from 'types'; const c = require('cjs');";
        let parsed = Parser::new(&allocator, source, SourceType::ts()).parse();
        let imports = |mode| {
            let mut found: Vec<_> = find_imports(&parsed.module_record, &parsed.program.body, mode)
                .into_iter()
                .map(|import| (import.specifier, import.import_kind))
                .collect();
            found.sort_by(|a, b| a.0.cmp(&b.0));
            found
        };
        let require = ("cjs".to_string(), ImportKind::Require);
        let types = ("types".to_string(), ImportKind::TypeOnly);
        let value = ("value".to_string(), ImportKind::StaticValue);

        assert_eq!(
            imports(ImportTraceType::All),
            [require.clone(), types.clone(), value.clone()]
        );
        assert_eq!(imports(ImportTraceType::Values), [require.clone(), value]);
        assert_eq!(imports(ImportTraceType::Types), [require, types]);
    }
}
