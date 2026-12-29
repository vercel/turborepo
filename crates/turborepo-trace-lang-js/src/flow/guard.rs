use std::{collections::HashMap, rc::Rc};

use oxc_ast::{AstKind, ast::*};
use oxc_semantic::{NodeId, SymbolId};
use oxc_span::{GetSpan, Span};
use turborepo_trace_core::eval::{PatPart, Value};

use super::{
    engine::Engine,
    value::{V, join},
};
use crate::extract::{evaluator::JsVal, origin::Tag};

const MAX_REGEX_STARTS: usize = 16;

struct ExitGuard<'a> {
    index: usize,
    test: &'a Expression<'a>,
    truth: bool,
}

#[derive(Default)]
pub(super) struct Guards<'a> {
    possible: Option<bool>,
    busy: bool,
    covers: HashMap<NodeId, Option<V<'a>>>,
    fixed: HashMap<SymbolId, bool>,
    exit_guards: HashMap<NodeId, Rc<[ExitGuard<'a>]>>,
}

type Cover<'a> = Option<V<'a>>;

fn both<'a>(a: Cover<'a>, b: Cover<'a>) -> Cover<'a> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if !exact(&a) && exact(&b) { b } else { a }),
        (a, b) => a.or(b),
    }
}

fn either<'a>(a: Cover<'a>, b: Cover<'a>) -> Cover<'a> {
    Some(join([a?, b?]))
}

fn exact(v: &V<'_>) -> bool {
    v.leaves().iter().all(|l| {
        matches!(
            l,
            V::Js(JsVal::Str(Value::Str(_)) | JsVal::Path(_, Value::Str(_)))
        )
    })
}

fn bounded(v: &V<'_>) -> bool {
    let starts = |v: &Value| match v {
        Value::Str(s) => !s.is_empty(),
        Value::Pattern(p) => matches!(p.first(), Some(PatPart::Lit(l)) if !l.is_empty()),
        _ => false,
    };
    let leaves = v.leaves();
    !leaves.is_empty()
        && leaves.iter().all(|l| match l {
            V::Js(JsVal::Str(v) | JsVal::Path(_, v) | JsVal::Url(_, v)) => starts(v),
            _ => false,
        })
}

fn open_leaf(l: &V<'_>) -> bool {
    matches!(l, V::Js(JsVal::Unknown(_))) && !l.is_scalar()
}

fn exits(s: &Statement<'_>) -> bool {
    match s {
        Statement::ThrowStatement(_)
        | Statement::ReturnStatement(_)
        | Statement::ContinueStatement(_)
        | Statement::BreakStatement(_) => true,
        Statement::BlockStatement(b) => b.body.last().is_some_and(exits),
        _ => false,
    }
}

fn within(outer: Span, inner: Span) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

impl<'a> Engine<'a, '_> {
    pub(super) fn guarded(
        &mut self,
        id: &'a IdentifierReference<'a>,
        sym: SymbolId,
        v: V<'a>,
    ) -> V<'a> {
        if self.guards.busy || self.sym.is_some() || !v.leaves().iter().any(open_leaf) {
            return v;
        }
        let src = self.src;
        let possible = *self.guards.possible.get_or_insert_with(|| {
            ["startsWith(", ".includes(", ".has(", ".test("]
                .iter()
                .any(|t| src.contains(t))
        });
        if !possible {
            return v;
        }
        let Some(node) = id
            .reference_id
            .get()
            .map(|r| self.scoping.get_reference(r).node_id())
        else {
            return v;
        };
        let cover = match self.guards.covers.get(&node) {
            Some(c) => c.clone(),
            None => {
                let c = if self.fixed_binding(sym) {
                    self.guards.busy = true;
                    let c = self.cover_at(node, sym, id.span).filter(bounded);
                    self.guards.busy = false;
                    c
                } else {
                    None
                };
                self.guards.covers.insert(node, c.clone());
                c
            }
        };
        let Some(cover) = cover else {
            return v;
        };
        join(
            v.into_leaves()
                .into_iter()
                .filter(|l| !open_leaf(l))
                .chain([cover]),
        )
    }

    fn fixed_binding(&mut self, sym: SymbolId) -> bool {
        if let Some(&f) = self.guards.fixed.get(&sym) {
            return f;
        }
        let f = self.fixed_binding_uncached(sym);
        self.guards.fixed.insert(sym, f);
        f
    }

    fn fixed_binding_uncached(&mut self, sym: SymbolId) -> bool {
        let scoping = self.scoping;
        if !scoping.symbol_redeclarations(sym).is_empty()
            || scoping.get_resolved_references(sym).any(|r| r.is_write())
        {
            return false;
        }
        let nodes = self.nodes;
        let decl = scoping.symbol_declaration(sym);
        match nodes.kind(decl) {
            AstKind::VariableDeclarator(_) => matches!(
                nodes.parent_kind(decl),
                AstKind::VariableDeclaration(v) if v.kind == VariableDeclarationKind::Const
            ),
            AstKind::FormalParameter(_) => {
                for k in nodes.ancestor_kinds(decl) {
                    match k {
                        AstKind::ArrowFunctionExpression(_) => return true,
                        AstKind::Function(f) => {
                            return !self.facts().uses_arguments(f.span.start);
                        }
                        _ => {}
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn cover_at(&mut self, node: NodeId, sym: SymbolId, name: Span) -> Cover<'a> {
        let nodes = self.nodes;
        let mut acc: Cover<'a> = None;
        let mut cur = node;
        loop {
            if !self.tick() {
                return None;
            }
            let p = nodes.parent_id(cur);
            if p == cur {
                break;
            }
            let at = nodes.kind(cur).span();
            match nodes.kind(p) {
                AstKind::IfStatement(i) => {
                    if within(i.consequent.span(), at) {
                        acc = both(acc, self.holds(&i.test, sym, name, true));
                    } else if i.alternate.as_ref().is_some_and(|a| within(a.span(), at)) {
                        acc = both(acc, self.holds(&i.test, sym, name, false));
                    }
                }
                AstKind::ConditionalExpression(c) => {
                    if within(c.consequent.span(), at) {
                        acc = both(acc, self.holds(&c.test, sym, name, true));
                    } else if within(c.alternate.span(), at) {
                        acc = both(acc, self.holds(&c.test, sym, name, false));
                    }
                }
                AstKind::LogicalExpression(l) if within(l.right.span(), at) => match l.operator {
                    LogicalOperator::And => {
                        acc = both(acc, self.holds(&l.left, sym, name, true));
                    }
                    LogicalOperator::Or => {
                        acc = both(acc, self.holds(&l.left, sym, name, false));
                    }
                    LogicalOperator::Coalesce => {}
                },
                AstKind::BlockStatement(b) => {
                    acc = both(acc, self.before(p, &b.body, at, sym, name));
                }
                AstKind::FunctionBody(b) => {
                    acc = both(acc, self.before(p, &b.statements, at, sym, name));
                }
                AstKind::Program(prog) => {
                    acc = both(acc, self.before(p, &prog.body, at, sym, name));
                }
                _ => {}
            }
            cur = p;
        }
        acc
    }

    fn before(
        &mut self,
        list_node: NodeId,
        list: &'a [Statement<'a>],
        at: Span,
        sym: SymbolId,
        name: Span,
    ) -> Cover<'a> {
        let i = list.partition_point(|s| s.span().end <= at.start);
        let containing = list.get(i)?;
        if !within(containing.span(), at) {
            return None;
        }
        let hoisted = match containing {
            Statement::FunctionDeclaration(_) => true,
            Statement::ExportDeclaration(e) => {
                matches!(e.declaration, Declaration::FunctionDeclaration(_))
            }
            Statement::ExportDefaultDeclaration(e) => matches!(
                e.declaration,
                ExportDefaultDeclarationKind::FunctionDeclaration(_)
            ),
            _ => false,
        };
        if hoisted {
            return None;
        }
        let guards = Rc::clone(self.guards.exit_guards.entry(list_node).or_insert_with(|| {
            list.iter()
                .enumerate()
                .filter_map(|(index, s)| {
                    let Statement::IfStatement(s) = s else {
                        return None;
                    };
                    if exits(&s.consequent) {
                        Some(ExitGuard {
                            index,
                            test: &s.test,
                            truth: false,
                        })
                    } else if s.alternate.as_ref().is_some_and(exits) {
                        Some(ExitGuard {
                            index,
                            test: &s.test,
                            truth: true,
                        })
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .into()
        }));
        let mut acc: Cover<'a> = None;
        for g in guards.iter().take_while(|g| g.index < i) {
            if !self.tick() {
                return None;
            }
            acc = both(acc, self.holds(g.test, sym, name, g.truth));
        }
        acc
    }

    fn holds(
        &mut self,
        e: &'a Expression<'a>,
        sym: SymbolId,
        name: Span,
        truth: bool,
    ) -> Cover<'a> {
        if !self.tick() {
            return None;
        }
        match e.get_inner_expression() {
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
                self.holds(&u.argument, sym, name, !truth)
            }
            Expression::LogicalExpression(l) => {
                let and = match l.operator {
                    LogicalOperator::And => true,
                    LogicalOperator::Or => false,
                    LogicalOperator::Coalesce => return None,
                };
                let a = self.holds(&l.left, sym, name, truth);
                let b = self.holds(&l.right, sym, name, truth);
                if and == truth {
                    both(a, b)
                } else {
                    either(a, b)
                }
            }
            Expression::CallExpression(c) if truth => self.atom(c, sym, name),
            Expression::ChainExpression(c) if truth => match &c.expression {
                ChainElement::CallExpression(c) => self.atom(c, sym, name),
                _ => None,
            },
            _ => None,
        }
    }

    fn is_sym(&self, e: &Expression<'a>, sym: SymbolId) -> bool {
        matches!(
            e.get_inner_expression(),
            Expression::Identifier(i)
                if i.reference_id
                    .get()
                    .and_then(|r| self.scoping.get_reference(r).symbol_id())
                    == Some(sym)
        )
    }

    fn atom(&mut self, c: &'a CallExpression<'a>, sym: SymbolId, name: Span) -> Cover<'a> {
        let [arg] = c.arguments.as_slice() else {
            return None;
        };
        let arg = arg.as_expression()?;
        let Expression::StaticMemberExpression(m) = c.callee.get_inner_expression() else {
            return None;
        };
        match m.property.name.as_str() {
            "startsWith" if self.is_sym(&m.object, sym) => {
                let p = self.eval(arg);
                let rest = self.unk(Tag::Unknown, "", name);
                Some(self.concat(p, rest, c.span))
            }
            "includes" | "has" if self.is_sym(arg, sym) => {
                let recv = self.eval(&m.object);
                if !recv.leaves().iter().all(|l| matches!(l, V::Array(_))) {
                    return None;
                }
                let v = self.elements(recv, c.span);
                exact(&v).then_some(v)
            }
            "test" if self.is_sym(arg, sym) => {
                let Expression::RegExpLiteral(r) = m.object.get_inner_expression() else {
                    return None;
                };
                let text = self.src.get(r.span.start as usize..r.span.end as usize)?;
                let starts = regex_starts(text)?;
                let rest = self.unk(Tag::Unknown, "", name);
                let mut out = Vec::with_capacity(starts.len());
                for s in starts {
                    out.push(self.concat(V::str(s), rest.clone(), c.span));
                }
                Some(join(out))
            }
            _ => None,
        }
    }
}

pub(super) fn regex_starts(text: &str) -> Option<Vec<String>> {
    let end = text.rfind('/')?;
    let (pattern, flags) = (text.get(1..end)?, &text[end + 1..]);
    if !flags.chars().all(|f| matches!(f, 'u' | 's' | 'd')) {
        return None;
    }
    let chars: Vec<char> = pattern.chars().collect();
    if chars.first() != Some(&'^') {
        return None;
    }
    let quantified = |i: usize| matches!(chars.get(i), Some('?' | '*' | '+' | '{'));
    let literal = |i: usize| -> Option<(char, usize)> {
        match *chars.get(i)? {
            '\\' => {
                let c = *chars.get(i + 1)?;
                (!c.is_alphanumeric() && c != '_').then_some((c, i + 2))
            }
            '^' | '$' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '/' => {
                None
            }
            c => Some((c, i + 1)),
        }
    };
    let mut starts: Vec<String> = vec![String::new()];
    let mut i = 1;
    loop {
        if let Some((c, next)) = literal(i) {
            if quantified(next) {
                break;
            }
            for s in &mut starts {
                s.push(c);
            }
            i = next;
            continue;
        }
        if chars.get(i) != Some(&'(') {
            break;
        }
        let mut j = i + 1;
        if chars.get(j) == Some(&'?') {
            if chars.get(j + 1) != Some(&':') {
                break;
            }
            j += 2;
        }
        let mut alts: Vec<String> = vec![String::new()];
        let closed = loop {
            match chars.get(j) {
                Some(')') => break true,
                Some('|') => {
                    alts.push(String::new());
                    j += 1;
                }
                _ => match literal(j) {
                    Some((c, next)) if !quantified(next) => {
                        if let Some(a) = alts.last_mut() {
                            a.push(c);
                        }
                        j = next;
                    }
                    _ => break false,
                },
            }
        };
        if !closed || quantified(j + 1) || starts.len() * alts.len() > MAX_REGEX_STARTS {
            break;
        }
        starts = starts
            .iter()
            .flat_map(|s| alts.iter().map(move |a| format!("{s}{a}")))
            .collect();
        i = j + 1;
    }
    let (mut depth, mut class, mut k) = (0usize, false, i);
    while let Some(&c) = chars.get(k) {
        match c {
            '\\' => k += 1,
            '[' if !class => class = true,
            ']' if class => class = false,
            '(' if !class => depth += 1,
            ')' if !class => depth = depth.saturating_sub(1),
            '|' if !class && depth == 0 => return None,
            _ => {}
        }
        k += 1;
    }
    starts.iter().all(|s| !s.is_empty()).then_some(starts)
}

#[cfg(test)]
mod tests {
    use super::regex_starts;

    fn starts(text: &str) -> Option<Vec<String>> {
        regex_starts(text)
    }

    #[test]
    fn a_literal_start_of_a_regular_expression() {
        let one = |s: &str| Some(vec![s.to_owned()]);
        assert_eq!(starts(r"/^\.\/handlers\//"), one("./handlers/"));
        assert_eq!(starts(r"/^services\/[^/]+\/src\//u"), one("services/"));
        assert_eq!(starts(r"/^abc$/"), one("abc"));
        assert_eq!(starts(r"/^abc?d/"), one("ab"));
        assert_eq!(starts(r"/^ab+/"), one("a"));
        assert_eq!(
            starts(r"/^(services|apps)\/x/"),
            Some(vec!["services/x".to_owned(), "apps/x".to_owned()])
        );
        assert_eq!(
            starts(r"/^(?:a|b)-(c|d)/"),
            Some(vec![
                "a-c".to_owned(),
                "a-d".to_owned(),
                "b-c".to_owned(),
                "b-d".to_owned()
            ])
        );
        assert_eq!(starts(r"/^lib\/(\w+)\//"), one("lib/"));
        assert_eq!(starts(r"/^lib\/(a|b)?x/"), one("lib/"));
    }

    #[test]
    fn expressions_without_a_literal_start() {
        assert_eq!(starts(r"/handlers\//"), None);
        assert_eq!(starts(r"/^a|b/"), None);
        assert_eq!(starts(r"/^ab(c|d)e|f/"), None);
        assert_eq!(starts(r"/^ab(c|d)+[|]/"), Some(vec!["ab".to_owned()]));
        assert_eq!(starts(r"/^abc/i"), None);
        assert_eq!(starts(r"/^abc/m"), None);
        assert_eq!(starts(r"/^abc/g"), None);
        assert_eq!(starts(r"/^abc/y"), None);
        assert_eq!(starts(r"/^\w+\/x/"), None);
        assert_eq!(starts(r"/^(a|)/"), None);
        assert_eq!(starts(r"/^a?/"), None);
        assert_eq!(starts(r"/^/"), None);
    }
}
