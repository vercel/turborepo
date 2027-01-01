//! Resolve trait calls across verified harness modules. Each call site binds
//! its own concrete arguments. An unknown expression keeps its test.

mod scopes;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap, HashSet},
    rc::Rc,
};

use scopes::{Module, Scopes};
use syn::{
    Block, Expr, FnArg, Item, ItemFn, Macro, Pat, Signature, Stmt, Type, punctuated::Punctuated,
};

use super::{Selection, has_cfg_test, ident_name, ordinary, path_is_ident, qualify};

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

fn unraw_module_path(module: &str) -> String {
    if !module.contains("r#") {
        return module.to_owned();
    }
    module
        .split("::")
        .map(|segment| segment.strip_prefix("r#").unwrap_or(segment))
        .collect::<Vec<_>>()
        .join("::")
}

impl Source {
    fn modules<'a>(
        &'a self,
        path: String,
        scope_path: String,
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
                    qualify(&scope_path, &ident_name(&m.ident)),
                    content,
                    cfg_test || has_cfg_test(&m.attrs),
                    out,
                );
            }
        }
        let scope = if scope_path.is_empty() {
            self.target.clone()
        } else {
            qualify(&self.target, &scope_path)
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
                unraw_module_path(&file.module),
                &file.items,
                file.cfg_test,
                &mut modules,
            );
        }
        self.scopes.bind(&modules)?;
        let mut traits = HashMap::new();
        let mut supers = HashMap::new();
        let mut changed = HashSet::new();
        let mut types = HashMap::new();
        let mut helpers = HashMap::new();
        let mut tests = Vec::new();
        for (index, m) in modules.iter().enumerate() {
            for item in m.items {
                match item {
                    Item::Trait(t) => {
                        ordinary(&t.attrs)?;
                        if !t.generics.params.is_empty() || t.generics.where_clause.is_some() {
                            return None;
                        }
                        let interface = qualify(&m.scope, &ident_name(&t.ident));
                        let mut parents = Vec::new();
                        for bound in &t.supertraits {
                            let syn::TypeParamBound::Trait(parent) = bound else {
                                return None;
                            };
                            parents.push(self.scopes.resolve(m, &parent.path)?);
                        }
                        supers.insert(interface.clone(), parents);
                        let mut methods = HashMap::new();
                        for member in &t.items {
                            let syn::TraitItem::Fn(method) = member else {
                                return None;
                            };
                            ordinary(&method.attrs)?;
                            if method.sig.receiver().is_none()
                                || conditional(&method.attrs)
                                || !method.sig.generics.params.is_empty()
                                || method.sig.generics.where_clause.is_some()
                            {
                                return None;
                            }
                            let default = method.default.as_ref().map(|body| {
                                if m.edits.contains(&start(body)) {
                                    changed.insert((index, start(body)));
                                }
                                Method {
                                    location: index,
                                    signature: &method.sig,
                                    body,
                                    default: true,
                                }
                            });
                            if methods
                                .insert(ident_name(&method.sig.ident), default)
                                .is_some()
                            {
                                return None;
                            }
                        }
                        traits.insert(interface, methods);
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
                                || !super::primitive(&ident_name(ty.path.get_ident()?))
                                || self.scopes.resolve(m, &ty.path).is_some()
                            {
                                return None;
                            }
                        }
                        types.insert(qualify(&m.scope, &ident_name(&s.ident)), &s.fields);
                    }
                    Item::Fn(f) if is_test(f) => tests.push((index, f)),
                    Item::Fn(f) => {
                        helpers.insert(qualify(&m.scope, &ident_name(&f.sig.ident)), (index, f));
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
        // One default may serve many implementations. Bound the total
        // number of effective methods, not just the source token count.
        let mut remaining_methods = 16_384usize;
        let mut pairs = HashSet::new();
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
                        let key = (owner.clone(), ident_name(&f.sig.ident));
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
                if negative.is_some()
                    || conditional(&i.attrs)
                    || !pairs.insert((owner.clone(), interface.clone()))
                {
                    return None;
                }
                remaining_methods = remaining_methods.checked_sub(methods.len())?;
                implemented.insert(interface.clone());
                let mut overrides = HashMap::new();
                for member in &i.items {
                    let syn::ImplItem::Fn(f) = member else {
                        return None;
                    };
                    let name = ident_name(&f.sig.ident);
                    if conditional(&f.attrs)
                        || !methods.contains_key(&name)
                        || !f.sig.generics.params.is_empty()
                        || f.sig.generics.where_clause.is_some()
                        || overrides
                            .insert(
                                name,
                                Method {
                                    location: index,
                                    signature: &f.sig,
                                    body: &f.block,
                                    default: false,
                                },
                            )
                            .is_some()
                    {
                        return None;
                    }
                    if m.edits.contains(&start(&f.block)) {
                        changed.insert((index, start(&f.block)));
                    }
                }
                // Defaults keep their declaration scope, but `self` still
                // denotes the concrete implementor when their bodies run.
                for (name, default) in methods {
                    let method = overrides.remove(name).or(*default)?;
                    implementations
                        .entry((owner.clone(), name.clone()))
                        .or_default()
                        .insert(interface.clone(), method);
                }
            }
        }
        for (owner, interface) in &pairs {
            for parent in supers.get(interface)? {
                if !pairs.contains(&(owner.clone(), parent.clone())) {
                    return None;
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
            supers,
            supers_cache: RefCell::new(HashMap::new()),
            changed,
            remaining: Cell::new(65_536),
        };
        let mut keep = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut results = Vec::new();
        let mut reached = false;
        let generics = HashSet::new();
        for (index, test) in tests {
            let m = &model.modules[index];
            let name = qualify(&m.path, &test.sig.ident.to_string());
            if !name.is_ascii() || name.contains('#') {
                return None;
            }
            let selected = targets.contains(m.target);
            let target = m.target;
            let hit = model.block(index, &test.block, Bindings::new(), 0, &generics, None);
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

#[derive(Clone, Copy)]
struct Method<'a> {
    location: usize,
    signature: &'a Signature,
    body: &'a Block,
    default: bool,
}

type Implementations<'a> = HashMap<(String, String), HashMap<String, Method<'a>>>;

fn conditional(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| path_is_ident(a.path(), "cfg"))
}

struct Dispatch<'a> {
    modules: Vec<Module<'a>>,
    scopes: Scopes,
    types: HashMap<String, &'a syn::Fields>,
    inherent: HashMap<(String, String), (usize, &'a syn::ImplItemFn)>,
    test_only_inherent: HashSet<(String, String)>,
    implementations: Implementations<'a>,
    helpers: HashMap<String, (usize, &'a ItemFn)>,
    supers: HashMap<String, Vec<String>>,
    supers_cache: RefCell<HashMap<String, Rc<[String]>>>,
    changed: HashSet<(usize, usize)>,
    remaining: Cell<usize>,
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
    /// `Some(true)` is a mutable reference, `Some(false)` is an immutable
    /// reference, and `None` is an owned value or unknown mutability.
    mutable: Option<bool>,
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
            mutable: None,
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
    f.attrs.iter().any(|a| path_is_ident(a.path(), "test"))
}

fn binding(pat: &Pat) -> Option<String> {
    match pat {
        Pat::Ident(p) if p.subpat.is_none() => Some(ident_name(&p.ident)),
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

fn pattern_mutability(pat: &Pat) -> Option<bool> {
    match pat {
        Pat::Ident(p) if p.by_ref.is_some() => Some(p.mutability.is_some()),
        Pat::Type(p) => reference_mutability(&p.ty).or_else(|| pattern_mutability(&p.pat)),
        Pat::Reference(p) => pattern_mutability(&p.pat),
        _ => None,
    }
}

fn mark_pattern_reference(pat: &Pat, value: &mut Value) {
    if pattern_reference(pat)
        && let Value::Instance(receiver) = value
    {
        receiver.reference = Some(true);
        if let Some(mutable) = pattern_mutability(pat) {
            receiver.mutable = Some(mutable);
        }
    }
}

fn shadows_generic(path: &syn::Path, generics: &HashSet<String>) -> bool {
    path.segments
        .first()
        .is_some_and(|segment| generics.contains(&ident_name(&segment.ident)))
}

fn is_reference(ty: &Type) -> bool {
    match ty {
        Type::Reference(_) => true,
        Type::Group(group) => is_reference(&group.elem),
        Type::Paren(paren) => is_reference(&paren.elem),
        _ => false,
    }
}

fn reference_mutability(ty: &Type) -> Option<bool> {
    match ty {
        Type::Reference(reference) => Some(reference.mutability.is_some()),
        Type::Group(group) => reference_mutability(&group.elem),
        Type::Paren(paren) => reference_mutability(&paren.elem),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Applicability {
    Yes,
    No,
    Unknown,
}

fn method_receiver_borrows(signature: &Signature) -> Option<(bool, Option<bool>)> {
    let receiver = signature.receiver()?;
    let borrows = receiver.reference.is_some() || is_reference(&receiver.ty);
    let mutability = if receiver.reference.is_some() {
        Some(receiver.mutability.is_some())
    } else {
        reference_mutability(&receiver.ty)
    };
    Some((borrows, mutability))
}

fn method_applicability(signature: &Signature, receiver: &Receiver) -> Applicability {
    let Some((borrows, mutability)) = method_receiver_borrows(signature) else {
        return Applicability::Unknown;
    };
    if receiver.reference != Some(false) && !borrows {
        return Applicability::No;
    }
    if borrows && mutability == Some(true) {
        return match receiver.mutable {
            Some(true) => Applicability::Yes,
            Some(false) => Applicability::No,
            None => Applicability::Unknown,
        };
    }
    Applicability::Yes
}

fn is_foreign_trait_path(path: &syn::Path) -> bool {
    path.segments.first().is_some_and(|segment| {
        matches!(
            ident_name(&segment.ident).as_str(),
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
    fn charge(&self) -> Result<(), Stop> {
        let remaining = self.remaining.get().checked_sub(1).ok_or(Stop::Unknown)?;
        self.remaining.set(remaining);
        Ok(())
    }

    fn super_closure(&self, root: &str) -> Result<Rc<[String]>, Stop> {
        if let Some(closure) = self.supers_cache.borrow().get(root).cloned() {
            return Ok(closure);
        }
        let mut seen = HashSet::new();
        let mut order = Vec::new();
        let mut stack = vec![root.to_string()];
        while let Some(interface) = stack.pop() {
            self.charge()?;
            if seen.contains(&interface) {
                continue;
            }
            if let Some(parents) = self.supers.get(&interface) {
                for parent in parents {
                    self.charge()?;
                    if !seen.contains(parent) {
                        stack.push(parent.clone());
                    }
                }
            }
            seen.insert(interface.clone());
            order.push(interface);
        }
        let closure: Rc<[String]> = Rc::from(order);
        self.supers_cache
            .borrow_mut()
            .insert(root.to_string(), Rc::clone(&closure));
        Ok(closure)
    }

    fn interface(&self, scope: usize, helper: &Signature, mut ty: &Type) -> Option<Interface> {
        while let Type::Reference(r) = ty {
            ty = &r.elem;
        }
        let (bounds, generic) = match ty {
            Type::TraitObject(t) => (&t.bounds, false),
            Type::ImplTrait(t) => (&t.bounds, false),
            Type::Path(p) if p.qself.is_none() && helper.generics.where_clause.is_none() => {
                let ident = ident_name(p.path.get_ident()?);
                let bound = helper
                    .generics
                    .type_params()
                    .find(|t| ident_name(&t.ident) == ident)?;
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

    fn concrete_interface(&self, scope: usize, ty: &Type) -> Result<Option<Interface>, Stop> {
        match ty {
            Type::Group(group) => self.concrete_interface(scope, &group.elem),
            Type::Paren(paren) => self.concrete_interface(scope, &paren.elem),
            Type::Reference(reference) => self.concrete_interface(scope, &reference.elem),
            Type::TraitObject(object) => self.bounds_interface(scope, &object.bounds).map(Some),
            Type::ImplTrait(imp) => self.bounds_interface(scope, &imp.bounds).map(Some),
            _ => Ok(None),
        }
    }

    fn bounds_interface(
        &self,
        scope: usize,
        bounds: &Punctuated<syn::TypeParamBound, syn::Token![+]>,
    ) -> Result<Interface, Stop> {
        let mut trait_bound = None;
        for bound in bounds {
            match bound {
                syn::TypeParamBound::Trait(bound) => {
                    if trait_bound.replace(bound).is_some() {
                        return Err(Stop::Unknown);
                    }
                }
                syn::TypeParamBound::Lifetime(_) => {}
                _ => return Err(Stop::Unknown),
            }
        }
        let bound = trait_bound.ok_or(Stop::Unknown)?;
        if !matches!(bound.modifier, syn::TraitBoundModifier::None) {
            return Err(Stop::Unknown);
        }
        let name = self
            .scopes
            .resolve(&self.modules[scope], &bound.path)
            .ok_or(Stop::Unknown)?;
        Ok(Interface {
            name,
            generic: false,
        })
    }

    fn pattern_interface(&self, scope: usize, pat: &Pat) -> Result<Option<Interface>, Stop> {
        match pat {
            Pat::Type(typed) => {
                if let Some(interface) = self.concrete_interface(scope, &typed.ty)? {
                    return Ok(Some(interface));
                }
                self.pattern_interface(scope, &typed.pat)
            }
            Pat::Reference(reference) => self.pattern_interface(scope, &reference.pat),
            _ => Ok(None),
        }
    }

    fn block(
        &mut self,
        scope: usize,
        block: &Block,
        mut vars: Bindings,
        depth: usize,
        generics: &HashSet<String>,
        default_trait: Option<&str>,
    ) -> Evaluation {
        if depth > 12 {
            return Err(Stop::Unknown);
        }
        if self.changed.contains(&(scope, start(block))) {
            return Err(Stop::Changed);
        }
        let mut result = Value::Plain;
        for stmt in &block.stmts {
            self.charge()?;
            result = match stmt {
                Stmt::Local(local) => {
                    let init = local.init.as_ref().ok_or(Stop::Unknown)?;
                    if init.diverge.is_some() {
                        return Err(Stop::Unknown);
                    }
                    let mut value =
                        self.expr(scope, &init.expr, &vars, depth, generics, default_trait)?;
                    mark_pattern_reference(&local.pat, &mut value);
                    if let Some(interface) = self.pattern_interface(scope, &local.pat)?
                        && let Value::Instance(receiver) = &mut value
                    {
                        receiver.interface = Some(interface);
                    }
                    vars.insert(binding(&local.pat).ok_or(Stop::Unknown)?, value);
                    Value::Plain
                }
                Stmt::Expr(e, semi) => {
                    let value = self.expr(scope, e, &vars, depth, generics, default_trait)?;
                    if semi.is_some() { Value::Plain } else { value }
                }
                Stmt::Macro(m) => {
                    self.assertion(scope, &m.mac, &vars, depth, generics, default_trait)?
                }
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
        default_trait: Option<&str>,
    ) -> Evaluation {
        let arity = match ident_name(mac.path.get_ident().ok_or(Stop::Unknown)?).as_str() {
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
            self.expr(scope, &arg, vars, depth + 1, generics, default_trait)?;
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
        method: Method<'_>,
        mut bound: Bindings,
        args: Vec<Value>,
        depth: usize,
        default_trait: Option<&str>,
    ) -> Evaluation {
        let inputs = method
            .signature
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
                r.interface = self.interface(method.location, method.signature, &param.ty);
                if let Some(mutable) = reference_mutability(&param.ty) {
                    r.reference = Some(true);
                    r.mutable = Some(mutable);
                } else if is_reference(&param.ty) || pattern_reference(&param.pat) {
                    r.reference = Some(true);
                    if let Some(mutable) = pattern_mutability(&param.pat) {
                        r.mutable = Some(mutable);
                    }
                }
            }
            bound.insert(binding(&param.pat).ok_or(Stop::Unknown)?, value);
        }
        let generics = method
            .signature
            .generics
            .params
            .iter()
            .filter_map(|param| match param {
                syn::GenericParam::Type(param) => Some(ident_name(&param.ident)),
                syn::GenericParam::Const(param) => Some(ident_name(&param.ident)),
                syn::GenericParam::Lifetime(_) => None,
            })
            .collect();
        let mut result = self.block(
            method.location,
            method.body,
            bound,
            depth + 1,
            &generics,
            default_trait,
        )?;
        if let Value::Instance(receiver) = &mut result {
            let mut explicit_interface = false;
            if let syn::ReturnType::Type(_, ty) = &method.signature.output {
                if let Some(mutable) = reference_mutability(ty) {
                    receiver.reference = Some(true);
                    receiver.mutable = Some(mutable);
                } else if is_reference(ty) {
                    receiver.reference = Some(true);
                }
                if let Some(interface) = self.concrete_interface(method.location, ty)? {
                    receiver.interface = Some(interface);
                    explicit_interface = true;
                }
            }
            if !explicit_interface && default_trait.is_some() {
                // A trait default's receiver interface is local to the
                // default body; concrete Self/&Self returns must not leak the
                // declaring trait to callers.
                receiver.interface = None;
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

    fn method(
        &mut self,
        receiver: Receiver,
        name: String,
        explicit: Option<&str>,
        args: Vec<Value>,
        depth: usize,
    ) -> Evaluation {
        if name == "clone" && receiver.reference != Some(false) {
            return Err(Stop::Unknown);
        }
        let key = (receiver.owner.clone(), name);
        let candidates = self.implementations.get(&key);
        if explicit.is_none() && self.test_only_inherent.contains(&key) {
            return Err(Stop::Unknown);
        }
        if explicit.is_none()
            && (is_prelude_method(&key.1)
                || candidates.is_some_and(|methods| {
                    methods
                        .keys()
                        .any(|interface| is_prelude_trait_name(interface))
                }))
        {
            // Prelude traits, blanket impls, and standard by-value conversion
            // methods are visible everywhere. An inherent method borrowing
            // `&self` can lose to a standard by-value conversion on an owned
            // receiver, so never model prelude method names through inherent
            // or local trait candidates.
            return Err(Stop::Unknown);
        }
        let (trait_interface, method) = match (explicit, self.inherent.get(&key), candidates) {
            (Some(interface), _, Some(ms)) => {
                let method = ms.get(interface).copied().ok_or(Stop::Unknown)?;
                (Some(interface.to_string()), method)
            }
            (None, Some(&(location, f)), None) => (
                None,
                Method {
                    location,
                    signature: &f.sig,
                    body: &f.block,
                    default: false,
                },
            ),
            (None, None, Some(ms)) if ms.len() == 1 => {
                let (interface, method) = ms.iter().next().ok_or(Stop::Unknown)?;
                (Some(interface.clone()), *method)
            }
            (None, None, Some(ms)) => {
                let (interface, method) = self.select_trait_method(&receiver, ms)?;
                (Some(interface), method)
            }
            _ => return Err(Stop::Unknown),
        };
        let Some((method_borrows, method_mutability)) = method_receiver_borrows(method.signature)
        else {
            return Err(Stop::Unknown);
        };
        if method_applicability(method.signature, &receiver) == Applicability::No {
            // A reference cannot call a method that consumes its referent by
            // value or requires a mutable borrow, and the standard blanket impl
            // may apply instead, so keep the test.
            return Err(Stop::Unknown);
        }
        let default_trait = method
            .default
            .then_some(trait_interface.as_deref())
            .flatten();
        let mut this = Value::instance(receiver.owner);
        if let Value::Instance(receiver) = &mut this {
            receiver.reference = Some(method_borrows);
            receiver.mutable = method_mutability;
            if let Some(interface) = default_trait {
                receiver.interface = Some(Interface {
                    name: interface.to_string(),
                    generic: false,
                });
            }
        }
        let vars = [("self".into(), this.clone()), ("Self".into(), this)].into();
        self.invoke(method, vars, args, depth, default_trait)
    }

    fn select_trait_method<'a>(
        &self,
        receiver: &Receiver,
        methods: &HashMap<String, Method<'a>>,
    ) -> Result<(String, Method<'a>), Stop> {
        let root = &receiver.interface.as_ref().ok_or(Stop::Unknown)?.name;
        let closure = self.super_closure(root)?;
        let mut selected = None;
        for interface in closure.iter() {
            self.charge()?;
            if let Some(method) = methods.get(interface).copied() {
                if selected.is_some() {
                    // A same-named method in a trait and a supertrait (or
                    // multiple supertraits) can resolve differently by
                    // mutability and receiver lookup. Never choose one.
                    return Err(Stop::Unknown);
                }
                selected = Some((interface.clone(), method));
            }
        }
        let (interface, method) = selected.ok_or(Stop::Unknown)?;
        if method_applicability(method.signature, receiver) != Applicability::Yes {
            return Err(Stop::Unknown);
        }
        Ok((interface, method))
    }

    fn default_self_interface(
        &self,
        root: &str,
        owner: &str,
        method: &str,
    ) -> Result<String, Stop> {
        let candidates = self
            .implementations
            .get(&(owner.to_string(), method.to_string()));
        let closure = self.super_closure(root)?;
        let mut selected = None;
        for interface in closure.iter() {
            self.charge()?;
            if candidates.is_some_and(|methods| methods.contains_key(interface)) {
                if selected.is_some() {
                    return Err(Stop::Unknown);
                }
                selected = Some(interface.clone());
            }
        }
        selected.ok_or(Stop::Unknown)
    }

    fn expr(
        &mut self,
        scope: usize,
        e: &Expr,
        vars: &Bindings,
        depth: usize,
        generics: &HashSet<String>,
        default_trait: Option<&str>,
    ) -> Evaluation {
        if depth > 12 {
            return Err(Stop::Unknown);
        }
        match e {
            Expr::Lit(_) => Ok(Value::Plain),
            Expr::Macro(m) => self.assertion(scope, &m.mac, vars, depth, generics, default_trait),
            Expr::Paren(p) => self.expr(scope, &p.expr, vars, depth + 1, generics, default_trait),
            Expr::Reference(r) => {
                let mut value =
                    self.expr(scope, &r.expr, vars, depth + 1, generics, default_trait)?;
                if let Value::Instance(receiver) = &mut value {
                    receiver.reference = Some(true);
                    receiver.mutable = Some(r.mutability.is_some());
                }
                Ok(value)
            }
            Expr::Path(p) if p.qself.is_none() => {
                if let Some(id) = p.path.get_ident()
                    && let Some(value) = vars.get(&ident_name(id))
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
                self.expr(scope, &f.base, vars, depth + 1, generics, default_trait)?
                    .receiver()?;
                Ok(Value::Plain)
            }
            Expr::Struct(s) if s.qself.is_none() && s.rest.is_none() => {
                let owner = self.name(scope, &s.path, vars, generics)?;
                if !self.types.contains_key(&owner) {
                    return Err(Stop::Unknown);
                }
                for field in &s.fields {
                    self.expr(scope, &field.expr, vars, depth + 1, generics, default_trait)?;
                }
                Ok(Value::instance(owner))
            }
            Expr::MethodCall(call) if call.turbofish.is_none() => {
                let receiver = self
                    .expr(
                        scope,
                        &call.receiver,
                        vars,
                        depth + 1,
                        generics,
                        default_trait,
                    )?
                    .receiver()?;
                let method_name = ident_name(&call.method);
                if method_name == "clone" && receiver.reference != Some(false) {
                    // A reference's `.clone()` uses the standard blanket impl
                    // and keeps the reference. Never model it as a local
                    // by-value clone that returns a different concrete type,
                    // and keep unknown provenance conservative.
                    return Err(Stop::Unknown);
                }
                let args = call
                    .args
                    .iter()
                    .map(|arg| self.expr(scope, arg, vars, depth + 1, generics, default_trait))
                    .collect::<Result<Vec<_>, _>>()?;
                self.method(receiver, method_name, None, args, depth)
            }
            Expr::Call(call) => {
                let Expr::Path(p) = &*call.func else {
                    return Err(Stop::Unknown);
                };
                if p.path
                    .get_ident()
                    .is_some_and(|id| id != "Self" && vars.contains_key(&ident_name(id)))
                    || shadows_generic(&p.path, generics)
                {
                    return Err(Stop::Unknown);
                }
                let args = call
                    .args
                    .iter()
                    .map(|arg| self.expr(scope, arg, vars, depth + 1, generics, default_trait))
                    .collect::<Result<Vec<_>, _>>()?;
                if p.qself.is_none()
                    && let Ok(name) = self.name(scope, &p.path, vars, generics)
                {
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
                        Method {
                            location,
                            signature: &helper.sig,
                            body: &helper.block,
                            default: false,
                        },
                        Bindings::new(),
                        args,
                        depth,
                        None,
                    );
                }
                let mut path = p.path.clone();
                let method = path.segments.pop().ok_or(Stop::Unknown)?.into_value();
                let method_name = ident_name(&method.ident);
                path.segments.pop_punct().ok_or(Stop::Unknown)?;
                if let Some(default_trait) = default_trait
                    && p.qself.is_none()
                    && path.is_ident("Self")
                {
                    let mut args = args.into_iter();
                    let receiver = args.next().ok_or(Stop::Unknown)?.receiver()?;
                    let interface =
                        self.default_self_interface(default_trait, &receiver.owner, &method_name)?;
                    return self.method(
                        receiver,
                        method_name,
                        Some(&interface),
                        args.collect(),
                        depth,
                    );
                }
                let owner = self.name(scope, &path, vars, generics)?;
                if !self.types.contains_key(&owner) {
                    let mut args = args.into_iter();
                    let receiver = args.next().ok_or(Stop::Unknown)?.receiver()?;
                    if let Some(q) = &p.qself {
                        let Type::Path(ty) = &*q.ty else {
                            return Err(Stop::Unknown);
                        };
                        if q.position != path.segments.len()
                            || ty.qself.is_some()
                            || self.name(scope, &ty.path, vars, generics)? != receiver.owner
                        {
                            return Err(Stop::Unknown);
                        }
                    }
                    return self.method(
                        receiver,
                        method_name,
                        Some(&owner),
                        args.collect(),
                        depth,
                    );
                }
                if p.qself.is_some() {
                    return Err(Stop::Unknown);
                }
                let key = (owner.clone(), method_name);
                if self.test_only_inherent.contains(&key) {
                    return Err(Stop::Unknown);
                }
                let &(location, f) = self.inherent.get(&key).ok_or(Stop::Unknown)?;
                let vars = [("Self".into(), Value::instance(owner))].into();
                self.invoke(
                    Method {
                        location,
                        signature: &f.sig,
                        body: &f.block,
                        default: false,
                    },
                    vars,
                    args,
                    depth,
                    None,
                )
            }
            _ => Err(Stop::Unknown),
        }
    }
}
