#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;

use turborepo_trace_core::fs::normalize;

use crate::{GoOptions, GoRoot, VendorMode, constraint::LATEST_GO_MINOR, modules};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Env {
    cgo: Option<bool>,
    tags: Vec<String>,
    vendor: Option<VendorMode>,
    workspace: bool,
    goroot: Option<PathBuf>,
    modcache: PathBuf,
}

impl Env {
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
    tags: Vec<String>,
    cgo: Option<bool>,
    go_minor: u32,
    modcache: PathBuf,
    goroot: Option<PathBuf>,
    vendor: VendorMode,
    workspace: bool,
    key: String,
}

impl EffectiveOptions {
    /// The effective options of `opts`. The environment is read here: resolve
    /// once per language.
    pub fn resolve(opts: &GoOptions) -> Self {
        Self::with(opts, &Env::read())
    }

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

    pub(crate) fn config_key(&self) -> String {
        format!("facts-{}/{}", crate::FACTS_VERSION, self.key)
    }

    pub(crate) fn tags(&self) -> &[String] {
        &self.tags
    }

    pub(crate) fn cgo(&self) -> Option<bool> {
        self.cgo
    }

    pub(crate) fn go_minor(&self) -> u32 {
        self.go_minor
    }

    pub(crate) fn modcache(&self) -> &PathBuf {
        &self.modcache
    }

    pub(crate) fn goroot(&self) -> Option<&PathBuf> {
        self.goroot.as_ref()
    }

    pub(crate) fn vendor(&self) -> VendorMode {
        self.vendor
    }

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
