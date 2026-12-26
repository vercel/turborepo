//! First-party package discovery (one shard per package).
//!
//! The JavaScript workspace members come from the host through
//! [`WorkspaceMembers`] (`turbo` supplies them from its package graph). The
//! repo root is always a package, and every other language's package boundary
//! comes from the host's repository model through [`Model`]: each ecosystem
//! declares the manifests that define its packages. A file belongs to the
//! deepest package root above it.
//!
//! Built-in ecosystems declare these package manifests:
//!
//! | Manifest | Package | Name |
//! |---|---|---|
//! | `pyproject.toml`, else `setup.py` | a Python project | `pypi:<project name>` (`[project]` or `[tool.poetry]`, PEP 503), else `pypi:<dir>` |
//! | `go.mod` | a Go module | `go:<module path>` |
//! | `Cargo.toml` with `[package]` | a crate | `crates:<package name>` |
//!
//! Manifests below `vendor/` or `testdata/` directories are not packages
//! (vendored code and Go test fixtures). A directory that is both a JS package
//! and another language's package stays the JS package (one shard per
//! directory).
//!
//! Package names come from the manifest's `name` (or the root path, `.` for the
//! root). Names must be unique because cross-package edges refer to workspace
//! packages by name; a duplicate gets `#<root>` appended.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
};

use turborepo_trace_core::repo::{EcosystemPackage, Model};

/// One first-party package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageDef {
    /// Unique name.
    pub name: String,
    /// Root relative to the repo root (`""` for the root package).
    pub root: String,
    /// Manifest path relative to the repo root, if any.
    pub manifest: Option<String>,
}

/// The packages of a repository and the file → package assignment.
#[derive(Clone, Debug)]
pub struct Workspace {
    /// Packages, sorted by root; index 0 is the root package.
    pub packages: Vec<PackageDef>,
    by_root: HashMap<String, usize>,
}

impl Workspace {
    /// Discovers packages from the repo root and the walked files, with the
    /// JavaScript workspace members that `members` names (the other languages'
    /// packages and the root are found as always).
    pub fn discover_with(
        root: &Path,
        files: &[String],
        cache: &crate::smallfiles::SmallFiles,
        members: &dyn WorkspaceMembers,
    ) -> Workspace {
        let model = members.model();
        let read_json = |p: &Path| -> Option<serde_json::Value> {
            serde_json::from_slice(&cache.read(p)?).ok()
        };
        let root_manifest = read_json(&root.join("package.json"));
        let mut packages = vec![PackageDef {
            name: root_manifest
                .as_ref()
                .and_then(|m| m.get("name")?.as_str().map(str::to_owned))
                .unwrap_or_else(|| ".".to_owned()),
            root: String::new(),
            manifest: files
                .iter()
                .any(|f| f == "package.json")
                .then(|| "package.json".to_owned()),
        }];
        let member_dirs = members.js_members(root, files, cache);
        let member_dirs: HashSet<&str> = member_dirs.iter().map(String::as_str).collect();
        // In file order: the walked manifests of the member directories.
        let members: Vec<(&String, &str)> = files
            .iter()
            .filter_map(|f| {
                let dir = f.strip_suffix("/package.json")?;
                member_dirs.contains(dir).then_some((f, dir))
            })
            .collect();
        // Member manifests are read in parallel (thousands in big monorepos), in file
        // order.
        use rayon::prelude::*;
        packages.par_extend(members.par_iter().map(|(f, dir)| {
            let name = read_json(&root.join(f))
                .and_then(|m| m.get("name")?.as_str().map(str::to_owned))
                .unwrap_or_else(|| (*dir).to_owned());
            PackageDef {
                name,
                root: (*dir).to_owned(),
                manifest: Some((*f).clone()),
            }
        }));
        // Language package boundaries (see the module docs).
        let model = model.get();
        let mut roots: HashSet<String> = packages.iter().map(|p| p.root.clone()).collect();
        let mut lang: Vec<(u8, PackageDef)> = Vec::new();
        for f in files {
            let (dir, file) = match f.rsplit_once('/') {
                Some((d, n)) => (d, n),
                None => ("", f.as_str()),
            };
            let host_manifest = model.is_package_manifest(file);
            if (host_manifest || default_package_manifest(file))
                && !dir
                    .split('/')
                    .any(|c| c == "vendor" || c == "testdata" || c == "node_modules")
            {
                let bytes = cache.read(&root.join(f));
                let text = bytes
                    .as_deref()
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .unwrap_or_default();
                let package = if host_manifest {
                    model.ecosystem_package(file, text, dir)
                } else {
                    fallback_package(file, text, dir)
                        .map(|(name, precedence)| EcosystemPackage { name, precedence })
                };
                if let Some(package) = package {
                    lang.push((
                        package.precedence,
                        PackageDef {
                            name: package.name,
                            root: dir.to_owned(),
                            manifest: Some(f.clone()),
                        },
                    ));
                }
            }
        }
        // Lower precedence runs first; equal precedence keeps file order.
        lang.sort_by(|a, b| (a.1.root.as_str(), a.0).cmp(&(b.1.root.as_str(), b.0)));
        for (_, def) in lang {
            if def.root.is_empty() {
                // The repo root is already a package; name it after the language manifest
                // unless a root `package.json` names it.
                if packages[0].manifest.is_none() {
                    packages[0].name = def.name;
                    packages[0].manifest = def.manifest;
                }
                continue;
            }
            if roots.insert(def.root.clone()) {
                packages.push(def);
            }
        }
        packages[1..].sort_by(|a, b| a.root.cmp(&b.root));
        let mut seen = HashSet::new();
        for p in &mut packages {
            if !seen.insert(p.name.clone()) {
                p.name = format!("{}#{}", p.name, p.root);
                seen.insert(p.name.clone());
            }
        }
        let by_root = packages
            .iter()
            .enumerate()
            .map(|(i, p)| (p.root.clone(), i))
            .collect();
        Workspace { packages, by_root }
    }

    /// The package owning the repo-relative path `rel`: the deepest package
    /// root above it.
    pub fn owner(&self, rel: &str) -> usize {
        let mut cur = rel;
        while let Some(i) = cur.rfind('/') {
            cur = &cur[..i];
            if let Some(&p) = self.by_root.get(cur) {
                return p;
            }
        }
        0
    }

    /// The package with this root, if any.
    pub fn by_root(&self, root: &str) -> Option<usize> {
        self.by_root.get(root).copied()
    }
}

/// Which directories are the JavaScript workspace members of a repository.
///
/// The store finds every other package itself (the root, `pyproject.toml`,
/// `go.mod` and `Cargo.toml` packages). The host that knows the workspace
/// (Turborepo's package graph) supplies the JavaScript members through this
/// trait.
pub trait WorkspaceMembers: Send + Sync + std::fmt::Debug {
    /// The host's repository configuration model, if it supplies one.
    fn model(&self) -> Model {
        Model::default()
    }

    /// Cargo task owners from the host's package graph, if available. Other
    /// manifests still define package boundaries for source analysis.
    fn cargo_members(&self) -> Option<&BTreeSet<String>> {
        None
    }

    /// The member directories, relative to `root` and `/`-separated, given the
    /// walked files (`files`, root-relative). Only directories whose
    /// `package.json` was walked become packages.
    fn js_members(
        &self,
        root: &Path,
        files: &[String],
        cache: &crate::smallfiles::SmallFiles,
    ) -> Vec<String>;
}

/// A [`WorkspaceMembers`] list that the host gives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListedMembers {
    /// JavaScript member directories.
    pub js: Vec<String>,
    /// Native Cargo task owners (repository-relative, `.` for the root).
    pub cargo: Option<BTreeSet<String>>,
    /// The host's repository configuration model.
    pub model: Model,
}

impl WorkspaceMembers for ListedMembers {
    fn model(&self) -> Model {
        self.model.clone()
    }

    fn cargo_members(&self) -> Option<&BTreeSet<String>> {
        self.cargo.as_ref()
    }

    fn js_members(
        &self,
        _root: &Path,
        _files: &[String],
        _cache: &crate::smallfiles::SmallFiles,
    ) -> Vec<String> {
        self.js.clone()
    }
}

/// The [`WorkspaceMembers`] of a build ([`crate::GraphOptions::members`]).
/// The default names no JavaScript members: a host supplies them.
#[derive(Clone, Debug)]
pub struct Members(pub std::sync::Arc<dyn WorkspaceMembers>);

impl Default for Members {
    fn default() -> Self {
        Members(std::sync::Arc::new(ListedMembers::default()))
    }
}

impl PartialEq for Members {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Members {}

fn default_package_manifest(file: &str) -> bool {
    matches!(
        file,
        "pyproject.toml" | "setup.py" | "go.mod" | "Cargo.toml"
    )
}

/// Package declarations for the default host model, which carries no
/// ecosystem configuration.
fn fallback_package(file: &str, text: &str, dir: &str) -> Option<(String, u8)> {
    let dir_name = || {
        if dir.is_empty() {
            ".".to_owned()
        } else {
            dir.rsplit('/').next().unwrap_or(dir).to_owned()
        }
    };
    match file {
        "go.mod" => {
            let module = turborepo_trace_lockfile::gosum::parse_go_mod(text)
                .ok()
                .and_then(|m| m.module)
                .unwrap_or_else(dir_name);
            Some((format!("go:{module}"), 0))
        }
        "Cargo.toml" => {
            toml_field(text, &["[package]"], "name").map(|n| (format!("crates:{n}"), 0))
        }
        "pyproject.toml" => {
            let name =
                toml_field(text, &["[project]", "[tool.poetry]"], "name").unwrap_or_else(dir_name);
            Some((
                format!("pypi:{}", turborepo_trace_lockfile::pep503_name(&name)),
                0,
            ))
        }
        "setup.py" => Some((
            format!(
                "pypi:{}",
                turborepo_trace_lockfile::pep503_name(&dir_name())
            ),
            1,
        )),
        _ => None,
    }
}

/// `key = "value"` in one of the TOML `sections` (line-based; enough for
/// package names).
fn toml_field(text: &str, sections: &[&str], key: &str) -> Option<String> {
    let mut in_section = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_section = sections.contains(&t);
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((k, v)) = t.split_once('=')
            && k.trim() == key
        {
            let v = v.trim();
            let v = v.split('#').next().unwrap_or(v).trim();
            return Some(v.trim_matches(|c| c == '"' || c == '\'').to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(js: &[&str]) -> ListedMembers {
        ListedMembers {
            js: js.iter().map(|s| (*s).to_owned()).collect(),
            cargo: None,
            model: Model::default(),
        }
    }

    fn listed_with_ecosystems(root: &Path, js: &[&str]) -> ListedMembers {
        ListedMembers {
            js: js.iter().map(|s| (*s).to_owned()).collect(),
            cargo: None,
            model: turborepo_trace_testkit::repo_model(root),
        }
    }

    fn discover(root: &Path, files: &[String], members: &ListedMembers) -> Workspace {
        Workspace::discover_with(
            root,
            files,
            &crate::smallfiles::SmallFiles::in_memory(),
            members,
        )
    }

    #[test]
    fn language_package_boundaries() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        let files = [
            ("pyproject.toml", "[project]\nname = \"My_App\"\n"),
            ("svc/go.mod", "module example.com/svc\n\ngo 1.22\n"),
            ("svc/vendor/x/go.mod", "module x\n"),
            ("svc/testdata/m/go.mod", "module m\n"),
            (
                "crates/a/Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
            ),
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("legacy/setup.py", "from setuptools import setup\n"),
            ("web/package.json", "{\"name\":\"web\"}"),
            ("web/pyproject.toml", "[project]\nname = \"web-tools\"\n"),
        ];
        for (f, c) in files {
            std::fs::create_dir_all(r.join(f).parent().unwrap()).unwrap();
            std::fs::write(r.join(f), c).unwrap();
        }
        std::fs::write(r.join("package.json"), r#"{"workspaces":["web"]}"#).unwrap();
        let mut names: Vec<String> = files.iter().map(|(f, _)| f.to_string()).collect();
        names.push("package.json".into());
        let w = discover(r, &names, &listed(&["web"]));
        let roots: Vec<_> = w
            .packages
            .iter()
            .map(|p| (p.root.as_str(), p.name.as_str()))
            .collect();
        assert_eq!(
            roots,
            [
                ("", "."),
                ("crates/a", "crates:a"),
                ("legacy", "pypi:legacy"),
                ("svc", "go:example.com/svc"),
                ("web", "web"),
            ]
        );
        assert_eq!(w.owner("svc/internal/x.go"), 3);
        assert_eq!(w.owner("svc/vendor/x/y.go"), 3);
        let hosted = discover(r, &names, &listed_with_ecosystems(r, &["web"]));
        let hosted_roots: Vec<_> = hosted
            .packages
            .iter()
            .map(|p| (p.root.as_str(), p.name.as_str()))
            .collect();
        assert_eq!(roots, hosted_roots);

        // Without a root package.json the root takes the language manifest's name.
        std::fs::remove_file(r.join("package.json")).unwrap();
        names.pop();
        let w = discover(r, &names, &listed(&["web"]));
        assert_eq!(w.packages[0].name, "pypi:my-app");
        assert_eq!(w.packages[0].manifest.as_deref(), Some("pyproject.toml"));
        let hosted = discover(r, &names, &listed_with_ecosystems(r, &["web"]));
        assert_eq!(hosted.packages[0].name, "pypi:my-app");
    }

    #[test]
    fn a_malformed_go_mod_names_the_directory_instead_of_panicking() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        std::fs::create_dir_all(r.join("svc")).unwrap();
        std::fs::create_dir_all(r.join("ok")).unwrap();
        // `é` is two bytes. A byte-wise skip after `\` used to panic the parse.
        std::fs::write(r.join("svc/go.mod"), "module \"\\\u{00e9}\"\n").unwrap();
        std::fs::write(
            r.join("ok/go.mod"),
            "module example.com/ok\nignore (\n\t./a\n\t./b\n)\n",
        )
        .unwrap();
        let files = ["svc/go.mod".to_owned(), "ok/go.mod".to_owned()];
        for members in [listed(&[]), listed_with_ecosystems(r, &[])] {
            let w = discover(r, &files, &members);
            let name = |root: &str| {
                w.packages
                    .iter()
                    .find(|p| p.root == root)
                    .map(|p| p.name.as_str())
            };
            assert_eq!(name("svc"), Some("go:svc"));
            assert_eq!(name("ok"), Some("go:example.com/ok"));
        }
    }

    #[test]
    fn listed_members_and_owner() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        let files = [
            "package.json",
            "apps/web/package.json",
            "apps/web/src/a.ts",
            "services/sandbox/package.json",
            "packages/x/package.json",
            "packages/x/test/fixture/package.json",
            "tests/package.json",
        ];
        for f in files {
            std::fs::create_dir_all(r.join(f).parent().unwrap()).unwrap();
            std::fs::write(r.join(f), "{}").unwrap();
        }
        std::fs::write(r.join("package.json"), r#"{"name":"root"}"#).unwrap();
        std::fs::write(r.join("apps/web/package.json"), r#"{"name":"web"}"#).unwrap();
        std::fs::write(r.join("packages/x/package.json"), r#"{"name":"web"}"#).unwrap();
        let files: Vec<String> = files.iter().map(|s| s.to_string()).collect();
        let w = discover(r, &files, &listed(&["apps/web", "packages/x", "tests"]));
        let roots: Vec<_> = w
            .packages
            .iter()
            .map(|p| (p.root.as_str(), p.name.as_str()))
            .collect();
        assert_eq!(
            roots,
            [
                ("", "root"),
                ("apps/web", "web"),
                ("packages/x", "web#packages/x"),
                ("tests", "tests")
            ]
        );
        assert_eq!(w.owner("apps/web/src/a.ts"), 1);
        assert_eq!(w.owner("packages/x/test/fixture/package.json"), 2);
        assert_eq!(w.owner("services/sandbox/a.ts"), 0);
        assert_eq!(w.owner("x.ts"), 0);
    }
}
