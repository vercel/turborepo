//! `turbo.json` / `turbo.jsonc`: the task graph and declared inputs.
//!
//! The host resolves the configuration (through Turborepo's loader): the
//! resolved definitions arrive as [`TurboTask`]s, with the config files read.
//! This module turns them into task records and does not parse `turbo.json`.
//!
//! A task definition's `dependsOn` names tasks of the workspace dependencies
//! (`^build`), named tasks (`build`, `web#gen`) or the root (`//#gen`).
//! Declared inputs, outputs, env and `persistent` become the same parts of
//! [`TaskSpec`] as before.
//!
//! Declared inputs are never dropped: recognized inputs only add to them.
//! Without declared `inputs`, nothing is added: the recognized commands decide
//! (turbo's default, the whole package, is what unknown commands fall back to).
//!
//! Declared `outputs` link producers only within the declaring package, minus
//! nested workspace packages ([`scope_outputs`]). A file elsewhere is produced
//! by the tasks of the package that contains it; a glob reaching there
//! (`$TURBO_ROOT$/**/dist/**/*`, a task collecting its dependencies' `dist/`
//! for the cache) is kept as [`OutputKind::CacheOnly`], which doesn't link.
//! Otherwise such a task "produces" every `dist/` in the repository, and every
//! test that resolves through one depends on it.

use std::path::{Path, PathBuf};

use turborepo_trace_core::{
    Fsx, UncertaintyKind, fsx,
    repo::{PackageQuery, TurboGlobals, TurboTask},
};

use crate::{
    recognizers::util::add_glob,
    registry::{Recognition, RecognizeCx, Recognizer},
    sources::{Contribution, DiscoveredTask, SourceCx, TaskSource, Workspace, npm::filter_ref},
    spec::{Command, Output, OutputKind, TaskRef, TaskSpec},
};

/// Task sources of this module.
pub fn sources() -> Vec<&'static dyn TaskSource> {
    vec![&Turbo]
}

/// Recognizers of this module.
pub fn recognizers() -> Vec<&'static dyn Recognizer> {
    vec![&TurboRun]
}

/// `turbo.json` files.
pub struct Turbo;

// ---------------------------------------------------------------------------------------
// Sections: what of a turbo config one task depends on

/// File names of turbo configs.
pub const CONFIG_NAMES: &[&str] = &["turbo.json", "turbo.jsonc"];

/// Suffix of the section holding everything but the task table
/// (`globalDependencies`, `globalEnv`, `extends`, ...): an input of every task
/// the config governs.
pub const GLOBAL_SECTION: &str = "#global";

/// Whether `path` (any form, `/`-separated) names a turbo config.
pub fn is_config(path: &str) -> bool {
    CONFIG_NAMES.contains(&path.rsplit('/').next().unwrap_or(path))
}

/// The suffix of the section of a turbo config that defines the tasks named
/// `name`: the entries `name`, `<package>#name` and `//#name` of the task
/// table.
///
/// A task does not depend on its turbo config as a whole. Editing the `lint`
/// entry of the root `turbo.json` changes nothing for `build` tasks, so the
/// graph store records, per task, the pseudo-paths `<config>#global` and
/// `<config>#tasks/<name>` as inputs instead of the file (the file's contents
/// still key the package's shard). A change of the config is translated into
/// changes of the sections that differ.
pub fn task_section(name: &str) -> String {
    format!("#tasks/{}", name.replace('%', "%25").replace('/', "%2F"))
}

/// Splits a section pseudo-path (`turbo.json#tasks/build`) into the config path
/// and the section suffix. `None` for any other path.
pub fn split_section(path: &str) -> Option<(&str, &str)> {
    path.match_indices('#')
        .map(|(i, _)| path.split_at(i))
        .find(|(file, section)| {
            is_config(file) && (*section == GLOBAL_SECTION || section.starts_with("#tasks/"))
        })
}

/// Adds one resolved task definition to `spec`. `nested`: the directories of
/// the workspace packages strictly inside `pkg_dir`.
fn apply_task(fs: &Fsx, def: &TurboTask, pkg_dir: &Path, nested: &[PathBuf], spec: &mut TaskSpec) {
    for d in &def.topological_dependencies {
        spec.dep(TaskRef::Upstream { name: d.clone() }, "turbo dependsOn ^");
    }
    for d in &def.task_dependencies {
        if let Some((p, n)) = d.split_once('#') {
            let package = if p == "//" { "." } else { p };
            spec.dep(
                TaskRef::Package {
                    package: package.to_string(),
                    name: n.to_string(),
                },
                "turbo dependsOn",
            );
        } else {
            spec.dep(TaskRef::Local { name: d.clone() }, "turbo dependsOn");
        }
    }
    if !def.inputs.is_empty()
        || def.default_inputs
        || !def.jit_inputs.is_empty()
        || def.default_jit_inputs
    {
        let mut declared = TaskSpec::default();
        let apply_inputs = |patterns: &[String], default: bool, out: &mut TaskSpec| {
            if default {
                out.membership(pkg_dir.to_path_buf(), "**", "turbo inputs $TURBO_DEFAULT$");
            }
            let (negatives, positives): (Vec<&String>, Vec<&String>) =
                patterns.iter().partition(|p| p.starts_with('!'));
            for i in positives {
                add_resolved_glob(fs, pkg_dir, i, "turbo inputs", out);
            }
            for i in negatives {
                add_resolved_glob(fs, pkg_dir, i, "turbo inputs", out);
            }
        };
        apply_inputs(&def.inputs, def.default_inputs, &mut declared);
        // Turbo hashes startup inputs and JIT inputs independently and unions
        // the files they select, so a JIT exclusion cannot narrow startup inputs.
        let mut jit = TaskSpec::default();
        apply_inputs(&def.jit_inputs, def.default_jit_inputs, &mut jit);
        declared.merge(jit);
        for m in &mut declared.memberships {
            m.reason = "turbo inputs".into();
            m.data = true;
        }
        // The files turbo hashes for the task: read, whatever the commands run or
        // compile (their recognizers add that).
        declared.data_inputs = std::mem::take(&mut declared.inputs);
        spec.merge(declared);
    }
    let mut outputs: Vec<Output> = Vec::new();
    for o in &def.outputs {
        let abs = fsx::normalize(&pkg_dir.join(o));
        let abs = abs.to_string_lossy();
        let (prefix, rest) = crate::glob::split_static_prefix(&abs);
        outputs.push(Output {
            path: fsx::normalize(Path::new(prefix)),
            pattern: (!rest.is_empty()).then(|| rest.to_string()),
            exclude: Vec::new(),
            kind: OutputKind::Declared,
            part: None,
        });
    }
    for n in &def.output_exclusions {
        let abs = fsx::normalize(&pkg_dir.join(n));
        for o in &mut outputs {
            if let Ok(r) = abs.strip_prefix(&o.path) {
                o.exclude.push(r.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    spec.outputs.extend(scope_outputs(outputs, pkg_dir, nested));
    if def.persistent {
        spec.persistent = true;
    }
    spec.env.extend(def.env.iter().cloned());
    spec.env.extend(def.pass_through_env.iter().cloned());
}

/// Adds a glob the host resolved relative to the package directory (`..`
/// segments reach `$TURBO_ROOT$`; a leading `!` excludes).
fn add_resolved_glob(fs: &Fsx, pkg_dir: &Path, pattern: &str, reason: &str, out: &mut TaskSpec) {
    let (negated, raw) = match pattern.strip_prefix('!') {
        Some(raw) => (true, raw),
        None => (false, pattern),
    };
    let abs = fsx::normalize(&pkg_dir.join(raw));
    let abs = abs.to_string_lossy();
    let pattern = if negated {
        format!("!{abs}")
    } else {
        abs.into_owned()
    };
    add_glob(fs, Path::new(""), &pattern, reason, out);
}

/// The part of glob `pattern` (relative to a directory `D`) below `D/<segs…>`,
/// relative to that subdirectory: `None` when no match can lie at or below it.
/// Exact for literal and single-segment wildcard segments; a `**` keeps the
/// rest (a superset).
fn narrow_pattern(pattern: Option<&str>, segs: &[&str]) -> Option<Option<String>> {
    let Some(pattern) = pattern else {
        // The whole directory `D` is the output.
        return Some(None);
    };
    let parts: Vec<&str> = pattern.split('/').filter(|p| !p.is_empty()).collect();
    let mut j = 0;
    for s in segs {
        match parts.get(j) {
            // Matches end above the subdirectory.
            None => return None,
            Some(&"**") => return Some(Some(parts[j..].join("/"))),
            Some(p) if crate::glob::matches(p, s) => j += 1,
            Some(_) => return None,
        }
    }
    if j == parts.len() {
        // The subdirectory itself matches: all of it is the output.
        Some(None)
    } else {
        Some(Some(parts[j..].join("/")))
    }
}

/// Scope declared outputs to the declaring package (`pkg_dir`, minus the
/// `nested` package directories inside it): the in-package part stays
/// [`OutputKind::Declared`] (it links producers); when an output reaches beyond
/// it, the original is kept as [`OutputKind::CacheOnly`] (recorded, not
/// linked).
pub fn scope_outputs(outputs: Vec<Output>, pkg_dir: &Path, nested: &[PathBuf]) -> Vec<Output> {
    let mut out = Vec::new();
    for o in outputs {
        // The in-package part: (base, pattern, excludes relative to base).
        let part: Option<(PathBuf, Option<String>, Vec<String>)> = if o.path.starts_with(pkg_dir) {
            Some((o.path.clone(), o.pattern.clone(), o.exclude.clone()))
        } else if let Ok(rel) = pkg_dir.strip_prefix(&o.path) {
            let segs: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
            // Excludes relative to the outer directory are dropped (a superset).
            narrow_pattern(o.pattern.as_deref(), &segs).map(|p| (pkg_dir.to_path_buf(), p, vec![]))
        } else {
            None
        };
        let part = part.filter(|(base, _, _)| !nested.iter().any(|n| base.starts_with(n)));
        let scoped = part.map(|(base, pattern, mut exclude)| {
            for n in nested {
                if let Ok(r) = n.strip_prefix(&base) {
                    exclude.push(format!("{}/**", r.to_string_lossy().replace('\\', "/")));
                }
            }
            Output {
                path: base,
                pattern,
                exclude,
                kind: o.kind,
                part: None,
            }
        });
        match scoped {
            Some(s) if s == o => out.push(o),
            Some(s) => {
                out.push(Output {
                    kind: OutputKind::CacheOnly,
                    ..o
                });
                out.push(s);
            }
            None => out.push(Output {
                kind: OutputKind::CacheOnly,
                ..o
            }),
        }
    }
    out
}

/// Adds root-level `globalDependencies`/`globalEnv` to `spec`.
fn apply_globals(fs: &Fsx, globals: &TurboGlobals, repo_root: &Path, spec: &mut TaskSpec) {
    // Hash inputs of every task, like `inputs`: read, not run or compiled.
    let mut declared = TaskSpec::default();
    for g in &globals.dependencies {
        add_glob(fs, repo_root, g, "turbo globalDependencies", &mut declared);
    }
    for m in &mut declared.memberships {
        m.data = true;
    }
    declared.data_inputs = std::mem::take(&mut declared.inputs);
    spec.merge(declared);
    spec.env.extend(globals.env.iter().cloned());
    spec.env.extend(globals.pass_through_env.iter().cloned());
}

impl TaskSource for Turbo {
    fn id(&self) -> &'static str {
        "turbo"
    }

    fn config_file_names(&self) -> &'static [&'static str] {
        &["turbo.json", "turbo.jsonc"]
    }

    fn discover(&self, cx: &SourceCx<'_>) -> Vec<DiscoveredTask> {
        let ws: &Workspace = cx.workspace;

        let pkg = cx.package;
        let native = match &pkg.name {
            None => super::native::package_name(cx.fs, &ws.model, &ws.root, &pkg.dir),
            Some(_) => None,
        };
        let query = PackageQuery {
            dir: &pkg.dir,
            rel: &pkg.rel,
            name: pkg.name.as_deref(),
            native_name: native.as_deref(),
        };
        let config = ws.model.get().turbo_package(&ws.root, &query);
        let mut read_files = Vec::new();
        for file in &config.files {
            if cx.fs.is_file(file) {
                turborepo_trace_core::record::read(file);
                read_files.push(file.clone());
            } else {
                turborepo_trace_core::record::missing(file);
            }
        }
        for dir in [&ws.root, &pkg.dir] {
            for name in CONFIG_NAMES {
                let path = dir.join(name);
                if !cx.fs.is_file(&path) {
                    turborepo_trace_core::record::missing(&path);
                }
            }
        }
        if let Some(error) = &config.error {
            return unreadable(cx, &read_files, error);
        }
        if config.tasks.is_empty() {
            return Vec::new();
        }
        let nested: Vec<PathBuf> = ws
            .packages
            .iter()
            .filter(|p| p.dir != pkg.dir && p.dir.starts_with(&pkg.dir))
            .map(|p| p.dir.clone())
            .collect();
        let mut out: Vec<DiscoveredTask> = Vec::new();
        for (name, def) in config.tasks {
            let mut t = DiscoveredTask::new(cx.script_id(&name), name, pkg.dir.clone());
            t.mode = Contribution::Augments;
            t.files = read_files.clone();
            apply_task(cx.fs, &def, &pkg.dir, &nested, &mut t.spec);
            apply_globals(cx.fs, &config.globals, &ws.root, &mut t.spec);
            out.push(t);
        }
        out
    }
}

/// An unreadable turbo config: every script of the package gets an uncertainty
/// and the whole package as a membership (the config may declare anything).
fn unreadable(cx: &SourceCx<'_>, files: &[PathBuf], error: &str) -> Vec<DiscoveredTask> {
    let scripts = crate::sources::read_json(cx.fs, &cx.package.dir.join("package.json"))
        .and_then(|m| {
            m.get("scripts")
                .and_then(|s| s.as_object())
                .map(|o| o.keys().cloned().collect::<Vec<_>>())
        })
        .unwrap_or_default();
    let detail = match files.first() {
        Some(file) => format!("unreadable {}: {error}", file.display()),
        None => format!("unreadable turbo config: {error}"),
    };
    scripts
        .into_iter()
        .map(|name| {
            let mut t = DiscoveredTask::new(cx.script_id(&name), name, cx.package.dir.clone());
            t.mode = Contribution::Augments;
            t.files.extend(files.iter().cloned());
            t.spec
                .uncertain(UncertaintyKind::ParseIncomplete, detail.clone());
            t.spec
                .membership(cx.package.dir.clone(), "**", "unreadable turbo config");
            t
        })
        .collect()
}

/// `turbo run a b [--filter x]`, `turbo a` (turbo 2).
pub struct TurboRun;

impl Recognizer for TurboRun {
    fn id(&self) -> &'static str {
        "turbo"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["turbo"]
    }
    fn recognize(&self, cmd: &Command, _cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("npm", "turbo");
        let args = crate::recognizers::util::Args::new(
            cmd,
            0,
            &[
                "--filter",
                "-F",
                "--concurrency",
                "--cache-dir",
                "--output-logs",
                "--log-order",
                "--graph",
                "--env-mode",
                "--cache",
                "--log-prefix",
                "--profile",
                "--summarize",
                "--ui",
                "--affected-base",
                "--scope",
                "--since",
                "--team",
                "--token",
                "--api",
                "--global-deps",
            ],
        )
        .collect_all();
        let mut pos = crate::recognizers::util::positionals(&args);
        match pos.first() {
            Some(&"run") => {
                pos.remove(0);
            }
            Some(
                &("prune" | "daemon" | "login" | "logout" | "link" | "unlink" | "gen" | "generate"
                | "telemetry" | "bin" | "info" | "ls" | "query" | "watch" | "boundaries"
                | "scan" | "devtools"),
            ) => {
                return Recognition::Ignored;
            }
            _ => {}
        }
        let mut filters: Vec<&str> =
            crate::recognizers::util::opts(&args, &["--filter", "-F", "--scope"]);
        if crate::recognizers::util::flag(&args, &["--affected"])
            || crate::recognizers::util::opt(&args, &["--since"]).is_some()
        {
            filters.clear();
        }
        for t in pos {
            if let Some((p, n)) = t.split_once('#') {
                let package = if p == "//" {
                    ".".to_string()
                } else {
                    p.to_string()
                };
                out.dep(
                    TaskRef::Package {
                        package,
                        name: n.to_string(),
                    },
                    "turbo run",
                );
            } else if filters.is_empty() {
                out.dep(
                    TaskRef::All {
                        name: t.to_string(),
                    },
                    "turbo run",
                );
            } else {
                for f in &filters {
                    out.dep(filter_ref(f, t), "turbo run");
                }
            }
        }
        Recognition::Full
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn o(path: &str, pattern: Option<&str>) -> Output {
        Output {
            path: PathBuf::from(path),
            pattern: pattern.map(str::to_string),
            exclude: vec![],
            kind: OutputKind::Declared,
            part: None,
        }
    }

    fn show(v: &[Output]) -> Vec<String> {
        v.iter()
            .map(|o| {
                format!(
                    "{} {}{}{} {}",
                    o.kind.as_str(),
                    o.path.display(),
                    o.pattern
                        .as_deref()
                        .map(|p| format!(" {p}"))
                        .unwrap_or_default(),
                    if o.exclude.is_empty() {
                        String::new()
                    } else {
                        format!(" !{}", o.exclude.join(","))
                    },
                    o.links_producer()
                )
            })
            .collect()
    }

    #[test]
    fn startup_and_jit_input_exclusions_stay_in_their_mode() {
        let pkg_dir = Path::new("/repo/apps/web");
        let def = TurboTask {
            inputs: vec!["!src/ignored/**".into(), "src/**".into()],
            default_inputs: false,
            jit_inputs: vec![
                "generated/**".into(),
                "!generated/private/**".into(),
                "!src/**".into(),
            ],
            ..Default::default()
        };
        let mut spec = TaskSpec::default();
        apply_task(
            &turborepo_trace_core::Fsx::default(),
            &def,
            pkg_dir,
            &[],
            &mut spec,
        );
        spec.normalize();

        let src = spec
            .memberships
            .iter()
            .find(|m| m.dir == pkg_dir.join("src"))
            .expect("startup src membership");
        assert_eq!(src.pattern, "**");
        assert_eq!(src.exclude, ["ignored/**"]);

        let generated = spec
            .memberships
            .iter()
            .find(|m| m.dir == pkg_dir.join("generated"))
            .expect("jit generated membership");
        assert_eq!(generated.pattern, "**");
        assert_eq!(generated.exclude, ["private/**"]);
    }

    #[test]
    fn narrows_patterns_to_a_subdirectory() {
        let n = |p: Option<&str>, s: &[&str]| narrow_pattern(p, s);
        assert_eq!(
            n(Some("**/dist/**/*"), &["t", "s"]),
            Some(Some("**/dist/**/*".into()))
        );
        assert_eq!(
            n(Some("*/s/dist/**"), &["t", "s"]),
            Some(Some("dist/**".into()))
        );
        assert_eq!(n(Some("apps/*/dist/x.json"), &["packages", "a"]), None);
        assert_eq!(n(Some("t/*"), &["t", "s"]), Some(None));
        assert_eq!(n(Some("t"), &["t", "s"]), None);
        assert_eq!(n(None, &["t"]), Some(None));
        assert_eq!(n(Some("t/**"), &["t", "s"]), Some(Some("**".into())));
    }

    #[test]
    fn declared_outputs_link_only_inside_their_package() {
        // A test server's build: `$TURBO_ROOT$/**/dist/**/*` collects every
        // dependency's dist/ for the cache. Only its own dist/ links.
        let v = scope_outputs(
            vec![o("/r", Some("**/dist/**/*"))],
            Path::new("/r/t/s"),
            &[],
        );
        assert_eq!(
            show(&v),
            [
                "cache_only /r **/dist/**/* false",
                "declared /r/t/s **/dist/**/* true"
            ]
        );
        // A root task `//#keep-buildinfo`: outputs in other packages only.
        let nested = [PathBuf::from("/r/apps/a"), PathBuf::from("/r/apps/b")];
        let v = scope_outputs(
            vec![
                o("/r/apps", Some("*/dist/tsbuildinfo.json")),
                o("/r/apps/a/dist", None),
            ],
            Path::new("/r"),
            &nested,
        );
        assert_eq!(
            show(&v),
            [
                "cache_only /r/apps */dist/tsbuildinfo.json false",
                "declared /r/apps */dist/tsbuildinfo.json !a/**,b/** true",
                "cache_only /r/apps/a/dist false",
            ]
        );
        // Ordinary outputs are unchanged.
        let v = scope_outputs(vec![o("/r/p/dist", Some("**"))], Path::new("/r/p"), &[]);
        assert_eq!(show(&v), ["declared /r/p/dist ** true"]);
        // A sibling package's directory: not produced here.
        let v = scope_outputs(vec![o("/r/q/gen", None)], Path::new("/r/p"), &[]);
        assert_eq!(show(&v), ["cache_only /r/q/gen false"]);
    }
}
