//! Build output that a package's manifest names as its entry.
//!
//! A workspace package whose `package.json` says `"main": "dist/index.js"`
//! (or names such a file in `module`, `types`, `typings`, `browser`, `bin` or
//! `exports`) is loaded through a file that is not a source file: something
//! builds it. When git ignores the file (it is missing in a fresh checkout, or
//! it is there because a build left it), whoever imports the package runs what
//! the build made of the package's sources, so it depends on what the build
//! reads. (A missing entry that git does not ignore is a file someone has yet
//! to write: adding it is a change the importers see.)
//!
//! Two rules make that dependency reach the sources:
//!
//! 1. **A task that writes outputs with a script** ([`script_writes_outputs`]).
//!    The inputs of `node build.js` are whatever the script reads while it
//!    runs: a path relative to the working directory, a directory it lists, a
//!    tool it calls. The script's own imports do not say. A task with outputs
//!    that link importers and a command run by a script interpreter therefore
//!    reads its whole package, like a task with an unknown command.
//! 2. **An entry that no task of the package writes** ([`entry_task`]). The
//!    package has no build script, the script declares no outputs, or what it
//!    declares does not cover the entry. The package then gets a task of its
//!    own (`package-entry:<package>`) that stands for whatever builds the
//!    entry: its output is the entry's directory, its input every file of the
//!    package. The graph store links the importers of the output to it as to
//!    any producer.
//!
//! An entry that a recognized build writes (`tsc` with its `outDir`, a
//! declared output of a bundler the registry reads) is linked to that task
//! and its inputs alone: nothing here adds to it.

use std::path::{Component, Path, PathBuf};

use turborepo_trace_frameworks::fsx;

use crate::{
    Task,
    registry::{CommandReport, Recognition},
    sources::Package,
    spec::{Output, OutputKind, TaskId, TaskSpec},
};

/// The reason of the membership of rule 1 (a fallback:
/// [`crate::fallback::is_fallback`]).
pub const SCRIPT_REASON: &str = "outputs written by a script";

/// The reason of the membership of an entry task.
pub const ENTRY_REASON: &str = "package entry built from the package";

/// The kind of an entry task's id ([`TaskId::Other`]).
pub const ENTRY_KIND: &str = "package-entry";

/// Whether a task with these outputs and commands writes outputs that link
/// importers with a script (rule 1 of the module docs).
pub fn script_writes_outputs(spec: &TaskSpec, commands: &[CommandReport]) -> bool {
    spec.outputs
        .iter()
        .any(|o| o.links_producer() && o.part.is_none())
        && commands.iter().any(|c| {
            c.recognition != Recognition::Ignored
                && c.recognizer
                    .is_some_and(|r| crate::runs::SCRIPT_RUNNERS.contains(&r))
        })
}

/// The paths the manifest value `v` names as entries of its package, relative
/// to the package as written (`./dist/index.js`, `dist/*.js`).
fn entry_fields(v: &serde_json::Value) -> Vec<String> {
    fn leaves(v: &serde_json::Value, out: &mut Vec<String>, depth: usize) {
        match v {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(a) if depth < 16 => {
                a.iter().for_each(|x| leaves(x, out, depth + 1))
            }
            serde_json::Value::Object(o) if depth < 16 => {
                o.values().for_each(|x| leaves(x, out, depth + 1))
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for field in [
        "main", "module", "types", "typings", "browser", "bin", "exports",
    ] {
        if let Some(x) = v.get(field) {
            leaves(x, &mut out, 0);
        }
    }
    out
}

/// The path below the package that an entry names, up to its first pattern
/// (`dist/*.js` names `dist`), and whether it is a directory: what is left of
/// a pattern, and a value that ends in `/` (`"./lib/": "./dist/"`). `None` for
/// what names no place inside the package: an empty value, a path that climbs
/// out, an absolute one.
fn entry_path(written: &str) -> Option<(PathBuf, bool)> {
    let mut out = PathBuf::new();
    let mut dir = written.ends_with('/');
    for c in Path::new(written).components() {
        match c {
            Component::CurDir => {}
            Component::Normal(s) => {
                if s.to_string_lossy().contains('*') {
                    dir = true;
                    break;
                }
                out.push(s);
            }
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some((out, dir))
}

/// The task that stands for whatever builds the entries of `pkg` that git
/// ignores and that no task of `tasks` (the package's) writes (rule 2 of the
/// module docs). `walked(path)`: whether the absolute path is a file of the
/// repository, or a directory with one below it. `ignored(path, dir)`: whether
/// git ignores the path (`dir`: as a directory).
pub fn entry_task(
    pkg: &Package,
    tasks: &[Task],
    walked: &dyn Fn(&Path) -> bool,
    ignored: &dyn Fn(&Path, bool) -> bool,
) -> Option<Task> {
    let manifest = pkg.dir.join("package.json");
    let value: serde_json::Value = serde_json::from_slice(&fsx::read(&manifest).ok()?).ok()?;
    let mut outputs: Vec<PathBuf> = Vec::new();
    for written in entry_fields(&value) {
        let Some((rel, is_dir)) = entry_path(&written) else {
            continue;
        };
        let path = pkg.dir.join(&rel);
        // A directory is asked about as one: `dist/` ignores no file named `dist`.
        if walked(&path) || !ignored(&path, is_dir) {
            continue;
        }
        let covered = tasks.iter().any(|t| {
            t.spec
                .outputs
                .iter()
                .any(|o| o.links_producer() && o.covers(&path))
        });
        if covered {
            continue;
        }
        // The highest directory of the entry that git ignores as a whole: the
        // build's own directory (`dist`).
        let mut out = path.clone();
        let mut dir = PathBuf::from(&pkg.dir);
        for c in rel.parent().into_iter().flat_map(Path::components) {
            dir.push(c);
            if !walked(&dir) && ignored(&dir, true) {
                out = dir;
                break;
            }
        }
        if !outputs.iter().any(|o| out.starts_with(o)) {
            outputs.retain(|o| !o.starts_with(&out));
            outputs.push(out);
        }
    }
    if outputs.is_empty() {
        return None;
    }
    outputs.sort();
    let mut spec = TaskSpec::default();
    for o in outputs {
        spec.outputs.push(Output::of_kind(o, OutputKind::Declared));
    }
    spec.membership(pkg.dir.clone(), "**", ENTRY_REASON);
    spec.config(manifest.clone());
    spec.normalize();
    Some(Task {
        id: TaskId::other(ENTRY_KIND, pkg.rel.clone()),
        name: "package entry".to_owned(),
        package: pkg.rel.clone(),
        package_name: pkg.name.clone(),
        sources: vec!["npm"],
        files: vec![manifest],
        lines: Vec::new(),
        commands: Vec::new(),
        line_recognition: Vec::new(),
        spec,
        deps: Vec::new(),
        observations: turborepo_trace_core::Observations::default(),
        decided_by: turborepo_trace_core::Observations::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_paths_stop_at_a_pattern_and_stay_inside_the_package() {
        assert_eq!(
            entry_path("./dist/index.js"),
            Some(("dist/index.js".into(), false))
        );
        assert_eq!(entry_path("dist/*.js"), Some(("dist".into(), true)));
        assert_eq!(entry_path("./dist/*/index.js"), Some(("dist".into(), true)));
        assert_eq!(entry_path("./dist/"), Some(("dist".into(), true)));
        assert_eq!(entry_path("./*"), None);
        assert_eq!(entry_path("../other/index.js"), None);
        assert_eq!(entry_path("/abs/index.js"), None);
        assert_eq!(entry_path(""), None);
    }

    #[test]
    fn entry_fields_read_every_shape() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{ "main": "dist/index.js", "types": "./dist/index.d.ts",
                 "bin": { "tool": "bin/tool.js" },
                 "exports": { ".": { "import": "./esm/index.mjs", "default": ["./cjs/index.js"] },
                              "./package.json": "./package.json" },
                 "scripts": { "build": "x" } }"#,
        )
        .unwrap();
        let mut fields = entry_fields(&v);
        fields.sort();
        assert_eq!(
            fields,
            [
                "./cjs/index.js",
                "./dist/index.d.ts",
                "./esm/index.mjs",
                "./package.json",
                "bin/tool.js",
                "dist/index.js",
            ]
        );
    }
}
