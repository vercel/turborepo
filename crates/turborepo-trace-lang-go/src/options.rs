//! Go's effective options: the declared [`GoOptions`] with the environment
//! (`CGO_ENABLED`, `GOFLAGS`, `GOWORK`, `GOMODCACHE`, `GOPATH`, `GOROOT`) and
//! Go's own defaults resolved.
//!
//! They are resolved once, when the language is built, and are both what
//! [`Language::config_key`](turborepo_trace_core::Language::config_key)
//! describes and what
//! [`GoResolver::new`](crate::GoResolver::new) resolves with: a graph stored
//! under one set of effective options is never reused under another.

#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;

use turborepo_trace_core::fs::normalize;

use crate::{GoOptions, GoRoot, VendorMode, constraint::LATEST_GO_MINOR, modules};

/// The environment values the Go options fall back to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Env {
    /// `CGO_ENABLED`, when it is `0` or `1`.
    cgo: Option<bool>,
    /// Tags of `GOFLAGS -tags=`, in order.
    tags: Vec<String>,
    /// `GOFLAGS -mod=`; the last flag wins.
    vendor: Option<VendorMode>,
    /// `GOWORK` is not `off`.
    workspace: bool,
    /// The default `GOROOT`.
    goroot: Option<PathBuf>,
    /// The default module cache.
    modcache: PathBuf,
}

impl Env {
    /// Reads the process environment.
    fn read() -> Self {
        let cgo = std::env::var("CGO_ENABLED")
            .ok()
            .and_then(|v| match v.as_str() {
                "0" => Some(false),
                "1" => Some(true),
                _ => None,
            });
        let mut tags = Vec::new();
        let mut vendor = None;
        if let Ok(flags) = std::env::var("GOFLAGS") {
            for f in flags.split_ascii_whitespace() {
                if let Some(t) = f.strip_prefix("-tags=") {
                    tags.extend(t.split(',').filter(|t| !t.is_empty()).map(String::from));
                }
                match f {
                    "-mod=vendor" => vendor = Some(VendorMode::On),
                    "-mod=mod" | "-mod=readonly" => vendor = Some(VendorMode::Off),
                    _ => {}
                }
            }
        }
        Env {
            cgo,
            tags,
            vendor,
            workspace: std::env::var("GOWORK").map_or(true, |v| v != "off"),
            goroot: modules::default_goroot(),
            modcache: modules::default_modcache(),
        }
    }
}

/// Go's options with the environment and Go's defaults applied.
///
/// Resolved once, by [`EffectiveOptions::resolve`] when the language is built:
/// the language's config key and its resolver describe the same options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveOptions {
    /// Build tags: the declared tags, then those of `GOFLAGS`.
    tags: Vec<String>,
    /// `CGO_ENABLED` or the declared value. `None` leaves the choice to the
    /// target: on for a native build, off when cross-compiling.
    cgo: Option<bool>,
    /// The Go release for `go1.N` tags.
    go_minor: u32,
    /// The module cache, normalized.
    modcache: PathBuf,
    /// `GOROOT`, or `None` for the bundled standard library list only.
    goroot: Option<PathBuf>,
    /// Vendoring: the declared mode, then `GOFLAGS -mod=`.
    vendor: VendorMode,
    /// Whether `go.work` files are used.
    workspace: bool,
    /// Machine-independent description of the options for the graph cache key.
    key: String,
}

impl EffectiveOptions {
    /// The effective options of `opts`. The environment is read here: resolve
    /// once per language.
    pub fn resolve(opts: &GoOptions) -> Self {
        Self::with(opts, &Env::read())
    }

    /// [`EffectiveOptions::resolve`] against a given environment.
    fn with(opts: &GoOptions, env: &Env) -> Self {
        let mut tags = opts.tags.clone();
        tags.extend(env.tags.iter().cloned());
        let cgo = opts.cgo.or(env.cgo);
        let go_minor = opts.go_minor.unwrap_or(LATEST_GO_MINOR);
        let modcache = normalize(
            &opts
                .modcache
                .clone()
                .unwrap_or_else(|| env.modcache.clone()),
        );
        let goroot = match &opts.goroot {
            GoRoot::Auto => env.goroot.clone(),
            GoRoot::Path(p) => Some(normalize(p)),
            GoRoot::None => None,
        };
        let vendor = match opts.vendor {
            VendorMode::Auto => env.vendor.unwrap_or(VendorMode::Auto),
            mode => mode,
        };
        let workspace = opts.workspace.unwrap_or(env.workspace);
        // Environment-derived paths differ across machines even when the Go
        // options are equivalent; keep only declared paths in the key.
        let modcache_key = opts
            .modcache
            .as_ref()
            .map(|p| format!("{:?}", normalize(p)))
            .unwrap_or_else(|| "env".to_owned());
        let goroot_key = match &opts.goroot {
            GoRoot::Auto => format!("auto:{}", goroot.is_some()),
            GoRoot::Path(p) => format!("{:?}", normalize(p)),
            GoRoot::None => "none".to_owned(),
        };
        let key = format!(
            "tags={tags:?};cgo={cgo:?};go_minor={go_minor};modcache={modcache_key};\
             goroot={goroot_key};vendor={vendor:?};workspace={workspace}"
        );
        EffectiveOptions {
            tags,
            cgo,
            go_minor,
            modcache,
            goroot,
            vendor,
            workspace,
            key,
        }
    }

    /// The part of
    /// [`Language::config_key`](turborepo_trace_core::Language::config_key)
    /// that describes these options, so that a graph stored under one set
    /// of them is not reused under another.
    pub(crate) fn config_key(&self) -> String {
        format!("facts-{}/{}", crate::FACTS_VERSION, self.key)
    }

    /// Build tags.
    pub(crate) fn tags(&self) -> &[String] {
        &self.tags
    }

    /// `CGO_ENABLED` or the declared value; `None` leaves it to the target.
    pub(crate) fn cgo(&self) -> Option<bool> {
        self.cgo
    }

    /// The Go release for `go1.N` tags.
    pub(crate) fn go_minor(&self) -> u32 {
        self.go_minor
    }

    /// The module cache.
    pub(crate) fn modcache(&self) -> &PathBuf {
        &self.modcache
    }

    /// `GOROOT`, if any.
    pub(crate) fn goroot(&self) -> Option<&PathBuf> {
        self.goroot.as_ref()
    }

    /// Vendoring.
    pub(crate) fn vendor(&self) -> VendorMode {
        self.vendor
    }

    /// Whether `go.work` files are used.
    pub(crate) fn workspace(&self) -> bool {
        self.workspace
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        Env {
            cgo: None,
            tags: Vec::new(),
            vendor: None,
            workspace: true,
            goroot: None,
            modcache: PathBuf::from("/modcache"),
        }
    }

    #[test]
    fn declared_options_are_kept() {
        let opts = GoOptions {
            tags: vec!["integration".into()],
            cgo: Some(false),
            go_minor: Some(21),
            modcache: Some(PathBuf::from("/elsewhere/mod")),
            goroot: GoRoot::Path(PathBuf::from("/go")),
            vendor: VendorMode::Off,
            workspace: Some(false),
        };
        let e = EffectiveOptions::with(
            &opts,
            &Env {
                cgo: Some(true),
                tags: vec!["env".into()],
                vendor: Some(VendorMode::On),
                workspace: true,
                goroot: Some(PathBuf::from("/env/go")),
                modcache: PathBuf::from("/env/mod"),
            },
        );
        assert_eq!(e.tags(), ["integration", "env"]);
        assert_eq!(e.cgo(), Some(false));
        assert_eq!(e.go_minor(), 21);
        assert_eq!(e.modcache(), &PathBuf::from("/elsewhere/mod"));
        assert_eq!(e.goroot(), Some(&PathBuf::from("/go")));
        assert_eq!(e.vendor(), VendorMode::Off);
        assert!(!e.workspace());
    }

    #[test]
    fn the_config_key_describes_the_effective_options() {
        let with = |opts: &GoOptions, env: &Env| EffectiveOptions::with(opts, env).config_key();
        let base_env = env();
        // A tag the environment adds changes the key: a graph stored without it is
        // not reused with it.
        assert_ne!(
            with(&GoOptions::default(), &base_env),
            with(
                &GoOptions::default(),
                &Env {
                    tags: vec!["integration".into()],
                    ..env()
                }
            )
        );
        // The same effective option is one key, whichever way it was declared.
        assert_eq!(
            with(
                &GoOptions {
                    cgo: Some(true),
                    ..GoOptions::default()
                },
                &base_env
            ),
            with(
                &GoOptions::default(),
                &Env {
                    cgo: Some(true),
                    ..env()
                }
            )
        );
    }

    #[test]
    fn defaults_come_from_the_environment() {
        let e = EffectiveOptions::with(
            &GoOptions::default(),
            &Env {
                cgo: Some(false),
                tags: vec!["env".into()],
                vendor: Some(VendorMode::On),
                workspace: false,
                goroot: Some(PathBuf::from("/env/go")),
                modcache: PathBuf::from("/env/mod"),
            },
        );
        assert_eq!(e.tags(), ["env"]);
        assert_eq!(e.cgo(), Some(false));
        assert_eq!(e.go_minor(), LATEST_GO_MINOR);
        assert_eq!(e.modcache(), &PathBuf::from("/env/mod"));
        assert_eq!(e.goroot(), Some(&PathBuf::from("/env/go")));
        assert_eq!(e.vendor(), VendorMode::On);
        assert!(!e.workspace());
    }
}
