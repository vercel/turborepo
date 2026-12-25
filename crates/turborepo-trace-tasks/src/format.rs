//! In-place formatters, and scripts that only format.
//!
//! A formatter in write mode (`prettier --write`, `oxfmt`, `biome format
//! --write`, `dprint fmt`) rewrites each file it is pointed at. What it writes
//! into a file is a function of that file, of the formatter's configuration and
//! of its version: no other file takes part. So when a task generates code and
//! then calls a formatting script (`"generate": "gen && pnpm -w fmt"`), the
//! generated files do not depend on the rest of what the formatter is pointed
//! at, which for a root formatting script is the whole repository.
//!
//! [`format_only`] recognizes such a script from its command line. A command
//! that runs it ([`crate::sources::npm::PackageManager`]) records the
//! dependency as *in place* ([`crate::spec::TaskDep::in_place`]), and a task
//! that has an output its consumers link to drops its in-place dependencies
//! ([`drop_in_place_deps`]): consumers of the generated files then reach the
//! generator's own inputs only.
//!
//! What this gives up, and what it keeps:
//!
//! - The formatter's configuration and version are no longer inputs of the
//!   caller's outputs. Formatting does not change what code does; a consumer
//!   that compares generated text byte for byte after a formatter upgrade is
//!   the cost.
//! - The formatting task itself keeps its file set: it is affected by every
//!   file it formats.
//! - A caller without linking outputs keeps the dependency (nothing links to
//!   it, and its own verdict stays "whatever the formatter reads").
//! - A check (`--check`, `--list-different`) keeps the dependency: the caller
//!   then fails on any unformatted file. So do linters with `--fix`, which
//!   report what they can't fix.
//! - A `pre<script>` or `post<script>` hook keeps the dependency unless that
//!   hook is also formatting-only. The package manager runs those hooks around
//!   the script, and around every script the line invokes. A hook runs as a
//!   script body, so its own `pre`/`post` scripts do not run.

use std::path::Path;

use turborepo_trace_core::Fsx;

use crate::{
    registry::{RecognizeCx, strip_wrappers},
    shell,
    sources::read_json,
    spec::{Command, TaskSpec},
};

/// How deep `pnpm <script>` chains are followed.
const MAX_DEPTH: usize = 3;

/// Whether `arg` switches a formatter from writing to checking.
pub fn is_check_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--check" | "-c" | "--list-different" | "-l" | "--no-write" | "--dry-run"
    )
}

/// Whether `cmd` (wrappers stripped) runs formatter `prog` in write mode: it
/// rewrites the files it is given and reports nothing about their contents.
pub fn formats_in_place(prog: &str, cmd: &Command) -> bool {
    let has = |flags: &[&str]| cmd.args().any(|a| flags.contains(&a));
    if cmd.args().any(is_check_flag) {
        return false;
    }
    match prog {
        "prettier" => has(&["--write", "-w"]),
        // oxfmt writes unless told to check.
        "oxfmt" => true,
        "biome" => cmd.args().find(|a| !a.starts_with('-')) == Some("format") && has(&["--write"]),
        "dprint" => cmd.args().find(|a| !a.starts_with('-')) == Some("fmt"),
        _ => false,
    }
}

/// Whether every command of the script line `line`, run in `dir`, is an
/// in-place formatter ([`formats_in_place`]) or a call of a script of the same
/// package that is. Unsupported shell syntax, redirections and any other
/// command make it `false`. A named script's lifecycle hooks are not part of
/// `line`. [`script_formats_in_place`] includes them.
pub fn format_only(line: &str, dir: &Path, cx: &RecognizeCx<'_>) -> bool {
    format_only_at(line, dir, cx, 0)
}

/// Whether script `name` in `dir` only formats in place, including every
/// lifecycle hook the package manager runs for it and for scripts it invokes.
///
/// A missing script, a non-string script, or a hook that is not proven
/// formatting-only is `false`: the caller keeps the dependency.
pub fn script_formats_in_place(dir: &Path, name: &str, cx: &RecognizeCx<'_>) -> bool {
    script_formats_in_place_at(dir, name, cx, 0)
}

/// A `package.json` script body.
enum ScriptBody {
    /// No such script.
    Absent,
    /// A string command line.
    Text(String),
    /// Present, but not a string. Not proven formatting-only.
    Opaque,
}

fn script_body(fs: &Fsx, dir: &Path, name: &str) -> ScriptBody {
    let Some(manifest) = read_json(fs, &dir.join("package.json")) else {
        return ScriptBody::Absent;
    };
    let Some(scripts) = manifest.get("scripts").and_then(|s| s.as_object()) else {
        return ScriptBody::Absent;
    };
    match scripts.get(name) {
        None => ScriptBody::Absent,
        Some(v) => match v.as_str() {
            Some(s) => ScriptBody::Text(s.to_string()),
            None => ScriptBody::Opaque,
        },
    }
}

fn script_formats_in_place_at(dir: &Path, name: &str, cx: &RecognizeCx<'_>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    if !hooks_format_only(dir, name, cx, depth) {
        return false;
    }
    match script_body(cx.fs, dir, name) {
        ScriptBody::Text(text) => format_only_at(&text, dir, cx, depth),
        _ => false,
    }
}

/// `pre<name>` and `post<name>` run as script bodies, not as `npm run`. Their
/// own hooks do not run. A hook that invokes another script is followed by
/// [`format_only_at`], which checks that script's hooks.
fn hooks_format_only(dir: &Path, name: &str, cx: &RecognizeCx<'_>, depth: usize) -> bool {
    for prefix in ["pre", "post"] {
        let hook = format!("{prefix}{name}");
        match script_body(cx.fs, dir, &hook) {
            ScriptBody::Absent => {}
            ScriptBody::Opaque => return false,
            ScriptBody::Text(text) if !format_only_at(&text, dir, cx, depth) => return false,
            ScriptBody::Text(_) => {}
        }
    }
    true
}

fn format_only_at(line: &str, dir: &Path, cx: &RecognizeCx<'_>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    let mut parsed = shell::parse(line, dir, cx.env);
    for c in &mut parsed.commands {
        c.repo_root = Some(cx.repo_root.to_path_buf());
    }
    if !parsed.uncertainties.is_empty() || parsed.commands.is_empty() {
        return false;
    }
    parsed.commands.iter().all(|c| {
        if !c.redirects.is_empty() {
            return false;
        }
        // The script of the same package that a package-manager command runs, before
        // wrappers are stripped (`pnpm fmt:all` is not a wrapper around a program).
        if let Some(name) = local_script(c)
            && !matches!(script_body(cx.fs, dir, name), ScriptBody::Absent)
        {
            return !c.args().any(is_check_flag)
                && script_formats_in_place_at(dir, name, cx, depth + 1);
        }
        let mut scratch = TaskSpec::default();
        let real = strip_wrappers(c, cx, &mut scratch);
        real.program_name()
            .is_some_and(|p| formats_in_place(p, &real))
    })
}

/// The script name of `pnpm <script> …`, `yarn <script> …`, `npm run <script>
/// …` with no option that sends it to another package.
fn local_script(cmd: &Command) -> Option<&str> {
    let pm = cmd.program_name()?;
    if !matches!(pm, "pnpm" | "yarn" | "npm" | "bun") {
        return None;
    }
    let mut args = cmd.args();
    let first = args.next()?;
    if first.starts_with('-') {
        return None;
    }
    match first {
        "run" | "run-script" => args.next().filter(|a| !a.starts_with('-')),
        s if pm != "npm" => Some(s),
        _ => None,
    }
}

/// The command line of script `name` in the package at `dir`.
pub fn script_text(fs: &Fsx, dir: &Path, name: &str) -> Option<String> {
    match script_body(fs, dir, name) {
        ScriptBody::Text(s) => Some(s),
        _ => None,
    }
}

/// Removes the in-place dependencies of a task that produces outputs (see the
/// module docs).
pub fn drop_in_place_deps(spec: &mut TaskSpec) {
    if spec.task_deps.iter().any(|d| d.in_place) && spec.outputs.iter().any(|o| o.links_producer())
    {
        spec.task_deps.retain(|d| !d.in_place);
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::{registry::Budget, shell::Env};

    fn only(line: &str) -> bool {
        let env = Env::new();
        let scripts: Vec<String> = Vec::new();
        let root = Path::new("/r");
        let __ws_217 = crate::sources::Workspace::from_roots(root, Vec::<String>::new());
        let cx = RecognizeCx {
            workspace: &__ws_217,
            repo_root: root,
            package_root: root,
            env: &env,
            task_name: None,
            scripts: &scripts,
            depth: 0,
            budget: &Budget::default(),
            fs: crate::test_fs(),
        };
        format_only(line, root, &cx)
    }

    #[test]
    fn formatters_in_write_mode() {
        for line in [
            "oxfmt --no-error-on-unmatched-pattern --write",
            "oxfmt .",
            "prettier --write .",
            "prettier -w src && oxfmt",
            "pnpm exec prettier --write 'src/**/*.ts'",
            "npx prettier --write .",
            "biome format --write .",
            "dprint fmt",
        ] {
            assert!(only(line), "{line}");
        }
    }

    #[test]
    fn checks_linters_and_other_commands_are_not() {
        for line in [
            "oxfmt --check .",
            "oxfmt --list-different",
            "prettier .",
            "prettier --check .",
            "prettier --write . --check",
            "biome check --write .",
            "biome format .",
            "dprint check",
            "eslint --fix .",
            "oxlint --fix",
            "prettier --write . && node scripts/gen.js",
            "prettier --write . > log.txt",
            "prettier --write $FILES",
            "",
        ] {
            assert!(!only(line), "{line}");
        }
    }

    #[test]
    fn formatting_hooks_stay_in_place_and_generators_do_not() {
        let root = std::env::temp_dir().join(format!("tt-fmt-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{
                "scripts": {
                    "fmt": "prettier --write .",
                    "prefmt": "oxfmt .",
                    "postfmt": "prettier --write src",
                    "wrap": "pnpm fmt",
                    "gen": "prettier --write .",
                    "pregen": "node scripts/pregen.js src/schema.json",
                    "nested": "pnpm inner",
                    "inner": "prettier --write .",
                    "preinner": "node scripts/pregen.js src/schema.json",
                    "opaque": "prettier --write .",
                    "preopaque": ["not", "a", "string"]
                }
            }"#,
        )
        .unwrap();
        let env = Env::new();
        let scripts = Vec::new();
        let __ws_293 = crate::sources::Workspace::from_roots(&root, Vec::<String>::new());
        let cx = RecognizeCx {
            workspace: &__ws_293,
            repo_root: &root,
            package_root: &root,
            env: &env,
            task_name: None,
            scripts: &scripts,
            depth: 0,
            budget: &Budget::default(),
            fs: crate::test_fs(),
        };
        assert!(script_formats_in_place(&root, "fmt", &cx));
        assert!(script_formats_in_place(&root, "wrap", &cx));
        assert!(!script_formats_in_place(&root, "gen", &cx));
        assert!(!script_formats_in_place(&root, "nested", &cx));
        assert!(!script_formats_in_place(&root, "opaque", &cx));
        assert!(!script_formats_in_place(&root, "missing", &cx));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn hook_generator_inputs_stay_reachable_from_generated_outputs() {
        let root = std::env::temp_dir().join(format!("tt-fmt-reach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/gen")).unwrap();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("src/schema.json"), "{}").unwrap();
        std::fs::write(root.join("src/extra.json"), "{}").unwrap();
        std::fs::write(root.join("src/gen/out.js"), "").unwrap();
        std::fs::write(root.join("scripts/pregen.js"), "").unwrap();
        std::fs::write(root.join("scripts/postgen.js"), "").unwrap();
        std::fs::write(root.join("gen.js"), "").unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{
                "name": "hooks",
                "scripts": {
                    "generate": "node gen.js > src/gen/out.js && npm run fmt",
                    "fmt": "prettier --write .",
                    "prefmt": "node scripts/pregen.js src/schema.json",
                    "postfmt": "node scripts/postgen.js src/extra.json",
                    "use": "node src/gen/out.js"
                }
            }"#,
        )
        .unwrap();
        let ws = crate::sources::Workspace::from_roots(&root, Vec::<String>::new());
        let set = crate::discover(&ws, &crate::Options::default());
        let generate_id = "task:.#generate".parse().unwrap();
        let generate = set.get(&generate_id).unwrap();
        assert!(
            generate.spec.outputs.iter().any(|o| o.links_producer()),
            "{:?}",
            generate.spec.outputs
        );
        assert!(
            generate.spec.task_deps.iter().any(|d| {
                matches!(&d.target, crate::spec::TaskRef::Local { name } if name == "fmt")
                    && !d.in_place
            }),
            "{:?}",
            generate.spec.task_deps
        );
        let produced = generate
            .spec
            .outputs
            .iter()
            .find(|o| o.links_producer() && o.path.ends_with("src/gen/out.js"))
            .unwrap_or_else(|| panic!("no generated output: {:?}", generate.spec.outputs))
            .path
            .clone();
        let producers = set.producers_of(&produced);
        assert!(
            producers.iter().any(|t| t.name == "generate"),
            "{:?}",
            producers
                .iter()
                .map(|t| t.id.to_string())
                .collect::<Vec<_>>()
        );
        let mut reachable = Vec::new();
        for producer in producers {
            for task in set.closure(&producer.id) {
                reachable.extend(task.spec.inputs.iter().cloned());
            }
        }
        let has = |name: &str| reachable.iter().any(|p| p.ends_with(name));
        assert!(
            has("src/schema.json"),
            "schema not reachable: {reachable:?}"
        );
        assert!(has("src/extra.json"), "extra not reachable: {reachable:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
