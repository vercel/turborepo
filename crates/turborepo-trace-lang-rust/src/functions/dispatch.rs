//! Resolve trait calls across verified harness modules. Each call site binds
//! its own concrete arguments. An unknown expression keeps its test.

mod scopes;

use std::collections::{BTreeSet, HashMap, HashSet};

use scopes::{Module, Scopes};
use syn::{Block, Expr, FnArg, Item, ItemFn, Macro, Pat, Stmt, Type, punctuated::Punctuated};

use super::{Selection, ordinary, qualify};

#[derive(Default)]
pub(super) struct Sources {
    pub has_traits: bool,
    files: Vec<Source>,
    scopes: Scopes,
}

struct Source {
    target: String,
    module: String,
    items: Vec<Item>,
    edits: HashSet<usize>,
}

impl Source {
    fn modules<'a>(&'a self, path: String, items: &'a [Item], out: &mut Vec<Module<'a>>) {
        for item in items {
            if let Item::Mod(m) = item
                && let Some((_, content)) = &m.content
            {
                self.modules(qualify(&path, &m.ident.to_string()), content, out);
            }
        }
        let scope = if path.is_empty() {
            self.target.clone()
        } else {
            qualify(&self.target, &path)
        };
        out.push(Module {
            target: &self.target,
            path,
            scope,
            items,
            edits: &self.edits,
        });
    }
}

impl Sources {
    pub(super) fn dependency(&mut self, target: &str, name: &str, library: &str) {
        self.scopes.dependency(target, name, library);
    }

    pub(super) fn add(
        &mut self,
        target: &str,
        module: &str,
        items: Vec<Item>,
        edits: HashSet<usize>,
        has_traits: bool,
    ) {
        self.has_traits |= has_traits;
        self.files.push(Source {
            target: target.into(),
            module: module.into(),
            items,
            edits,
        });
    }

    pub(super) fn select(mut self, targets: &BTreeSet<&str>) -> Option<Selection> {
        let mut modules = Vec::new();
        let mut edits = 0;
        for file in &self.files {
            if file.target.contains("::") {
                return None;
            }
            edits += file.edits.len();
            file.modules(file.module.clone(), &file.items, &mut modules);
        }
        self.scopes.bind(&modules)?;
        let mut traits = HashMap::new();
        let mut types = HashSet::new();
        let mut helpers = HashMap::new();
        let mut tests = Vec::new();
        for (index, m) in modules.iter().enumerate() {
            for item in m.items {
                match item {
                    Item::Trait(t) => {
                        ordinary(&t.attrs)?;
                        if !t.supertraits.is_empty()
                            || !t.generics.params.is_empty()
                            || t.generics.where_clause.is_some()
                        {
                            return None;
                        }
                        let mut methods = HashSet::new();
                        for member in &t.items {
                            let syn::TraitItem::Fn(method) = member else {
                                return None;
                            };
                            ordinary(&method.attrs)?;
                            if method.default.is_some()
                                || method.sig.receiver().is_none()
                                || !method.sig.generics.params.is_empty()
                                || method.sig.generics.where_clause.is_some()
                                || !methods.insert(method.sig.ident.to_string())
                            {
                                return None;
                            }
                        }
                        traits.insert(qualify(&m.scope, &t.ident.to_string()), methods);
                    }
                    Item::Struct(s) if matches!(s.fields, syn::Fields::Unit) => {
                        types.insert(qualify(&m.scope, &s.ident.to_string()));
                    }
                    Item::Fn(f) if is_test(f) => tests.push((index, f)),
                    Item::Fn(f) => {
                        helpers.insert(qualify(&m.scope, &f.sig.ident.to_string()), (index, f));
                    }
                    Item::Use(_) | Item::Mod(_) | Item::Impl(_) => {}
                    _ => return None,
                }
            }
        }
        let mut implementations = Implementations::new();
        let mut implemented = HashSet::new();
        let mut changed = HashSet::new();
        for (index, m) in modules.iter().enumerate() {
            for item in m.items {
                let Item::Impl(i) = item else {
                    continue;
                };
                let (None, path, _) = i.trait_.as_ref()? else {
                    return None;
                };
                let Type::Path(ty) = &*i.self_ty else {
                    return None;
                };
                if ty.qself.is_some()
                    || !i.generics.params.is_empty()
                    || i.generics.where_clause.is_some()
                    || path
                        .segments
                        .iter()
                        .any(|segment| !matches!(segment.arguments, syn::PathArguments::None))
                    || ty
                        .path
                        .segments
                        .iter()
                        .any(|segment| !matches!(segment.arguments, syn::PathArguments::None))
                {
                    return None;
                }
                let interface = self.scopes.resolve(m, path)?;
                let methods = traits.get(&interface)?;
                let owner = self.scopes.resolve(m, &ty.path)?;
                if !types.contains(&owner) || methods.len() != i.items.len() {
                    return None;
                }
                implemented.insert(interface.clone());
                for member in &i.items {
                    let syn::ImplItem::Fn(f) = member else {
                        return None;
                    };
                    let name = f.sig.ident.to_string();
                    if !methods.contains(&name)
                        || !f.sig.generics.params.is_empty()
                        || f.sig.generics.where_clause.is_some()
                    {
                        return None;
                    }
                    // Offsets are file-local. Never compare an edit in one
                    // module with a method at the same offset in another.
                    let offset = start(&f.block);
                    if m.edits.contains(&offset) {
                        changed.insert((index, offset));
                    }
                    if implementations
                        .entry((owner.clone(), name))
                        .or_default()
                        .insert(interface.clone(), (index, &f.block))
                        .is_some()
                    {
                        return None;
                    }
                }
            }
        }
        if edits == 0 || changed.len() != edits || implemented.len() != traits.len() {
            return None;
        }
        let mut model = Dispatch {
            modules,
            scopes: self.scopes,
            implementations,
            helpers,
            types,
            changed,
            remaining: 65_536,
        };
        let mut keep = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut results = Vec::new();
        let mut reached = false;
        for (index, test) in tests {
            let m = &model.modules[index];
            let name = qualify(&m.path, &test.sig.ident.to_string());
            let selected = targets.contains(m.target);
            let target = m.target;
            let hit = model.block(index, &test.block, Bindings::new(), 0, &HashSet::new());
            if hit != Some(false) {
                keep.insert(name.clone());
            }
            reached |= selected && hit == Some(true);
            names.insert(name.clone());
            if selected {
                results.push((target, name));
            }
        }
        if !reached {
            return None;
        }
        let mut result = Selection {
            harness_names: Some(names),
            ..Selection::default()
        };
        for (target, name) in results {
            let selected = result.selected.entry(target.into()).or_default();
            if keep.contains(&name) {
                selected.push(name);
            } else {
                result.skip.insert(name);
            }
        }
        for tests in result.selected.values_mut() {
            tests.sort();
        }
        Some(result)
    }
}

type Implementations<'a> = HashMap<(String, String), HashMap<String, (usize, &'a Block)>>;

struct Dispatch<'a> {
    modules: Vec<Module<'a>>,
    scopes: Scopes,
    types: HashSet<String>,
    implementations: Implementations<'a>,
    helpers: HashMap<String, (usize, &'a ItemFn)>,
    changed: HashSet<(usize, usize)>,
    remaining: usize,
}

#[derive(Clone)]
struct Receiver {
    owner: String,
    interface: Option<String>,
}

type Bindings = HashMap<String, Receiver>;

fn start(block: &Block) -> usize {
    block.brace_token.span.join().byte_range().start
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
    fn interface(&self, scope: usize, helper: &ItemFn, mut ty: &Type) -> Option<String> {
        while let Type::Reference(r) = ty {
            ty = &r.elem;
        }
        let bounds = match ty {
            Type::TraitObject(t) => &t.bounds,
            Type::ImplTrait(t) => &t.bounds,
            Type::Path(p) if p.qself.is_none() && helper.sig.generics.where_clause.is_none() => {
                let ident = p.path.get_ident()?;
                let bound = helper
                    .sig
                    .generics
                    .type_params()
                    .find(|t| t.ident == *ident)?;
                if bound.default.is_some() {
                    return None;
                }
                &bound.bounds
            }
            _ => return None,
        };
        let syn::TypeParamBound::Trait(bound) = bounds.first()? else {
            return None;
        };
        if bounds.len() != 1 || !matches!(bound.modifier, syn::TraitBoundModifier::None) {
            return None;
        }
        self.scopes.resolve(&self.modules[scope], &bound.path)
    }

    fn receiver(
        &self,
        scope: usize,
        expr: &Expr,
        vars: &Bindings,
        generics: &HashSet<String>,
    ) -> Option<Receiver> {
        match expr {
            Expr::Reference(r) => self.receiver(scope, &r.expr, vars, generics),
            Expr::Paren(p) => self.receiver(scope, &p.expr, vars, generics),
            Expr::Path(p) if p.qself.is_none() => {
                if let Some(ident) = p.path.get_ident()
                    && let Some(value) = vars.get(&ident.to_string())
                {
                    return Some(value.clone());
                }
                let root = p.path.segments.first()?.ident.to_string();
                if generics.contains(&root) {
                    return None;
                }
                let name = self.scopes.resolve(&self.modules[scope], &p.path)?;
                self.types.contains(&name).then_some(Receiver {
                    owner: name,
                    interface: None,
                })
            }
            _ => None,
        }
    }

    // Some(false) is the only result that can justify a skip. Recursion,
    // unresolved receivers and exhausted analysis budgets all return None.
    fn block(
        &mut self,
        scope: usize,
        block: &Block,
        mut vars: Bindings,
        depth: usize,
        generics: &HashSet<String>,
    ) -> Option<bool> {
        if depth > 12 {
            return None;
        }
        if self.changed.contains(&(scope, start(block))) {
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
                    let owner = self.receiver(scope, &init.expr, &vars, generics)?;
                    vars.insert(binding(&local.pat)?, owner);
                    false
                }
                Stmt::Expr(e, _) => self.expr(scope, e, &vars, depth, generics)?,
                Stmt::Macro(m) => self.assertion(scope, &m.mac, &vars, depth, generics)?,
                _ => return None,
            };
            if hit {
                return Some(true);
            }
        }
        Some(false)
    }

    fn assertion(
        &mut self,
        scope: usize,
        mac: &Macro,
        vars: &Bindings,
        depth: usize,
        generics: &HashSet<String>,
    ) -> Option<bool> {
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
            if self.expr(scope, &arg, vars, depth + 1, generics)? {
                return Some(true);
            }
        }
        Some(false)
    }

    fn expr(
        &mut self,
        scope: usize,
        e: &Expr,
        vars: &Bindings,
        depth: usize,
        generics: &HashSet<String>,
    ) -> Option<bool> {
        if depth > 12 {
            return None;
        }
        match e {
            Expr::Lit(_) => Some(false),
            Expr::Macro(m) => self.assertion(scope, &m.mac, vars, depth, generics),
            Expr::Paren(p) => self.expr(scope, &p.expr, vars, depth + 1, generics),
            Expr::MethodCall(call) if call.turbofish.is_none() => {
                if !call.args.iter().all(|arg| matches!(arg, Expr::Lit(_))) {
                    return None;
                }
                let receiver = self.receiver(scope, &call.receiver, vars, generics)?;
                let candidates = self
                    .implementations
                    .get(&(receiver.owner.clone(), call.method.to_string()))?;
                // A single declared bound distinguishes equally named methods
                // on the same concrete type. Never choose by insertion order.
                let &(location, implementation) = if candidates.len() == 1 {
                    candidates.values().next()?
                } else {
                    candidates.get(receiver.interface.as_ref()?)?
                };
                let this = Receiver {
                    owner: receiver.owner,
                    interface: None,
                };
                self.block(
                    location,
                    implementation,
                    [("self".into(), this)].into(),
                    depth + 1,
                    &HashSet::new(),
                )
            }
            Expr::Call(call) => {
                let Expr::Path(p) = &*call.func else {
                    return None;
                };
                if p.qself.is_some()
                    || p.path
                        .get_ident()
                        .is_some_and(|id| vars.contains_key(&id.to_string()))
                {
                    return None;
                }
                // A helper type/const parameter shadows a module or extern
                // binding with the same name. Never resolve that path as a
                // free function; an associated trait call needs full bound
                // modeling, so keep the test.
                let root = p.path.segments.first()?.ident.to_string();
                if generics.contains(&root) {
                    return None;
                }
                let name = self.scopes.resolve(&self.modules[scope], &p.path)?;
                let (location, helper) = *self.helpers.get(&name)?;
                if helper.sig.inputs.len() != call.args.len()
                    || helper.sig.generics.where_clause.is_some()
                    || helper.sig.generics.const_params().next().is_some()
                {
                    return None;
                }
                let mut bound = Bindings::new();
                for (input, arg) in helper.sig.inputs.iter().zip(&call.args) {
                    let FnArg::Typed(param) = input else {
                        return None;
                    };
                    let mut receiver = self.receiver(scope, arg, vars, generics)?;
                    receiver.interface = self.interface(location, helper, &param.ty);
                    bound.insert(binding(&param.pat)?, receiver);
                }
                let helper_generics: HashSet<String> = helper
                    .sig
                    .generics
                    .type_params()
                    .map(|param| param.ident.to_string())
                    .chain(
                        helper
                            .sig
                            .generics
                            .const_params()
                            .map(|param| param.ident.to_string()),
                    )
                    .collect();
                self.block(location, &helper.block, bound, depth + 1, &helper_generics)
            }
            _ => None,
        }
    }
}
