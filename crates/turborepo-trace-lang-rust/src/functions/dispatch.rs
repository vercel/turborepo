//! Resolve trait calls across verified harness modules. Each call site binds
//! its own concrete arguments. An unknown expression keeps its test.

mod scopes;

use std::collections::{BTreeSet, HashMap, HashSet};

use scopes::{Module, Scopes};
use syn::{
    Block, Expr, FnArg, Item, ItemFn, Macro, Pat, Signature, Stmt, Type, punctuated::Punctuated,
};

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
    cfg_test: bool,
}

impl Source {
    fn modules<'a>(
        &'a self,
        path: String,
        items: &'a [Item],
        cfg_test: bool,
        out: &mut Vec<Module<'a>>,
    ) {
        for item in items {
            if let Item::Mod(m) = item
                && let Some((_, content)) = &m.content
            {
                self.modules(
                    qualify(&path, &m.ident.to_string()),
                    content,
                    cfg_test || has_cfg_test(&m.attrs),
                    out,
                );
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
            cfg_test,
        });
    }
}

fn has_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Ident>()
                .is_ok_and(|ident| ident == "test")
    })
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
        cfg_test: bool,
    ) {
        self.has_traits |= has_traits;
        self.files.push(Source {
            target: target.into(),
            module: module.into(),
            items,
            edits,
            cfg_test,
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
            file.modules(
                file.module.clone(),
                &file.items,
                file.cfg_test,
                &mut modules,
            );
        }
        self.scopes.bind(&modules)?;
        let mut traits = HashMap::new();
        let mut types = HashMap::new();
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
                    Item::Struct(s) if s.generics.params.is_empty() => {
                        // A field with an unmodeled destructor could invoke a
                        // changed method when the containing value goes away.
                        for f in &s.fields {
                            let Type::Path(ty) = &f.ty else {
                                return None;
                            };
                            if !f.attrs.is_empty()
                                || ty.qself.is_some()
                                || !super::primitive(&ty.path.get_ident()?.to_string())
                                || self.scopes.resolve(m, &ty.path).is_some()
                            {
                                return None;
                            }
                        }
                        types.insert(qualify(&m.scope, &s.ident.to_string()), &s.fields);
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
        let mut inherent = HashMap::new();
        let mut test_only_inherent = HashSet::new();
        let mut changed = HashSet::new();
        for (index, m) in modules.iter().enumerate() {
            for item in m.items {
                let Item::Impl(i) = item else {
                    continue;
                };
                let Type::Path(ty) = &*i.self_ty else {
                    return None;
                };
                if ty.qself.is_some()
                    || !i.generics.params.is_empty()
                    || i.generics.where_clause.is_some()
                    || ty
                        .path
                        .segments
                        .iter()
                        .any(|segment| !matches!(segment.arguments, syn::PathArguments::None))
                {
                    return None;
                }
                let owner = self.scopes.resolve(m, &ty.path)?;
                if !types.contains_key(&owner) {
                    return None;
                }
                let Some((negative, path, _)) = &i.trait_ else {
                    let impl_test_only = m.cfg_test || has_cfg_test(&i.attrs);
                    for member in &i.items {
                        let syn::ImplItem::Fn(f) = member else {
                            return None;
                        };
                        let key = (owner.clone(), f.sig.ident.to_string());
                        if impl_test_only || has_cfg_test(&f.attrs) {
                            // A cfg(test) inherent method can shadow a
                            // production trait method in unit-test builds
                            // while not existing for downstream dependents.
                            // Remember the collision so calls keep their test
                            // instead of choosing either return type.
                            test_only_inherent.insert(key);
                            continue;
                        }
                        if inherent.insert(key, (index, f)).is_some() {
                            return None;
                        }
                        let offset = start(&f.block);
                        if m.edits.contains(&offset) {
                            changed.insert((index, offset));
                        }
                    }
                    continue;
                };
                if path
                    .segments
                    .iter()
                    .any(|segment| !matches!(segment.arguments, syn::PathArguments::None))
                    || is_foreign_trait_path(path)
                {
                    return None;
                }
                let interface = self.scopes.resolve(m, path)?;
                let methods = traits.get(&interface)?;
                if negative.is_some() || methods.len() != i.items.len() {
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
                        .insert(interface.clone(), (index, f))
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
            inherent,
            test_only_inherent,
            helpers,
            types,
            changed,
            remaining: 65_536,
        };
        let mut keep = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut results = Vec::new();
        let mut reached = false;
        let generics = HashSet::new();
        for (index, test) in tests {
            let m = &model.modules[index];
            let name = qualify(&m.path, &test.sig.ident.to_string());
            let selected = targets.contains(m.target);
            let target = m.target;
            let hit = model.block(index, &test.block, Bindings::new(), 0, &generics);
            if hit.is_err() {
                keep.insert(name.clone());
            }
            reached |= selected && matches!(hit, Err(Stop::Changed));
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

type Implementations<'a> = HashMap<(String, String), HashMap<String, (usize, &'a syn::ImplItemFn)>>;

struct Dispatch<'a> {
    modules: Vec<Module<'a>>,
    scopes: Scopes,
    types: HashMap<String, &'a syn::Fields>,
    inherent: HashMap<(String, String), (usize, &'a syn::ImplItemFn)>,
    test_only_inherent: HashSet<(String, String)>,
    implementations: Implementations<'a>,
    helpers: HashMap<String, (usize, &'a ItemFn)>,
    changed: HashSet<(usize, usize)>,
    remaining: usize,
}

#[derive(Clone)]
struct Interface {
    name: String,
    /// A bound introduced by a generic type parameter belongs only to the
    /// helper using that parameter, never to a concrete returned value.
    generic: bool,
}

#[derive(Clone)]
struct Receiver {
    owner: String,
    interface: Option<Interface>,
    /// `Some(false)` is a known owned value, `Some(true)` is a reference, and
    /// `None` means the provenance could not be established.
    reference: Option<bool>,
}

#[derive(Clone)]
enum Value {
    Plain,
    Instance(Receiver),
}

impl Value {
    fn instance(owner: String) -> Self {
        Self::Instance(Receiver {
            owner,
            interface: None,
            reference: Some(false),
        })
    }
    fn receiver(self) -> Result<Receiver, Stop> {
        match self {
            Self::Instance(r) => Ok(r),
            Self::Plain => Err(Stop::Unknown),
        }
    }
}

// Only a completed evaluation proves a test can be skipped. An unknown
// result keeps its test but cannot count as a confirmed path to the edit.
enum Stop {
    Changed,
    Unknown,
}
type Evaluation = Result<Value, Stop>;
type Bindings = HashMap<String, Value>;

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
        Pat::Reference(p) => binding(&p.pat),
        _ => None,
    }
}

fn pattern_reference(pat: &Pat) -> bool {
    match pat {
        Pat::Ident(p) => p.by_ref.is_some(),
        Pat::Type(p) => is_reference(&p.ty) || pattern_reference(&p.pat),
        Pat::Reference(p) => pattern_reference(&p.pat),
        _ => false,
    }
}

fn mark_pattern_reference(pat: &Pat, value: &mut Value) {
    if pattern_reference(pat)
        && let Value::Instance(receiver) = value
    {
        receiver.reference = Some(true);
    }
}

fn shadows_generic(path: &syn::Path, generics: &HashSet<String>) -> bool {
    path.segments
        .first()
        .is_some_and(|segment| generics.contains(&segment.ident.to_string()))
}

fn is_reference(ty: &Type) -> bool {
    match ty {
        Type::Reference(_) => true,
        Type::Group(group) => is_reference(&group.elem),
        Type::Paren(paren) => is_reference(&paren.elem),
        _ => false,
    }
}

fn is_foreign_trait_path(path: &syn::Path) -> bool {
    path.segments.first().is_some_and(|segment| {
        matches!(
            segment.ident.to_string().as_str(),
            "std" | "core" | "alloc" | "prelude"
        )
    })
}

fn is_prelude_trait_name(interface: &str) -> bool {
    matches!(
        interface.rsplit("::").next().unwrap_or(interface),
        "Clone"
            | "Copy"
            | "Default"
            | "Drop"
            | "Eq"
            | "PartialEq"
            | "Ord"
            | "PartialOrd"
            | "Hash"
            | "Debug"
            | "Display"
            | "From"
            | "Into"
            | "TryFrom"
            | "TryInto"
            | "AsRef"
            | "AsMut"
            | "Borrow"
            | "BorrowMut"
            | "ToOwned"
            | "ToString"
            | "IntoIterator"
            | "Iterator"
            | "Extend"
            | "FromIterator"
    )
}

fn is_prelude_method(name: &str) -> bool {
    matches!(
        name,
        "clone"
            | "clone_from"
            | "clone_into"
            | "from"
            | "into"
            | "try_from"
            | "try_into"
            | "as_ref"
            | "as_mut"
            | "borrow"
            | "borrow_mut"
            | "to_owned"
            | "to_string"
            | "into_iter"
            | "default"
            | "drop"
            | "eq"
            | "ne"
            | "partial_cmp"
            | "lt"
            | "le"
            | "gt"
            | "ge"
            | "cmp"
            | "hash"
            | "fmt"
            | "deref"
            | "deref_mut"
            | "next"
            | "size_hint"
            | "nth"
    )
}

impl Dispatch<'_> {
    fn interface(&self, scope: usize, helper: &Signature, mut ty: &Type) -> Option<Interface> {
        while let Type::Reference(r) = ty {
            ty = &r.elem;
        }
        let (bounds, generic) = match ty {
            Type::TraitObject(t) => (&t.bounds, false),
            Type::ImplTrait(t) => (&t.bounds, false),
            Type::Path(p) if p.qself.is_none() && helper.generics.where_clause.is_none() => {
                let ident = p.path.get_ident()?;
                let bound = helper.generics.type_params().find(|t| t.ident == *ident)?;
                if bound.default.is_some() {
                    return None;
                }
                (&bound.bounds, true)
            }
            _ => return None,
        };
        let syn::TypeParamBound::Trait(bound) = bounds.first()? else {
            return None;
        };
        if bounds.len() != 1 || !matches!(bound.modifier, syn::TraitBoundModifier::None) {
            return None;
        }
        let name = self.scopes.resolve(&self.modules[scope], &bound.path)?;
        Some(Interface { name, generic })
    }

    fn block(
        &mut self,
        scope: usize,
        block: &Block,
        mut vars: Bindings,
        depth: usize,
        generics: &HashSet<String>,
    ) -> Evaluation {
        if depth > 12 {
            return Err(Stop::Unknown);
        }
        if self.changed.contains(&(scope, start(block))) {
            return Err(Stop::Changed);
        }
        let mut result = Value::Plain;
        for stmt in &block.stmts {
            self.remaining = self.remaining.checked_sub(1).ok_or(Stop::Unknown)?;
            result = match stmt {
                Stmt::Local(local) => {
                    let init = local.init.as_ref().ok_or(Stop::Unknown)?;
                    if init.diverge.is_some() {
                        return Err(Stop::Unknown);
                    }
                    let mut value = self.expr(scope, &init.expr, &vars, depth, generics)?;
                    mark_pattern_reference(&local.pat, &mut value);
                    vars.insert(binding(&local.pat).ok_or(Stop::Unknown)?, value);
                    Value::Plain
                }
                Stmt::Expr(e, semi) => {
                    let value = self.expr(scope, e, &vars, depth, generics)?;
                    if semi.is_some() { Value::Plain } else { value }
                }
                Stmt::Macro(m) => self.assertion(scope, &m.mac, &vars, depth, generics)?,
                _ => return Err(Stop::Unknown),
            };
        }
        Ok(result)
    }

    fn assertion(
        &mut self,
        scope: usize,
        mac: &Macro,
        vars: &Bindings,
        depth: usize,
        generics: &HashSet<String>,
    ) -> Evaluation {
        let arity = match mac
            .path
            .get_ident()
            .ok_or(Stop::Unknown)?
            .to_string()
            .as_str()
        {
            "assert_eq" | "assert_ne" => 2,
            "assert" => 1,
            _ => return Err(Stop::Unknown),
        };
        let args = mac
            .parse_body_with(Punctuated::<Expr, syn::Token![,]>::parse_terminated)
            .map_err(|_| Stop::Unknown)?;
        if args.len() != arity {
            return Err(Stop::Unknown);
        }
        for arg in args {
            self.expr(scope, &arg, vars, depth + 1, generics)?;
        }
        Ok(Value::Plain)
    }

    fn name(
        &self,
        scope: usize,
        path: &syn::Path,
        vars: &Bindings,
        generics: &HashSet<String>,
    ) -> Result<String, Stop> {
        if path.is_ident("Self")
            && let Some(Value::Instance(r)) = vars.get("Self")
        {
            return Ok(r.owner.clone());
        }
        if shadows_generic(path, generics) {
            return Err(Stop::Unknown);
        }
        self.scopes
            .resolve(&self.modules[scope], path)
            .ok_or(Stop::Unknown)
    }

    fn invoke(
        &mut self,
        location: usize,
        sig: &Signature,
        body: &Block,
        mut bound: Bindings,
        args: Vec<Value>,
        depth: usize,
    ) -> Evaluation {
        let inputs = sig
            .inputs
            .iter()
            .skip(usize::from(bound.contains_key("self")));
        if inputs.len() != args.len() {
            return Err(Stop::Unknown);
        }
        for (input, mut value) in inputs.zip(args) {
            let FnArg::Typed(param) = input else {
                return Err(Stop::Unknown);
            };
            if let Value::Instance(r) = &mut value {
                r.interface = self.interface(location, sig, &param.ty);
                if is_reference(&param.ty) || pattern_reference(&param.pat) {
                    r.reference = Some(true);
                }
            }
            bound.insert(binding(&param.pat).ok_or(Stop::Unknown)?, value);
        }
        let generics = sig
            .generics
            .params
            .iter()
            .filter_map(|param| match param {
                syn::GenericParam::Type(param) => Some(param.ident.to_string()),
                syn::GenericParam::Const(param) => Some(param.ident.to_string()),
                syn::GenericParam::Lifetime(_) => None,
            })
            .collect();
        let mut result = self.block(location, body, bound, depth + 1, &generics)?;
        if let Value::Instance(receiver) = &mut result {
            if let syn::ReturnType::Type(_, ty) = &sig.output
                && is_reference(ty)
            {
                receiver.reference = Some(true);
            }
            if receiver
                .interface
                .as_ref()
                .is_some_and(|interface| interface.generic)
            {
                receiver.interface = None;
            }
        }
        Ok(result)
    }

    fn expr(
        &mut self,
        scope: usize,
        e: &Expr,
        vars: &Bindings,
        depth: usize,
        generics: &HashSet<String>,
    ) -> Evaluation {
        if depth > 12 {
            return Err(Stop::Unknown);
        }
        match e {
            Expr::Lit(_) => Ok(Value::Plain),
            Expr::Macro(m) => self.assertion(scope, &m.mac, vars, depth, generics),
            Expr::Paren(p) => self.expr(scope, &p.expr, vars, depth + 1, generics),
            Expr::Reference(r) => {
                let mut value = self.expr(scope, &r.expr, vars, depth + 1, generics)?;
                if let Value::Instance(receiver) = &mut value {
                    receiver.reference = Some(true);
                }
                Ok(value)
            }
            Expr::Path(p) if p.qself.is_none() => {
                if let Some(id) = p.path.get_ident()
                    && let Some(value) = vars.get(&id.to_string())
                {
                    return Ok(value.clone());
                }
                let owner = self.name(scope, &p.path, vars, generics)?;
                if !matches!(self.types.get(&owner), Some(syn::Fields::Unit)) {
                    return Err(Stop::Unknown);
                }
                Ok(Value::instance(owner))
            }
            Expr::Field(f) => {
                // The indexed structs contain only scalar fields.
                self.expr(scope, &f.base, vars, depth + 1, generics)?
                    .receiver()?;
                Ok(Value::Plain)
            }
            Expr::Struct(s) if s.qself.is_none() && s.rest.is_none() => {
                let owner = self.name(scope, &s.path, vars, generics)?;
                if !self.types.contains_key(&owner) {
                    return Err(Stop::Unknown);
                }
                for field in &s.fields {
                    self.expr(scope, &field.expr, vars, depth + 1, generics)?;
                }
                Ok(Value::instance(owner))
            }
            Expr::MethodCall(call) if call.turbofish.is_none() => {
                let receiver = self
                    .expr(scope, &call.receiver, vars, depth + 1, generics)?
                    .receiver()?;
                if call.method == "clone" && receiver.reference != Some(false) {
                    // A reference's `.clone()` uses the standard blanket impl
                    // and keeps the reference. Never model it as a local
                    // by-value clone that returns a different concrete type,
                    // and keep unknown provenance conservative.
                    return Err(Stop::Unknown);
                }
                let args = call
                    .args
                    .iter()
                    .map(|arg| self.expr(scope, arg, vars, depth + 1, generics))
                    .collect::<Result<Vec<_>, _>>()?;
                let method_name = call.method.to_string();
                let key = (receiver.owner.clone(), method_name.clone());
                if self.test_only_inherent.contains(&key) {
                    return Err(Stop::Unknown);
                }
                let candidates = self.implementations.get(&key);
                if is_prelude_method(&method_name)
                    || candidates.is_some_and(|methods| {
                        methods
                            .keys()
                            .any(|interface| is_prelude_trait_name(interface))
                    })
                {
                    // Prelude traits, blanket impls, and standard by-value
                    // conversion methods are visible everywhere. An inherent
                    // method borrowing `&self` can lose to a standard by-value
                    // conversion on an owned receiver, so never model prelude
                    // method names through inherent or local trait candidates.
                    return Err(Stop::Unknown);
                }
                let method = match (self.inherent.get(&key), candidates) {
                    (Some(m), None) => Some(m),
                    (None, Some(ms)) if ms.len() == 1 => ms.values().next(),
                    (None, Some(ms)) => receiver
                        .interface
                        .as_ref()
                        .and_then(|interface| ms.get(&interface.name)),
                    // Inherent and trait methods may compete after auto-borrow.
                    _ => None,
                };
                let &(location, f) = method.ok_or(Stop::Unknown)?;
                let method_receiver = f.sig.receiver().ok_or(Stop::Unknown)?;
                let method_borrows =
                    method_receiver.reference.is_some() || is_reference(&method_receiver.ty);
                if receiver.reference != Some(false) && !method_borrows {
                    // A reference cannot call a method that consumes its
                    // referent by value; the standard blanket impl may apply
                    // instead, so keep the test.
                    return Err(Stop::Unknown);
                }
                let mut this = Value::instance(receiver.owner);
                if let Value::Instance(receiver) = &mut this {
                    receiver.reference = Some(method_borrows);
                }
                let vars = [("self".into(), this.clone()), ("Self".into(), this)].into();
                self.invoke(location, &f.sig, &f.block, vars, args, depth)
            }
            Expr::Call(call) => {
                let Expr::Path(p) = &*call.func else {
                    return Err(Stop::Unknown);
                };
                if p.qself.is_some()
                    || p.path
                        .get_ident()
                        .is_some_and(|id| id != "Self" && vars.contains_key(&id.to_string()))
                    || shadows_generic(&p.path, generics)
                {
                    return Err(Stop::Unknown);
                }
                let args = call
                    .args
                    .iter()
                    .map(|arg| self.expr(scope, arg, vars, depth + 1, generics))
                    .collect::<Result<Vec<_>, _>>()?;
                if let Ok(name) = self.name(scope, &p.path, vars, generics) {
                    if matches!(self.types.get(&name), Some(syn::Fields::Unnamed(_))) {
                        return Ok(Value::instance(name));
                    }
                    let &(location, helper) = self.helpers.get(&name).ok_or(Stop::Unknown)?;
                    if helper.sig.generics.where_clause.is_some()
                        || helper.sig.generics.const_params().next().is_some()
                    {
                        return Err(Stop::Unknown);
                    }
                    return self.invoke(
                        location,
                        &helper.sig,
                        &helper.block,
                        Bindings::new(),
                        args,
                        depth,
                    );
                }
                let mut path = p.path.clone();
                let method = path.segments.pop().ok_or(Stop::Unknown)?.into_value();
                path.segments.pop_punct().ok_or(Stop::Unknown)?;
                let owner = self.name(scope, &path, vars, generics)?;
                let key = (owner.clone(), method.ident.to_string());
                if self.test_only_inherent.contains(&key) {
                    return Err(Stop::Unknown);
                }
                let &(location, f) = self.inherent.get(&key).ok_or(Stop::Unknown)?;
                let vars = [("Self".into(), Value::instance(owner))].into();
                self.invoke(location, &f.sig, &f.block, vars, args, depth)
            }
            _ => Err(Stop::Unknown),
        }
    }
}
