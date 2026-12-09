//! Configuration a transformer finds by itself.
//!
//! A transformer compiles every file a test loads, and the compilers behind the
//! common ones look for their configuration on disk without the jest config
//! naming it. A change to such a file changes the code of the tests, so the
//! files are inputs of every test of the project:
//!
//! - **Babel** (`babel-jest`: jest's default when no `transform` is set, and
//!   when one names it; a first-party transformer that loads it or
//!   `@babel/core`; `ts-jest` with `babelConfig`):
//!   - `babel.config.*` is the project-wide configuration of Babel's root, the
//!     working directory of the run, or with `rootMode: "upward"` the first
//!     directory above it that has one. The run starts in the project's
//!     directory or above it (a root configuration with `projects`), so every
//!     directory from the project root up to the repository root is asked.
//!   - `.babelrc*` governs the files below its directory within its package:
//!     the ones at any depth below the project root, and the ones between the
//!     project root and the directory of its `package.json`.
//!   - `.browserslistrc` / `browserslist` (the targets of `@babel/preset-env`)
//!     are looked up from Babel's root upward.
//! - **SWC** (`@swc/jest`, or a first-party transformer that loads it or
//!   `@swc/core`): `.swcrc` from the working directory and from the compiled
//!   file upward, and the browserslist files for `env`.
//!
//! A vitest project that processes style sheets (`test.css`) reads the
//! PostCSS and Tailwind CSS configuration the same way ([`add_css_inputs`]).
//!
//! Configuration files written in code are entries (what they import is an
//! input too); the others are read by content. Names that do not exist are
//! probes, and the files below the project root are a listing, so a file that
//! appears is a change.
//!
//! Not modelled: a `.babelrc` of another workspace package that
//! `babelrcRoots` admits, files a JSON configuration names with `extends`, and
//! the `babel` / `browserslist` fields of a `package.json` above the project's
//! own package.

use std::path::{Path, PathBuf};

use turborepo_trace_core::{RefKind, eval::Value};
use turborepo_trace_lang_js::extract::config::ConfigVal;

use crate::{
    fsx::{self, PathFsx},
    inputs::{GlobalInputs, InputRef, InputRole, MembershipSpec, Target},
};

/// The compilers whose configuration discovery applies to a project.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Compilers {
    /// Babel compiles (some of) the project's files.
    pub babel: bool,
    /// SWC compiles (some of) the project's files.
    pub swc: bool,
}

impl Compilers {
    const BOTH: Self = Self {
        babel: true,
        swc: true,
    };

    fn or(self, o: Self) -> Self {
        Self {
            babel: self.babel || o.babel,
            swc: self.swc || o.swc,
        }
    }
}

/// Project-wide Babel configuration, in Babel's lookup order.
const BABEL_ROOT_NAMES: &[&str] = &[
    "babel.config.js",
    "babel.config.cjs",
    "babel.config.mjs",
    "babel.config.json",
    "babel.config.cts",
    "babel.config.ts",
];

/// File-relative Babel configuration.
const BABELRC_NAMES: &[&str] = &[
    ".babelrc",
    ".babelrc.js",
    ".babelrc.cjs",
    ".babelrc.mjs",
    ".babelrc.json",
    ".babelrc.cts",
];

/// What browserslist reads in a directory besides `package.json`.
const BROWSERSLIST_NAMES: &[&str] = &[".browserslistrc", "browserslist"];

const SWCRC: &str = ".swcrc";

/// What `postcss-load-config` reads in a directory besides `package.json`.
const POSTCSS_NAMES: &[&str] = &[
    "postcss.config.js",
    "postcss.config.cjs",
    "postcss.config.mjs",
    "postcss.config.ts",
    "postcss.config.cts",
    "postcss.config.mts",
    ".postcssrc",
    ".postcssrc.json",
    ".postcssrc.yaml",
    ".postcssrc.yml",
    ".postcssrc.js",
    ".postcssrc.cjs",
    ".postcssrc.mjs",
    ".postcssrc.ts",
    ".postcssrc.cts",
    ".postcssrc.mts",
];

/// The configuration of Tailwind CSS, which its PostCSS plugin looks up by
/// itself.
const TAILWIND_NAMES: &[&str] = &[
    "tailwind.config.js",
    "tailwind.config.cjs",
    "tailwind.config.mjs",
    "tailwind.config.ts",
    "tailwind.config.cts",
    "tailwind.config.mts",
];

/// Whether `request` names the package `pkg` (`pkg`, `pkg/sub`, a path through
/// `node_modules/pkg/`).
fn names_package(request: &str, pkg: &str) -> bool {
    request == pkg
        || request
            .strip_prefix(pkg)
            .is_some_and(|rest| rest.starts_with('/'))
        || request.contains(&format!("/node_modules/{pkg}/"))
}

fn of_request(request: &str) -> Compilers {
    Compilers {
        babel: names_package(request, "babel-jest") || names_package(request, "@babel/core"),
        swc: names_package(request, "@swc/jest") || names_package(request, "@swc/core"),
    }
}

/// The compilers a first-party transformer file hands code to, by what it
/// loads. A load that is not a literal may be either.
fn of_wrapper(file: &Path) -> Compilers {
    let Ok(src) = fsx::read(file) else {
        return Compilers::BOTH;
    };
    let ex = turborepo_trace_lang_js::scan(
        &src,
        turborepo_trace_lang_js::Dialect::from_path(file),
        turborepo_trace_lang_js::ScanOptions::default(),
    );
    let mut out = Compilers::default();
    for r in &ex.refs {
        if !matches!(
            r.kind,
            RefKind::Import | RefKind::Require | RefKind::DynamicImport | RefKind::ReExport
        ) {
            continue;
        }
        match r.spec.as_literal() {
            Some(spec) => out = out.or(of_request(spec)),
            None => return Compilers::BOTH,
        }
    }
    out
}

/// The compilers behind the jest `transform` table `tv` of a project with root
/// `root`. No table is jest's default, `babel-jest`; `next_jest` (the
/// configuration comes from `next/jest`, which sets its own SWC transformer
/// that takes its options from the Next.js configuration) then means none. A
/// table that is not fully known may hold either.
pub fn compilers(tv: Option<&ConfigVal>, root: &Path, next_jest: bool) -> Compilers {
    let mut out = Compilers::default();
    let mut table = false;
    for alt in tv.map(ConfigVal::alternatives).unwrap_or_default() {
        match alt {
            ConfigVal::Null => {}
            ConfigVal::Obj(o) => {
                table = true;
                if o.open.is_some() {
                    out = Compilers::BOTH;
                }
                for (_, v) in &o.entries {
                    for a in v.alternatives() {
                        let (module, options) = match a {
                            ConfigVal::Arr(xs) => (xs.first(), xs.get(1)),
                            a => (Some(a), None),
                        };
                        // A relative request is a file: jest resolves it from the
                        // project root, `require.resolve` from its module.
                        let (request, base) = match module {
                            Some(ConfigVal::Str(Value::Str(s))) => (s.as_str(), root),
                            Some(ConfigVal::Resolve { spec, from_dir }) => {
                                (spec.as_str(), Path::new(from_dir.as_str()))
                            }
                            _ => {
                                out = Compilers::BOTH;
                                continue;
                            }
                        };
                        out = out.or(of_request(request));
                        // `ts-jest` hands its output to Babel when asked to.
                        if names_package(request, "ts-jest")
                            && matches!(options, Some(ConfigVal::Obj(o)) if o.open.is_some() || o.get("babelConfig").is_some())
                        {
                            out.babel = true;
                        }
                        let local = PathBuf::from(crate::common::replace_root_dir(request, root));
                        let local = if crate::common::is_path_request(request) {
                            fsx::normalize(&base.join(&local))
                        } else {
                            local
                        };
                        if local.is_absolute() && !fsx::in_node_modules(&local) {
                            let file = crate::jsconfig::resolve_local(&local).unwrap_or(local);
                            out = out.or(of_wrapper(&file));
                        }
                    }
                }
            }
            _ => return Compilers::BOTH,
        }
    }
    if !table && !next_jest {
        out.babel = true;
    }
    out
}

/// The directories from `root` up to the repository root
/// ([`fsx::base`]). Without a known repository root (a load outside a graph
/// build) `root` alone: nothing says where the tree ends, and a directory
/// above it is not asked about.
fn upward(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf()];
    let Some(base) = fsx::base().filter(|b| root.starts_with(b)) else {
        return out;
    };
    let mut dir = root;
    while dir != base {
        let Some(up) = dir.parent() else { break };
        out.push(up.to_path_buf());
        dir = up;
    }
    out
}

fn is_code(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()),
        Some("js" | "cjs" | "mjs" | "ts" | "cts" | "mts")
    )
}

/// `p` is read by the compiler: loaded when it is code, read otherwise, a
/// probe when it does not exist.
fn add(p: PathBuf, global: &mut GlobalInputs) {
    if !p.fx_is_file() {
        if !global.probes.contains(&p) {
            global.probes.push(p);
        }
    } else if is_code(&p) {
        let e = InputRef {
            role: InputRole::Transform,
            target: Target::Path(p),
        };
        if !global.entries.contains(&e) {
            global.entries.push(e);
        }
    } else if !global.reads.contains(&p) {
        global.reads.push(p);
    }
}

/// The files below `root` that `pattern` names, with the listing.
fn below(root: &Path, pattern: &str, reason: &str, global: &mut GlobalInputs) {
    let mut found = Vec::new();
    fsx::walk_files_matching(root, pattern, &mut |p| found.push(p.to_path_buf()));
    for p in found {
        add(p, global);
    }
    global.memberships.push(MembershipSpec {
        dir: root.to_path_buf(),
        pattern: pattern.into(),
        reason: reason.into(),
    });
}

/// Adds what the compilers `c` of a project with root `root` find by
/// themselves to the project's inputs.
pub fn add_inputs(c: Compilers, root: &Path, global: &mut GlobalInputs) {
    if !c.babel && !c.swc {
        return;
    }
    let dirs = upward(root);
    if c.babel {
        for dir in &dirs {
            for n in BABEL_ROOT_NAMES {
                add(dir.join(n), global);
            }
        }
        // File-relative configuration stops at the package of the file.
        for dir in &dirs {
            if dir != root {
                for n in BABELRC_NAMES {
                    add(dir.join(n), global);
                }
            }
            if dir.join("package.json").fx_is_file() {
                break;
            }
        }
        below(
            root,
            "**/.babelrc*",
            "file-relative Babel configuration",
            global,
        );
    }
    if c.swc {
        for dir in &dirs {
            if dir != root {
                add(dir.join(SWCRC), global);
            }
        }
        below(root, "**/.swcrc", "SWC configuration", global);
    }
    for dir in &dirs {
        for n in BROWSERSLIST_NAMES {
            add(dir.join(n), global);
        }
    }
}

/// Adds what vite reads to process the style sheets of a vitest project with
/// root `root` whose `test.css` asks for it: without that option a test gets an
/// empty module for a style sheet, with it the style sheet goes through
/// PostCSS. The PostCSS configuration is looked up from the root upward
/// (`postcss.config.*`, `.postcssrc*`), the Tailwind CSS configuration by its
/// plugin, and the browserslist files by the plugins that add prefixes. The
/// files Tailwind scans for class names (`content`) are not modelled.
pub fn add_css_inputs(root: &Path, global: &mut GlobalInputs) {
    for dir in upward(root) {
        for n in POSTCSS_NAMES
            .iter()
            .chain(TAILWIND_NAMES)
            .chain(BROWSERSLIST_NAMES)
        {
            add(dir.join(n), global);
        }
    }
}
