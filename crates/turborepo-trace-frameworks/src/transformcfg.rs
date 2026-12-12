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
//! A configuration also names files by strings, which no import statement
//! shows: Babel's `plugins`, `presets` (at any depth: `overrides`, `env`) and
//! `extends`, SWC's `jsc.experimental.plugins`, and the `plugins` of a PostCSS
//! configuration ([`add_named`]). A name that is a path, or that names a
//! workspace package, is an input like the configuration itself; a preset or
//! an extended configuration is read for the files it names in turn.
//!
//! Not modelled: a `.babelrc` of another workspace package that
//! `babelrcRoots` admits, the `browserslist` field of a `package.json` above
//! the project's own package, and a plugin whose name the configuration
//! computes in a way that is not followed.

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
                        let request = match module {
                            Some(ConfigVal::Str(Value::Str(s))) => s.as_str(),
                            Some(ConfigVal::Resolve { spec, .. }) => spec.as_str(),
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

/// The tool whose configuration a file is, for the files it names by strings.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Tool {
    Babel,
    Swc,
    PostCss,
}

/// How many configurations deep `extends` and local presets are followed.
const MAX_NAMED_DEPTH: u32 = 6;

/// The names under the keys `keys` anywhere in `v`: a string, the first item
/// of a `[name, options]` pair, `require.resolve(name)`, and with `map_keys`
/// the keys of an object (PostCSS's `plugins: { name: options }`). Each with
/// the directory a relative name is resolved from, when the value carries one.
fn collect_names(
    v: &ConfigVal,
    keys: &[&str],
    map_keys: bool,
    out: &mut Vec<(String, Option<PathBuf>)>,
) {
    fn names(v: &ConfigVal, pair: bool, map_keys: bool, out: &mut Vec<(String, Option<PathBuf>)>) {
        match v {
            ConfigVal::Str(Value::Str(s)) => out.push((s.clone(), None)),
            ConfigVal::Resolve { spec, from_dir } => {
                out.push((spec.clone(), Some(PathBuf::from(from_dir))))
            }
            ConfigVal::Alts(xs) => xs.iter().for_each(|x| names(x, pair, map_keys, out)),
            // An item of the list: a name, or `[name, options]`.
            ConfigVal::Arr(xs) if pair => {
                if let Some(x) = xs.first() {
                    names(x, false, false, out)
                }
            }
            ConfigVal::Arr(xs) => xs.iter().for_each(|x| names(x, true, false, out)),
            ConfigVal::Obj(o) if map_keys => {
                out.extend(o.entries.iter().map(|(k, _)| (k.clone(), None)))
            }
            _ => {}
        }
    }
    match v {
        ConfigVal::Obj(o) => {
            for (k, x) in &o.entries {
                if keys.contains(&k.as_str()) {
                    names(x, false, map_keys, out);
                }
                collect_names(x, keys, map_keys, out);
            }
        }
        ConfigVal::Arr(xs) | ConfigVal::Alts(xs) => xs
            .iter()
            .for_each(|x| collect_names(x, keys, map_keys, out)),
        _ => {}
    }
}

/// The package names Babel may load for the plugin or preset `name`: the name
/// itself, and the name with the `babel-plugin-` or `babel-preset-` prefix
/// that Babel adds to a short name. Babel loads exactly one of them, and which
/// one depends on the key the name is under and on its shape, so each one
/// that is a workspace package counts.
fn babel_candidates(name: &str) -> Vec<String> {
    let mut out = vec![name.to_string()];
    for prefix in ["babel-plugin", "babel-preset"] {
        match name.strip_prefix('@') {
            Some(scoped) => match scoped.split_once('/') {
                Some((scope, rest)) => out.push(format!("@{scope}/{prefix}-{rest}")),
                None => out.push(format!("@{scoped}/{prefix}")),
            },
            None => out.push(format!("{prefix}-{name}")),
        }
    }
    out
}

/// Adds the files that the configuration file `config` of `tool` names by
/// strings ([`collect_names`]) to the inputs. A path is taken from the
/// directory of the configuration, as the tools do; a package name is an
/// input when it names a workspace package (an installed package is pinned by
/// the lockfile). A file named by Babel may be a preset or an extended
/// configuration, which names files itself: it is read the same way.
fn add_named(
    config: &Path,
    tool: Tool,
    json_key: Option<&str>,
    depth: u32,
    global: &mut GlobalInputs,
) {
    let loaded = crate::jsconfig::load(
        config,
        crate::jsconfig::LoadOptions {
            json_key,
            ..Default::default()
        },
    );
    let Some(value) = loaded.value else { return };
    let (keys, map_keys): (&[&str], bool) = match tool {
        Tool::Babel => (&["plugins", "presets", "extends"], false),
        Tool::Swc => (&["plugins"], false),
        Tool::PostCss => (&["plugins"], true),
    };
    let mut found = Vec::new();
    collect_names(&value, keys, map_keys, &mut found);
    let dir = config.parent().unwrap_or(Path::new("/"));
    let repo = fsx::base().or_else(|| crate::jsconfig::repo_root(dir));
    for (name, from) in found {
        let from = from.as_deref().unwrap_or(dir);
        // Babel takes `module:` off a name and loads what is left as it is
        // written: a package, or a path (`module:./tools/plugin.js`).
        let name = match tool {
            Tool::Babel => name.strip_prefix("module:").unwrap_or(&name),
            _ => name.as_str(),
        };
        let files: Vec<PathBuf> = if crate::common::is_path_request(name) {
            let p = fsx::join(from, name);
            vec![if p.fx_is_file() {
                p
            } else {
                crate::jsconfig::resolve_local(&p).unwrap_or(p)
            }]
        } else {
            let candidates = match tool {
                Tool::Babel => babel_candidates(name),
                _ => vec![name.to_string()],
            };
            repo.as_deref()
                .map(|repo| {
                    candidates
                        .iter()
                        .filter_map(|c| {
                            crate::jsconfig::workspace_module(from, c, repo).and_then(Result::ok)
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        for file in files {
            if fsx::in_node_modules(&file) {
                continue;
            }
            let new = !global.probes.contains(&file)
                && !global.reads.contains(&file)
                && !global
                    .entries
                    .iter()
                    .any(|e| e.target == Target::Path(file.clone()));
            add(file.clone(), global);
            if new && tool == Tool::Babel && depth < MAX_NAMED_DEPTH && file.fx_is_file() {
                add_named(&file, tool, None, depth + 1, global);
            }
        }
    }
}

/// [`add`] of the configuration file `p` of `tool`, with the files it names
/// ([`add_named`]).
fn add_config(p: PathBuf, tool: Tool, global: &mut GlobalInputs) {
    let read = p.fx_is_file();
    add(p.clone(), global);
    if read {
        add_named(&p, tool, None, 0, global);
    }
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
fn below(root: &Path, pattern: &str, reason: &str, tool: Tool, global: &mut GlobalInputs) {
    let mut found = Vec::new();
    fsx::walk_files_matching(root, pattern, &mut |p| found.push(p.to_path_buf()));
    for p in found {
        add_config(p, tool, global);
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
                add_config(dir.join(n), Tool::Babel, global);
            }
        }
        // File-relative configuration stops at the package of the file.
        for dir in &dirs {
            if dir != root {
                for n in BABELRC_NAMES {
                    add_config(dir.join(n), Tool::Babel, global);
                }
            }
            // The `babel` field of the package's manifest is file-relative
            // configuration too.
            let manifest = dir.join("package.json");
            if manifest.fx_is_file() {
                if fsx::read(&manifest)
                    .is_ok_and(|b| b.windows(b"\"babel\"".len()).any(|w| w == b"\"babel\""))
                {
                    add_named(&manifest, Tool::Babel, Some("babel"), 0, global);
                }
                break;
            }
        }
        below(
            root,
            "**/.babelrc*",
            "file-relative Babel configuration",
            Tool::Babel,
            global,
        );
    }
    if c.swc {
        for dir in &dirs {
            if dir != root {
                add_config(dir.join(SWCRC), Tool::Swc, global);
            }
        }
        below(root, "**/.swcrc", "SWC configuration", Tool::Swc, global);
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
        for n in POSTCSS_NAMES {
            add_config(dir.join(n), Tool::PostCss, global);
        }
        for n in TAILWIND_NAMES.iter().chain(BROWSERSLIST_NAMES) {
            add(dir.join(n), global);
        }
    }
}
