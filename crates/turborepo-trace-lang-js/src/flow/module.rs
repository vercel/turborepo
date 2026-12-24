//! Configuration modules evaluated by the value-flow engine (step 1 of the
//! config-evaluator migration): the module's exports as [`ConfigVal`] values,
//! with local helpers loaded through [`ModuleHost`].

#[cfg(test)]
use oxc_allocator::Allocator;
#[cfg(test)]
use oxc_ast::{
    AstKind,
    ast::{
        AssignmentOperator, AssignmentTarget, BindingPattern, Declaration,
        ExportDefaultDeclarationKind, Expression, ModuleExportName,
    },
};
#[cfg(test)]
use oxc_parser::{ParseOptions, Parser};
#[cfg(test)]
use oxc_semantic::{Scoping, SemanticBuilder, SymbolId};
#[cfg(test)]
use oxc_span::Span;

#[cfg(test)]
use super::{
    MAX_BYTES, STACK_BYTES,
    engine::Engine,
    shallow_enough, source_types,
    value::{FnRef, V, join},
};
use crate::extract::config::ConfigModule;
#[cfg(test)]
use crate::{
    extract::config::{ConfigObj, ConfigVal, config_from_flow},
    lexer::Dialect,
};

/// What an import or `require` asks of a module.
pub(super) enum ModuleKind<'a> {
    Require,
    Namespace,
    Default,
    Named(&'a str),
}

/// Loads and evaluates local modules for configuration evaluation (`require`
/// and `import` of a relative path). The host is rooted at the directory of
/// the module being evaluated.
pub(crate) trait ModuleHost: Send {
    /// Evaluates the module `spec` (a relative or absolute path request).
    fn load(&mut self, spec: &str) -> Result<ConfigModule, String>;
}

/// Evaluates the configuration module `src` at `file` (an absolute
/// `/`-separated path): its `module.exports`, default export and named exports
/// as [`ConfigVal`] views. `None` when the file cannot be analyzed (it does not
/// parse, is too large or too deep, or uses `eval` / `with`).
#[cfg(test)]
pub(crate) fn module_exports(
    src: &[u8],
    dialect: Dialect,
    file: &str,
    host: &mut dyn ModuleHost,
) -> Option<ConfigModule> {
    if src.len() > MAX_BYTES || dialect.dts {
        return None;
    }
    let text = std::str::from_utf8(src).ok()?;
    if !shallow_enough(src, dialect) {
        return None;
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("turbo-trace-module".into())
            .stack_size(STACK_BYTES)
            .spawn_scoped(scope, || analyze(text, dialect, file, host))
            .ok()?
            .join()
            .ok()?
    })
}

/// A top-level export expression or symbol.
#[cfg(test)]
enum Export<'a> {
    Expr(&'a Expression<'a>),
    Function(FnRef<'a>),
    Symbol(SymbolId),
}

/// A named re-export from another module.
#[cfg(test)]
struct ReExport {
    at: u32,
    spec: String,
    names: Vec<(String, String)>,
}

#[cfg(test)]
fn analyze(
    text: &str,
    dialect: Dialect,
    file: &str,
    host: &mut dyn ModuleHost,
) -> Option<ConfigModule> {
    for st in source_types(dialect) {
        let alloc = Allocator::default();
        let ret = Parser::new(&alloc, text, st)
            .with_options(ParseOptions {
                allow_return_outside_function: true,
                ..ParseOptions::default()
            })
            .parse();
        if ret.is_flow_language {
            return None;
        }
        if ret.fatal_error || !ret.diagnostics.is_empty() {
            continue;
        }
        let sem = SemanticBuilder::new()
            .with_build_nodes(true)
            .build(&ret.program)
            .semantic;
        let nodes = sem.nodes();
        let scoping = sem.scoping();
        let mut dynamic = false;
        let mut default: Option<Export<'_>> = None;
        let mut cjs: Vec<(u32, bool, Option<String>, Export<'_>)> = Vec::new();
        let mut named: Vec<(String, Export<'_>)> = Vec::new();
        let mut reexports: Vec<ReExport> = Vec::new();
        for node in nodes.iter() {
            match node.kind() {
                AstKind::ExportDefaultDeclaration(d) => match &d.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                        default = Some(Export::Function(FnRef::Function(f)));
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(_)
                    | ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => {}
                    other => {
                        if let Some(e) = other.as_expression() {
                            default = Some(Export::Expr(e));
                        }
                    }
                },
                AstKind::ExportDeclaration(d) => match &d.declaration {
                    Declaration::VariableDeclaration(v) => {
                        for declarator in &v.declarations {
                            if let BindingPattern::BindingIdentifier(id) = &declarator.id
                                && let Some(sym) = id.symbol_id.get()
                            {
                                named.push((id.name.to_string(), Export::Symbol(sym)));
                            }
                        }
                    }
                    Declaration::FunctionDeclaration(f) => {
                        if let Some(id) = &f.id
                            && let Some(sym) = id.symbol_id.get()
                        {
                            named.push((id.name.to_string(), Export::Symbol(sym)));
                        }
                    }
                    _ => {}
                },
                AstKind::ExportNamedDeclaration(d) => {
                    if d.export_kind != oxc_ast::ast::ImportOrExportKind::Value {
                        continue;
                    }
                    for spec in &d.specifiers {
                        let local = export_name(&spec.local);
                        let name = export_name(&spec.exported);
                        if let (Some(local), Some(name)) = (local, name)
                            && let Some(sym) = top_symbol(scoping, &local)
                        {
                            if name == "default" {
                                default = Some(Export::Symbol(sym));
                            } else {
                                named.push((name, Export::Symbol(sym)));
                            }
                        }
                    }
                }
                AstKind::ExportFromDeclaration(d) => {
                    if d.export_kind != oxc_ast::ast::ImportOrExportKind::Value {
                        continue;
                    }
                    let Some(spec) = d.source.value.as_str() else {
                        continue;
                    };
                    let mut names = Vec::new();
                    for specifier in &d.specifiers {
                        if specifier.export_kind != oxc_ast::ast::ImportOrExportKind::Value {
                            continue;
                        }
                        if let (Some(local), Some(exported)) = (
                            export_name(&specifier.local),
                            export_name(&specifier.exported),
                        ) {
                            names.push((local, exported));
                        }
                    }
                    if !names.is_empty() {
                        reexports.push(ReExport {
                            at: d.span.start,
                            spec: spec.to_owned(),
                            names,
                        });
                    }
                }
                AstKind::TSExportAssignment(d)
                    if matches!(nodes.parent_kind(node.id()), AstKind::Program(_)) =>
                {
                    cjs.push((d.span.start, false, None, Export::Expr(&d.expression)));
                }
                AstKind::AssignmentExpression(a) if a.operator == AssignmentOperator::Assign => {
                    let parent = nodes.parent_id(node.id());
                    let top_level = matches!(nodes.kind(parent), AstKind::ExpressionStatement(_))
                        && matches!(nodes.parent_kind(parent), AstKind::Program(_));
                    if top_level {
                        if let Some(key) = cjs_export_target(a, scoping) {
                            cjs.push((a.span.start, false, key, Export::Expr(&a.right)));
                        }
                    } else if let Some(conditional) = export_context(nodes, node.id())
                        && let Some(key) = cjs_export_target(a, scoping)
                    {
                        cjs.push((a.span.start, conditional, key, Export::Expr(&a.right)));
                    }
                }
                AstKind::CallExpression(c) => {
                    if let Expression::Identifier(id) = &c.callee
                        && id.name == "eval"
                        && id
                            .reference_id
                            .get()
                            .is_none_or(|r| !scoping.has_binding(r))
                    {
                        dynamic = true;
                    }
                }
                AstKind::WithStatement(_) => dynamic = true,
                _ => {}
            }
        }
        if dynamic {
            return None;
        }
        let (dir, base) = match file.rfind('/') {
            Some(0) => ("/".to_string(), &file[1..]),
            Some(i) => (file[..i].to_string(), &file[i + 1..]),
            None => (".".to_string(), file),
        };
        let mut engine = Engine::new_module(nodes, scoping, text, Some(base), Some(host));
        let mut out = ConfigModule::default();
        if let Some(export) = default {
            let v = eval_export(&mut engine, export);
            let v = call_exported(&mut engine, v);
            out.esm_default = Some(config_from_flow(v, file, &dir));
        }
        if !cjs.is_empty() {
            cjs.sort_by_key(|(at, _, _, _)| *at);
            let mut value: Option<ConfigVal> = None;
            for (_, conditional, key, export) in cjs {
                let v = eval_export(&mut engine, export);
                let v = if key.is_none() && !conditional {
                    call_exported(&mut engine, v)
                } else {
                    v
                };
                let cv = config_from_flow(v, file, &dir);
                value = Some(match key {
                    None => {
                        if conditional {
                            ConfigVal::alts([value.take().unwrap_or(ConfigVal::Null), cv])
                        } else {
                            cv
                        }
                    }
                    Some(k) => {
                        let mut o = match value.take() {
                            Some(ConfigVal::Obj(o)) => o,
                            _ => ConfigObj::default(),
                        };
                        let old = o.get(&k).cloned();
                        o.set(
                            k,
                            if conditional {
                                ConfigVal::alts([old.unwrap_or(ConfigVal::Null), cv])
                            } else {
                                cv
                            },
                        );
                        ConfigVal::Obj(o)
                    }
                });
            }
            out.cjs = value;
        }
        for (name, export) in named {
            let v = eval_export(&mut engine, export);
            set_named(&mut out, name, config_from_flow(v, file, &dir));
        }
        reexports.sort_by_key(|re| re.at);
        for re in reexports {
            let span = Span::new(re.at, re.at);
            for (local, exported) in re.names {
                let v = if local == "default" {
                    engine.module_import(&re.spec, ModuleKind::Default, span)
                } else {
                    engine.module_import(&re.spec, ModuleKind::Named(&local), span)
                };
                let v = if exported == "default" {
                    call_exported(&mut engine, v)
                } else {
                    v
                };
                let cv = config_from_flow(v, file, &dir);
                if exported == "default" {
                    out.esm_default = Some(cv);
                } else {
                    set_named(&mut out, exported, cv);
                }
            }
        }
        return Some(out);
    }
    None
}

#[cfg(test)]
fn export_name(n: &ModuleExportName<'_>) -> Option<String> {
    match n {
        ModuleExportName::IdentifierName(i) => Some(i.name.as_str().to_owned()),
        ModuleExportName::IdentifierReference(i) => Some(i.name.as_str().to_owned()),
        ModuleExportName::StringLiteral(l) => l.value.as_str().map(str::to_owned),
    }
}

#[cfg(test)]
fn top_symbol(scoping: &Scoping, name: &str) -> Option<SymbolId> {
    let root = scoping.root_scope_id();
    scoping
        .symbol_ids()
        .find(|&sym| scoping.symbol_scope_id(sym) == root && scoping.symbol_name(sym) == name)
}

#[cfg(test)]
fn eval_export<'a>(engine: &mut Engine<'a, '_>, export: Export<'a>) -> V<'a> {
    match export {
        Export::Expr(e) => engine.site(e).unwrap_or(V::Void),
        Export::Function(f) => V::Func(f),
        Export::Symbol(s) => engine.symbol_site(s),
    }
}

#[cfg(test)]
fn call_exported<'a>(engine: &mut Engine<'a, '_>, v: V<'a>) -> V<'a> {
    let mut out = Vec::new();
    for l in v.into_leaves() {
        out.push(match l {
            V::Func(f) => engine.call_fn_noargs(f),
            V::NextJestValue(inner) => (*inner).clone(),
            other => other,
        });
    }
    join(out)
}

#[cfg(test)]
fn set_named(out: &mut ConfigModule, name: String, value: ConfigVal) {
    if let Some((_, slot)) = out.named.iter_mut().find(|(k, _)| *k == name) {
        *slot = value;
    } else {
        out.named.push((name, value));
    }
}

/// Whether an assignment is in executable top-level code (`Some(false)`) or
/// under a conditional statement (`Some(true)`). Assignments inside functions
/// or classes are not executed when the module loads (`None`).
#[cfg(test)]
fn export_context(nodes: &oxc_semantic::AstNodes<'_>, start: oxc_semantic::NodeId) -> Option<bool> {
    let mut cur = start;
    let mut conditional = false;
    loop {
        let parent = nodes.parent_id(cur);
        if parent == cur {
            return None;
        }
        match nodes.kind(parent) {
            AstKind::Program(_) => return Some(conditional),
            AstKind::Function(_)
            | AstKind::ArrowFunctionExpression(_)
            | AstKind::MethodDefinition(_) => return None,
            AstKind::IfStatement(_)
            | AstKind::TryStatement(_)
            | AstKind::ForStatement(_)
            | AstKind::ForInStatement(_)
            | AstKind::ForOfStatement(_)
            | AstKind::WhileStatement(_)
            | AstKind::DoWhileStatement(_)
            | AstKind::SwitchStatement(_) => conditional = true,
            _ => {}
        }
        cur = parent;
    }
}

#[cfg(test)]
fn is_unbound(id: &oxc_ast::ast::IdentifierReference<'_>, scoping: &Scoping) -> bool {
    id.reference_id
        .get()
        .is_none_or(|r| scoping.get_reference(r).symbol_id().is_none())
}

/// `Some(None)` for `module.exports = v`, `Some(Some(name))` for
/// `module.exports.name = v` or `exports.name = v`, `None` for anything else.
#[cfg(test)]
fn cjs_export_target(
    a: &oxc_ast::ast::AssignmentExpression<'_>,
    scoping: &Scoping,
) -> Option<Option<String>> {
    let AssignmentTarget::StaticMemberExpression(m) = &a.left else {
        return None;
    };
    let is_global = |e: &Expression<'_>, name: &str| match e.get_inner_expression() {
        Expression::Identifier(id) => id.name == name && is_unbound(id, scoping),
        _ => false,
    };
    if is_global(&m.object, "module") && m.property.name == "exports" {
        return Some(None);
    }
    if is_global(&m.object, "exports") {
        return Some(Some(m.property.name.to_string()));
    }
    if let Expression::StaticMemberExpression(o) = m.object.get_inner_expression()
        && is_global(&o.object, "module")
        && o.property.name == "exports"
    {
        return Some(Some(m.property.name.to_string()));
    }
    None
}
