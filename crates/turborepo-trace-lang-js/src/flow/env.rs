use std::collections::{HashMap, HashSet, hash_map::Entry};

use oxc_ast::{AstKind, ast::*};
use oxc_semantic::AstNodes;
use oxc_span::{GetSpan, Span};
use turborepo_trace_core::{
    Origin,
    env::{
        EnvAlt, EnvArg, EnvBase, EnvCall, EnvFact, EnvName, EnvPart, EnvTerm, EnvValue,
        command_assignments, is_env_name,
    },
    eval::{PatPart, Value},
};

use super::{
    engine::{Args, Engine},
    value::{FnRef, V},
};
use crate::{
    extract::{
        evaluator::{self, Anchor, JsVal},
        origin::{self, Tag},
    },
    lexer::{Dialect, Kw, Lexer, TokKind, Token},
};

const MAX_CALLS: usize = 256;
const MAX_ARGS: usize = 6;
const MAX_ALTS: usize = 64;
const MAX_SETS: usize = 4096;
const MAX_ASSIGN_EVALS: usize = 8192;
const MAX_ASSIGN_STEPS: u64 = 400_000;
const REST_ARGS: usize = 4;
const MAX_HELPER_FNS: usize = 4096;

const ARG_FN: &str = "$env";

fn arg_marker(i: usize) -> Box<str> {
    origin::mark(Tag::Param, &format!("{ARG_FN}#{i}"), &format!("$arg{i}"))
}

fn arg_call_marker(i: usize) -> Box<str> {
    origin::mark(Tag::Param, &format!("{ARG_FN}#{i}"), &format!("$arg{i}()"))
}

fn arg_env_marker(i: usize) -> Box<str> {
    origin::mark(
        Tag::Env,
        &format!("$arg{i}"),
        &format!("process.env[$arg{i}]"),
    )
}

fn marker_index(reason: &str) -> Option<usize> {
    (0..MAX_ARGS).find(|&i| *arg_marker(i) == *reason)
}

pub(super) fn call_of_arg<'a>(reason: &str) -> Option<V<'a>> {
    marker_index(reason).map(|i| V::Js(JsVal::Unknown(arg_call_marker(i))))
}

pub(super) fn env_of_args<'a>(k: &V<'a>) -> Option<V<'a>> {
    let mut out = Vec::new();
    for l in k.leaves() {
        match l {
            V::Js(JsVal::Unknown(r)) => {
                out.push(V::Js(JsVal::Unknown(arg_env_marker(marker_index(r)?))))
            }
            V::Void => {}
            _ => return None,
        }
    }
    if out.is_empty() {
        return None;
    }
    Some(super::value::join(out))
}

pub(super) fn exact_env(reason: &str) -> Option<&str> {
    let (marks, text) = origin::parse(reason)?;
    let [(Tag::Env, name)] = marks.as_slice() else {
        return None;
    };
    if name.is_empty() || *name == "*" || name.starts_with('$') {
        return None;
    }
    (text.strip_prefix("process.env.") == Some(name)).then_some(*name)
}

struct CallRec {
    reason: Box<str>,
    call: EnvCall,
}

#[derive(Default)]
pub(crate) struct EnvState {
    calls: Vec<CallRec>,
}

impl EnvState {
    fn part_of(&self, reason: &str) -> Option<EnvPart> {
        if let Some(i) = marker_index(reason) {
            return Some(EnvPart::Arg(i as u32));
        }
        for i in 0..MAX_ARGS {
            if *arg_call_marker(i) == *reason {
                return Some(EnvPart::ArgCall(i as u32));
            }
            if *arg_env_marker(i) == *reason {
                return Some(EnvPart::Var(EnvName::Arg(i as u32)));
            }
        }
        if let Some(name) = exact_env(reason) {
            return Some(EnvPart::Var(EnvName::Name(name.to_owned())));
        }
        if origin::has_tag(reason, Tag::Ref) {
            return self
                .calls
                .iter()
                .position(|c| *c.reason == *reason)
                .map(|k| EnvPart::Call(k as u32));
        }
        None
    }

    fn unknown(reason: &str) -> EnvAlt {
        let mut text = origin::strip(reason);
        if text.len() > 160 {
            let mut n = 160;
            while !text.is_char_boundary(n) {
                n -= 1;
            }
            text.truncate(n);
        }
        EnvAlt::Unknown(text)
    }

    fn reason_alt(&self, reason: &str) -> EnvAlt {
        match self.part_of(reason) {
            Some(p) => EnvAlt::Term(EnvTerm {
                base: EnvBase::Str,
                parts: vec![p],
            }),
            None => Self::unknown(reason),
        }
    }

    fn value_alts(&self, base: EnvBase, v: &Value, out: &mut Vec<EnvAlt>) {
        match v {
            Value::Str(s) => {
                if base == EnvBase::Str && s.is_empty() {
                    return;
                }
                out.push(EnvAlt::Term(EnvTerm {
                    base,
                    parts: if s.is_empty() {
                        Vec::new()
                    } else {
                        vec![EnvPart::Lit(s.clone())]
                    },
                }));
            }
            Value::Unknown { reason } => match self.part_of(reason) {
                Some(p) => out.push(EnvAlt::Term(EnvTerm {
                    base,
                    parts: vec![p],
                })),
                None if base == EnvBase::FileDir => out.push(EnvAlt::Term(EnvTerm {
                    base,
                    parts: vec![EnvPart::Wild],
                })),
                None => out.push(Self::unknown(reason)),
            },
            Value::Pattern(parts) => {
                let mut ps = Vec::with_capacity(parts.len());
                for (i, p) in parts.iter().enumerate() {
                    match p {
                        PatPart::Lit(s) => ps.push(EnvPart::Lit(s.clone())),
                        PatPart::Wild { reason } => match self.part_of(reason) {
                            Some(p) => ps.push(p),
                            None if i == 0 && base != EnvBase::FileDir => {
                                out.push(Self::unknown(reason));
                                return;
                            }
                            None => ps.push(EnvPart::Wild),
                        },
                    }
                }
                out.push(EnvAlt::Term(EnvTerm { base, parts: ps }));
            }
            Value::Alternatives(a) => {
                for x in a {
                    self.value_alts(base, x, out);
                }
            }
        }
    }

    fn js_alts(&self, j: &JsVal, out: &mut Vec<EnvAlt>) {
        match j {
            JsVal::Str(v) => self.value_alts(EnvBase::Str, v, out),
            JsVal::Path(Anchor::Tmp, _) | JsVal::Url(Anchor::Tmp, _) => {}
            JsVal::Path(an, v) | JsVal::Url(an, v) => {
                let base = match an {
                    Anchor::Cwd => EnvBase::Cwd,
                    _ => EnvBase::FileDir,
                };
                self.value_alts(base, &evaluator::normalize_value(v.clone(), true), out);
            }
            JsVal::Unknown(r) => out.push(self.reason_alt(r)),
            JsVal::File => out.push(EnvAlt::Unknown("__filename".into())),
            JsVal::FileUrl => out.push(EnvAlt::Unknown("import.meta.url".into())),
            JsVal::Resolved(m, _) => {
                out.push(EnvAlt::Unknown(m.to_string()));
            }
            JsVal::Alts(vs) => vs.iter().for_each(|x| self.js_alts(x, out)),
            JsVal::Obj(_) | JsVal::Func(_) | JsVal::Arr(_) => {}
        }
    }

    fn alts(&self, v: &V<'_>, out: &mut Vec<EnvAlt>) {
        for l in v.leaves() {
            match l {
                V::Js(j) => self.js_alts(j, out),
                V::Import(i) => {
                    out.push(EnvAlt::Unknown(format!("imported {}#{}", i.module, i.name)))
                }
                V::Void
                | V::Object(_)
                | V::Array(_)
                | V::Func(_)
                | V::Builtin(_)
                | V::Method(..)
                | V::Loader(_)
                | V::Bool(_)
                | V::Num(_)
                | V::Regex(..)
                | V::NextJestFactory
                | V::NextJestValue(_)
                | V::Alts(_) => {}
            }
        }
    }

    fn finish(&self, alts: Vec<EnvAlt>) -> EnvValue {
        let mut out: Vec<EnvAlt> = Vec::new();
        for a in alts {
            if !out.contains(&a) {
                out.push(a);
                if out.len() > MAX_ALTS {
                    out = vec![EnvAlt::Unknown("too many alternatives".into())];
                    break;
                }
            }
        }
        let mut map: Vec<(u32, u32)> = Vec::new();
        let mut calls: Vec<EnvCall> = Vec::new();
        self.remap(&mut out, &mut map, &mut calls);
        EnvValue { alts: out, calls }
    }

    fn remap(&self, alts: &mut [EnvAlt], map: &mut Vec<(u32, u32)>, calls: &mut Vec<EnvCall>) {
        for a in alts {
            let EnvAlt::Term(t) = a else { continue };
            for p in &mut t.parts {
                let EnvPart::Call(k) = p else { continue };
                if let Some(m) = map.iter().find(|m| m.0 == *k) {
                    *k = m.1;
                    continue;
                }
                let Some(rec) = self.calls.get(*k as usize) else {
                    continue;
                };
                let new = calls.len() as u32;
                map.push((*k, new));
                let mut c = rec.call.clone();
                calls.push(EnvCall {
                    module: String::new(),
                    export: String::new(),
                    args: Vec::new(),
                });
                for arg in &mut c.args {
                    self.remap(&mut arg.value, map, calls);
                    if let Some(r) = &mut arg.returns {
                        self.remap(r, map, calls);
                    }
                }
                calls[new as usize] = c;
                *k = new;
            }
        }
    }

    pub(super) fn value_of(&self, val: &JsVal) -> EnvValue {
        let mut alts = Vec::new();
        self.js_alts(val, &mut alts);
        self.finish(alts)
    }

    pub(super) fn uses(&self, val: &JsVal) -> Vec<(Origin, EnvValue)> {
        let mut buckets: Vec<(Origin, Vec<EnvAlt>)> = Vec::new();
        for leaf in evaluator::split_alts(val.clone()) {
            let mut reasons: Vec<Box<str>> = Vec::new();
            let mut alts = Vec::new();
            match &leaf {
                JsVal::Unknown(r) => {
                    reasons.push(r.clone());
                    alts.push(self.reason_alt(r));
                }
                JsVal::Str(v) if leading_wild(v) => {
                    evaluator::wild_reasons(v, &mut reasons);
                    self.value_alts(EnvBase::Str, v, &mut alts);
                }
                JsVal::Path(Anchor::Cwd, v) | JsVal::Url(Anchor::Cwd, v) => {
                    let v = evaluator::normalize_value(v.clone(), true);
                    if !leading_wild(&v) {
                        continue;
                    }
                    evaluator::wild_reasons(&v, &mut reasons);
                    self.value_alts(EnvBase::Cwd, &v, &mut alts);
                }
                _ => continue,
            }
            let (o, _) = origin::combine(reasons.iter().map(|r| &**r));
            if !matches!(o, Origin::Env | Origin::Call) {
                continue;
            }
            match buckets.iter_mut().find(|b| b.0 == o) {
                Some(b) => b.1.extend(alts),
                None => buckets.push((o, alts)),
            }
        }
        buckets
            .into_iter()
            .map(|(o, alts)| (o, self.finish(alts)))
            .collect()
    }
}

fn leading_wild(v: &Value) -> bool {
    match v {
        Value::Unknown { .. } => true,
        Value::Pattern(p) => matches!(p.first(), Some(PatPart::Wild { .. })),
        _ => false,
    }
}

impl<'a> Engine<'a, '_> {
    pub(super) fn import_call(
        &mut self,
        module: &str,
        export: &str,
        args: &Args<'a>,
        span: Span,
    ) -> V<'a> {
        let payload = format!("{module}#{export}");
        if args.has_rest() || args.positional().len() > MAX_ARGS {
            return self.unk(Tag::Call, &payload, span);
        }
        let vals: Vec<V<'a>> = args.positional().to_vec();
        let mut call = EnvCall {
            module: module.to_owned(),
            export: export.to_owned(),
            args: Vec::with_capacity(vals.len()),
        };
        for v in &vals {
            let arg = self.env_arg(v, span);
            call.args.push(arg);
        }
        let k = match self.env.calls.iter().position(|c| c.call == call) {
            Some(k) => k,
            None => {
                if self.env.calls.len() >= MAX_CALLS {
                    return self.unk(Tag::Call, &payload, span);
                }
                let text = self.text(span);
                let reason = origin::mark(
                    Tag::Call,
                    &payload,
                    &origin::mark(Tag::Ref, &self.env.calls.len().to_string(), &text),
                );
                self.env.calls.push(CallRec { reason, call });
                self.env.calls.len() - 1
            }
        };
        V::Js(JsVal::Unknown(self.env.calls[k].reason.clone()))
    }

    fn env_arg(&mut self, v: &V<'a>, span: Span) -> EnvArg {
        let mut arg = EnvArg::default();
        self.env.alts(v, &mut arg.value);
        let fns: Vec<FnRef<'a>> = v
            .leaves()
            .iter()
            .filter_map(|l| match l {
                V::Func(f) => Some(*f),
                _ => None,
            })
            .collect();
        if !fns.is_empty() {
            let mut returns = Vec::new();
            for f in fns {
                let r = self.inline(f, &Args::of(Vec::new()), span);
                self.env.alts(&r, &mut returns);
            }
            arg.returns = Some(returns);
        }
        arg
    }

    fn assigned(&mut self, e: &'a Expression<'a>, deep: bool, out: &mut Vec<EnvAlt>) {
        let Some(v) = self.site(e) else {
            out.push(EnvAlt::Unknown(self.text(e.span())));
            return;
        };
        self.env.alts(&v, out);
        if !deep {
            return;
        }
        for l in v.into_leaves() {
            match l {
                V::Func(f) => {
                    let r = self.site_inline(f, &Args::of(Vec::new()));
                    self.env.alts(&r, out);
                }
                V::Object(o) => self.env.alts(&o.values(), out),
                V::Array(a) => self.env.alts(&a.elements(), out),
                _ => {}
            }
        }
    }

    fn summarize(&mut self, f: FnRef<'a>) -> Option<EnvValue> {
        let params = match f {
            FnRef::Function(func) => &func.params,
            FnRef::Arrow(a) => &a.params,
        };
        let n = if params.rest.is_some() {
            REST_ARGS.max(params.items.len())
        } else {
            params.items.len()
        };
        if n > MAX_ARGS {
            return None;
        }
        let args = Args::of(
            (0..n)
                .map(|i| V::Js(JsVal::Unknown(arg_marker(i))))
                .collect(),
        );
        let v = self.site_inline(f, &args);
        let mut alts = Vec::new();
        self.env.alts(&v, &mut alts);
        let value = self.env.finish(alts);
        let template = !value.alts.is_empty()
            && value.alts.iter().all(|a| matches!(a, EnvAlt::Term(_)))
            && value.alts.iter().any(|a| match a {
                EnvAlt::Term(t) => t
                    .parts
                    .iter()
                    .any(|p| matches!(p, EnvPart::Var(_) | EnvPart::Call(_))),
                EnvAlt::Unknown(_) => false,
            });
        template.then_some(value)
    }
}

fn is_process_env(obj: &Expression<'_>) -> bool {
    match obj.get_inner_expression() {
        Expression::StaticMemberExpression(m) => {
            m.property.name == "env"
                && matches!(m.object.get_inner_expression(), Expression::Identifier(id) if id.name == "process")
        }
        _ => false,
    }
}

fn not_an_assignment(callee: &Expression<'_>) -> bool {
    let mut e = callee;
    loop {
        match e.get_inner_expression() {
            Expression::StaticMemberExpression(m) => e = &m.object,
            Expression::ComputedMemberExpression(m) => e = &m.object,
            Expression::CallExpression(c) => e = &c.callee,
            Expression::Identifier(id) => {
                return matches!(
                    id.name.as_str(),
                    "expect" | "assert" | "console" | "describe" | "it" | "test"
                );
            }
            _ => return false,
        }
    }
}

fn shell_value(v: &str) -> Vec<EnvAlt> {
    if v.is_empty() {
        return Vec::new();
    }
    for prefix in ["$PWD/", "${PWD}/", "$(pwd)/"] {
        if let Some(rest) = v.strip_prefix(prefix)
            && !rest.contains(['$', '`'])
        {
            return vec![EnvAlt::Term(EnvTerm {
                base: EnvBase::Cwd,
                parts: vec![EnvPart::Lit(rest.to_owned())],
            })];
        }
    }
    if v.contains(['$', '`']) {
        return vec![EnvAlt::Unknown(format!("shell expansion {v}"))];
    }
    vec![EnvAlt::Term(EnvTerm::str(v))]
}

struct TopFn<'a> {
    name: &'a str,
    f: FnRef<'a>,
    exports: Vec<String>,
    envish: bool,
}

fn top_functions<'a>(program: &'a Program<'a>, text: &str) -> Vec<TopFn<'a>> {
    fn declared<'a>(d: &'a Declaration<'a>, exported: bool, out: &mut Vec<TopFn<'a>>) {
        match d {
            Declaration::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    out.push(TopFn {
                        name: id.name.as_str(),
                        f: FnRef::Function(f),
                        exports: if exported {
                            vec![id.name.as_str().to_owned()]
                        } else {
                            Vec::new()
                        },
                        envish: false,
                    });
                }
            }
            Declaration::VariableDeclaration(v) => {
                for d in &v.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let f = match d.init.as_ref().map(|e| e.get_inner_expression()) {
                        Some(Expression::ArrowFunctionExpression(a)) => FnRef::Arrow(a),
                        Some(Expression::FunctionExpression(f)) => FnRef::Function(f),
                        _ => continue,
                    };
                    out.push(TopFn {
                        name: id.name.as_str(),
                        f,
                        exports: if exported {
                            vec![id.name.as_str().to_owned()]
                        } else {
                            Vec::new()
                        },
                        envish: false,
                    });
                }
            }
            _ => {}
        }
    }
    let mut out: Vec<TopFn<'a>> = Vec::new();
    let mut named: Vec<(&str, String)> = Vec::new();
    for s in &program.body {
        match s {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    out.push(TopFn {
                        name: id.name.as_str(),
                        f: FnRef::Function(f),
                        exports: Vec::new(),
                        envish: false,
                    });
                }
            }
            Statement::VariableDeclaration(v) => {
                for d in &v.declarations {
                    let BindingPattern::BindingIdentifier(id) = &d.id else {
                        continue;
                    };
                    let f = match d.init.as_ref().map(|e| e.get_inner_expression()) {
                        Some(Expression::ArrowFunctionExpression(a)) => FnRef::Arrow(a),
                        Some(Expression::FunctionExpression(f)) => FnRef::Function(f),
                        _ => continue,
                    };
                    out.push(TopFn {
                        name: id.name.as_str(),
                        f,
                        exports: Vec::new(),
                        envish: false,
                    });
                }
            }
            Statement::ExportDeclaration(d) => declared(&d.declaration, true, &mut out),
            Statement::ExportDefaultDeclaration(d) => {
                if let ExportDefaultDeclarationKind::FunctionDeclaration(f) = &d.declaration {
                    out.push(TopFn {
                        name: f.id.as_ref().map_or("default", |id| id.name.as_str()),
                        f: FnRef::Function(f),
                        exports: vec!["default".to_owned()],
                        envish: false,
                    });
                }
            }
            Statement::ExportNamedDeclaration(n) => {
                for sp in &n.specifiers {
                    if let (ModuleExportName::IdentifierReference(l), Some(e)) =
                        (&sp.local, export_name(&sp.exported))
                    {
                        named.push((l.name.as_str(), e));
                    }
                }
            }
            _ => {}
        }
    }
    let mut index: HashMap<&'a str, usize> = HashMap::new();
    for (i, f) in out.iter().enumerate() {
        index.entry(f.name).or_insert(i);
    }
    for (local, exported) in named {
        if let Some(&i) = index.get(local)
            && !out[i].exports.contains(&exported)
        {
            out[i].exports.push(exported);
        }
    }
    let body = |f: &TopFn<'a>| -> &str {
        let sp = f.f.span();
        text.get(sp.start as usize..sp.end as usize).unwrap_or("")
    };
    let mut callers: HashMap<&'a str, Vec<usize>> = HashMap::new();
    let mut envish: Vec<usize> = Vec::new();
    for (i, f) in out.iter_mut().enumerate() {
        if i >= MAX_HELPER_FNS {
            f.envish = true;
            envish.push(i);
            continue;
        }
        let b = body(f);
        if b.contains("process.env") {
            f.envish = true;
            envish.push(i);
            continue;
        }
        called(b, |name| {
            if let Some((&name, _)) = index.get_key_value(name) {
                callers.entry(name).or_default().push(i);
            }
        });
    }
    while let Some(j) = envish.pop() {
        let name = out[j].name;
        let Some(cs) = callers.remove(name) else {
            continue;
        };
        for i in cs {
            if !out[i].envish {
                out[i].envish = true;
                envish.push(i);
            }
        }
    }
    out
}

fn called(b: &str, mut f: impl FnMut(&str)) {
    let bytes = b.as_bytes();
    let mut at = 0;
    while let Some(open) = memchr::memchr(b'(', &bytes[at..]) {
        let open = at + open;
        let mut start = open;
        for (i, c) in b[..open].char_indices().rev() {
            if !is_ident_char(c) {
                break;
            }
            start = i;
        }
        if start < open {
            f(&b[start..open]);
        }
        at = open + 1;
    }
}

fn is_ident_char(c: char) -> bool {
    oxc_syntax::identifier::is_identifier_part(c)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn export_name(n: &ModuleExportName<'_>) -> Option<String> {
    match n {
        ModuleExportName::IdentifierName(i) => Some(i.name.as_str().to_owned()),
        ModuleExportName::IdentifierReference(i) => Some(i.name.as_str().to_owned()),
        ModuleExportName::StringLiteral(s) => s.value.as_str().map(str::to_owned),
    }
}

fn name_literal<'a>(e: &'a Expression<'a>) -> Option<&'a str> {
    match e {
        Expression::StringLiteral(s) => s.value.as_str().filter(|n| is_env_name(n)),
        _ => None,
    }
}

struct CallName<'a> {
    name: &'a str,
    first: usize,
    repeated: bool,
}

#[derive(Default)]
struct CallAlts {
    items: Vec<(EnvAlt, Option<usize>)>,
    index: HashMap<EnvAlt, usize>,
    overflow: bool,
}

impl CallAlts {
    fn insert(&mut self, owner: Option<usize>, alt: EnvAlt) -> bool {
        if let Some(&pos) = self.index.get(&alt) {
            if owner.is_none() || self.items[pos].1 != owner {
                self.items[pos].1 = None;
            }
            return true;
        }
        if self.items.len() > MAX_ALTS {
            self.overflow = true;
            return false;
        }
        let pos = self.items.len();
        self.index.insert(alt.clone(), pos);
        self.items.push((alt, owner));
        true
    }

    fn alts_excluding(&self, only_at: Option<usize>) -> Vec<EnvAlt> {
        self.items
            .iter()
            .filter(|(_, owner)| only_at.is_none() || *owner != only_at)
            .map(|(alt, _)| alt.clone())
            .collect()
    }
}

struct Sets {
    facts: Vec<EnvFact>,
    seen: HashSet<(String, EnvValue, bool)>,
    count: usize,
    evals: usize,
    start_steps: u64,
}

impl Sets {
    fn exhausted(&self, engine: &Engine<'_, '_>) -> bool {
        self.count >= MAX_SETS
            || self.evals >= MAX_ASSIGN_EVALS
            || engine.total_steps().saturating_sub(self.start_steps) >= MAX_ASSIGN_STEPS
    }

    fn eval_assigned<'a>(
        &mut self,
        engine: &mut Engine<'a, '_>,
        e: &'a Expression<'a>,
        deep: bool,
        out: &mut Vec<EnvAlt>,
    ) {
        self.evals += 1;
        engine.assigned(e, deep, out);
    }

    fn push_exhausted(&mut self, name: &str, at: u32, expr: Option<Span>) {
        let value = EnvValue {
            alts: vec![EnvAlt::Unknown("too many assignments in one file".into())],
            calls: Vec::new(),
        };
        if !self.seen.insert((name.to_owned(), value.clone(), false)) {
            return;
        }
        self.count += 1;
        self.facts.push(EnvFact::Set {
            name: name.to_owned(),
            line: at,
            value,
            candidate: false,
            at: expr.map(|s| [s.start, s.end]),
        });
    }

    fn push(
        &mut self,
        state: &EnvState,
        name: &str,
        at: u32,
        alts: Vec<EnvAlt>,
        expr: Option<Span>,
        candidate: bool,
    ) {
        if alts.is_empty() {
            return;
        }
        let value = if self.count >= MAX_SETS {
            EnvValue {
                alts: vec![EnvAlt::Unknown("too many assignments in one file".into())],
                calls: Vec::new(),
            }
        } else {
            state.finish(alts)
        };
        if !self
            .seen
            .insert((name.to_owned(), value.clone(), candidate))
        {
            return;
        }
        self.count += 1;
        let unknown = value.alts.iter().any(|a| matches!(a, EnvAlt::Unknown(_)));
        self.facts.push(EnvFact::Set {
            name: name.to_owned(),
            line: at,
            value,
            candidate,
            at: expr.filter(|_| unknown).map(|s| [s.start, s.end]),
        });
    }
}

fn collect_call<'a>(engine: &mut Engine<'a, '_>, sets: &mut Sets, c: &'a CallExpression<'a>) {
    if c.arguments.len() < 2 || not_an_assignment(&c.callee) {
        return;
    }
    let mut names: Vec<CallName<'a>> = Vec::new();
    let mut name_pos: HashMap<&'a str, usize> = HashMap::new();
    for (i, a) in c.arguments.iter().enumerate() {
        let Some(name) = a.as_expression().and_then(name_literal) else {
            continue;
        };
        match name_pos.entry(name) {
            Entry::Vacant(e) => {
                e.insert(names.len());
                names.push(CallName {
                    name,
                    first: i,
                    repeated: false,
                });
            }
            Entry::Occupied(e) => {
                names[*e.get()].repeated = true;
            }
        }
    }
    if names.is_empty() {
        return;
    }
    if sets.exhausted(engine) {
        for entry in names {
            sets.push_exhausted(entry.name, c.span.start, None);
        }
        return;
    }
    let mut pool = CallAlts::default();
    let mut arg_alts = Vec::new();
    let mut budget_hit = false;
    for (j, arg) in c.arguments.iter().enumerate() {
        if let Some(name) = arg.as_expression().and_then(name_literal) {
            let entry = &names[name_pos[name]];
            if j != entry.first {
                continue;
            }
            let owner = (!entry.repeated).then_some(j);
            if !pool.insert(owner, EnvAlt::Term(EnvTerm::str(name))) {
                break;
            }
            continue;
        }
        if sets.exhausted(engine) {
            budget_hit = true;
            break;
        }
        arg_alts.clear();
        match arg.as_expression() {
            Some(e) => sets.eval_assigned(engine, e, true, &mut arg_alts),
            None => {
                sets.evals += 1;
                arg_alts.push(EnvAlt::Unknown(engine.text(arg.span())));
            }
        }
        let mut overflow = false;
        for alt in arg_alts.drain(..) {
            if !pool.insert(Some(j), alt) {
                overflow = true;
                break;
            }
        }
        if overflow {
            break;
        }
    }
    if budget_hit {
        for entry in names {
            sets.push_exhausted(entry.name, c.span.start, None);
        }
        return;
    }
    if pool.overflow {
        for entry in names {
            if sets.count >= MAX_SETS {
                sets.push_exhausted(entry.name, c.span.start, None);
            } else {
                sets.push(
                    &engine.env,
                    entry.name,
                    c.span.start,
                    vec![EnvAlt::Unknown("too many alternatives".into())],
                    None,
                    true,
                );
            }
        }
        return;
    }
    for entry in names {
        if sets.count >= MAX_SETS {
            sets.push_exhausted(entry.name, c.span.start, None);
            continue;
        }
        let only_at = (!entry.repeated).then_some(entry.first);
        let alts = pool.alts_excluding(only_at);
        sets.push(&engine.env, entry.name, c.span.start, alts, None, true);
    }
}

pub(super) fn collect<'a>(engine: &mut Engine<'a, '_>, nodes: &AstNodes<'a>) -> Vec<EnvFact> {
    let text = engine.src;
    let mut sets = Sets {
        facts: Vec::new(),
        seen: Default::default(),
        count: 0,
        evals: 0,
        start_steps: engine.total_steps(),
    };
    let mut program: Option<&'a Program<'a>> = None;
    for node in nodes.iter() {
        match node.kind() {
            AstKind::Program(p) => program = Some(p),
            AstKind::AssignmentExpression(a) => {
                let (obj, name) = match &a.left {
                    AssignmentTarget::StaticMemberExpression(m) => {
                        (&m.object, Some(m.property.name.as_str()))
                    }
                    AssignmentTarget::ComputedMemberExpression(m) => (
                        &m.object,
                        match &m.expression {
                            Expression::StringLiteral(s) => s.value.as_str(),
                            _ => None,
                        },
                    ),
                    _ => continue,
                };
                let Some(name) = name else { continue };
                if !(is_env_name(name) || is_process_env(obj)) {
                    continue;
                }
                if sets.exhausted(engine) {
                    sets.push_exhausted(name, a.span.start, Some(a.right.span()));
                    continue;
                }
                let mut alts = Vec::new();
                match a.operator {
                    AssignmentOperator::Assign
                    | AssignmentOperator::LogicalOr
                    | AssignmentOperator::LogicalNullish
                    | AssignmentOperator::LogicalAnd => {
                        sets.eval_assigned(engine, &a.right, false, &mut alts)
                    }
                    _ => alts.push(EnvAlt::Unknown(engine.text(a.span))),
                }
                sets.push(
                    &engine.env,
                    name,
                    a.span.start,
                    alts,
                    Some(a.right.span()),
                    false,
                );
            }
            AstKind::ObjectExpression(o) => {
                let mut spread = false;
                for prop in &o.properties {
                    let p = match prop {
                        ObjectPropertyKind::ObjectProperty(p) => p,
                        ObjectPropertyKind::SpreadProperty(_) => {
                            spread = true;
                            continue;
                        }
                    };
                    if p.computed || p.method || p.kind != PropertyKind::Init {
                        continue;
                    }
                    if p.shorthand && !spread {
                        continue;
                    }
                    let name = match &p.key {
                        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
                        PropertyKey::StringLiteral(s) => s.value.as_str(),
                        _ => None,
                    };
                    let Some(name) = name.filter(|n| is_env_name(n)) else {
                        continue;
                    };
                    if sets.exhausted(engine) {
                        sets.push_exhausted(name, p.span.start, Some(p.value.span()));
                        continue;
                    }
                    let mut alts = Vec::new();
                    sets.eval_assigned(engine, &p.value, false, &mut alts);
                    sets.push(
                        &engine.env,
                        name,
                        p.span.start,
                        alts,
                        Some(p.value.span()),
                        false,
                    );
                }
            }
            AstKind::CallExpression(c) => collect_call(engine, &mut sets, c),
            AstKind::StringLiteral(s) => {
                let Some(v) = s.value.as_str() else { continue };
                if !v.contains('=') {
                    continue;
                }
                for (name, value, _) in command_assignments(v) {
                    sets.push(
                        &engine.env,
                        name,
                        s.span.start,
                        shell_value(value),
                        None,
                        false,
                    );
                }
            }
            AstKind::TemplateLiteral(t) => {
                for (i, q) in t.quasis.iter().enumerate() {
                    let raw = q.value.raw.as_str();
                    if !raw.contains('=') {
                        continue;
                    }
                    for (name, value, at_end) in command_assignments(raw) {
                        let mut alts = Vec::new();
                        match (at_end, t.expressions.get(i)) {
                            (true, Some(e)) => {
                                let next = t.quasis.get(i + 1).map_or("", |q| q.value.raw.as_str());
                                let ends = (next.is_empty() && i + 2 >= t.quasis.len())
                                    || next.starts_with([
                                        ' ', '\t', '\n', ';', '&', '|', ')', '"', '\'',
                                    ]);
                                if ends {
                                    if sets.exhausted(engine) {
                                        sets.push_exhausted(name, t.span.start, None);
                                        continue;
                                    }
                                    sets.eval_assigned(engine, e, false, &mut alts);
                                } else {
                                    alts.push(EnvAlt::Unknown(engine.text(t.span)));
                                }
                            }
                            (true, None) => {}
                            (false, _) => alts = shell_value(value),
                        }
                        sets.push(&engine.env, name, t.span.start, alts, None, false);
                    }
                }
            }
            _ => {}
        }
    }
    let mut facts = sets.facts;
    if let Some(p) = program
        && text.contains("process.env[")
    {
        for f in top_functions(p, text) {
            if f.exports.is_empty() || !f.envish {
                continue;
            }
            let Some(value) = engine.summarize(f.f) else {
                continue;
            };
            for export in f.exports {
                facts.push(EnvFact::Helper {
                    export,
                    value: value.clone(),
                });
            }
        }
    }
    facts
}

struct Significant<'s> {
    src: &'s [u8],
    lexer: Lexer<'s>,
    current: Option<Token>,
    last: Option<u8>,
    ambiguous_regex: bool,
    after_ambiguous_regex: bool,
}

impl<'s> Significant<'s> {
    fn new(src: &'s [u8], dialect: Dialect) -> Self {
        Self {
            src,
            lexer: Lexer::new(src, dialect),
            current: None,
            last: None,
            ambiguous_regex: false,
            after_ambiguous_regex: false,
        }
    }

    fn before(&mut self, up_to: usize) -> Option<u8> {
        let up_to = up_to.min(self.src.len());
        loop {
            let token = match self.current {
                Some(token) => token,
                None => {
                    let token = self.lexer.next_token();
                    self.current = Some(token);
                    token
                }
            };
            if token.kind == TokKind::Eof || token.start as usize >= up_to {
                break;
            }
            if token.end as usize > up_to {
                if token.kind == TokKind::Regex || self.after_ambiguous_regex {
                    self.ambiguous_regex = true;
                }
                break;
            }
            if token.kind == TokKind::Regex
                && (matches!(self.last, Some(b'}' | b'>'))
                    || matches!(token.prev_kw, Kw::Of | Kw::Await | Kw::Yield))
            {
                self.after_ambiguous_regex = true;
            }
            self.current = None;
            if token.kind == TokKind::TripleSlash {
                continue;
            }
            self.last = token
                .end
                .checked_sub(1)
                .and_then(|end| self.src.get(end as usize).copied());
        }
        self.last
    }

    fn uncertain(&mut self) -> bool {
        self.ambiguous_regex || self.lexer.jsx_failed() || self.lexer.take_error().is_some()
    }
}

pub(crate) fn may_have_facts(src: &[u8], dialect: Dialect) -> bool {
    if src.len() > super::MAX_BYTES {
        return true;
    }
    let n = src.len();
    let skip_ws = |mut j: usize| {
        while j < n && matches!(src[j], b' ' | b'\t' | b'\r' | b'\n') {
            j += 1;
        }
        j
    };
    let assigns = |j: usize| {
        src.get(j) == Some(&b'=') && !matches!(src.get(j + 1), Some(b'=' | b'>'))
            || (matches!(src.get(j), Some(b'|' | b'?' | b'&'))
                && src.get(j + 1) == src.get(j)
                && src.get(j + 2) == Some(&b'='))
            || (matches!(src.get(j), Some(b'+' | b'-' | b'*' | b'/' | b'%'))
                && src.get(j + 1) == Some(&b'='))
    };
    for at in memchr::memmem::find_iter(src, b"process.env") {
        let mut j = at + b"process.env".len();
        match src.get(j) {
            Some(b'[') => return true,
            Some(b'.') | Some(b'?') => {
                j += 1;
                if src.get(j) == Some(&b'.') {
                    j += 1;
                }
                while j < n && is_ident_byte(src[j]) {
                    j += 1;
                }
                if assigns(skip_ws(j)) {
                    return true;
                }
            }
            _ => {
                if assigns(skip_ws(j)) {
                    return true;
                }
            }
        }
    }
    let mut sig = Significant::new(src, dialect);
    let mut spread = None;
    let mut i = 0;
    while i < n {
        let c = src[i];
        if !(c.is_ascii_uppercase() || c == b'_') {
            if is_ident_byte(c) {
                while i < n && is_ident_byte(src[i]) {
                    i += 1;
                }
            } else {
                if c == b'.' && src.get(i + 1) == Some(&b'.') && src.get(i + 2) == Some(&b'.') {
                    spread = Some(i);
                }
                i += 1;
            }
            continue;
        }
        let s = i;
        let mut upper = false;
        let mut ok = true;
        while i < n && is_ident_byte(src[i]) {
            let b = src[i];
            upper |= b.is_ascii_uppercase();
            ok &= b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_';
            i += 1;
        }
        if !ok || !upper || i - s < 3 {
            continue;
        }
        let prev = if s > 0 { src[s - 1] } else { b' ' };
        let quoted = matches!(prev, b'\'' | b'"' | b'`') && src.get(i) == Some(&prev);
        let j = skip_ws(if quoted { i + 1 } else { i });
        let next = src.get(j).copied().unwrap_or(b' ');
        if prev == b'.' && assigns(j) {
            return true;
        }
        if !quoted && j == i && assigns(j) && matches!(prev, b' ' | b'\'' | b'"' | b'`' | b';') {
            return true;
        }
        let before = sig.before(if quoted { s - 1 } else { s });
        match (before, next) {
            (Some(b'{' | b','), b':') if src.get(j + 1) != Some(&b':') => return true,
            (Some(b'{' | b','), b'}' | b',') if !quoted => {
                if spread.is_some_and(|p| p >= s.saturating_sub(2048)) {
                    return true;
                }
            }
            (Some(b'('), b',') | (Some(b','), b',' | b')') if quoted => return true,
            (Some(b'['), b']') if quoted && assigns(skip_ws(j + 1)) => return true,
            _ => {}
        }
    }
    sig.uncertain()
}

pub(super) fn set_lines(facts: &mut [EnvFact], text: &str) {
    if facts.is_empty() {
        return;
    }
    let idx = turborepo_trace_core::lexkit::LineIndex::new(text.as_bytes());
    for f in facts {
        match f {
            EnvFact::Set { line, .. } | EnvFact::Use { line, .. } => {
                *line = idx.line_col(*line).line;
            }
            EnvFact::Helper { .. } => {}
        }
    }
}
