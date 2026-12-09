//! The ambient declarations of a project that `ts-jest` type-checks.
//!
//! `ts-jest` compiles each file a test loads with a TypeScript language
//! service and, unless told otherwise, fails the test file on a type error
//! (`diagnostics`). What a file imports is followed by the tracer, type-only
//! imports included. What it does **not** import can still decide its types:
//! a declaration file that the `tsconfig.json` brings into the program
//! (`files`, `include`, a `typeRoots` directory in the repository) declares
//! globals and augments modules for every file. A change to one can turn any
//! test of the project red, so these files are inputs of every test:
//!
//! - the configuration `ts-jest` reads: the `tsconfig` option, else the first
//!   `tsconfig.json` from the project root upward, and what it `extends`;
//! - every `.d.ts`, `.d.mts` and `.d.cts` file below the directories that
//!   `include` names (the directory of the configuration when neither `include`
//!   nor `files` is set), and the declaration files `files` names. `exclude` is
//!   not applied: a file too many selects more, never less;
//! - the files below a `typeRoots` directory that is not in `node_modules`.
//!
//! Not when type errors do not fail a test: `diagnostics: false`, or
//! `isolatedModules: true` (each file is transpiled alone, without the
//! program), as an option of the transformer or of `globals['ts-jest']`.
//! Anything else those options are set to counts as checking. A key that the
//! transformer's options do not set is read from `globals['ts-jest']`, and a
//! `tsconfig` that the environment decides is each file it may be.
//!
//! Declaration files are entries (what they import or reference is an input
//! too). Not modelled: an inline `tsconfig` object's own `files`, a wrapper
//! transformer that calls `ts-jest`, and a global script (a `.ts` file without
//! imports or exports that declares globals) that nothing imports.

use std::path::{Path, PathBuf};

use turborepo_trace_core::eval::Value;
use turborepo_trace_lang_js::extract::config::ConfigVal;

use crate::{
    common::{Reader, is_path_request, replace_root_dir},
    fsx::{self, PathFsx},
    inputs::{GlobalInputs, InputRef, InputRole, MembershipSpec, Target},
    jsconfig::{self, LoadOptions},
};

/// How many configurations deep `extends` is followed.
const MAX_EXTENDS: u32 = 8;

/// The declaration files a walk asks for.
const DECLARATIONS: &[&str] = &["**/*.d.ts", "**/*.d.mts", "**/*.d.cts"];

fn names_ts_jest(request: &str) -> bool {
    request == "ts-jest"
        || request.starts_with("ts-jest/")
        || request.contains("/node_modules/ts-jest/")
}

fn string(v: &ConfigVal) -> Option<&str> {
    match v {
        ConfigVal::Str(Value::Str(s)) => Some(s),
        _ => None,
    }
}

/// The known strings of `v`, each as a file; `None` for a part that is no
/// known string.
fn known_strings(v: &Value, out: &mut Vec<Option<String>>) {
    match v {
        Value::Alternatives(vs) => vs.iter().for_each(|x| known_strings(x, out)),
        Value::Str(s) => out.push(Some(s.clone())),
        _ => out.push(None),
    }
}

/// The readings of `ts-jest` options given in `layers`, where an earlier
/// layer sets a key before a later one (the options of the transformer before
/// those of `globals['ts-jest']`): for each, whether type errors fail a test
/// and the `tsconfig` it names (`None`: the one found from the project root).
/// A value the environment decides (`process.env.CI ? 'a.json' : 'b.json'`)
/// is one reading per alternative; an alternative that names no file (an
/// inline object, a value that was not read) is the lookup from the root.
fn options(layers: &[&ConfigVal], out: &mut Vec<(bool, Option<String>)>) {
    fn go<'a>(
        layers: &[&'a ConfigVal],
        picked: &mut Vec<&'a ConfigVal>,
        out: &mut Vec<(bool, Option<String>)>,
    ) {
        if let Some((first, rest)) = layers.split_first() {
            for alt in first.alternatives() {
                picked.push(alt);
                go(rest, picked, out);
                picked.pop();
            }
            return;
        }
        let field = |key: &str| picked.iter().find_map(|o| o.field(key));
        let off = matches!(field("diagnostics"), Some(ConfigVal::Bool(false)))
            || matches!(field("isolatedModules"), Some(ConfigVal::Bool(true)));
        // A layer whose value was not read may leave the key to the next one.
        let mut files = Vec::new();
        let mut set = false;
        for layer in picked.iter() {
            let Some(v) = layer.field("tsconfig") else {
                continue;
            };
            set = !matches!(v, ConfigVal::Unknown(_));
            for alt in v.alternatives() {
                match alt {
                    ConfigVal::Str(s) => known_strings(s, &mut files),
                    _ => files.push(None),
                }
            }
            if set {
                break;
            }
        }
        if !set && !files.contains(&None) {
            files.push(None);
        }
        for file in files {
            let reading = (!off, file);
            if !out.contains(&reading) {
                out.push(reading);
            }
        }
    }
    go(layers, &mut Vec::new(), out);
}

/// The `ts-jest` runs of a jest project: for each place `ts-jest` is
/// configured, whether it type-checks and the `tsconfig` it is given.
///
/// With options of the transformer and `globals['ts-jest']` both set,
/// `ts-jest` 29.1 and later read a key from the transformer's options and
/// then from the globals; 29.0 reads the transformer's options alone. Both
/// are readings.
fn runs(r: &Reader<'_>) -> Vec<(bool, Option<String>)> {
    let mut out = Vec::new();
    let legacy = r.get("globals").and_then(|g| g.field("ts-jest"));
    let mut named = false;
    for alt in r
        .get("transform")
        .as_ref()
        .map(ConfigVal::alternatives)
        .unwrap_or_default()
    {
        let ConfigVal::Obj(o) = alt else { continue };
        for (_, v) in &o.entries {
            for a in v.alternatives() {
                let (module, opts) = match a {
                    ConfigVal::Arr(xs) => (xs.first(), xs.get(1)),
                    a => (Some(a), None),
                };
                let request = match module {
                    Some(ConfigVal::Str(Value::Str(s))) => s.as_str(),
                    Some(ConfigVal::Resolve { spec, .. }) => spec.as_str(),
                    _ => continue,
                };
                if names_ts_jest(request) {
                    named = true;
                    match (opts, legacy.as_ref()) {
                        (Some(opts), Some(legacy)) => {
                            options(&[opts, legacy], &mut out);
                            options(&[opts], &mut out);
                        }
                        (Some(o), None) | (None, Some(o)) => options(&[o], &mut out),
                        (None, None) => options(&[], &mut out),
                    }
                }
            }
        }
    }
    // A preset of `ts-jest` that is not installed (its table was not merged).
    if !named
        && r.get("preset")
            .as_ref()
            .and_then(string)
            .is_some_and(names_ts_jest)
    {
        options(legacy.as_ref().as_slice(), &mut out);
    }
    out
}

/// What a `tsconfig.json` brings into the program besides imports.
#[derive(Default)]
struct Program {
    /// `files` that are declaration files.
    files: Option<Vec<PathBuf>>,
    /// The directories `include` names (the part of each pattern before its
    /// first wildcard).
    include: Option<Vec<PathBuf>>,
    /// `compilerOptions.typeRoots`.
    type_roots: Option<Vec<PathBuf>>,
    /// The configuration files read.
    read: Vec<PathBuf>,
}

fn is_declaration(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".d.ts") || n.ends_with(".d.mts") || n.ends_with(".d.cts"))
}

fn strings(v: Option<ConfigVal>) -> Option<Vec<String>> {
    match v? {
        ConfigVal::Arr(xs) => Some(xs.iter().filter_map(string).map(str::to_owned).collect()),
        _ => None,
    }
}

/// Reads the configuration `path` and what it extends: a field of the
/// extending file replaces the one of its base, and each is relative to the
/// file that sets it.
fn program(path: &Path, depth: u32, out: &mut Program) {
    if out.read.iter().any(|p| p == path) {
        return;
    }
    out.read.push(path.to_path_buf());
    let loaded = jsconfig::load(
        path,
        LoadOptions {
            helper_depth: 0,
            ..LoadOptions::default()
        },
    );
    let Some(cfg) = loaded.value else { return };
    let dir = path.parent().unwrap_or(Path::new("/"));
    if out.files.is_none()
        && let Some(files) = strings(cfg.field("files"))
    {
        out.files = Some(
            files
                .iter()
                .map(|f| fsx::join(dir, f))
                .filter(|p| is_declaration(p))
                .collect(),
        );
    }
    if out.include.is_none()
        && let Some(include) = strings(cfg.field("include"))
    {
        out.include = Some(
            include
                .iter()
                .map(|pattern| {
                    let fixed: Vec<&str> = pattern
                        .split('/')
                        .take_while(|s| !s.contains(['*', '?']))
                        .collect();
                    fsx::join(dir, &fixed.join("/"))
                })
                .collect(),
        );
    }
    if out.type_roots.is_none()
        && let Some(roots) = strings(
            cfg.field("compilerOptions")
                .and_then(|c| c.field("typeRoots")),
        )
    {
        out.type_roots = Some(roots.iter().map(|r| fsx::join(dir, r)).collect());
    }
    if depth == 0 {
        return;
    }
    let bases = match cfg.field("extends") {
        Some(ConfigVal::Arr(xs)) => xs.iter().filter_map(string).map(str::to_owned).collect(),
        Some(v) => string(&v).map(str::to_owned).into_iter().collect(),
        None => Vec::new(),
    };
    // A later base replaces an earlier one.
    for base in bases.iter().rev() {
        if !is_path_request(base) {
            continue;
        }
        let p = fsx::join(dir, base);
        let p = if p.fx_is_file() {
            p
        } else {
            PathBuf::from(format!("{}.json", p.display()))
        };
        if p.fx_is_file() {
            program(&p, depth - 1, out);
        }
    }
}

fn read(p: PathBuf, global: &mut GlobalInputs) {
    if !global.reads.contains(&p) && !global.config_files.contains(&p) {
        global.reads.push(p);
    }
}

fn declaration(p: PathBuf, global: &mut GlobalInputs) {
    let e = InputRef {
        role: InputRole::Transform,
        target: Target::Path(p),
    };
    if !global.entries.contains(&e) {
        global.entries.push(e);
    }
}

/// The declaration files below `dir`, with the listing.
fn declarations_below(dir: &Path, reason: &str, global: &mut GlobalInputs) {
    if fsx::in_node_modules(dir) {
        return;
    }
    if dir.fx_is_file() {
        if is_declaration(dir) {
            declaration(dir.to_path_buf(), global);
        }
        return;
    }
    for pattern in DECLARATIONS {
        let mut found = Vec::new();
        fsx::walk_files_matching(dir, pattern, &mut |p| found.push(p.to_path_buf()));
        for p in found {
            declaration(p, global);
        }
        let m = MembershipSpec {
            dir: dir.to_path_buf(),
            pattern: (*pattern).into(),
            reason: reason.into(),
        };
        if !global.memberships.contains(&m) {
            global.memberships.push(m);
        }
    }
}

/// Adds the ambient declarations of the jest project read by `r`, with root
/// `root`, to the inputs of its tests when `ts-jest` type-checks them.
pub fn add_inputs(r: &Reader<'_>, root: &Path, global: &mut GlobalInputs) {
    for (checks, tsconfig) in runs(r) {
        if !checks {
            continue;
        }
        let config = match tsconfig {
            Some(t) => Some(fsx::join(root, &replace_root_dir(&t, root))),
            None => {
                let base = fsx::base().filter(|b| root.starts_with(b));
                let mut found = None;
                for dir in root.ancestors() {
                    let p = dir.join("tsconfig.json");
                    if p.fx_is_file() {
                        found = Some(p);
                        break;
                    }
                    global.probes.push(p);
                    if base.as_deref().is_none_or(|b| b == dir) {
                        break;
                    }
                }
                found
            }
        };
        let Some(config) = config else { continue };
        if !config.fx_is_file() {
            global.probes.push(config);
            continue;
        }
        let mut p = Program::default();
        program(&config, MAX_EXTENDS, &mut p);
        for f in std::mem::take(&mut p.read) {
            read(f, global);
        }
        let dir = config.parent().unwrap_or(Path::new("/")).to_path_buf();
        for f in p.files.iter().flatten() {
            if f.fx_is_file() {
                declaration(f.clone(), global);
            } else {
                global.probes.push(f.clone());
            }
        }
        let include = match (p.include, &p.files) {
            (Some(i), _) => i,
            (None, Some(_)) => Vec::new(),
            (None, None) => vec![dir],
        };
        for d in include {
            declarations_below(&d, "declaration files of the tsconfig (ts-jest)", global);
        }
        for d in p.type_roots.into_iter().flatten() {
            declarations_below(&d, "type roots of the tsconfig (ts-jest)", global);
        }
    }
}
