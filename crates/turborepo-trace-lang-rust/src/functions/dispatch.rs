//! Resolve calls in a single file with a local trait and concrete unit structs.
//! A helper is analyzed separately at each call site. An unknown expression
//! keeps its test, rather than guessing which implementation it dispatches to.

use std::collections::{BTreeSet, HashMap, HashSet};

use syn::{Block, Expr, FnArg, Item, ItemFn, Macro, Pat, Stmt, Type, punctuated::Punctuated};

use super::{Function, Selection, ordinary, qualify};

struct Dispatch<'a> {
    implementations: HashMap<String, HashMap<String, &'a Block>>,
    helpers: HashMap<String, &'a ItemFn>,
    changed: HashSet<usize>,
    remaining: usize,
}

type Bindings = HashMap<String, String>;

fn start(block: &Block) -> usize {
    block.brace_token.span.join().byte_range().start
}

pub(super) fn select(target: &str, file: &syn::File, edits: &[&Function]) -> Option<Selection> {
    let mut traits = file.items.iter().filter_map(|item| match item {
        Item::Trait(t) => Some(t),
        _ => None,
    });
    let interface = traits.next()?;
    ordinary(&interface.attrs)?;
    if traits.next().is_some()
        || !interface.supertraits.is_empty()
        || !interface.generics.params.is_empty()
    {
        return None;
    }
    let mut methods = HashSet::new();
    for item in &interface.items {
        let syn::TraitItem::Fn(method) = item else {
            return None;
        };
        ordinary(&method.attrs)?;
        if method.default.is_some()
            || method.sig.receiver().is_none()
            || !methods.insert(method.sig.ident.to_string())
        {
            return None;
        }
    }
    let mut model = Dispatch {
        implementations: HashMap::new(),
        helpers: HashMap::new(),
        changed: edits.iter().map(|f| f.body.start).collect(),
        remaining: 65_536,
    };
    let mut types = HashSet::new();
    let mut tests = Vec::new();
    for item in &file.items {
        match item {
            Item::Trait(_) => {}
            Item::Struct(s) if matches!(s.fields, syn::Fields::Unit) => {
                types.insert(s.ident.to_string());
            }
            Item::Impl(i) => {
                let (None, path, _) = i.trait_.as_ref()? else {
                    return None;
                };
                let Type::Path(ty) = &*i.self_ty else {
                    return None;
                };
                if path.get_ident()? != &interface.ident
                    || ty.qself.is_some()
                    || !i.generics.params.is_empty()
                {
                    return None;
                }
                let owner = ty.path.get_ident()?.to_string();
                let mut bodies = HashMap::new();
                for member in &i.items {
                    let syn::ImplItem::Fn(f) = member else {
                        return None;
                    };
                    let name = f.sig.ident.to_string();
                    if !methods.contains(&name) || bodies.insert(name, &f.block).is_some() {
                        return None;
                    }
                }
                if bodies.len() != methods.len()
                    || model.implementations.insert(owner, bodies).is_some()
                {
                    return None;
                }
            }
            Item::Fn(f) if is_test(f) => tests.push((f.sig.ident.to_string(), f)),
            Item::Fn(f) => {
                if model.helpers.insert(f.sig.ident.to_string(), f).is_some() {
                    return None;
                }
            }
            Item::Mod(m) => {
                // An inline test module may import its parent but not shadow it.
                for item in &m.content.as_ref()?.1 {
                    match item {
                        Item::Use(u) => {
                            let syn::UseTree::Path(path) = &u.tree else {
                                return None;
                            };
                            if path.ident != "super" || !matches!(*path.tree, syn::UseTree::Glob(_))
                            {
                                return None;
                            }
                        }
                        Item::Fn(f) if is_test(f) => {
                            tests.push((qualify(&m.ident.to_string(), &f.sig.ident.to_string()), f))
                        }
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
    }
    // Only implementation bodies may have changed. A helper edit could
    // affect every instantiation, including ones outside the model.
    if model.changed.is_empty()
        || model
            .implementations
            .keys()
            .any(|name| !types.contains(name))
        || model
            .implementations
            .values()
            .flat_map(|methods| methods.values())
            .filter(|b| model.changed.contains(&start(b)))
            .count()
            != model.changed.len()
    {
        return None;
    }
    let mut keep = BTreeSet::new();
    let mut skip = BTreeSet::new();
    let mut reached = false;
    for (name, test) in tests {
        if model.helpers.contains_key(&test.sig.ident.to_string()) {
            return None;
        }
        match model.block(&test.block, Bindings::new(), 0) {
            Some(false) => {
                skip.insert(name);
            }
            result => {
                reached |= result == Some(true);
                keep.insert(name);
            }
        }
    }
    if !reached || !keep.is_disjoint(&skip) {
        return None;
    }
    Some(Selection {
        harness_names: Some(keep.union(&skip).cloned().collect()),
        skip,
        selected: [(target.to_owned(), keep.into_iter().collect())].into(),
    })
}

fn is_test(f: &ItemFn) -> bool {
    f.attrs.iter().any(|a| a.path().is_ident("test"))
}

fn binding(pat: &Pat) -> Option<String> {
    match pat {
        Pat::Ident(p) if p.subpat.is_none() => Some(p.ident.to_string()),
        Pat::Type(p) => binding(&p.pat),
        _ => None,
    }
}

impl Dispatch<'_> {
    fn receiver(&self, expr: &Expr, vars: &Bindings) -> Option<String> {
        match expr {
            Expr::Reference(r) => self.receiver(&r.expr, vars),
            Expr::Paren(p) => self.receiver(&p.expr, vars),
            Expr::Path(p) if p.qself.is_none() => {
                let name = p.path.get_ident()?.to_string();
                vars.get(&name)
                    .cloned()
                    .or_else(|| self.implementations.contains_key(&name).then_some(name))
            }
            _ => None,
        }
    }

    // Some(false) is the only result that can justify a skip. Recursion,
    // unresolved receivers and exhausted analysis budgets all return None.
    fn block(&mut self, block: &Block, mut vars: Bindings, depth: usize) -> Option<bool> {
        if depth > 12 {
            return None;
        }
        if self.changed.contains(&start(block)) {
            return Some(true);
        }
        for stmt in &block.stmts {
            self.remaining = self.remaining.checked_sub(1)?;
            let hit = match stmt {
                Stmt::Local(local) => {
                    let init = local.init.as_ref()?;
                    if init.diverge.is_some() {
                        return None;
                    }
                    let owner = self.receiver(&init.expr, &vars)?;
                    vars.insert(binding(&local.pat)?, owner);
                    false
                }
                Stmt::Expr(e, _) => self.expr(e, &vars, depth)?,
                Stmt::Macro(m) => self.assertion(&m.mac, &vars, depth)?,
                _ => return None,
            };
            if hit {
                return Some(true);
            }
        }
        Some(false)
    }

    fn assertion(&mut self, mac: &Macro, vars: &Bindings, depth: usize) -> Option<bool> {
        let arity = match mac.path.get_ident()?.to_string().as_str() {
            "assert_eq" | "assert_ne" => 2,
            "assert" => 1,
            _ => return None,
        };
        let args = mac
            .parse_body_with(Punctuated::<Expr, syn::Token![,]>::parse_terminated)
            .ok()?;
        if args.len() != arity {
            return None;
        }
        for arg in args {
            if self.expr(&arg, vars, depth + 1)? {
                return Some(true);
            }
        }
        Some(false)
    }

    fn expr(&mut self, e: &Expr, vars: &Bindings, depth: usize) -> Option<bool> {
        if depth > 12 {
            return None;
        }
        match e {
            Expr::Lit(_) => Some(false),
            Expr::Macro(m) => self.assertion(&m.mac, vars, depth),
            Expr::Paren(p) => self.expr(&p.expr, vars, depth + 1),
            Expr::MethodCall(call) if call.turbofish.is_none() => {
                if !call.args.iter().all(|arg| matches!(arg, Expr::Lit(_))) {
                    return None;
                }
                let owner = self.receiver(&call.receiver, vars)?;
                let implementation = *self
                    .implementations
                    .get(&owner)?
                    .get(&call.method.to_string())?;
                self.block(implementation, [("self".into(), owner)].into(), depth + 1)
            }
            Expr::Call(call) => {
                let Expr::Path(p) = &*call.func else {
                    return None;
                };
                if p.qself.is_some() || p.path.leading_colon.is_some() || p.path.segments.len() != 1
                {
                    return None;
                }
                let name = p.path.segments.first()?.ident.to_string();
                if vars.contains_key(&name) {
                    return None;
                }
                let helper = *self.helpers.get(&name)?;
                if helper.sig.inputs.len() != call.args.len() {
                    return None;
                }
                let mut bound = Bindings::new();
                for (input, arg) in helper.sig.inputs.iter().zip(&call.args) {
                    let FnArg::Typed(param) = input else {
                        return None;
                    };
                    bound.insert(binding(&param.pat)?, self.receiver(arg, vars)?);
                }
                self.block(&helper.block, bound, depth + 1)
            }
            _ => None,
        }
    }
}
