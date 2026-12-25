//! Microfrontends routing (`microfrontends.json` / `microfrontends.jsonc`) and
//! the middleware (`middleware.ts` / `proxy.ts`) matcher.
//!
//! A microfrontends config lists, per application, the path patterns it serves.
//! A URL that matches another application's paths is not served by this app:
//! the visit maps to no local route. A group gated by a `flag` may or may not
//! apply, which is an ambiguity.

use std::path::{Path, PathBuf};

use serde::Serialize;
use turborepo_trace_core::fsx::PathFsx;

use super::p2r::PathPattern;

/// Config file names.
pub const MFE_NAMES: &[&str] = &["microfrontends.json", "microfrontends.jsonc"];
/// Middleware file names (Next 16 calls it `proxy`).
pub const MIDDLEWARE_NAMES: &[&str] = &[
    "middleware.ts",
    "middleware.js",
    "middleware.mjs",
    "middleware.tsx",
    "middleware.jsx",
    "proxy.ts",
    "proxy.js",
    "proxy.mjs",
    "src/middleware.ts",
    "src/middleware.js",
    "src/proxy.ts",
    "src/proxy.js",
];

/// One path pattern of another application.
#[derive(Clone, Debug, Serialize)]
pub struct MfePath {
    /// The application that serves it.
    pub app: String,
    /// The pattern.
    pub source: String,
    /// The feature flag gating the group, if any.
    pub flag: Option<String>,
    /// Compiled pattern.
    #[serde(skip)]
    pub pattern: Option<PathPattern>,
}

/// The microfrontends config as it concerns this app.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Microfrontends {
    /// The file.
    pub file: Option<PathBuf>,
    /// This app's name in the config.
    pub this_app: Option<String>,
    /// Patterns served by other applications.
    pub others: Vec<MfePath>,
    /// When this app is a child: the patterns it serves (other URLs go
    /// elsewhere).
    pub own: Vec<MfePath>,
    /// Parse problems.
    pub errors: Vec<String>,
}

impl Microfrontends {
    /// Builds the app's routing view from the host's loaded configuration.
    pub fn from_config(
        config: &turborepo_trace_core::repo::MicrofrontendsConfig,
        pkg_name: Option<&str>,
    ) -> Microfrontends {
        let mut m = Microfrontends {
            file: config.file.clone(),
            errors: config.errors.clone(),
            ..Default::default()
        };
        let this = config
            .applications
            .iter()
            .find(|app| pkg_name.is_some_and(|n| app.name == n || app.package_name == n))
            .or_else(|| config.applications.iter().find(|app| app.routing.is_none()))
            .map(|app| app.name.clone());
        m.this_app = this.clone();
        for app in &config.applications {
            let Some(groups) = &app.routing else {
                continue;
            };
            for group in groups {
                let flag = group.flag.clone();
                for src in &group.paths {
                    let pattern = PathPattern::new(src).ok();
                    if pattern.is_none() {
                        m.errors.push(format!("unsupported path pattern {src}"));
                    }
                    let mp = MfePath {
                        app: app.name.clone(),
                        source: src.clone(),
                        flag: flag.clone(),
                        pattern,
                    };
                    if Some(&app.name) == this.as_ref() {
                        m.own.push(mp);
                    } else {
                        m.others.push(mp);
                    }
                }
            }
        }
        m
    }
}

/// The middleware files of an app (existing ones), and its `config.matcher`
/// sources if they could be read.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Middleware {
    /// Files.
    pub files: Vec<PathBuf>,
    /// `config.matcher` entries (`None`: no matcher, or unreadable: every
    /// path).
    pub matcher: Option<Vec<String>>,
}

impl Middleware {
    /// Finds the middleware of the app at `root`.
    pub fn load(root: &Path) -> Middleware {
        let files: Vec<PathBuf> = MIDDLEWARE_NAMES
            .iter()
            .map(|n| root.join(n))
            .filter(|p| p.fx_is_file())
            .collect();
        let mut matcher = None;
        if let Some(f) = files.first() {
            use turborepo_trace_lang_js::extract::config::{ConfigVal, NoLoad, eval_config};
            let src = turborepo_trace_core::fsx::read(f).unwrap_or_default();
            let m = eval_config(
                &src,
                turborepo_trace_lang_js::Dialect::from_path(f),
                &f.to_string_lossy(),
                &mut NoLoad,
            );
            let v = m.import_named("config");
            if !v.is_null() {
                match v.field("matcher") {
                    Some(ConfigVal::Arr(xs)) => {
                        let s: Option<Vec<String>> = xs
                            .iter()
                            .map(|x| {
                                x.as_str().map(String::from).or_else(|| {
                                    x.field("source").and_then(|s| s.as_str().map(String::from))
                                })
                            })
                            .collect();
                        matcher = s;
                    }
                    Some(x) => matcher = x.as_str().map(|s| vec![s.to_string()]),
                    None => {}
                }
            }
        }
        Middleware { files, matcher }
    }

    /// Whether the middleware may run for `path` (a rendered path).
    pub fn runs_for(&self, path: &str) -> bool {
        if self.files.is_empty() {
            return false;
        }
        match &self.matcher {
            None => true,
            Some(ms) => ms.iter().any(|m| match PathPattern::new(m) {
                Ok(p) => p.matches(path).is_some(),
                Err(_) => true,
            }),
        }
    }
}
