//! `affected`: erased-equal changes (`turborepo_trace_graph::barrel::erase`).
//!
//! [`erased_equal`] decides whether the base and head versions of a modified JS
//! or TS file produce the same runtime JavaScript, so that a test run by a
//! per-file transpiler cannot observe the change by loading the file as a
//! module. A raw-source import (`?raw`, a raw loader) reads the bytes, comments
//! included. That edge is not a module load. The graph classifies it
//! (`turborepo_trace_graph::barrel::erase`). Both
//! versions are reduced to a [`Canonical`] form and compared; anything that
//! cannot be reduced counts as a change.
//!
//! # The canonical form
//!
//! 1. **Parse** with oxc (parser plus semantic syntax checks). A version with
//!    syntax or early errors, or Flow syntax, has no canonical form: a syntax
//!    error breaks every test that loads the file.
//! 2. **Erase** ([`Mode::Erased`]): encode the runtime JavaScript AST as a
//!    canonical structural string, skipping TypeScript-only syntax:
//!    - `only_remove_type_imports`: imports are kept unless they are `import
//!      type` (the `verbatimModuleSyntax` reading). Whether another transpiler
//!      also drops an import whose bindings are unused or only used as types
//!      depends on the value references to those bindings, and the printed code
//!      contains every value reference, so equal prints imply equal decisions
//!      under either setting;
//!    - class fields without initializer are kept (`x: number;` prints as
//!      `x;`): equal prints mean equal field lists, whatever
//!      `useDefineForClassFields` says;
//!    - no JSX transform, no downleveling, no enum inlining: JSX, enums (as
//!      their runtime object), namespaces with values and parameter properties
//!      all stay in the print.
//! 3. **Marks**: facts the print does not carry are compared next to it:
//!    - how each import or re-export without value specifiers was written
//!      (`import 'x'`, `import {} from 'x'`, `import {type A} from 'x'`):
//!      transpilers disagree on which of these load `x`;
//!    - the names bound by ambient declarations (`declare const x`, `declare
//!      module`, `declare global`): they emit nothing, but can shadow an import
//!      and so change which imports count as used;
//!    - `const` and `declare` on enums (inlined or not by some transpilers);
//!    - directive comments: JSX pragmas, `@jest-environment` and friends, Flow
//!      pragmas, coverage and bundler annotations, `sourceMappingURL`,
//!      triple-slash references. All other comments are trivia.
//! 4. **No erasure** ([`Mode::Raw`]) for files where types have runtime meaning
//!    that depends on configuration that is not read: any decorator
//!    (`emitDecoratorMetadata` / SWC `decoratorMetadata` emit the *types* of
//!    decorated members), `import x = require()`, `export =` and `export as
//!    namespace`. Such a file is only equal when both versions have the same
//!    tokens and the same line breaks between them (comments and blank lines
//!    may differ).
//! 5. **Declaration files** ([`Mode::Declaration`]): a `.d.ts` file has no
//!    runtime code at all; two versions that parse are equal.
//!
//! # What this assumes
//!
//! - The runner transpiles each file on its own
//!   (`turborepo_trace_graph::barrel::Runner`), and its transform does not
//!   derive runtime code from type annotations other than decorator metadata.
//! - Tests don't observe source positions or comments of other modules (line
//!   numbers in stack traces, `Function.prototype.toString()` of a function
//!   with comments).

use std::fmt::Write as _;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{ScopeFlags, Scoping, SemanticBuilder};
use oxc_span::SourceType;
use turborepo_trace_lang_js::{
    Dialect,
    lexer::{Lexer, TokKind},
};

/// How a version was reduced.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// TypeScript syntax erased from the canonical runtime AST.
    Erased,
    /// Tokens and line breaks (types have runtime meaning here).
    Raw,
    /// A declaration file: no runtime code.
    Declaration,
}

/// The runtime-relevant content of one version of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Canonical {
    /// How it was reduced.
    pub mode: Mode,
    /// The canonical code.
    pub code: String,
    /// Facts the code does not carry (see the module documentation), in source
    /// order.
    pub marks: Vec<String>,
    /// Directive comments, in source order.
    pub directives: Vec<String>,
}

pub(crate) use turborepo_trace_lang_js::symbols::DIRECTIVES;

/// What the pre-transform scan collects.
#[derive(Default)]
struct Scan {
    /// A construct whose runtime meaning depends on types or configuration.
    hard: bool,
    marks: Vec<String>,
    /// Depth of ambient declarations being walked.
    ambient: u32,
}

impl Scan {
    fn in_ambient(&mut self, f: impl FnOnce(&mut Self)) {
        self.ambient += 1;
        f(self);
        self.ambient -= 1;
    }
}

impl<'a> Visit<'a> for Scan {
    fn visit_decorator(&mut self, _it: &Decorator<'a>) {
        self.hard = true;
    }

    fn visit_ts_import_equals_declaration(&mut self, _it: &TSImportEqualsDeclaration<'a>) {
        self.hard = true;
    }

    fn visit_ts_export_assignment(&mut self, _it: &TSExportAssignment<'a>) {
        self.hard = true;
    }

    fn visit_ts_namespace_export_declaration(&mut self, _it: &TSNamespaceExportDeclaration<'a>) {
        self.hard = true;
    }

    // Type declarations bind no values and contain nothing the scan looks for.
    fn visit_ts_interface_declaration(&mut self, _it: &TSInterfaceDeclaration<'a>) {}

    fn visit_ts_type_alias_declaration(&mut self, _it: &TSTypeAliasDeclaration<'a>) {}

    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        if self.ambient > 0 {
            self.marks.push(format!("ambient {}", it.name));
        }
    }

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        if it.declare {
            self.in_ambient(|s| walk::walk_variable_declaration(s, it));
        } else {
            walk::walk_variable_declaration(self, it);
        }
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if it.declare {
            self.in_ambient(|s| walk::walk_function(s, it, flags));
        } else {
            walk::walk_function(self, it, flags);
        }
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        if it.declare {
            self.in_ambient(|s| walk::walk_class(s, it));
        } else {
            walk::walk_class(self, it);
        }
    }

    fn visit_ts_enum_declaration(&mut self, it: &TSEnumDeclaration<'a>) {
        self.marks.push(format!(
            "enum{}{} {}",
            if it.r#const { " const" } else { "" },
            if it.declare { " declare" } else { "" },
            it.id.name
        ));
        if it.declare {
            self.in_ambient(|s| walk::walk_ts_enum_declaration(s, it));
        } else {
            walk::walk_ts_enum_declaration(self, it);
        }
    }

    fn visit_ts_namespace_declaration(&mut self, it: &TSNamespaceDeclaration<'a>) {
        if it.declare {
            self.in_ambient(|s| walk::walk_ts_namespace_declaration(s, it));
        } else {
            walk::walk_ts_namespace_declaration(self, it);
        }
    }

    fn visit_ts_external_module_declaration(&mut self, it: &TSExternalModuleDeclaration<'a>) {
        self.marks.push(format!("ambient module {:?}", it.id.value));
        self.in_ambient(|s| walk::walk_ts_external_module_declaration(s, it));
    }

    fn visit_ts_global_declaration(&mut self, it: &TSGlobalDeclaration<'a>) {
        self.in_ambient(|s| walk::walk_ts_global_declaration(s, it));
    }

    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        if it.import_kind == ImportOrExportKind::Type {
            return;
        }
        let form = match &it.specifiers {
            None => Some("bare"),
            Some(s) if s.is_empty() => Some("empty"),
            Some(s)
                if s.iter().all(|x| {
                    matches!(x, ImportDeclarationSpecifier::ImportSpecifier(i)
                        if i.import_kind == ImportOrExportKind::Type)
                }) =>
            {
                Some("types")
            }
            Some(_) => None,
        };
        if let Some(form) = form {
            self.marks
                .push(format!("import {form} {:?}", it.source.value));
        }
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        if it.export_kind == ImportOrExportKind::Type {
            return;
        }
        let form = if it.specifiers.is_empty() {
            Some("empty")
        } else if it
            .specifiers
            .iter()
            .all(|x| x.export_kind == ImportOrExportKind::Type)
        {
            Some("types")
        } else {
            None
        };
        if let Some(form) = form {
            self.marks
                .push(format!("export {form} {:?}", it.source.value));
        }
    }
}

/// A canonical structural encoding of the runtime JavaScript AST.
struct Encode<'s> {
    out: String,
    scoping: &'s Scoping,
}

impl<'s> Encode<'s> {
    fn begin(&mut self, tag: &str) {
        self.out.push('(');
        self.out.push_str(tag);
    }

    fn end(&mut self) {
        self.out.push(')');
    }

    fn word(&mut self, word: &str) {
        self.out.push(' ');
        self.out.push_str(word);
    }

    fn text(&mut self, text: &str) {
        self.out.push(' ');
        let _ = write!(self.out, "{text:?}");
    }

    fn string_value<T: std::fmt::Debug>(&mut self, value: T) {
        self.out.push(' ');
        let _ = write!(self.out, "{value:?}");
    }

    fn program(&mut self, program: &Program<'_>) {
        self.begin("program");
        if let Some(hashbang) = &program.hashbang {
            self.begin("hashbang");
            self.text(hashbang.value.as_str());
            self.end();
        }
        for directive in &program.directives {
            self.directive(directive);
        }
        let mut emitted_module = false;
        let mut dropped_module = false;
        for stmt in &program.body {
            if let Some(module) = stmt.as_module_declaration() {
                if self.module_declaration(module) {
                    emitted_module = true;
                } else {
                    dropped_module = true;
                }
            } else {
                self.statement(stmt);
            }
        }
        if dropped_module && !emitted_module {
            self.begin("export-empty");
            self.end();
        }
        self.end();
    }

    fn directive(&mut self, directive: &Directive<'_>) {
        self.begin("directive");
        self.string_value(directive.expression.value);
        self.end();
    }

    fn statement(&mut self, stmt: &Statement<'_>) {
        if let Some(decl) = stmt.as_declaration() {
            let _ = self.declaration(decl);
            return;
        }
        if let Some(module) = stmt.as_module_declaration() {
            let _ = self.module_declaration(module);
            return;
        }
        match stmt {
            Statement::BlockStatement(block) => self.block(block),
            Statement::BreakStatement(stmt) => {
                self.begin("break");
                if let Some(label) = &stmt.label {
                    self.text(label.name.as_str());
                }
                self.end();
            }
            Statement::ContinueStatement(stmt) => {
                self.begin("continue");
                if let Some(label) = &stmt.label {
                    self.text(label.name.as_str());
                }
                self.end();
            }
            Statement::DebuggerStatement(_) => {
                self.begin("debugger");
                self.end();
            }
            Statement::DoWhileStatement(stmt) => {
                self.begin("do-while");
                self.statement(&stmt.body);
                self.expression(&stmt.test);
                self.end();
            }
            Statement::EmptyStatement(_) => {
                self.begin("empty");
                self.end();
            }
            Statement::ExpressionStatement(stmt) => {
                self.begin("expr-stmt");
                self.expression(&stmt.expression);
                self.end();
            }
            Statement::ForInStatement(stmt) => {
                self.begin("for-in");
                self.for_statement_left(&stmt.left);
                self.expression(&stmt.right);
                self.statement(&stmt.body);
                self.end();
            }
            Statement::ForOfStatement(stmt) => {
                self.begin("for-of");
                if stmt.r#await {
                    self.word("await");
                }
                self.for_statement_left(&stmt.left);
                self.expression(&stmt.right);
                self.statement(&stmt.body);
                self.end();
            }
            Statement::ForStatement(stmt) => {
                self.begin("for");
                if let Some(init) = &stmt.init {
                    self.for_statement_init(init);
                }
                if let Some(test) = &stmt.test {
                    self.expression(test);
                }
                if let Some(update) = &stmt.update {
                    self.expression(update);
                }
                self.statement(&stmt.body);
                self.end();
            }
            Statement::IfStatement(stmt) => {
                self.begin("if");
                self.expression(&stmt.test);
                self.statement(&stmt.consequent);
                if let Some(alternate) = &stmt.alternate {
                    self.begin("else");
                    self.statement(alternate);
                    self.end();
                }
                self.end();
            }
            Statement::LabeledStatement(stmt) => {
                self.begin("labeled");
                self.text(stmt.label.name.as_str());
                self.statement(&stmt.body);
                self.end();
            }
            Statement::ReturnStatement(stmt) => {
                self.begin("return");
                if let Some(argument) = &stmt.argument {
                    self.expression(argument);
                }
                self.end();
            }
            Statement::SwitchStatement(stmt) => {
                self.begin("switch");
                self.expression(&stmt.discriminant);
                for case in &stmt.cases {
                    self.begin("case");
                    if let Some(test) = &case.test {
                        self.expression(test);
                    } else {
                        self.word("default");
                    }
                    for consequent in &case.consequent {
                        self.statement(consequent);
                    }
                    self.end();
                }
                self.end();
            }
            Statement::ThrowStatement(stmt) => {
                self.begin("throw");
                self.expression(&stmt.argument);
                self.end();
            }
            Statement::TryStatement(stmt) => {
                self.begin("try");
                self.block(&stmt.block);
                if let Some(handler) = &stmt.handler {
                    self.begin("catch");
                    if let Some(param) = &handler.param {
                        self.binding_pattern(&param.pattern);
                    }
                    self.block(&handler.body);
                    self.end();
                }
                if let Some(finalizer) = &stmt.finalizer {
                    self.begin("finally");
                    self.block(finalizer);
                    self.end();
                }
                self.end();
            }
            Statement::WhileStatement(stmt) => {
                self.begin("while");
                self.expression(&stmt.test);
                self.statement(&stmt.body);
                self.end();
            }
            Statement::WithStatement(stmt) => {
                self.begin("with");
                self.expression(&stmt.object);
                self.statement(&stmt.body);
                self.end();
            }
            _ => {}
        }
    }

    fn block(&mut self, block: &BlockStatement<'_>) {
        self.begin("block");
        for stmt in &block.body {
            self.statement(stmt);
        }
        self.end();
    }

    fn function_body(&mut self, body: &FunctionBody<'_>) {
        self.begin("block");
        for directive in &body.directives {
            self.directive(directive);
        }
        for stmt in &body.statements {
            self.statement(stmt);
        }
        self.end();
    }

    fn declaration(&mut self, decl: &Declaration<'_>) -> bool {
        match decl {
            Declaration::VariableDeclaration(decl) => {
                if decl.declare {
                    return false;
                }
                self.variable_declaration(decl);
            }
            Declaration::FunctionDeclaration(function) => {
                if function.is_typescript_syntax() {
                    return false;
                }
                self.function(function);
            }
            Declaration::ClassDeclaration(class) => {
                if class.declare {
                    return false;
                }
                self.class(class);
            }
            Declaration::TSEnumDeclaration(decl) => {
                if decl.declare {
                    return false;
                }
                self.enum_declaration(decl);
            }
            Declaration::TSNamespaceDeclaration(decl) => {
                if self.is_type_only_namespace(decl) {
                    return false;
                }
                self.namespace(decl);
            }
            Declaration::TSTypeAliasDeclaration(_)
            | Declaration::TSInterfaceDeclaration(_)
            | Declaration::TSExternalModuleDeclaration(_)
            | Declaration::TSGlobalDeclaration(_)
            | Declaration::TSImportEqualsDeclaration(_) => return false,
        }
        true
    }

    fn variable_declaration(&mut self, decl: &VariableDeclaration<'_>) {
        self.begin("var");
        self.word(match decl.kind {
            VariableDeclarationKind::Var => "var",
            VariableDeclarationKind::Let => "let",
            VariableDeclarationKind::Const => "const",
            VariableDeclarationKind::Using => "using",
            VariableDeclarationKind::AwaitUsing => "await-using",
        });
        for declarator in &decl.declarations {
            self.begin("declarator");
            self.binding_pattern(&declarator.id);
            if let Some(init) = &declarator.init {
                self.expression(init);
            }
            self.end();
        }
        self.end();
    }

    fn function(&mut self, function: &Function<'_>) {
        self.begin(if function.is_expression() {
            "function-expr"
        } else {
            "function-decl"
        });
        if function.r#async {
            self.word("async");
        }
        if function.generator {
            self.word("generator");
        }
        if let Some(id) = &function.id {
            self.binding_identifier(id);
        }
        self.parameters(&function.params);
        if let Some(body) = &function.body {
            self.function_body(body);
        } else {
            self.begin("no-body");
            self.end();
        }
        self.end();
    }

    fn parameters(&mut self, params: &FormalParameters<'_>) {
        self.begin("params");
        for param in &params.items {
            self.begin("param");
            if param.has_modifier() {
                self.word("property");
            }
            self.binding_pattern(&param.pattern);
            if let Some(init) = &param.initializer {
                self.begin("default");
                self.expression(init);
                self.end();
            }
            self.end();
        }
        if let Some(rest) = &params.rest {
            self.begin("rest");
            self.binding_pattern(&rest.rest.argument);
            self.end();
        }
        self.end();
    }

    fn binding_identifier(&mut self, id: &BindingIdentifier<'_>) {
        self.begin("bind");
        self.text(id.name.as_str());
        self.end();
    }

    fn binding_pattern(&mut self, pattern: &BindingPattern<'_>) {
        match pattern {
            BindingPattern::BindingIdentifier(id) => self.binding_identifier(id),
            BindingPattern::ObjectPattern(pattern) => {
                self.begin("object-pattern");
                for property in &pattern.properties {
                    self.begin("property");
                    self.property_key(&property.key);
                    self.binding_pattern(&property.value);
                    self.end();
                }
                if let Some(rest) = &pattern.rest {
                    self.begin("rest");
                    self.binding_pattern(&rest.argument);
                    self.end();
                }
                self.end();
            }
            BindingPattern::ArrayPattern(pattern) => {
                self.begin("array-pattern");
                for element in &pattern.elements {
                    if let Some(element) = element {
                        self.binding_pattern(element);
                    } else {
                        self.begin("hole");
                        self.end();
                    }
                }
                if let Some(rest) = &pattern.rest {
                    self.begin("rest");
                    self.binding_pattern(&rest.argument);
                    self.end();
                }
                self.end();
            }
            BindingPattern::AssignmentPattern(pattern) => {
                self.begin("default");
                self.binding_pattern(&pattern.left);
                self.expression(&pattern.right);
                self.end();
            }
        }
    }

    fn class(&mut self, class: &Class<'_>) {
        self.begin("class");
        if let Some(id) = &class.id {
            self.binding_identifier(id);
        }
        if let Some(heritage) = &class.heritage {
            self.begin("extends");
            self.expression(&heritage.expression);
            self.end();
        }
        self.begin("class-body");
        for element in &class.body.body {
            match element {
                ClassElement::StaticBlock(block) => {
                    self.begin("static-block");
                    for stmt in &block.body {
                        self.statement(stmt);
                    }
                    self.end();
                }
                ClassElement::MethodDefinition(method) => {
                    if method.r#type.is_abstract() || method.value.is_typescript_syntax() {
                        continue;
                    }
                    self.begin("method");
                    if method.r#static {
                        self.word("static");
                    }
                    self.word(match method.kind {
                        MethodDefinitionKind::Constructor => "constructor",
                        MethodDefinitionKind::Method => "method",
                        MethodDefinitionKind::Get => "get",
                        MethodDefinitionKind::Set => "set",
                    });
                    self.property_key(&method.key);
                    self.function(&method.value);
                    self.end();
                }
                ClassElement::PropertyDefinition(property) => {
                    if property.r#type == PropertyDefinitionType::TSAbstractPropertyDefinition
                        || property.declare
                    {
                        continue;
                    }
                    self.begin("field");
                    if property.r#static {
                        self.word("static");
                    }
                    self.property_key(&property.key);
                    if let Some(value) = &property.value {
                        self.expression(value);
                    }
                    self.end();
                }
                ClassElement::AccessorProperty(property) => {
                    if property.r#type.is_abstract() {
                        continue;
                    }
                    self.begin("accessor");
                    if property.r#static {
                        self.word("static");
                    }
                    self.property_key(&property.key);
                    if let Some(value) = &property.value {
                        self.expression(value);
                    }
                    self.end();
                }
                ClassElement::TSIndexSignature(_) => {}
            }
        }
        self.end();
        self.end();
    }

    fn enum_declaration(&mut self, decl: &TSEnumDeclaration<'_>) {
        self.begin(if decl.r#const { "const-enum" } else { "enum" });
        self.binding_identifier(&decl.id);
        self.begin("enum-body");
        for member in &decl.body.members {
            self.begin("member");
            match &member.id {
                TSEnumMemberName::Identifier(id) => self.text(id.name.as_str()),
                TSEnumMemberName::String(lit) | TSEnumMemberName::ComputedString(lit) => {
                    self.string_value(lit.value);
                }
                TSEnumMemberName::ComputedTemplateString(template) => {
                    self.template_literal(template, false);
                }
            }
            if let Some(initializer) = &member.initializer {
                self.expression(initializer);
            }
            self.end();
        }
        self.end();
        self.end();
    }

    fn is_type_only_namespace(&self, decl: &TSNamespaceDeclaration<'_>) -> bool {
        decl.declare || self.scoping.symbol_flags(decl.id.symbol_id()).is_namespace_module()
    }

    fn namespace(&mut self, decl: &TSNamespaceDeclaration<'_>) {
        self.begin("namespace");
        self.binding_identifier(&decl.id);
        match &decl.body {
            TSNamespaceDeclarationBody::TSNamespaceDeclaration(inner) => {
                if !self.is_type_only_namespace(inner) {
                    self.namespace(inner);
                }
            }
            TSNamespaceDeclarationBody::TSModuleBlock(block) => {
                self.begin("block");
                for directive in &block.directives {
                    self.directive(directive);
                }
                for stmt in &block.body {
                    self.statement(stmt);
                }
                self.end();
            }
        }
        self.end();
    }

    fn expression(&mut self, expr: &Expression<'_>) {
        match expr {
            Expression::ParenthesizedExpression(expr) => self.expression(&expr.expression),
            Expression::TSAsExpression(expr) => self.expression(&expr.expression),
            Expression::TSSatisfiesExpression(expr) => self.expression(&expr.expression),
            Expression::TSTypeAssertion(expr) => self.expression(&expr.expression),
            Expression::TSNonNullExpression(expr) => self.expression(&expr.expression),
            Expression::TSInstantiationExpression(expr) => self.expression(&expr.expression),
            Expression::BooleanLiteral(literal) => {
                self.begin("bool");
                self.word(if literal.value { "true" } else { "false" });
                self.end();
            }
            Expression::NullLiteral(_) => {
                self.begin("null");
                self.end();
            }
            Expression::NumericLiteral(literal) => {
                self.begin("number");
                let _ = write!(self.out, " {:x}", literal.value.to_bits());
                self.end();
            }
            Expression::BigIntLiteral(literal) => {
                self.begin("bigint");
                self.text(literal.value.as_str());
                self.end();
            }
            Expression::RegExpLiteral(literal) => {
                self.begin("regexp");
                let text = literal
                    .raw
                    .as_ref()
                    .map_or(literal.regex.pattern.text.as_str(), |raw| raw.as_str());
                self.text(text);
                let _ = write!(self.out, " {:x}", literal.regex.flags.bits());
                self.end();
            }
            Expression::StringLiteral(literal) => {
                self.begin("string");
                self.string_value(literal.value);
                self.end();
            }
            Expression::TemplateLiteral(template) => self.template_literal(template, false),
            Expression::Identifier(identifier) => {
                self.begin("identifier");
                self.text(identifier.name.as_str());
                self.end();
            }
            Expression::Super(_) => {
                self.begin("super");
                self.end();
            }
            Expression::ArrayExpression(array) => {
                self.begin("array");
                for element in &array.elements {
                    match element {
                        ArrayExpressionElement::SpreadElement(spread) => {
                            self.begin("spread");
                            self.expression(&spread.argument);
                            self.end();
                        }
                        ArrayExpressionElement::Elision(_) => {
                            self.begin("hole");
                            self.end();
                        }
                        _ => {
                            if let Some(expr) = element.as_expression() {
                                self.expression(expr);
                            }
                        }
                    }
                }
                self.end();
            }
            Expression::ArrowFunctionExpression(function) => {
                self.begin("arrow");
                if function.r#async {
                    self.word("async");
                }
                self.parameters(&function.params);
                match &function.body {
                    ArrowFunctionBody::FunctionBody(body) => self.function_body(body),
                    _ => {
                        if let Some(expr) = function.body.as_expression() {
                            self.expression(expr);
                        }
                    }
                }
                self.end();
            }
            Expression::AssignmentExpression(expr) => {
                self.begin("assign");
                self.word(expr.operator.as_str());
                self.assignment_target(&expr.left);
                self.expression(&expr.right);
                self.end();
            }
            Expression::AwaitExpression(expr) => {
                self.begin("await");
                self.expression(&expr.argument);
                self.end();
            }
            Expression::BinaryExpression(expr) => {
                self.begin("binary");
                self.word(expr.operator.as_str());
                self.expression(&expr.left);
                self.expression(&expr.right);
                self.end();
            }
            Expression::CallExpression(call) => self.call_expression(call),
            Expression::ChainExpression(chain) => {
                self.begin("chain");
                self.chain_element(&chain.expression);
                self.end();
            }
            Expression::ClassExpression(class) => self.class(class),
            Expression::ConditionalExpression(expr) => {
                self.begin("conditional");
                self.expression(&expr.test);
                self.expression(&expr.consequent);
                self.expression(&expr.alternate);
                self.end();
            }
            Expression::FunctionExpression(function) => self.function(function),
            Expression::ImportExpression(expr) => {
                self.begin("import");
                self.expression(&expr.source);
                if let Some(options) = &expr.options {
                    self.begin("options");
                    self.expression(options);
                    self.end();
                }
                if let Some(phase) = &expr.phase {
                    self.word(match phase {
                        ImportPhase::Source => "source",
                        ImportPhase::Defer => "defer",
                    });
                }
                self.end();
            }
            Expression::LogicalExpression(expr) => {
                self.begin("logical");
                self.word(expr.operator.as_str());
                self.expression(&expr.left);
                self.expression(&expr.right);
                self.end();
            }
            Expression::NewExpression(expr) => {
                self.begin("new");
                self.expression(&expr.callee);
                self.arguments(&expr.arguments);
                self.end();
            }
            Expression::ObjectExpression(object) => {
                self.begin("object");
                for property in &object.properties {
                    match property {
                        ObjectPropertyKind::ObjectProperty(property) => {
                            self.begin("property");
                            self.word(match property.kind {
                                PropertyKind::Init => "init",
                                PropertyKind::Get => "get",
                                PropertyKind::Set => "set",
                            });
                            if property.method {
                                self.word("method");
                            }
                            self.property_key(&property.key);
                            self.expression(&property.value);
                            self.end();
                        }
                        ObjectPropertyKind::SpreadProperty(spread) => {
                            self.begin("spread");
                            self.expression(&spread.argument);
                            self.end();
                        }
                    }
                }
                self.end();
            }
            Expression::SequenceExpression(expr) => {
                self.begin("sequence");
                for expression in &expr.expressions {
                    self.expression(expression);
                }
                self.end();
            }
            Expression::TaggedTemplateExpression(expr) => {
                self.begin("tagged-template");
                self.expression(&expr.tag);
                self.template_literal(&expr.quasi, true);
                self.end();
            }
            Expression::ThisExpression(_) => {
                self.begin("this");
                self.end();
            }
            Expression::UnaryExpression(expr) => {
                self.begin("unary");
                self.word(expr.operator.as_str());
                self.expression(&expr.argument);
                self.end();
            }
            Expression::UpdateExpression(expr) => {
                self.begin("update");
                self.word(expr.operator.as_str());
                if expr.prefix {
                    self.word("prefix");
                }
                self.simple_assignment_target(&expr.argument);
                self.end();
            }
            Expression::YieldExpression(expr) => {
                self.begin("yield");
                if expr.delegate {
                    self.word("delegate");
                }
                if let Some(argument) = &expr.argument {
                    self.expression(argument);
                }
                self.end();
            }
            Expression::PrivateInExpression(expr) => {
                self.begin("private-in");
                self.text(expr.left.name.as_str());
                self.expression(&expr.right);
                self.end();
            }
            Expression::ImportMeta(_) => {
                self.begin("import-meta");
                self.end();
            }
            Expression::NewTarget(_) => {
                self.begin("new-target");
                self.end();
            }
            Expression::JSXElement(element) => self.jsx_element(element),
            Expression::JSXFragment(fragment) => self.jsx_fragment(fragment),
            Expression::V8IntrinsicExpression(expr) => {
                self.begin("v8-intrinsic");
                self.text(expr.name.name.as_str());
                self.arguments(&expr.arguments);
                self.end();
            }
            Expression::ComputedMemberExpression(expr) => self.computed_member(expr),
            Expression::StaticMemberExpression(expr) => self.static_member(expr),
            Expression::PrivateFieldExpression(expr) => self.private_field(expr),
        }
    }

    fn call_expression(&mut self, call: &CallExpression<'_>) {
        self.begin("call");
        if call.optional {
            self.word("optional");
        }
        self.expression(&call.callee);
        self.arguments(&call.arguments);
        self.end();
    }

    fn arguments(&mut self, arguments: &[Argument<'_>]) {
        self.begin("arguments");
        for argument in arguments {
            if let Argument::SpreadElement(spread) = argument {
                self.begin("spread");
                self.expression(&spread.argument);
                self.end();
            } else if let Some(expr) = argument.as_expression() {
                self.expression(expr);
            }
        }
        self.end();
    }

    fn chain_element(&mut self, element: &ChainElement<'_>) {
        match element {
            ChainElement::CallExpression(call) => self.call_expression(call),
            ChainElement::TSNonNullExpression(expr) => self.expression(&expr.expression),
            ChainElement::ComputedMemberExpression(expr) => self.computed_member(expr),
            ChainElement::StaticMemberExpression(expr) => self.static_member(expr),
            ChainElement::PrivateFieldExpression(expr) => self.private_field(expr),
        }
    }

    fn computed_member(&mut self, member: &ComputedMemberExpression<'_>) {
        self.begin("computed-member");
        if member.optional {
            self.word("optional");
        }
        self.expression(&member.object);
        self.expression(&member.expression);
        self.end();
    }

    fn static_member(&mut self, member: &StaticMemberExpression<'_>) {
        self.begin("static-member");
        if member.optional {
            self.word("optional");
        }
        self.expression(&member.object);
        self.text(member.property.name.as_str());
        self.end();
    }

    fn private_field(&mut self, member: &PrivateFieldExpression<'_>) {
        self.begin("private-member");
        if member.optional {
            self.word("optional");
        }
        self.expression(&member.object);
        self.text(member.field.name.as_str());
        self.end();
    }

    fn template_literal(&mut self, template: &TemplateLiteral<'_>, tagged: bool) {
        self.begin("template");
        if tagged {
            self.word("tagged");
        }
        for (index, quasi) in template.quasis.iter().enumerate() {
            self.begin("quasi");
            if tagged {
                self.text(quasi.value.raw.as_str());
                if let Some(cooked) = quasi.value.cooked {
                    self.string_value(cooked);
                } else {
                    self.word("invalid");
                }
            } else if let Some(cooked) = quasi.value.cooked {
                self.string_value(cooked);
            } else {
                self.text(quasi.value.raw.as_str());
            }
            self.end();
            if let Some(expr) = template.expressions.get(index) {
                self.expression(expr);
            }
        }
        self.end();
    }

    fn property_key(&mut self, key: &PropertyKey<'_>) {
        if let PropertyKey::PrivateIdentifier(id) = key {
            self.begin("private-key");
            self.text(id.name.as_str());
            self.end();
            return;
        }
        if let Some(name) = key.static_name() {
            self.begin("key");
            self.string_value(name.as_js_str());
            self.end();
        } else if let Some(expr) = key.as_expression() {
            self.begin("computed-key");
            self.expression(expr);
            self.end();
        } else {
            self.begin("key");
            self.end();
        }
    }

    fn assignment_target(&mut self, target: &AssignmentTarget<'_>) {
        if let Some(pattern) = target.as_assignment_target_pattern() {
            match pattern {
                AssignmentTargetPattern::ArrayAssignmentTarget(array) => {
                    self.begin("array-target");
                    for element in &array.elements {
                        if let Some(element) = element {
                            self.assignment_target_maybe_default(element);
                        } else {
                            self.begin("hole");
                            self.end();
                        }
                    }
                    if let Some(rest) = &array.rest {
                        self.begin("rest");
                        self.assignment_target(&rest.target);
                        self.end();
                    }
                    self.end();
                }
                AssignmentTargetPattern::ObjectAssignmentTarget(object) => {
                    self.begin("object-target");
                    for property in &object.properties {
                        match property {
                            AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(property) => {
                                self.begin("property");
                                self.begin("key");
                                self.text(property.binding.name.as_str());
                                self.end();
                                self.begin("identifier");
                                self.text(property.binding.name.as_str());
                                self.end();
                                if let Some(init) = &property.init {
                                    self.begin("default");
                                    self.expression(init);
                                    self.end();
                                }
                                self.end();
                            }
                            AssignmentTargetProperty::AssignmentTargetPropertyProperty(property) => {
                                self.begin("property");
                                self.property_key(&property.name);
                                self.assignment_target_maybe_default(&property.binding);
                                self.end();
                            }
                        }
                    }
                    if let Some(rest) = &object.rest {
                        self.begin("rest");
                        self.assignment_target(&rest.target);
                        self.end();
                    }
                    self.end();
                }
            }
            return;
        }
        if let Some(simple) = target.as_simple_assignment_target() {
            self.simple_assignment_target(simple);
        }
    }

    fn assignment_target_maybe_default(&mut self, target: &AssignmentTargetMaybeDefault<'_>) {
        if let AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(default) = target {
            self.begin("default");
            self.assignment_target(&default.binding);
            self.expression(&default.init);
            self.end();
            return;
        }
        if let Some(target) = target.as_assignment_target() {
            self.assignment_target(target);
        }
    }

    fn simple_assignment_target(&mut self, target: &SimpleAssignmentTarget<'_>) {
        if let Some(expr) = target.get_expression() {
            self.expression(expr);
            return;
        }
        match target {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                self.begin("identifier");
                self.text(identifier.name.as_str());
                self.end();
            }
            SimpleAssignmentTarget::ComputedMemberExpression(expr) => self.computed_member(expr),
            SimpleAssignmentTarget::StaticMemberExpression(expr) => self.static_member(expr),
            SimpleAssignmentTarget::PrivateFieldExpression(expr) => self.private_field(expr),
            _ => {}
        }
    }

    fn for_statement_init(&mut self, init: &ForStatementInit<'_>) {
        if let ForStatementInit::VariableDeclaration(decl) = init {
            self.variable_declaration(decl);
        } else if let Some(expr) = init.as_expression() {
            self.expression(expr);
        }
    }

    fn for_statement_left(&mut self, left: &ForStatementLeft<'_>) {
        if let ForStatementLeft::VariableDeclaration(decl) = left {
            self.variable_declaration(decl);
        } else if let Some(target) = left.as_assignment_target() {
            self.assignment_target(target);
        }
    }

    fn refers_to_type(&self, identifier: &IdentifierReference<'_>) -> bool {
        let reference = self.scoping.get_reference(identifier.reference_id());
        reference.symbol_id().is_some_and(|symbol_id| {
            reference.is_type()
                || self.scoping.symbol_flags(symbol_id).is_ambient()
                    && self
                        .scoping
                        .symbol_redeclarations(symbol_id)
                        .iter()
                        .all(|redeclaration| redeclaration.flags.is_ambient())
        })
    }

    fn module_declaration(&mut self, decl: &ModuleDeclaration<'_>) -> bool {
        match decl {
            ModuleDeclaration::ImportDeclaration(decl) => self.import_declaration(decl),
            ModuleDeclaration::ExportAllDeclaration(decl) => {
                if decl.export_kind == ImportOrExportKind::Type {
                    return false;
                }
                self.begin("export-all");
                if let Some(exported) = &decl.exported {
                    self.module_export_name(exported);
                }
                self.string_value(decl.source.value);
                if let Some(with_clause) = &decl.with_clause {
                    self.with_clause(with_clause);
                }
                self.end();
                true
            }
            ModuleDeclaration::ExportDefaultDeclaration(decl) => self.export_default(decl),
            ModuleDeclaration::ExportDeclaration(decl) => self.export_declaration(decl),
            ModuleDeclaration::ExportNamedDeclaration(decl) => self.export_named(decl),
            ModuleDeclaration::ExportFromDeclaration(decl) => self.export_from(decl),
            ModuleDeclaration::TSExportAssignment(_)
            | ModuleDeclaration::TSNamespaceExportDeclaration(_) => false,
        }
    }

    fn import_declaration(&mut self, decl: &ImportDeclaration<'_>) -> bool {
        if decl.import_kind == ImportOrExportKind::Type {
            return false;
        }
        self.begin("import");
        if let Some(phase) = &decl.phase {
            self.word(match phase {
                ImportPhase::Source => "source",
                ImportPhase::Defer => "defer",
            });
        }
        self.string_value(decl.source.value);
        if let Some(specifiers) = &decl.specifiers {
            let has_kept = specifiers.iter().any(|specifier| {
                !matches!(
                    specifier,
                    ImportDeclarationSpecifier::ImportSpecifier(specifier)
                        if specifier.import_kind == ImportOrExportKind::Type
                )
            });
            if has_kept {
                self.begin("specifiers");
                for specifier in specifiers {
                    match specifier {
                        ImportDeclarationSpecifier::ImportSpecifier(specifier) => {
                            if specifier.import_kind == ImportOrExportKind::Type {
                                continue;
                            }
                            self.begin("named");
                            self.module_export_name(&specifier.imported);
                            self.begin("bind");
                            self.text(specifier.local.name.as_str());
                            self.end();
                            self.end();
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(specifier) => {
                            self.begin("default");
                            self.begin("bind");
                            self.text(specifier.local.name.as_str());
                            self.end();
                            self.end();
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(specifier) => {
                            self.begin("namespace");
                            self.begin("bind");
                            self.text(specifier.local.name.as_str());
                            self.end();
                            self.end();
                        }
                    }
                }
                self.end();
            }
        }
        if let Some(with_clause) = &decl.with_clause {
            self.with_clause(with_clause);
        }
        self.end();
        true
    }

    fn with_clause(&mut self, with_clause: &WithClause<'_>) {
        self.begin("with");
        self.word(match with_clause.keyword {
            WithClauseKeyword::With => "with",
            WithClauseKeyword::Assert => "assert",
        });
        for attribute in &with_clause.with_entries {
            self.begin("attribute");
            match &attribute.key {
                ImportAttributeKey::Identifier(identifier) => {
                    self.text(identifier.name.as_str());
                }
                ImportAttributeKey::StringLiteral(literal) => {
                    self.string_value(literal.value);
                }
            }
            self.string_value(attribute.value.value);
            self.end();
        }
        self.end();
    }

    fn module_export_name(&mut self, name: &ModuleExportName<'_>) {
        match name {
            ModuleExportName::IdentifierName(identifier) => {
                self.text(identifier.name.as_str());
            }
            ModuleExportName::IdentifierReference(identifier) => {
                self.text(identifier.name.as_str());
            }
            ModuleExportName::StringLiteral(literal) => self.string_value(literal.value),
        }
    }

    fn export_specifier_kept(&self, specifier: &ExportSpecifier<'_>) -> bool {
        specifier.export_kind != ImportOrExportKind::Type
            && !matches!(
                &specifier.local,
                ModuleExportName::IdentifierReference(identifier)
                    if self.refers_to_type(identifier)
            )
    }

    fn export_specifier(&mut self, specifier: &ExportSpecifier<'_>) {
        self.begin("export-spec");
        self.module_export_name(&specifier.local);
        self.module_export_name(&specifier.exported);
        self.end();
    }

    fn export_declaration(&mut self, decl: &ExportDeclaration<'_>) -> bool {
        if !self.declaration_emits(&decl.declaration) {
            return false;
        }
        self.begin("export");
        let _ = self.declaration(&decl.declaration);
        self.end();
        true
    }

    fn declaration_emits(&self, decl: &Declaration<'_>) -> bool {
        match decl {
            Declaration::VariableDeclaration(decl) => !decl.declare,
            Declaration::FunctionDeclaration(function) => !function.is_typescript_syntax(),
            Declaration::ClassDeclaration(class) => !class.declare,
            Declaration::TSEnumDeclaration(decl) => !decl.declare,
            Declaration::TSNamespaceDeclaration(decl) => !self.is_type_only_namespace(decl),
            _ => false,
        }
    }

    fn export_named(&mut self, decl: &ExportNamedDeclaration<'_>) -> bool {
        if decl.export_kind == ImportOrExportKind::Type {
            return false;
        }
        if decl.specifiers.is_empty() {
            self.begin("export-named");
            self.end();
            return true;
        }
        let has_kept = decl
            .specifiers
            .iter()
            .any(|specifier| self.export_specifier_kept(specifier));
        if !has_kept {
            return false;
        }
        self.begin("export-named");
        for specifier in &decl.specifiers {
            if self.export_specifier_kept(specifier) {
                self.export_specifier(specifier);
            }
        }
        self.end();
        true
    }

    fn export_from(&mut self, decl: &ExportFromDeclaration<'_>) -> bool {
        if decl.export_kind == ImportOrExportKind::Type {
            return false;
        }
        if decl.specifiers.is_empty() {
            self.begin("export-from");
            self.string_value(decl.source.value);
            if let Some(with_clause) = &decl.with_clause {
                self.with_clause(with_clause);
            }
            self.end();
            return true;
        }
        let has_kept = decl
            .specifiers
            .iter()
            .any(|specifier| self.export_specifier_kept(specifier));
        if !has_kept {
            return false;
        }
        self.begin("export-from");
        for specifier in &decl.specifiers {
            if self.export_specifier_kept(specifier) {
                self.export_specifier(specifier);
            }
        }
        self.string_value(decl.source.value);
        if let Some(with_clause) = &decl.with_clause {
            self.with_clause(with_clause);
        }
        self.end();
        true
    }

    fn export_default(&mut self, decl: &ExportDefaultDeclaration<'_>) -> bool {
        if decl.declaration.is_typescript_syntax() {
            return false;
        }
        if let ExportDefaultDeclarationKind::Identifier(identifier) = &decl.declaration
            && self.refers_to_type(identifier)
        {
            return false;
        }
        self.begin("export-default");
        match &decl.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(function) => self.function(function),
            ExportDefaultDeclarationKind::ClassDeclaration(class) => self.class(class),
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => {}
            _ => {
                if let Some(expr) = decl.declaration.as_expression() {
                    self.expression(expr);
                }
            }
        }
        self.end();
        true
    }

    fn jsx_element(&mut self, element: &JSXElement<'_>) {
        self.begin("jsx");
        self.begin("opening");
        self.jsx_element_name(&element.opening_element.name);
        for attribute in &element.opening_element.attributes {
            match attribute {
                JSXAttributeItem::Attribute(attribute) => {
                    self.begin("attribute");
                    self.jsx_attribute_name(&attribute.name);
                    if let Some(value) = &attribute.value {
                        self.jsx_attribute_value(value);
                    }
                    self.end();
                }
                JSXAttributeItem::SpreadAttribute(attribute) => {
                    self.begin("spread-attribute");
                    self.expression(&attribute.argument);
                    self.end();
                }
            }
        }
        self.end();
        for child in &element.children {
            self.jsx_child(child);
        }
        if let Some(closing) = &element.closing_element {
            self.begin("closing");
            self.jsx_element_name(&closing.name);
            self.end();
        }
        self.end();
    }

    fn jsx_fragment(&mut self, fragment: &JSXFragment<'_>) {
        self.begin("jsx-fragment");
        for child in &fragment.children {
            self.jsx_child(child);
        }
        self.end();
    }

    fn jsx_element_name(&mut self, name: &JSXElementName<'_>) {
        match name {
            JSXElementName::Identifier(identifier) => {
                self.text(identifier.name.as_str());
            }
            JSXElementName::IdentifierReference(identifier) => {
                self.text(identifier.name.as_str());
            }
            JSXElementName::NamespacedName(name) => {
                self.text(name.namespace.name.as_str());
                self.text(name.name.name.as_str());
            }
            JSXElementName::MemberExpression(member) => self.jsx_member_expression(member),
            JSXElementName::ThisExpression(_) => self.word("this"),
        }
    }

    fn jsx_member_expression(&mut self, member: &JSXMemberExpression<'_>) {
        match &member.object {
            JSXMemberExpressionObject::IdentifierReference(identifier) => {
                self.text(identifier.name.as_str());
            }
            JSXMemberExpressionObject::MemberExpression(member) => {
                self.jsx_member_expression(member);
            }
            JSXMemberExpressionObject::ThisExpression(_) => self.word("this"),
        }
        self.text(member.property.name.as_str());
    }

    fn jsx_attribute_name(&mut self, name: &JSXAttributeName<'_>) {
        match name {
            JSXAttributeName::Identifier(identifier) => {
                self.text(identifier.name.as_str());
            }
            JSXAttributeName::NamespacedName(name) => {
                self.text(name.namespace.name.as_str());
                self.text(name.name.name.as_str());
            }
        }
    }

    fn jsx_attribute_value(&mut self, value: &JSXAttributeValue<'_>) {
        match value {
            JSXAttributeValue::StringLiteral(literal) => self.string_value(literal.value),
            JSXAttributeValue::ExpressionContainer(container) => {
                self.jsx_expression_container(container);
            }
            JSXAttributeValue::Element(element) => self.jsx_element(element),
            JSXAttributeValue::Fragment(fragment) => self.jsx_fragment(fragment),
        }
    }

    fn jsx_child(&mut self, child: &JSXChild<'_>) {
        match child {
            JSXChild::Text(text) => {
                self.begin("jsx-text");
                self.text(text.value.as_str());
                self.end();
            }
            JSXChild::Element(element) => self.jsx_element(element),
            JSXChild::Fragment(fragment) => self.jsx_fragment(fragment),
            JSXChild::ExpressionContainer(container) => self.jsx_expression_container(container),
            JSXChild::Spread(spread) => {
                self.begin("jsx-spread");
                self.expression(&spread.expression);
                self.end();
            }
        }
    }

    fn jsx_expression_container(&mut self, container: &JSXExpressionContainer<'_>) {
        self.begin("jsx-expression");
        match &container.expression {
            JSXExpression::EmptyExpression(_) => self.word("empty"),
            _ => {
                if let Some(expr) = container.expression.as_expression() {
                    self.expression(expr);
                }
            }
        }
        self.end();
    }
}

/// Whether `c` ends a line (ECMAScript line terminators).
fn is_line_end(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// The tokens of `src` with the line breaks between them, comments and other
/// whitespace dropped. `comments` are the comment spans (sorted). `None` when
/// the lexer fails or leaves bytes that are neither a token, a comment nor
/// whitespace.
fn raw_tokens(path: &str, src: &str, comments: &[(u32, u32)]) -> Option<String> {
    let bytes = src.as_bytes();
    let mut lx = Lexer::new(bytes, Dialect::from_path(Path::new(path)));
    let mut out = String::with_capacity(src.len());
    let mut pos = 0usize;
    let mut ci = 0usize;
    loop {
        let t = lx.next_token();
        let (start, end) = (t.start as usize, t.end as usize);
        if start < pos || end < start || end > bytes.len() {
            return None;
        }
        // The gap before the token: whitespace and comments only.
        let mut newline = false;
        let mut p = pos;
        while p < start {
            while ci < comments.len() && (comments[ci].1 as usize) <= p {
                ci += 1;
            }
            if let Some(&(cs, ce)) = comments.get(ci)
                && (cs as usize) <= p
            {
                let ce = (ce as usize).min(start);
                newline |= src.get(p..ce)?.chars().any(is_line_end);
                p = ce;
                continue;
            }
            let c = src.get(p..)?.chars().next()?;
            if !c.is_whitespace() && c != '\u{feff}' {
                return None;
            }
            newline |= is_line_end(c);
            p += c.len_utf8();
        }
        if t.kind == TokKind::Eof {
            break;
        }
        // A line break before the first token means nothing.
        out.push(if newline || out.is_empty() { '\n' } else { ' ' });
        out.push_str(src.get(start..end)?);
        pos = end;
    }
    if lx.take_error().is_some() || lx.jsx_failed() {
        return None;
    }
    Some(out)
}

/// The canonical form of one version of `path`, or why it has none.
pub(crate) fn canonical(path: &str, src: &str) -> Result<Canonical, &'static str> {
    let st = SourceType::from_path(path).map_err(|_| "not a JS or TS file")?;
    let alloc = Allocator::default();
    let ret = Parser::new(&alloc, src, st).parse();
    if ret.fatal_error || !ret.diagnostics.is_empty() || ret.is_flow_language {
        return Err("parse errors");
    }
    let program = ret.program;
    let mut scan = Scan::default();
    scan.visit_program(&program);
    let mut directives = Vec::new();
    let mut comments = Vec::with_capacity(program.comments.len());
    for c in &program.comments {
        comments.push((c.span.start, c.span.end));
        let text = src
            .get(c.span.start as usize..c.span.end as usize)
            .unwrap_or("");
        if DIRECTIVES.iter().any(|d| text.contains(d)) {
            directives.push(text.to_owned());
        }
    }
    let sem = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .with_excess_capacity(2.0)
        .with_enum_eval(true)
        .build(&program);
    if !sem.diagnostics.is_empty() {
        return Err("parse errors");
    }
    if st.is_typescript_definition() {
        return Ok(Canonical {
            mode: Mode::Declaration,
            code: String::new(),
            marks: Vec::new(),
            directives: Vec::new(),
        });
    }
    if scan.hard {
        let code = raw_tokens(path, src, &comments).ok_or("not tokenizable")?;
        return Ok(Canonical {
            mode: Mode::Raw,
            code,
            marks: Vec::new(),
            directives,
        });
    }
    let scoping = sem.semantic.into_scoping();
    let mut encode = Encode {
        out: String::with_capacity(src.len()),
        scoping: &scoping,
    };
    encode.program(&program);
    Ok(Canonical {
        mode: Mode::Erased,
        code: encode.out,
        marks: scan.marks,
        directives,
    })
}

/// Whether the base and head versions of `path` have the same runtime
/// JavaScript; the error says why not (or why that cannot be shown).
pub(crate) fn erased_equal(path: &str, base: &str, head: &str) -> Result<(), String> {
    if base == head {
        return Ok(());
    }
    let h = canonical(path, head).map_err(|e| format!("head: {e}"))?;
    let b = canonical(path, base).map_err(|e| format!("base: {e}"))?;
    if h.mode != b.mode {
        return Err("types with runtime meaning (decorators, import =) at one revision".to_owned());
    }
    if h.directives != b.directives {
        return Err("directive comments differ".to_owned());
    }
    if h.code != b.code {
        return Err(match h.mode {
            Mode::Raw => "code differs (types not erased: decorators or import =)".to_owned(),
            _ => "runtime code differs".to_owned(),
        });
    }
    if h.marks != b.marks {
        return Err("ambient declarations, enum kinds or type-only import forms differ".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eq(path: &str, base: &str, head: &str) -> bool {
        erased_equal(path, base, head).is_ok()
    }

    fn why(path: &str, base: &str, head: &str) -> String {
        erased_equal(path, base, head).err().unwrap_or_default()
    }

    #[test]
    fn types_comments_and_formatting_are_erased() {
        // Annotations, interfaces, aliases, generics, assertions, modifiers.
        assert!(eq(
            "a.ts",
            "export function f(a: number): number { return a + 1; }\n",
            "export function f(a: string | number): any {\n  return a + 1;\n}\n"
        ));
        assert!(eq(
            "a.ts",
            "export interface A { x: number }\nexport const a = 1;\n",
            "export interface A { x: number; y: string }\nexport interface B {}\nexport type C = \
             A | B;\nexport const a = 1;\n"
        ));
        assert!(eq(
            "a.ts",
            "export const a = f(x);\n",
            "export const a = f<Foo>(x as unknown as Bar)!;\n"
        ));
        assert!(eq(
            "a.ts",
            "export class K { x = 1; m(a) { return a; } }\n",
            "export class K<T> implements I {\n  private readonly x: number = 1;\n  public m(a: \
             T): T { return a; }\n  n?(): void;\n}\n"
        ));
        assert!(eq(
            "a.ts",
            "export function f(a) { return a; }\n",
            "export function f(a: number): number;\nexport function f(a: string): string;\nexport \
             function f(this: void, a?: any) { return a; }\n"
        ));
        // Type-only imports and exports.
        assert!(eq(
            "a.ts",
            "import { b } from './b';\nexport const a = b;\n",
            "import type { T } from './t';\nimport { b, type U } from './b';\nexport type { T } \
             from './t';\nexport const a: T | U = b;\n"
        ));
        // Comments and whitespace.
        assert!(eq(
            "a.ts",
            "export const a = 1; // one\n",
            "/** The number one. */\nexport const a =\n    1;\n\n\n"
        ));
        assert!(eq(
            "a.js",
            "module.exports = { a: 1 }\n",
            "// c\nmodule.exports = {\n  a: 1,\n};\n"
        ));
        assert!(eq(
            "a.tsx",
            "export const C = (p) => <div a={p.a}>x</div>;\n",
            "export const C = (p: Props): JSX.Element => <div a={p.a}>x</div>;\n"
        ));
        // Ambient declarations with the same names.
        assert!(eq(
            "a.ts",
            "declare const x: number;\nexport const a = 1;\n",
            "declare const x: string;\nexport const a = 1;\n"
        ));
    }

    #[test]
    fn runtime_changes_are_changes() {
        assert_eq!(
            why("a.ts", "export const a = 1;\n", "export const a = 2;\n"),
            "runtime code differs"
        );
        assert!(!eq(
            "a.ts",
            "export const a = 1;\n",
            "export const a = 1;\nexport const b = 2;\n"
        ));
        assert!(!eq(
            "a.ts",
            "import { b } from './b';\nexport const a = 1;\n",
            "import { b } from './c';\nexport const a = 1;\n"
        ));
        // A string is not a comment, and JSX text is not whitespace.
        assert!(!eq(
            "a.ts",
            "export const a = 'x';\n",
            "export const a = 'x ';\n"
        ));
        assert!(!eq(
            "a.tsx",
            "export const C = () => <b>a b</b>;\n",
            "export const C = () => <b>a  b</b>;\n"
        ));
        // Statement order.
        assert!(!eq("a.ts", "f();\ng();\n", "g();\nf();\n"));
    }

    #[test]
    fn enums_namespaces_and_parameter_properties_count() {
        assert!(!eq(
            "a.ts",
            "export enum E { A = 1 }\n",
            "export enum E { A = 2 }\n"
        ));
        assert!(!eq(
            "a.ts",
            "export enum E { A }\n",
            "export enum E { A, B }\n"
        ));
        assert!(!eq(
            "a.ts",
            "export enum E { A }\n",
            "export const enum E { A }\n"
        ));
        assert!(!eq(
            "a.ts",
            "export const enum E { A = 1 }\n",
            "export const enum E { A = 2 }\n"
        ));
        assert!(!eq(
            "a.ts",
            "declare enum E { A = 1 }\nexport const a = 1;\n",
            "declare const enum E { A = 1 }\nexport const a = 1;\n"
        ));
        assert!(!eq(
            "a.ts",
            "export namespace N { export const a = 1; }\n",
            "export namespace N { export const a = 2; }\n"
        ));
        // A namespace with types only has no runtime code.
        assert!(eq(
            "a.ts",
            "export namespace N { export type A = 1; }\nexport const a = 1;\n",
            "export namespace N { export type A = 2; }\nexport const a = 1;\n"
        ));
        assert!(!eq(
            "a.ts",
            "export class K { constructor(x: number) {} }\n",
            "export class K { constructor(private x: number) {} }\n"
        ));
        // Visibility of a parameter property has no runtime meaning.
        assert!(eq(
            "a.ts",
            "export class K { constructor(public x: number) {} }\n",
            "export class K { constructor(private readonly x: string) {} }\n"
        ));
    }

    #[test]
    fn class_fields_count() {
        // `useDefineForClassFields`: a field without initializer defines a property.
        assert!(!eq(
            "a.ts",
            "export class K { }\n",
            "export class K { x: number; }\n"
        ));
        assert!(eq(
            "a.ts",
            "export class K { x: number; }\n",
            "export class K { x?: string; }\n"
        ));
        // `declare` fields emit nothing.
        assert!(eq(
            "a.ts",
            "export class K { }\n",
            "export class K { declare x: number; }\n"
        ));
        assert!(!eq(
            "a.ts",
            "export class K { x; }\n",
            "export class K { declare x: number; }\n"
        ));
    }

    #[test]
    fn decorators_keep_their_types() {
        // emitDecoratorMetadata: the parameter type is emitted.
        assert!(!eq(
            "a.ts",
            "@Injectable()\nexport class K { constructor(private a: A) {} }\n",
            "@Injectable()\nexport class K { constructor(private a: B) {} }\n"
        ));
        assert!(!eq(
            "a.ts",
            "export class K { @Prop() x: string; }\n",
            "export class K { @Prop() x: number; }\n"
        ));
        // Comments and blank lines are still trivia.
        assert!(eq(
            "a.ts",
            "@Injectable()\nexport class K { constructor(private a: A) {} }\n",
            "// The service.\n@Injectable()\n\nexport class K { constructor(private a: A) {} } // \
             end\n"
        ));
        // Adding a decorator, or a type next to one.
        assert!(!eq(
            "a.ts",
            "export class K { x: string; }\n",
            "export class K { @Prop() x: string; }\n"
        ));
        // Line breaks are kept (automatic semicolon insertion).
        assert!(!eq(
            "a.ts",
            "@D() export class K {}\nfunction f() { return 1 }\n",
            "@D() export class K {}\nfunction f() { return\n1 }\n"
        ));
    }

    #[test]
    fn import_equals_and_export_assignment_are_not_erased() {
        assert!(!eq(
            "a.ts",
            "import x = require('./x');\nexport const a: number = x.a;\n",
            "import x = require('./x');\nexport const a: string = x.a;\n"
        ));
        assert!(eq(
            "a.ts",
            "import x = require('./x');\nexport const a: number = x.a;\n",
            "// c\nimport x = require('./x');\n\nexport const a: number = x.a;\n"
        ));
        assert!(!eq(
            "a.ts",
            "const a: number = 1;\nexport = a;\n",
            "const a: any = 1;\nexport = a;\n"
        ));
    }

    #[test]
    fn imports_that_may_load_a_module_count() {
        // `import {type A}` loads './t' under verbatimModuleSyntax; `import type` never
        // does.
        assert!(!eq(
            "a.ts",
            "import type { A } from './t';\nexport const a = 1;\n",
            "import { type A } from './t';\nexport const a = 1;\n"
        ));
        assert!(!eq(
            "a.ts",
            "import './t';\nexport const a = 1;\n",
            "import { type A } from './t';\nexport const a = 1;\n"
        ));
        assert!(!eq(
            "a.ts",
            "import {} from './t';\nexport const a = 1;\n",
            "import './t';\nexport const a = 1;\n"
        ));
        assert!(eq(
            "a.ts",
            "import { type A } from './t';\nexport const a = 1;\n",
            "import { type A, type B } from './t';\nexport const a = 1;\n"
        ));
        // An import whose only use is a type is kept or elided by its value references,
        // which are the same at both revisions.
        assert!(eq(
            "a.ts",
            "import { A } from './t';\nexport const a = 1;\n",
            "import { A } from './t';\nexport const a: A = 1;\n"
        ));
        // A new import is a new module load (unless it is `import type`).
        assert!(!eq(
            "a.ts",
            "export const a = 1;\n",
            "import { A } from './t';\nexport const a: A = 1;\n"
        ));
        assert!(eq(
            "a.ts",
            "export const a = 1;\n",
            "import type { A } from './t';\nexport const a: A = 1;\n"
        ));
        assert!(!eq(
            "a.ts",
            "export type { A } from './t';\nexport const a = 1;\n",
            "export { type A } from './t';\nexport const a = 1;\n"
        ));
        assert!(!eq(
            "a.ts",
            "export const a = 1;\n",
            "export * from './t';\nexport const a = 1;\n"
        ));
        assert!(eq(
            "a.ts",
            "export const a = 1;\n",
            "export type * from './t';\nexport const a = 1;\n"
        ));
    }

    #[test]
    fn exported_type_names_count_when_they_disappear() {
        // `export { A }` of a local type is erased; of nothing, it is a syntax error.
        assert!(eq(
            "a.ts",
            "interface A { x: 1 }\nexport { A };\nexport const a = 1;\n",
            "type A = { x: 2 };\nexport { A };\nexport const a = 1;\n"
        ));
        assert!(!eq(
            "a.ts",
            "interface A { x: 1 }\nexport { A };\nexport const a = 1;\n",
            "export { A };\nexport const a = 1;\n"
        ));
    }

    #[test]
    fn ambient_names_count() {
        assert!(!eq(
            "a.ts",
            "export const a = 1;\n",
            "declare const x: number;\nexport const a = 1;\n"
        ));
        assert!(!eq(
            "a.ts",
            "declare module 'm' { export const x: number; }\nexport const a = 1;\n",
            "declare module 'm' { export const y: number; }\nexport const a = 1;\n"
        ));
        assert!(eq(
            "a.ts",
            "declare module 'm' { interface I { a: 1 } }\nexport const a = 1;\n",
            "declare module 'm' { interface I { a: 1; b: 2 } interface J {} }\nexport const a = \
             1;\n"
        ));
        assert!(eq(
            "a.ts",
            "declare global { interface Window { a: 1 } }\nexport const a = 1;\n",
            "declare global { interface Window { a: 1; b: 2 } }\nexport const a = 1;\n"
        ));
    }

    #[test]
    fn directive_comments_count() {
        assert!(!eq(
            "a.tsx",
            "export const C = () => <div/>;\n",
            "/** @jsx h */\nexport const C = () => <div/>;\n"
        ));
        assert!(!eq(
            "a.ts",
            "/* istanbul ignore next */\nexport const a = 1;\n",
            "export const a = 1;\n"
        ));
        assert!(!eq(
            "a.ts",
            "/**\n * @jest-environment node\n */\nexport const a = 1;\n",
            "/**\n * @jest-environment jsdom\n */\nexport const a = 1;\n"
        ));
        assert!(eq(
            "a.ts",
            "// eslint-disable-next-line no-console\nexport const a = 1;\n",
            "// @ts-expect-error because\nexport const a = 1;\n"
        ));
    }

    #[test]
    fn declaration_files_have_no_runtime_code() {
        assert!(eq(
            "a.d.ts",
            "export declare const a: number;\n",
            "export declare const a: string;\nexport declare function f(): void;\n"
        ));
        assert!(!eq(
            "a.d.ts",
            "export declare const a: number;\n",
            "export declare const a: ;\n"
        ));
    }

    #[test]
    fn broken_versions_are_changes() {
        assert_eq!(
            why("a.ts", "export const a = 1;\n", "export const a = ;\n"),
            "head: parse errors"
        );
        assert_eq!(
            why("a.ts", "export const a = ;\n", "export const a = 1;\n"),
            "base: parse errors"
        );
        // Early errors.
        assert!(!eq(
            "a.ts",
            "export function f() { let x = 1; }\n",
            "export function f() { let x = 1; let x: number = 1; }\n"
        ));
        assert!(!eq("a.json", "{}", "{ }"));
    }

    #[test]
    fn raw_tokens_cover_the_source() {
        let src = "a /* c */ b\n// d\n`x ${y} z` + 'q'\n";
        // Comment spans as the parser reports them.
        let comments = [(2, 9), (12, 16)];
        assert_eq!(
            raw_tokens("a.ts", src, &comments).as_deref(),
            Some("\na b\n`x ${ y } z` + 'q'")
        );
        // Bytes that are neither tokens, comments nor whitespace.
        assert_eq!(raw_tokens("a.ts", "a /* c */ b", &[]), None);
    }
}
