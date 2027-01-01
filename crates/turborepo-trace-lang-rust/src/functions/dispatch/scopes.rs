//! Bind names only inside the module tree verified by trace. Cargo supplies
//! the roots of external paths, including renamed workspace dependencies.

use std::collections::{HashMap, HashSet};

use syn::{Item, UseTree};

use super::super::{ident_name, qualify};

#[derive(Default)]
pub(super) struct Scopes {
    externs: HashMap<String, HashMap<String, String>>,
    definitions: HashSet<String>,
    imports: HashMap<String, String>,
    relative_imports: Vec<(String, String)>,
    parent_globs: HashSet<String>,
}

pub(super) struct Module<'a> {
    pub target: &'a str,
    pub path: String,
    pub scope: String,
    pub items: &'a [Item],
    pub edits: &'a HashSet<usize>,
    pub cfg_test: bool,
}

impl Scopes {
    pub(super) fn dependency(&mut self, target: &str, name: &str, library: &str) {
        let entry = self
            .externs
            .entry(target.into())
            .or_default()
            .entry(name.into())
            .or_insert_with(|| library.into());
        if entry != library {
            entry.clear();
        }
    }

    pub(super) fn bind(&mut self, modules: &[Module<'_>]) -> Option<()> {
        let mut scopes = HashSet::new();
        for m in modules {
            if !scopes.insert(m.scope.as_str()) {
                return None;
            }
            for item in m.items {
                let name = match item {
                    Item::Trait(t) => &t.ident,
                    Item::Fn(f) => &f.sig.ident,
                    Item::Struct(s) => &s.ident,
                    Item::Mod(m) => &m.ident,
                    Item::Impl(_) => continue,
                    Item::Use(u) if u.leading_colon.is_none() => {
                        self.import(m, &u.tree, &mut Vec::new())?;
                        continue;
                    }
                    _ => return None,
                };
                let name = ident_name(name);
                if self
                    .externs
                    .get(m.target)
                    .is_some_and(|deps| deps.contains_key(&name))
                {
                    return None;
                }
                if !self.definitions.insert(qualify(&m.scope, &name)) {
                    return None;
                }
            }
        }
        // In edition 2015, an unqualified import inside a submodule can refer
        // to the crate root rather than the module-relative item. Reject when
        // both definitions exist so the import origin is unambiguous.
        for (root, local) in &self.relative_imports {
            let root_exists = self.definitions.contains(root) || self.imports.contains_key(root);
            let local_exists = self.definitions.contains(local) || self.imports.contains_key(local);
            if root_exists && local_exists {
                return None;
            }
        }
        // Even an unused import could introduce an external trait or macro.
        for (alias, path) in &self.imports {
            if self.definitions.contains(alias) || self.canonical(path).is_none() {
                return None;
            }
        }
        for m in modules {
            for item in m.items {
                if let Item::Mod(child) = item
                    && !scopes.contains(qualify(&m.scope, &ident_name(&child.ident)).as_str())
                {
                    return None;
                }
            }
        }
        Some(())
    }

    fn import(&mut self, m: &Module<'_>, tree: &UseTree, parts: &mut Vec<String>) -> Option<()> {
        let (name, alias) = match tree {
            UseTree::Path(p) => {
                parts.push(ident_name(&p.ident));
                self.import(m, &p.tree, parts)?;
                parts.pop();
                return Some(());
            }
            UseTree::Group(g) => return g.items.iter().try_for_each(|t| self.import(m, t, parts)),
            UseTree::Glob(_) if parts.as_slice() == ["super"] && !m.path.is_empty() => {
                self.parent_globs.insert(m.scope.clone());
                return Some(());
            }
            UseTree::Glob(_) => return None,
            UseTree::Name(n) => (&n.ident, &n.ident),
            UseTree::Rename(r) => (&r.ident, &r.rename),
        };
        let name = ident_name(name);
        let alias = ident_name(alias);
        if self
            .externs
            .get(m.target)
            .is_some_and(|deps| deps.contains_key(&alias))
        {
            return None;
        }
        let mut parts = parts.clone();
        parts.push(name);
        let path = self.anchor(m, &parts)?;
        if !m.path.is_empty() {
            let first = &parts[0];
            let is_external = self
                .externs
                .get(m.target)
                .is_some_and(|deps| deps.contains_key(first));
            if !matches!(first.as_str(), "crate" | "self" | "super") && !is_external {
                self.relative_imports
                    .push((qualify(m.target, first), qualify(&m.scope, first)));
            }
        }
        self.imports
            .insert(qualify(&m.scope, &alias), path)
            .is_none()
            .then_some(())
    }

    fn anchor(&self, m: &Module<'_>, parts: &[String]) -> Option<String> {
        let (first, rest) = parts.split_first()?;
        let base = match first.as_str() {
            "crate" => m.target,
            "self" => &m.scope,
            "super" => m.scope.rsplit_once("::")?.0,
            name => {
                if let Some(target) = self.externs.get(m.target).and_then(|e| e.get(name)) {
                    if target.is_empty() {
                        return None;
                    }
                    target
                } else {
                    return Some(qualify(&m.scope, &parts.join("::")));
                }
            }
        };
        if rest.is_empty() {
            return None;
        }
        Some(qualify(base, &rest.join("::")))
    }

    fn canonical(&self, path: &str) -> Option<String> {
        let mut current = path;
        for _ in 0..16 {
            if self.definitions.contains(current) {
                return Some(current.into());
            }
            current = self.imports.get(current)?;
        }
        None
    }

    pub(super) fn resolve(&self, m: &Module<'_>, path: &syn::Path) -> Option<String> {
        if path.leading_colon.is_some() {
            return None;
        }
        let parts = path
            .segments
            .iter()
            .map(|s| ident_name(&s.ident))
            .collect::<Vec<_>>();
        if parts.len() != 1 {
            return self.canonical(&self.anchor(m, &parts)?);
        }
        let mut scope = m.scope.as_str();
        loop {
            if let Some(name) = self.canonical(&qualify(scope, &parts[0])) {
                return Some(name);
            }
            if !self.parent_globs.contains(scope) {
                return None;
            }
            scope = scope.rsplit_once("::")?.0;
        }
    }
}
