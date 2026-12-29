use std::rc::Rc;

use oxc_ast::ast::{ArrowFunctionExpression, Function};
use oxc_span::Span;
use turborepo_trace_core::eval::{MAX_KNOWN_STR, Value};

use crate::extract::{
    evaluator::JsVal,
    origin::{self, Tag},
};

pub(crate) const MAX_ALTS: usize = 64;
const SCALAR: &str = "@unknown[] number or\tboolean";
pub(crate) const MAX_ITEMS: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum V<'a> {
    Js(JsVal),
    Void,
    Bool(bool),
    Num(Rc<str>),
    Regex(Rc<str>, Rc<str>),
    Object(Rc<ObjV<'a>>),
    Array(Rc<ArrV<'a>>),
    Func(FnRef<'a>),
    Builtin(Builtin),
    Method(Builtin, Rc<str>),
    Loader(Rc<crate::extract::evaluator::Start>),

    Import(Rc<ImportRef>),
    Alts(Rc<Vec<V<'a>>>),
    NextJestFactory,
    NextJestValue(Rc<V<'a>>),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Trust {
    Fresh,
    Tracked,
    Shared,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ObjV<'a> {
    pub props: Vec<(Rc<str>, V<'a>)>,
    pub open: Option<V<'a>>,
    pub exact: Vec<Rc<str>>,
    pub late: Option<V<'a>>,
    pub trust: Trust,
    pub map: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ArrV<'a> {
    pub elems: Vec<V<'a>>,
    pub rest: Option<V<'a>>,
    pub trust: Trust,
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum FnRef<'a> {
    Function(&'a Function<'a>),
    Arrow(&'a ArrowFunctionExpression<'a>),
}

impl FnRef<'_> {
    pub(crate) fn span(&self) -> Span {
        match self {
            FnRef::Function(f) => f.span,
            FnRef::Arrow(f) => f.span,
        }
    }
}

impl PartialEq for FnRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.span() == other.span()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImportRef {
    pub module: Box<str>,
    pub name: Box<str>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Builtin {
    Os,
    Fs,
    FsPromises,
    Module,
    Object,
    Array,
    Json,
    Promise,
    SetCtor,
    MapCtor,
    Tmp,
}

impl<'a> V<'a> {
    pub(crate) fn str(s: impl Into<String>) -> V<'a> {
        let s = s.into();
        if s.len() > MAX_KNOWN_STR {
            return V::unknown(Tag::Unknown, "", "string too long");
        }
        V::Js(JsVal::Str(Value::Str(s)))
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        let mut steps = 8_192u32;
        let mut seen: Vec<*const ()> = Vec::new();
        fn value_bytes(v: &Value, steps: &mut u32) -> usize {
            if *steps == 0 {
                return usize::MAX / 4;
            }
            *steps -= 1;
            match v {
                Value::Str(s) => s.len(),
                Value::Unknown { reason } => reason.len(),
                Value::Pattern(p) => p
                    .iter()
                    .map(|x| match x {
                        turborepo_trace_core::eval::PatPart::Lit(s) => s.len(),
                        turborepo_trace_core::eval::PatPart::Wild { reason } => reason.len(),
                    })
                    .sum(),
                Value::Alternatives(a) => a.iter().map(|x| value_bytes(x, steps)).sum(),
            }
        }
        fn js_bytes(j: &JsVal, steps: &mut u32) -> usize {
            if *steps == 0 {
                return usize::MAX / 4;
            }
            *steps -= 1;
            match j {
                JsVal::Str(v) | JsVal::Path(_, v) | JsVal::Url(_, v) | JsVal::Resolved(_, v) => {
                    value_bytes(v, steps)
                }
                JsVal::Unknown(r) => r.len(),
                JsVal::Alts(vs) | JsVal::Arr(vs) => vs.iter().map(|x| js_bytes(x, steps)).sum(),
                _ => 1,
            }
        }
        fn rec<'a>(v: &V<'a>, steps: &mut u32, seen: &mut Vec<*const ()>) -> usize {
            if *steps == 0 {
                return usize::MAX / 4;
            }
            *steps -= 1;
            match v {
                V::Js(j) => js_bytes(j, steps),
                V::Object(o) => {
                    let p = Rc::as_ptr(o) as *const ();
                    if seen.contains(&p) {
                        return 0;
                    }
                    seen.push(p);
                    o.props
                        .iter()
                        .map(|(_, x)| rec(x, steps, seen))
                        .sum::<usize>()
                        + o.open.as_ref().map(|x| rec(x, steps, seen)).unwrap_or(0)
                }
                V::Array(a) => {
                    let p = Rc::as_ptr(a) as *const ();
                    if seen.contains(&p) {
                        return 0;
                    }
                    seen.push(p);
                    a.elems.iter().map(|x| rec(x, steps, seen)).sum::<usize>()
                        + a.rest.as_ref().map(|x| rec(x, steps, seen)).unwrap_or(0)
                }
                V::Alts(vs) => {
                    let p = Rc::as_ptr(vs) as *const ();
                    if seen.contains(&p) {
                        return 0;
                    }
                    seen.push(p);
                    vs.iter().map(|x| rec(x, steps, seen)).sum()
                }
                V::Num(n) | V::Regex(n, _) => n.len(),
                V::NextJestValue(v) => rec(v, steps, seen),
                _ => 1,
            }
        }
        rec(self, &mut steps, &mut seen)
    }

    pub(crate) fn unknown(tag: Tag, payload: &str, text: &str) -> V<'a> {
        V::Js(JsVal::Unknown(origin::mark(tag, payload, text)))
    }

    pub(crate) fn scalar() -> V<'a> {
        V::Js(JsVal::Unknown(SCALAR.into()))
    }

    pub(crate) fn is_scalar(&self) -> bool {
        matches!(self, V::Bool(_) | V::Num(_))
            || matches!(self, V::Js(JsVal::Unknown(r)) if &**r == SCALAR)
    }

    pub(crate) fn maybe_number(&self) -> bool {
        match self {
            V::Num(_) => true,
            V::Js(JsVal::Unknown(_)) => true,
            V::Js(JsVal::Str(Value::Str(s))) => {
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
            }
            _ => false,
        }
    }

    pub(crate) fn object(props: Vec<(Rc<str>, V<'a>)>, open: Option<V<'a>>) -> V<'a> {
        V::Object(Rc::new(ObjV {
            props,
            open,
            exact: Vec::new(),
            late: None,
            trust: Trust::Fresh,
            map: false,
        }))
    }

    pub(crate) fn bool(b: bool) -> V<'a> {
        V::Bool(b)
    }

    pub(crate) fn num(s: impl Into<String>) -> V<'a> {
        V::Num(Rc::from(s.into()))
    }

    pub(crate) fn regex(source: impl Into<String>, flags: impl Into<String>) -> V<'a> {
        V::Regex(Rc::from(source.into()), Rc::from(flags.into()))
    }

    pub(crate) fn array(elems: Vec<V<'a>>, rest: Option<V<'a>>) -> V<'a> {
        V::Array(Rc::new(ArrV {
            elems,
            rest,
            trust: Trust::Fresh,
        }))
    }

    pub(crate) fn leaves(&self) -> &[V<'a>] {
        match self {
            V::Alts(vs) => vs,
            v => std::slice::from_ref(v),
        }
    }

    pub(crate) fn into_leaves(self) -> Vec<V<'a>> {
        match self {
            V::Alts(vs) => Rc::try_unwrap(vs).unwrap_or_else(|rc| (*rc).clone()),
            v => vec![v],
        }
    }

    pub(crate) fn has_container(&self) -> bool {
        self.leaves()
            .iter()
            .any(|l| matches!(l, V::Object(_) | V::Array(_)))
    }

    pub(crate) fn shared(self) -> V<'a> {
        if !self.has_container() {
            return self;
        }
        join(self.into_leaves().into_iter().map(|l| match l {
            V::Object(o) if o.trust != Trust::Shared => {
                let mut o = (*o).clone();
                o.trust = Trust::Shared;
                V::Object(Rc::new(o))
            }
            V::Array(a) if a.trust != Trust::Shared => {
                let mut a = (*a).clone();
                a.trust = Trust::Shared;
                V::Array(Rc::new(a))
            }
            l => l,
        }))
    }
}

pub(crate) fn join<'a>(vals: impl IntoIterator<Item = V<'a>>) -> V<'a> {
    let mut out: Vec<V<'a>> = Vec::new();
    let mut over = false;
    for v in vals {
        for l in v.into_leaves() {
            match l {
                V::Js(j) if has_alts(&j) => {
                    for x in crate::extract::evaluator::split_alts(j) {
                        push(&mut out, V::Js(x), &mut over);
                    }
                }
                l => push(&mut out, l, &mut over),
            }
        }
    }
    if over {
        return V::unknown(Tag::Unknown, "", "too many alternatives");
    }
    match out.len() {
        0 => V::Void,
        1 => out.pop().unwrap_or(V::Void),
        _ => V::Alts(Rc::new(out)),
    }
}

fn has_alts(j: &JsVal) -> bool {
    matches!(
        j,
        JsVal::Alts(_)
            | JsVal::Str(Value::Alternatives(_))
            | JsVal::Path(_, Value::Alternatives(_))
            | JsVal::Url(_, Value::Alternatives(_))
    )
}

fn push<'a>(out: &mut Vec<V<'a>>, v: V<'a>, over: &mut bool) {
    if out.contains(&v) {
        return;
    }
    if out.len() >= MAX_ALTS {
        *over = true;
        return;
    }
    out.push(v);
}

impl<'a> ObjV<'a> {
    pub(crate) fn get(&self, name: &str) -> Option<&V<'a>> {
        self.props
            .iter()
            .rev()
            .find(|(k, _)| &**k == name)
            .map(|(_, v)| v)
    }

    pub(crate) fn set(&mut self, name: &str, v: V<'a>, weak: bool) {
        if let Some(slot) = self.props.iter_mut().find(|(k, _)| &**k == name) {
            slot.1 = if weak { join([slot.1.clone(), v]) } else { v };
        } else if self.props.len() < MAX_ITEMS {
            let v = if weak { join([V::Void, v]) } else { v };
            self.props.push((name.into(), v));
        } else {
            self.widen(v);
        }
    }

    pub(crate) fn widen(&mut self, v: V<'a>) {
        if !self.exact.is_empty() {
            self.late = Some(match self.late.take() {
                Some(o) => join([o, v.clone()]),
                None => v.clone(),
            });
        }
        self.open = Some(match self.open.take() {
            Some(o) => join([o, v]),
            None => v,
        });
    }

    pub(crate) fn set_exact(&mut self, name: &str) {
        if !self.exact.iter().any(|k| &**k == name) {
            self.exact.push(name.into());
        }
    }

    pub(crate) fn is_exact(&self, name: &str) -> bool {
        self.exact.iter().any(|k| &**k == name)
    }

    pub(crate) fn values(&self) -> V<'a> {
        join(
            self.props
                .iter()
                .map(|(_, v)| v.clone())
                .chain(self.open.clone()),
        )
    }
}

impl<'a> ArrV<'a> {
    pub(crate) fn elements(&self) -> V<'a> {
        join(self.elems.iter().cloned().chain(self.rest.clone()))
    }

    pub(crate) fn add(&mut self, v: V<'a>) {
        self.rest = Some(match self.rest.take() {
            Some(r) => join([r, v]),
            None => v,
        });
    }
}
