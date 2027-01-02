use std::path::{Path, PathBuf};

use oxc_resolver::ResolveError;
use turborepo_trace_core::{
    Externals, ExtraEdge, Part, RawRef, RefKind, Resolution, ResolveCx, Specifier, Target,
    Uncertainty, UncertaintyKind,
    eval::PatPart,
    fs::{FileKind, normalize},
    record,
    resolve_path::assets::{
        computed_specifier, refused_module_pattern, resolve_value_alternatives,
    },
};

use super::{
    At, JS_EXTENSIONS, JsResolver, System, TS_EXTENSIONS,
    assets::{self, JS_ASSET_RULES},
    is_dts, is_package_spec, is_ts_file, not_expanded, oxc_resolve, package_name,
};
use crate::extract::evaluator::{Located, Start};

struct Missing {
    module: String,
    from: PathBuf,
    outer: bool,
    place: Place,
    esm: bool,
    builtin: Option<String>,
    present: bool,
}

fn stays_in_package() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        turborepo_trace_core::debug::var_os("LOCATED_PACKAGE").is_none_or(|v| v != "0")
    });
    *ON
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Place {
    Own,
    Repository,
    Installed,
}

const LOCKFILES: &[&str] = &[
    "pnpm-lock.yaml",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
];

fn is_load(kind: RefKind) -> bool {
    matches!(
        kind,
        RefKind::Require | RefKind::Import | RefKind::DynamicImport | RefKind::ReExport
    )
}

fn package_of(path: &Path) -> Option<String> {
    let s = path.to_str()?;
    let rest = &s[s.rfind("/node_modules/")? + "/node_modules/".len()..];
    let name = package_name(rest);
    (!name.is_empty() && !name.starts_with('.')).then(|| name.to_owned())
}

impl JsResolver {
    pub(super) fn resolve_next_to_module(
        &self,
        r: &RawRef<'_>,
        spec: &Specifier<'_>,
        cx: &ResolveCx<'_>,
    ) -> Resolution {
        match spec {
            Specifier::Literal(s) => {
                let Some((located, rel)) = Located::parse(s) else {
                    return computed_specifier(r, spec);
                };
                if !(rel.is_empty() || rel.starts_with('/')) {
                    return computed_specifier(r, spec);
                }
                let mut res = self.next_to(&located, rel, r, cx);
                self.add_self_reference(&located, r, cx, &mut res, |own| {
                    self.next_to(own, rel, r, cx)
                });
                res
            }
            Specifier::Alternatives(alts) => self.alternatives_next_to(r, spec, alts, cx),
            Specifier::Pattern(parts) => {
                let located = match parts.first() {
                    Some(Part::Lit(first)) => Located::parse(first),
                    _ => None,
                };
                let Some((located, rest)) = located.filter(|(_, rest)| rest.starts_with('/'))
                else {
                    return computed_specifier(r, spec);
                };
                if !is_load(r.kind) {
                    return Resolution::unresolved(not_expanded(
                        r,
                        format!(
                            "pattern {} next to a resolved module is not expanded",
                            r.spec
                        ),
                    ));
                }
                let mut res = self.pattern_next_to(&located, rest, parts, r, cx);
                self.add_self_reference(&located, r, cx, &mut res, |own| {
                    self.pattern_next_to(own, rest, parts, r, cx)
                });
                res
            }
            Specifier::Unknown => computed_specifier(r, spec),
        }
    }

    fn alternatives_next_to(
        &self,
        r: &RawRef<'_>,
        spec: &Specifier<'_>,
        alts: &[Specifier<'_>],
        cx: &ResolveCx<'_>,
    ) -> Resolution {
        let (mut absent, mut recorded) = (0usize, false);
        let mut out = resolve_value_alternatives(r, spec, alts, |a| {
            let res = self.resolve_next_to_module(r, a, cx);
            absent += usize::from(res.none);
            recorded |= res.uncertainty.is_some();
            res
        });
        let mut seen: Vec<(RefKind, Box<str>)> = Vec::new();
        out.extra.retain(|e| {
            let key = (e.kind, e.spec.clone());
            let new = !seen.contains(&key);
            if new {
                seen.push(key);
            }
            new
        });
        if absent == 0 {
            return out;
        }
        if !recorded {
            out.uncertainty = None;
        }
        if absent == alts.len() {
            out.targets.clear();
            out.none = true;
        } else {
            out.targets.retain(|t| !matches!(t, Target::Unresolved));
            if out.targets.is_empty() {
                out.targets.push(Target::Unresolved);
            }
        }
        out
    }

    fn add_self_reference(
        &self,
        located: &Located,
        r: &RawRef<'_>,
        cx: &ResolveCx<'_>,
        res: &mut Resolution,
        resolve: impl FnOnce(&Located) -> Resolution,
    ) {
        if located.start().is_none() || !is_load(r.kind) {
            return;
        }
        let Some(pj) = record::pause(|| self.nearest_package_json(cx.fs, cx.from_dir)) else {
            return;
        };
        res.manifests.insert(0, cx.intern(&pj));
        let own = record::pause(|| cx.fs.read_manifest(&pj))
            .ok()
            .and_then(|b| {
                let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
                (v.get("name")?.as_str()? == package_name(located.module())
                    && v.get("exports").is_some())
                .then_some(())
            });
        if own.is_none() {
            return;
        }
        let Some(own) = Located::new(located.module(), false) else {
            return;
        };
        let other = resolve(&own);
        for t in other.targets {
            if !matches!(t, Target::Unresolved) && !res.targets.contains(&t) {
                res.targets.retain(|t| !matches!(t, Target::Unresolved));
                res.targets.push(t);
            }
        }
        res.manifests.extend(other.manifests);
    }

    fn locate(
        &self,
        located: &Located,
        cx: &ResolveCx<'_>,
        outer: bool,
    ) -> Result<PathBuf, Missing> {
        let start = match located.start() {
            None => None,
            Some(Start::Dir(d)) => Some(normalize(&cx.from_dir.join(&**d))),
            Some(Start::Next(inner, rel)) => {
                Some(normalize(&self.locate(inner, cx, false)?.join(&**rel)))
            }
        };
        let dir = match start {
            None => cx.from_dir.to_path_buf(),
            Some(p) if record::pause(|| cx.fs.is_file(&p)) => {
                record::missing(&p.join("node_modules"));
                p.parent().unwrap_or(&p).to_path_buf()
            }
            Some(p) => p,
        };
        let system = if located.esm() {
            System::Esm
        } else {
            System::Cjs
        };
        let oxc = self.oxc(system, cx.from_path);
        match oxc_resolve(oxc, At::Dir(&dir), located.module(), cx) {
            Ok(found) => Ok(normalize(found.path())),
            Err(e) => {
                let builtin = match e {
                    ResolveError::Builtin { resolved, .. } => Some(resolved),
                    _ => None,
                };
                let place = if located.start().is_none() {
                    Place::Own
                } else {
                    if record::pause(|| self.is_third_party(&dir, cx)) {
                        Place::Installed
                    } else if self.nearest_package_json(cx.fs, &dir)
                        == self.nearest_package_json(cx.fs, cx.from_dir)
                    {
                        Place::Own
                    } else {
                        Place::Repository
                    }
                };
                let manifest = if is_package_spec(located.module()) {
                    record::pause(|| {
                        assets::find_package_dir(cx, &dir, package_name(located.module()))
                            .map(|d| d.join("package.json"))
                            .filter(|pj| cx.fs.is_file(pj))
                    })
                } else {
                    None
                };
                if let Some(pj) = &manifest {
                    record::view_read(pj);
                }
                Err(Missing {
                    module: located.module().to_owned(),
                    from: dir,
                    outer,
                    place,
                    esm: located.esm(),
                    builtin,
                    present: manifest.is_some(),
                })
            }
        }
    }

    fn next_to(
        &self,
        located: &Located,
        rel: &str,
        r: &RawRef<'_>,
        cx: &ResolveCx<'_>,
    ) -> Resolution {
        let file = match self.locate(located, cx, true) {
            Ok(f) => f,
            Err(m) => return self.not_located(m, rel.is_empty(), r, cx),
        };
        let path = normalize(&file.join(rel.trim_start_matches('/')));
        let mut res = if is_load(r.kind) {
            self.load_path(r, &path, cx)
        } else {
            match cx.fs.stat(&path).map(|st| st.kind) {
                Some(FileKind::File) => Resolution::file(cx.intern(&path)),
                Some(FileKind::Dir) => Resolution::unresolved(Uncertainty::new(
                    UncertaintyKind::PatternTooBroad,
                    r.span,
                    format!(
                        "directory {} next to {located} is not expanded",
                        path.display()
                    ),
                )),
                _ => Resolution::target(Target::Unresolved),
            }
        };
        if !res.targets.iter().any(|t| matches!(t, Target::External(_)))
            && let Some(m) = file
                .parent()
                .and_then(|d| self.nearest_package_json(cx.fs, d))
        {
            res.manifests.push(cx.intern(&m));
        }
        res
    }

    fn load_path(&self, r: &RawRef<'_>, path: &Path, cx: &ResolveCx<'_>) -> Resolution {
        let found = if r.kind == RefKind::Require {
            let text = path.to_string_lossy();
            let dir = path.parent().unwrap_or(path);
            match oxc_resolve(self.oxc(System::Cjs, cx.from_path), At::Dir(dir), &text, cx) {
                Ok(f) => normalize(f.path()),
                Err(e) => return self.unresolved(r, &text, &e, cx),
            }
        } else {
            match cx.fs.stat(path).map(|st| st.kind) {
                Some(FileKind::File) => path.to_path_buf(),
                Some(FileKind::Dir) => {
                    return Resolution::unresolved(Uncertainty::new(
                        UncertaintyKind::UnresolvedSpecifier,
                        r.span,
                        format!("{} is a directory: import() loads files", path.display()),
                    ));
                }
                _ => {
                    return Resolution::unresolved(Uncertainty::new(
                        UncertaintyKind::UnresolvedSpecifier,
                        r.span,
                        format!("cannot resolve {}: no file {}", r.spec, path.display()),
                    ));
                }
            }
        };
        if is_dts(&found) && !self.include_types {
            return Resolution::unresolved(Uncertainty::new(
                UncertaintyKind::UnresolvedSpecifier,
                r.span,
                format!(
                    "{} resolves only to the declaration file {} (excluded; use --include-types)",
                    r.spec,
                    found.display()
                ),
            ));
        }
        if let Some(t) = self.third_party(&found, cx) {
            return Resolution::target(t);
        }
        let mut res = Resolution::file(cx.intern(&found));
        if let Some(m) = found
            .parent()
            .and_then(|d| self.nearest_package_json(cx.fs, d))
        {
            res.manifests.push(cx.intern(&m));
        }
        res
    }

    fn lockfile_edges(&self, from: &Path, cx: &ResolveCx<'_>, res: &mut Resolution) {
        let root = self.workspace_root(cx.from_dir, cx);
        for name in LOCKFILES {
            let path = root.join(name);
            if record::pause(|| cx.fs.is_file(&path)) {
                res.extra.push(ExtraEdge::new(
                    RefKind::FsRead,
                    Target::File(cx.intern(&path)),
                    *name,
                ));
            } else {
                record::missing(&path);
            }
        }
        if let Some(m) = self.nearest_package_json(cx.fs, from) {
            res.manifests.push(cx.intern(&m));
        }
    }

    fn third_party(&self, path: &Path, cx: &ResolveCx<'_>) -> Option<Target> {
        if self.externals == Externals::Follow || !self.is_third_party(path, cx) {
            return None;
        }
        Some(Target::External(package_of(path)?.into()))
    }

    fn pattern_next_to(
        &self,
        located: &Located,
        rest: &str,
        parts: &[Part<'_>],
        r: &RawRef<'_>,
        cx: &ResolveCx<'_>,
    ) -> Resolution {
        let file = match self.locate(located, cx, true) {
            Ok(f) => f,
            Err(m) => return self.not_located(m, false, r, cx),
        };
        let (head, tail) = rest.rsplit_once('/').unwrap_or(("", rest));
        let dir = normalize(&file.join(head.trim_start_matches('/')));
        if let Some(t) = self.third_party(&file, cx) {
            return Resolution::target(t);
        }
        let mut pat: Vec<PatPart> = parts.iter().map(PatPart::from).collect();
        pat[0] = PatPart::Lit(format!("{}/{tail}", dir.display()));
        let exts = if is_ts_file(cx.from_path) {
            TS_EXTENSIONS
        } else {
            JS_EXTENSIONS
        };
        let keep: fn(&Path) -> bool = if self.include_types {
            assets::keep_asset
        } else {
            |p| assets::keep_asset(p) && !is_dts(p)
        };
        let Some(mut res) = JS_ASSET_RULES.resolve_module_pattern(r, &pat, &dir, exts, keep, cx)
        else {
            return refused_module_pattern(r);
        };
        if let Some(m) = file
            .parent()
            .and_then(|d| self.nearest_package_json(cx.fs, d))
        {
            res.manifests.push(cx.intern(&m));
        }
        res
    }

    fn not_located(
        &self,
        m: Missing,
        exact: bool,
        r: &RawRef<'_>,
        cx: &ResolveCx<'_>,
    ) -> Resolution {
        let cannot = || {
            Uncertainty::new(
                UncertaintyKind::UnresolvedSpecifier,
                r.span,
                format!("cannot resolve '{}' from {}", m.module, m.from.display()),
            )
        };
        if !is_load(r.kind) {
            return Resolution::unresolved(cannot());
        }
        if let Some(b) = &m.builtin
            && exact
            && m.outer
        {
            return Resolution::target(Target::Builtin(b.as_str().into()));
        }
        let mut res = Resolution::none();
        let whole = exact && m.outer && m.place == Place::Own;
        if m.place == Place::Own {
            let kind = match (whole, m.esm) {
                (true, _) => r.kind,
                (false, true) => RefKind::DynamicImport,
                (false, false) => RefKind::Require,
            };
            res.extra.push(
                ExtraEdge::new(kind, Target::Unresolved, m.module.as_str())
                    .with_uncertainty(cannot()),
            );
        }
        if whole {
            return res;
        }
        let package = package_name(&m.module);
        let not_installed = format!(
            "{}: '{}' is not installed (searched from {})",
            r.spec,
            m.module,
            m.from.display()
        );
        let registry = stays_in_package();
        let plain = || format!("{} (not installed)", r.spec);
        let (u, spec) = match m.place {
            Place::Installed => (cannot(), plain()),
            _ if m.present => (cannot(), plain()),
            Place::Own if registry => (
                Uncertainty::new(
                    UncertaintyKind::UnresolvedSpecifier,
                    r.span,
                    format!(
                        "{not_installed}; the load is taken to stay in the package tree of the \
                         lockfile entry of '{package}'"
                    ),
                ),
                turborepo_trace_core::located::spec(&r.spec.to_string(), package, None),
            ),
            Place::Repository if registry => {
                self.lockfile_edges(&m.from, cx, &mut res);
                (
                    Uncertainty::new(
                        UncertaintyKind::UnresolvedSpecifier,
                        r.span,
                        format!(
                            "{not_installed}; the lockfile and the package.json of that place say \
                             what '{package}' is, and the load is taken to stay in its package \
                             tree"
                        ),
                    ),
                    turborepo_trace_core::located::spec(
                        &r.spec.to_string(),
                        package,
                        Some(&m.from),
                    ),
                )
            }
            _ => (
                Uncertainty::new(
                    UncertaintyKind::ComputedSpecifier,
                    r.span,
                    format!("{not_installed}, so the file is not known"),
                ),
                plain(),
            ),
        };
        res.extra
            .push(ExtraEdge::new(r.kind, Target::Unresolved, spec).with_uncertainty(u));
        res
    }
}
