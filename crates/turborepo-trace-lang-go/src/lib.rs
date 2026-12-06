//! Go language plugin of the tracer.
//!
//! # Module system
//!
//! A Go import names a package: a directory. Resolution follows `cmd/go` in
//! module mode without running it ([`modules`]): the standard library (bundled
//! list or `$GOROOT`), the main module or `go.work` workspace modules,
//! `vendor/` (with `vendor/modules.txt`), then the module cache
//! (`$GOMODCACHE/<escaped module>@<version>`), honoring `replace` (local
//! directories and module versions) and `exclude`. Versions are the `require`
//! versions of the main modules, which are the build list for `go` ≥ 1.17; a
//! minimal version selection over the module graph covers imports no listed
//! module provides.
//!
//! An import edge fans out to the package's non-test `.go` files that build for
//! the target ([`package`]): `//go:build` / `// +build` constraints
//! ([`constraint`]) and `_GOOS_GOARCH` file names for
//! [`turborepo_trace_core::Platform`] (the trace's `--target`, default host),
//! `-tags`, cgo and the Go release. The package's cgo, assembly and `.syso`
//! files come along, and `go.mod`, `go.sum`, `go.work` and `vendor/modules.txt`
//! are manifests. Every Go file also depends on its package mates
//! ([`turborepo_trace_core::Resolver::file_edges`]), a `_test.go` file on every
//! test file of its directory.
//!
//! # References ([`extract`])
//!
//! Imports (with aliases, `_` and `.`), `import "C"` with the preamble's
//! `#include` lines, `//go:embed` patterns ([`embed`];
//! [`turborepo_trace_core::RefKind::Embed`], build phase), and the runtime file
//! APIs in [`APIS`] (`os.ReadFile`, `os.Open`, `os.ReadDir`,
//! `template.ParseFiles`/`ParseGlob`, `http.Dir`, ...), which are
//! [`turborepo_trace_core::UncertaintyKind::CwdDependent`] unless absolute.
//! Files with a build constraint produce
//! [`turborepo_trace_core::RefFlags::CONDITIONAL`] references.
//!
//! A read whose path the evaluator can't follow (a parameter, a struct field, a
//! helper's result) is a `computed_specifier` record. Change queries bound it
//! by the path-like strings of the code loaded with it; [`names`] collects the
//! strings of a Go file for that, [`temp`] finds the names that hold a path
//! below a temporary directory, and [`anchors`] follows where the file's own
//! location (`runtime.Caller`) goes.
//!
//! # Third-party packages
//!
//! The package boundary is [`BOUNDARY`] (`pkg/mod` and `vendor`);
//! [`identity::module_identity`] maps a file there to `module@version` plus its
//! `go.sum` hash. A required module that is not in the module cache still has
//! an identity: its imports are edges to the module
//! version ([`modules::PkgLoc::NotDownloaded`]).

// Every public item is documented (the workspace lint, kept per crate here).
#![warn(missing_docs)]

pub mod anchors;
pub mod constraint;
pub mod embed;
pub mod extract;
pub mod header;
pub mod identity;
pub mod lex;
pub mod modules;
pub mod names;
pub mod package;
mod resolve;
pub mod stdlib;
pub mod temp;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub use constraint::BuildContext;
pub use extract::APIS;
pub use identity::{ModuleIdentity, module_identity, module_identity_in};
pub use modules::VendorMode;
pub use resolve::GoResolver;
use turborepo_trace_core::{
    ExtractCx, LangId, Language, PackageBoundary, ProjectCx, RefSink, Resolver,
    resolve_path::AssetRules,
};

/// `TURBO_TRACE_DEBUG_ANCHORS=0` turns following a file's location off (for A/B
/// measurements, as for JS; graphs built either way are not interchangeable): a
/// file that uses `runtime.Caller` then names everything below its location.
fn anchors_enabled() -> bool {
    static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        turborepo_trace_core::debug::var_os("ANCHORS").is_none_or(|v| v != "0")
    });
    *ENABLED
}

/// Where third-party Go packages live: the module cache and `vendor/`.
pub const BOUNDARY: PackageBoundary = PackageBoundary::GO;

/// Asset rules for runtime file references: the Go package boundary, every file
/// kept.
pub const ASSET_RULES: AssetRules = AssetRules::new(BOUNDARY);

/// How `GOROOT` is found (only consulted for standard library packages missing
/// from the bundled list).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GoRoot {
    /// `$GOROOT`, else common install locations.
    #[default]
    Auto,
    /// This directory.
    Path(PathBuf),
    /// None: the bundled list only.
    None,
}

/// Version of what the Go extractor records about a file beyond its references
/// (the names fact, `names::names`). Part of [`Language::config_key`], so a
/// change to it extracts every file again. (2: a string that climbs from the
/// working directory is marked with how far it climbs; 3: also with the other
/// parent steps of the file, and a file that can move the base of its package
/// is marked; 4: a call that changes the working directory is a record, and
/// its file is marked.)
const FACTS_VERSION: u32 = 4;

/// Go-specific options (the `go` command's flags and environment). Including
/// files for every target is the shared
/// [`turborepo_trace_core::TraceOptions::all_targets`] (`--all-targets`). Unset
/// fields fall back to the environment (`CGO_ENABLED`, `GOFLAGS`
/// `-tags=`/`-mod=`, `GOWORK`, `GOMODCACHE`, `GOPATH`, `GOROOT`) and then to
/// Go's defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GoOptions {
    /// Build tags (`-tags`).
    pub tags: Vec<String>,
    /// `CGO_ENABLED`. Default: `$CGO_ENABLED`, else on for native targets and
    /// off when cross-compiling.
    pub cgo: Option<bool>,
    /// The Go release for `go1.N` tags. Default:
    /// [`constraint::LATEST_GO_MINOR`].
    pub go_minor: Option<u32>,
    /// The module cache. Default: `$GOMODCACHE`, `$GOPATH/pkg/mod`,
    /// `~/go/pkg/mod`.
    pub modcache: Option<PathBuf>,
    /// `GOROOT` lookup.
    pub goroot: GoRoot,
    /// Vendoring (`-mod`).
    pub vendor: VendorMode,
    /// Use `go.work` files. Default: unless `GOWORK=off`.
    pub workspace: Option<bool>,
}

/// What of the machine a Go trace depends on besides the tree and the
/// options: the values that unset [`GoOptions`] fall back to, and what the
/// installed toolchain knows beyond the bundled standard library list.
///
/// Read once per language ([`Environment::of`]) and named in
/// [`Language::config_key`] ([`Environment::key`]), so a graph built in one
/// environment is not reused in another: without it, installing or removing a
/// toolchain, or setting `GOFLAGS`, changed what a fresh graph holds while a
/// stored one kept its old answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Environment {
    /// `GOROOT` ([`GoOptions::goroot`]): where it is. No part of the key: a
    /// toolchain at another place that holds the same packages gives the same
    /// graph.
    pub goroot: Option<PathBuf>,
    /// The standard library packages of that `GOROOT` that the bundled list
    /// does not hold ([`modules::extra_std`]), sorted. Empty without a
    /// toolchain and with one the list covers, so the two give the same graph;
    /// an import of a package that only a newer toolchain holds resolves with
    /// it and stays unresolved (an open uncertainty, never a smaller answer)
    /// without it.
    pub extra_std: Arc<Vec<String>>,
    /// `CGO_ENABLED` ([`GoOptions::cgo`], else the environment); `None` is
    /// Go's default for the target.
    pub cgo: Option<bool>,
    /// Build tags: [`GoOptions::tags`] and the `-tags=` of `GOFLAGS`.
    pub tags: Vec<String>,
    /// Vendoring: [`GoOptions::vendor`], else the `-mod=` of `GOFLAGS`.
    pub vendor: VendorMode,
    /// Whether `go.work` files count: [`GoOptions::workspace`], else unless
    /// `GOWORK=off`.
    pub workspace: bool,
}

impl Environment {
    /// The environment of this process for `opts`.
    pub fn of(opts: &GoOptions) -> Self {
        let cgo = opts
            .cgo
            .or_else(|| match std::env::var("CGO_ENABLED").ok().as_deref() {
                Some("0") => Some(false),
                Some("1") => Some(true),
                _ => None,
            });
        let mut tags = opts.tags.clone();
        let mut vendor = opts.vendor;
        if let Ok(flags) = std::env::var("GOFLAGS") {
            for f in flags.split_ascii_whitespace() {
                if let Some(t) = f.strip_prefix("-tags=") {
                    tags.extend(t.split(',').filter(|t| !t.is_empty()).map(String::from));
                }
                if opts.vendor == VendorMode::Auto {
                    match f {
                        "-mod=vendor" => vendor = VendorMode::On,
                        "-mod=mod" | "-mod=readonly" => vendor = VendorMode::Off,
                        _ => {}
                    }
                }
            }
        }
        let goroot = match &opts.goroot {
            GoRoot::Auto => modules::default_goroot(),
            GoRoot::Path(p) => Some(turborepo_trace_core::fs::normalize(p)),
            GoRoot::None => None,
        };
        let extra_std = goroot
            .as_deref()
            .map(modules::extra_std)
            .unwrap_or_default();
        let workspace = opts
            .workspace
            .unwrap_or_else(|| std::env::var("GOWORK").map_or(true, |v| v != "off"));
        Environment {
            goroot,
            extra_std,
            cgo,
            tags,
            vendor,
            workspace,
        }
    }

    /// What of the environment decides a graph, for
    /// [`Language::config_key`]: everything but the place of the toolchain.
    pub fn key(&self) -> String {
        format!(
            "std+{:?} cgo={:?} tags={:?} mod={:?} work={}",
            self.extra_std, self.cgo, self.tags, self.vendor, self.workspace
        )
    }
}

/// The Go language.
#[derive(Clone, Debug)]
pub struct GoLanguage {
    opts: Arc<GoOptions>,
    env: Arc<Environment>,
}

impl Default for GoLanguage {
    fn default() -> Self {
        GoLanguage::new(GoOptions::default())
    }
}

impl GoLanguage {
    /// Go with the given options, in the environment of this process
    /// ([`Environment::of`]).
    pub fn new(opts: GoOptions) -> Self {
        GoLanguage {
            env: Arc::new(Environment::of(&opts)),
            opts: Arc::new(opts),
        }
    }

    /// The environment the language was created in.
    pub fn environment(&self) -> &Environment {
        &self.env
    }

    /// The options.
    pub fn options(&self) -> &GoOptions {
        &self.opts
    }
}

impl Language for GoLanguage {
    fn id(&self) -> LangId {
        LangId("go")
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["go"]
    }

    fn sniff(&self, _path: &Path, _head: &[u8]) -> bool {
        false
    }

    fn extract<'s>(&self, src: &'s [u8], cx: &ExtractCx<'_>, out: &mut RefSink<'s>) {
        extract::extract(src, Some(cx.path), out);
        // The file's path names, for reads of other files whose path cannot be
        // evaluated (`turborepo_trace_core::names`).
        let test_file = cx
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("_test.go"));
        let names = names::names_with(src, test_file, anchors_enabled());
        // The parent steps of a file without names still raise how far the climbing
        // strings of the other files of its package can climb.
        if !names.is_empty() || names.ups > 0 {
            out.fact(names.encode());
        }
    }

    fn config_key(&self) -> String {
        format!("facts-{FACTS_VERSION}/{:?}/{}", self.opts, self.env.key())
    }

    fn resolver(&self, project: &ProjectCx<'_>) -> Box<dyn Resolver> {
        Box::new(GoResolver::with_environment(project, &self.opts, &self.env))
    }
}

#[cfg(test)]
mod environment_tests {
    use super::*;

    /// The key names what the toolchain adds to the bundled list, not where
    /// the toolchain is: no toolchain and one the list covers are the same
    /// environment.
    #[test]
    fn the_key_names_what_a_toolchain_adds() {
        let goroot = |packages: &[&str]| {
            let dir = tempfile::tempdir().unwrap();
            for package in ["fmt", "syscall/js", "internal/abi", "cmd/go"]
                .iter()
                .chain(packages)
            {
                let src = dir.path().join("src").join(package);
                std::fs::create_dir_all(&src).unwrap();
                std::fs::write(src.join("doc.go"), "package doc\n").unwrap();
            }
            std::fs::write(dir.path().join("src/fmt/fmt_test.go"), "package fmt\n").unwrap();
            dir
        };
        let env = |goroot: GoRoot| {
            Environment::of(&GoOptions {
                goroot,
                cgo: Some(false),
                workspace: Some(true),
                vendor: VendorMode::Off,
                ..GoOptions::default()
            })
        };
        let none = env(GoRoot::None);
        let covered = goroot(&[]);
        let covered = env(GoRoot::Path(covered.path().to_path_buf()));
        assert!(covered.extra_std.is_empty(), "{:?}", covered.extra_std);
        assert_eq!(none.key(), covered.key());
        let newer = goroot(&["newstd/thing", "newstd/internal/x", "newstd/testdata"]);
        let newer = env(GoRoot::Path(newer.path().to_path_buf()));
        assert_eq!(*newer.extra_std, ["newstd/thing"]);
        assert_ne!(none.key(), newer.key());
    }
}
