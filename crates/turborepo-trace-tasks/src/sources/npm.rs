//! `package.json` `scripts` (with `pre*`/`post*` hooks) and the commands that
//! refer to scripts: `npm|pnpm|yarn|bun run x`, `pnpm -F pkg run x`, `yarn
//! workspace pkg x`, `npm-run-all`/`run-s`/`run-p`, `concurrently`, `lerna
//! run`.
//!
//! Every script is a task `task:<pkg>#<name>`. A `pre<name>`/`post<name>`
//! script is a task dependency of `<name>` (npm runs both around it; pnpm only
//! with `enable-pre-post-scripts`, so this over-approximates there, which is
//! sound).

use std::{cell::RefCell, collections::BTreeMap, path::PathBuf};

use turborepo_trace_core::UncertaintyKind;

use crate::{
    recognizers::{
        run::node_like,
        util::{Args, DoubleDash, WordArg},
    },
    registry::{Recognition, RecognizeCx, Recognizer, is_pm_builtin, registry},
    sources::{DiscoveredTask, SourceCx, TaskSource, read_json},
    spec::{Command, EntryLang, TaskRef, TaskSpec},
};

/// Task sources of this module.
pub fn sources() -> Vec<&'static dyn TaskSource> {
    vec![&NpmScripts]
}

/// Recognizers of this module.
pub fn recognizers() -> Vec<&'static dyn Recognizer> {
    vec![&PackageManager, &RunAll, &Concurrently, &Lerna]
}

/// `package.json` `scripts`.
pub struct NpmScripts;

impl TaskSource for NpmScripts {
    fn id(&self) -> &'static str {
        "npm"
    }

    fn config_file_names(&self) -> &'static [&'static str] {
        &["package.json"]
    }

    fn discover(&self, cx: &SourceCx<'_>) -> Vec<DiscoveredTask> {
        let pj = cx.package.dir.join("package.json");
        let Some(manifest) = read_json(cx.fs, &pj) else {
            return Vec::new();
        };
        let Some(scripts) = manifest.get("scripts").and_then(|s| s.as_object()) else {
            return Vec::new();
        };
        let mut env = BTreeMap::new();
        // Package managers point `$npm_execpath` at themselves (`$npm_execpath run
        // build`).
        env.insert(
            "npm_execpath".to_string(),
            package_manager_of(&cx.workspace.root).to_string(),
        );
        if let Some(n) = manifest.get("name").and_then(|v| v.as_str()) {
            env.insert("npm_package_name".to_string(), n.to_string());
        }
        if let Some(v) = manifest.get("version").and_then(|v| v.as_str()) {
            env.insert("npm_package_version".to_string(), v.to_string());
        }
        let mut out = Vec::new();
        for (name, cmd) in scripts {
            let Some(line) = cmd.as_str() else { continue };
            let mut t =
                DiscoveredTask::new(cx.script_id(name), name.clone(), cx.package.dir.clone());
            t.lines.push(line.to_string());
            t.files.push(pj.clone());
            t.env = env.clone();
            t.env.insert("npm_lifecycle_event".into(), name.clone());
            for hook in ["pre", "post"] {
                let h = format!("{hook}{name}");
                if scripts.contains_key(&h) {
                    t.spec
                        .dep(TaskRef::Local { name: h }, format!("{hook} hook"));
                }
            }
            out.push(t);
        }
        out
    }
}

/// `npm`, `pnpm`, `yarn`, `bun` subcommands that run scripts (and `bun
/// <file>`).
pub struct PackageManager;

/// Arguments past this are not classified. The task depends on its whole
/// package instead.
const MAX_PM_ARGS: usize = 1024;

impl Recognizer for PackageManager {
    fn id(&self) -> &'static str {
        "package-manager"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["npm", "pnpm", "yarn", "bun", "corepack"]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        let mut cmd = cmd.clone();
        if cmd.program_name() == Some("corepack") {
            cmd = cmd.shifted(1);
            if cmd.argv.is_empty() {
                return Recognition::Ignored;
            }
        }
        let pm = cmd.program_name().unwrap_or("npm").to_string();
        let words = cmd.arg_words();
        if words.len() > MAX_PM_ARGS {
            out.uncertain(
                UncertaintyKind::UnknownCommand,
                format!("{pm} command over the recognition budget"),
            );
            cx.whole_package(out, &format!("{pm} command over the recognition budget"));
            return Recognition::Partial;
        }
        const PM_VALUE_FLAGS: &[&str] = &[
            "-F",
            "--filter",
            "--filter-prod",
            "--workspace",
            "-C",
            "--dir",
            "--prefix",
            "--cwd",
            "--loglevel",
        ];
        let mut filters: Vec<String> = Vec::new();
        let mut recursive = false;
        let mut dir: Option<String> = None;
        let mut rest: Vec<crate::spec::Word> = Vec::new();
        let mut args = Args::new(&cmd, 0, PM_VALUE_FLAGS);
        // Global options before (and mixed with) the subcommand.
        while let Some(arg) = args.next_word_arg() {
            let (k, inline, current) = match arg {
                WordArg::Pos { word, .. } => {
                    if word.text == "-" && rest.is_empty() && !args.after_double_dash() {
                        continue;
                    }
                    rest.push(word.clone());
                    continue;
                }
                WordArg::Opt {
                    name, value, word, ..
                } => (name, value, word),
            };
            let value = |args: &mut Args<'_>| -> Option<String> {
                if let Some(v) = inline {
                    return Some(v.to_string());
                }
                args.take_word().map(|w| w.text.clone())
            };
            match k {
                "-F" | "--filter" | "--filter-prod" | "-w" | "--workspace"
                    if !(pm == "pnpm" && k == "-w") =>
                {
                    if let Some(v) = value(&mut args) {
                        filters.push(v);
                    }
                }
                "-w" | "--workspace-root" if pm == "pnpm" => dir = Some(".root".into()),
                "-r" | "--recursive" | "-ws" | "--workspaces" => recursive = true,
                "-C" | "--dir" | "--prefix" | "--cwd" => dir = value(&mut args),
                "--parallel"
                | "--stream"
                | "-s"
                | "--silent"
                | "--if-present"
                | "--sequential"
                | "--no-bail"
                | "--reporter-hide-prefix"
                | "--aggregate-output"
                | "--loglevel"
                | "--frozen-lockfile" => {
                    if k == "--loglevel" {
                        let _ = value(&mut args);
                    }
                }
                _ if k.starts_with('-') && rest.is_empty() => {}
                _ => rest.push(current.clone()),
            }
        }
        let sub = rest.first().map(|w| w.text.clone()).unwrap_or_default();
        let (script, extra): (Option<String>, &[crate::spec::Word]) = match sub.as_str() {
            "run" | "run-script" | "rum" | "urn" => (
                rest.get(1).map(|w| w.text.clone()),
                rest.get(2..).unwrap_or(&[]),
            ),
            "test" | "t" | "tst" | "start" | "stop" | "restart" => {
                let n = match sub.as_str() {
                    "t" | "tst" => "test",
                    s => s,
                };
                (Some(n.to_string()), rest.get(1..).unwrap_or(&[]))
            }
            "workspace" if pm == "yarn" => {
                // yarn workspace <name> [run] <script>
                if let Some(ws) = rest.get(1) {
                    filters.push(ws.text.clone());
                }
                let mut j = 2;
                if rest.get(j).is_some_and(|w| w.text == "run") {
                    j += 1;
                }
                (
                    rest.get(j).map(|w| w.text.clone()),
                    rest.get(j + 1..).unwrap_or(&[]),
                )
            }
            "workspaces" if pm == "yarn" || pm == "npm" => {
                // yarn workspaces run x / yarn workspaces foreach [opts] run x
                recursive = true;
                let pos = rest.iter().position(|w| w.text == "run");
                match pos {
                    Some(p) => (
                        rest.get(p + 1).map(|w| w.text.clone()),
                        rest.get(p + 2..).unwrap_or(&[]),
                    ),
                    None => (None, &[][..]),
                }
            }
            "install" | "i" | "add" | "ci" | "remove" | "rm" | "uninstall" | "update" | "up"
            | "upgrade" | "link" | "unlink" | "prune" | "dedupe" | "rebuild" | "audit"
            | "outdated" | "why" | "list" | "ls" | "info" | "view" | "config" | "set" | "cache"
            | "login" | "logout" | "whoami" | "version" | "-v" | "--version" | "help" | "store"
            | "fetch" | "import" | "patch" | "patch-commit" | "licenses" | "init" | "create"
            | "pack" | "publish" | "deploy" | "dlx" | "exec" | "x" | "env" | "bin" | "root"
            | "pm" | "plugin" | "constraints" | "explain" | "dedup" | "approve-builds"
            | "setup" | "node" | "doctor" | "changeset" => {
                if matches!(sub.as_str(), "install" | "i" | "ci" | "add") {
                    out.config(cx.package_root.join("package.json"));
                }
                if matches!(sub.as_str(), "pack" | "publish" | "deploy") {
                    cx.whole_package(out, &format!("{pm} {sub}"));
                    return Recognition::Partial;
                }
                return Recognition::Ignored;
            }
            "" => return Recognition::Ignored,
            s if pm == "bun" => {
                let texts: Vec<String> = rest.iter().map(|w| w.text.clone()).collect();
                return bun(&cmd, s, &texts, cx, out);
            }
            s if (pm == "yarn" || pm == "pnpm") && !is_pm_builtin(&pm, s) => {
                (Some(s.to_string()), rest.get(1..).unwrap_or(&[]))
            }
            _ => {
                out.uncertain(UncertaintyKind::UnknownCommand, format!("{pm} {sub}"));
                cx.whole_package(out, &format!("unknown command `{pm} {sub}`"));
                return Recognition::Unknown;
            }
        };
        let Some(script) = script else {
            return Recognition::Ignored;
        };
        if pm == "bun"
            && crate::recognizers::util::is_pathish(&script)
            && !cx.scripts.contains(&script)
        {
            let texts: Vec<String> = rest.iter().map(|w| w.text.clone()).collect();
            return bun(&cmd, "run", &texts, cx, out);
        }
        let reason = format!("{pm} run");
        // A script that only formats in place, called with arguments that keep it that
        // way (paths, no `--check`), and whose lifecycle hooks only format too: a
        // dependency a producing task drops ([`crate::format`]).
        let formats = |dir: &std::path::Path| {
            let plain = extra.iter().all(|a| {
                !crate::format::is_check_flag(&a.text) && (!a.dynamic || a.text.contains('/'))
            });
            plain && crate::format::script_formats_in_place(dir, &script, cx)
        };
        if let Some(d) = dir {
            let abs = if d == ".root" {
                cx.repo_root.to_path_buf()
            } else {
                cmd.path(&d)
            };
            let in_place = formats(&abs);
            let target = TaskRef::Package {
                package: cx_rel(cx, &abs),
                name: script,
            };
            if in_place {
                out.dep_in_place(target, reason);
            } else {
                out.dep(target, reason);
            }
        } else if !filters.is_empty() {
            for f in filters {
                out.dep(filter_ref(&f, &script), reason.clone());
            }
        } else if recursive {
            out.dep(TaskRef::All { name: script }, reason);
        } else if cmd.cwd != cx.package_root {
            // `cd ../other && npm run x`
            out.dep(
                TaskRef::Package {
                    package: cx_rel(cx, &cmd.cwd),
                    name: script,
                },
                reason,
            );
        } else if formats(cx.package_root) {
            out.dep_in_place(TaskRef::Local { name: script }, reason);
        } else {
            out.dep(TaskRef::Local { name: script }, reason);
        }
        Recognition::Full
    }
}

/// The package manager of the repository at `root`, from its lockfile (`npm` by
/// default).
fn package_manager_of(root: &std::path::Path) -> &'static str {
    if root.join("pnpm-lock.yaml").is_file() {
        "pnpm"
    } else if root.join("yarn.lock").is_file() {
        "yarn"
    } else if root.join("bun.lock").is_file() || root.join("bun.lockb").is_file() {
        "bun"
    } else {
        "npm"
    }
}

/// The repo-relative form of an absolute path.
fn cx_rel(cx: &RecognizeCx<'_>, p: &std::path::Path) -> String {
    match p.strip_prefix(cx.repo_root) {
        Ok(r) if r.as_os_str().is_empty() => ".".into(),
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(_) => p.to_string_lossy().into_owned(),
    }
}

/// A package filter (`web`, `@acme/*`, `./apps/*`, `{apps/web}`, `web...`,
/// `...^web`, `[origin/main]`) → a task reference. Filters that select through
/// the dependency graph or git state over-approximate to every package.
pub fn filter_ref(f: &str, name: &str) -> TaskRef {
    let f = f.trim_matches(['{', '}']);
    if f.contains("...")
        || f.contains('[')
        || f.starts_with('!')
        || f.is_empty()
        || f == "*"
        || f == "**"
    {
        return TaskRef::All {
            name: name.to_string(),
        };
    }
    TaskRef::Package {
        package: f.to_string(),
        name: name.to_string(),
    }
}

fn bun(
    cmd: &Command,
    sub: &str,
    rest: &[String],
    cx: &RecognizeCx<'_>,
    out: &mut TaskSpec,
) -> Recognition {
    out.tool("system", "bun");
    match sub {
        "test" => {
            let args: Vec<&str> = rest
                .iter()
                .skip(1)
                .map(String::as_str)
                .filter(|a| !a.starts_with('-'))
                .collect();
            if args.is_empty() {
                out.membership(
                    cmd.cwd.clone(),
                    "**/*{.test,_test,.spec,_spec}.{js,jsx,ts,tsx,mjs,cjs,mts,cts}",
                    "bun test files",
                );
            }
            for a in args {
                crate::recognizers::util::add_path_input(cx.fs, cmd, a, "bun test files", out);
            }
            for n in ["bunfig.toml", "tsconfig.json"] {
                out.input(cmd.cwd.join(n));
            }
            cx.whole_package(out, "bun test preload and sources");
            Recognition::Full
        }
        "build" => {
            let a = crate::recognizers::util::Args::new(
                cmd,
                1,
                &[
                    "--outdir",
                    "--outfile",
                    "--target",
                    "--format",
                    "--external",
                    "-e",
                    "--sourcemap",
                    "--root",
                ],
            )
            .collect_all();
            for p in crate::recognizers::util::positionals(&a) {
                out.entry(cmd.path(p), EntryLang::Js);
            }
            for o in crate::recognizers::util::opts(&a, &["--outdir", "--outfile"]) {
                out.output(cmd.path(o));
            }
            Recognition::Full
        }
        "run" => {
            // `bun run file.ts` (not a script)
            let skip = cmd.argv.iter().position(|w| w.text == "run").unwrap_or(0);
            node_like(cmd, skip, cx, out)
        }
        s if crate::recognizers::util::is_pathish(s) => node_like(cmd, 0, cx, out),
        s if cx.scripts.iter().any(|x| x == s) => {
            out.dep(
                TaskRef::Local {
                    name: s.to_string(),
                },
                "bun run",
            );
            Recognition::Full
        }
        s => {
            out.uncertain(UncertaintyKind::UnknownCommand, format!("bun {s}"));
            cx.whole_package(out, &format!("unknown command `bun {s}`"));
            Recognition::Unknown
        }
    }
}

/// `npm-run-all`, `run-s`, `run-p` (and `npm-run-all2`): script names and
/// patterns.
pub struct RunAll;

impl Recognizer for RunAll {
    fn id(&self) -> &'static str {
        "npm-run-all"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["npm-run-all", "npm-run-all2", "run-s", "run-p"]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("npm", "npm-run-all");
        const RUN_ALL_VALUE_FLAGS: &[&str] =
            &["--npm-path", "--max-parallel", "-r", "--race-delay"];
        let args = Args::new(cmd, 0, RUN_ALL_VALUE_FLAGS)
            .double_dash(DoubleDash::Stop)
            .collect_all();
        let mut names = Vec::new();
        for arg in args {
            if let crate::recognizers::util::Arg::Pos(w) = arg
                && w != "-"
            {
                names.push(w.to_string());
            }
        }
        let mut complete = true;
        for n in names {
            // Arguments to scripts: `build -- --watch` style "name args".
            let n = n.split_whitespace().next().unwrap_or("").to_string();
            if n.contains('*') {
                let pat = n.replace(':', "/");
                let matched: Vec<&String> = cx
                    .scripts
                    .iter()
                    .filter(|s| crate::glob::matches(&pat, &s.replace(':', "/")))
                    .collect();
                if matched.is_empty() {
                    complete = false;
                }
                for s in matched {
                    out.dep(TaskRef::Local { name: s.clone() }, "npm-run-all pattern");
                }
            } else if !n.is_empty() {
                out.dep(TaskRef::Local { name: n }, "npm-run-all");
            }
        }
        if complete {
            Recognition::Full
        } else {
            Recognition::Partial
        }
    }
}

/// How many concurrently recognitions may be active on this thread. Past this,
/// or when the same command and environment are already active, recognition
/// stops.
const MAX_ACTIVE_CONCURRENTLY: usize = 8;

/// One concurrently command being recognized.
#[derive(Clone, PartialEq, Eq)]
struct ActiveCommand {
    text: String,
    cwd: PathBuf,
    env: String,
}

thread_local! {
    static ACTIVE_CONCURRENTLY: RefCell<Vec<ActiveCommand>> = const { RefCell::new(Vec::new()) };
}

fn active_command(cmd: &Command, cx: &RecognizeCx<'_>) -> ActiveCommand {
    let mut env = String::new();
    for (k, v) in cx.env {
        env.push_str(k);
        env.push('=');
        env.push_str(v);
        env.push('\0');
    }
    for (k, v) in &cmd.assigns {
        env.push_str(k);
        env.push('=');
        env.push_str(&v.text);
        if v.dynamic {
            env.push('?');
        }
        env.push('\0');
    }
    ActiveCommand {
        text: cmd.text.clone(),
        cwd: cmd.cwd.clone(),
        env,
    }
}

/// Pops the active concurrently command when recognition returns.
struct ActiveGuard;

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE_CONCURRENTLY.with(|s| {
            s.borrow_mut().pop();
        });
    }
}

/// `Ok` after recording `cmd` as active. `Err` when this command and
/// environment are already active, or the recursion budget is spent.
fn enter_concurrently(cmd: &Command, cx: &RecognizeCx<'_>) -> Result<ActiveGuard, String> {
    let key = active_command(cmd, cx);
    let blocked = ACTIVE_CONCURRENTLY.with(|s| {
        let s = s.borrow();
        s.iter().any(|k| k == &key) || s.len() >= MAX_ACTIVE_CONCURRENTLY
    });
    if blocked {
        return Err(format!(
            "`{}` repeated or over the recognition budget",
            cmd.text.trim()
        ));
    }
    ACTIVE_CONCURRENTLY.with(|s| s.borrow_mut().push(key));
    Ok(ActiveGuard)
}

/// `concurrently "cmd" "npm:x" …`: each argument is a command line.
pub struct Concurrently;

impl Recognizer for Concurrently {
    fn id(&self) -> &'static str {
        "concurrently"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["concurrently", "conc"]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("npm", "concurrently");
        let _active = match enter_concurrently(cmd, cx) {
            Ok(guard) => guard,
            Err(why) => {
                out.uncertain(UncertaintyKind::UnknownCommand, why);
                cx.whole_package(out, "concurrently recursion");
                return Recognition::Partial;
            }
        };
        const VALUE: &[&str] = &[
            "-n",
            "--names",
            "-c",
            "--prefix-colors",
            "-p",
            "--prefix",
            "-l",
            "--prefix-length",
            "-t",
            "--timestamp-format",
            "-s",
            "--success",
            "--restart-tries",
            "--restart-after",
            "-m",
            "--max-processes",
            "--default-input-target",
            "--name-separator",
            "--teardown",
            "--pad-prefix",
        ];
        // Real invocations run a handful of commands. Beyond this many, recognizing
        // each one (shell parse, registry dispatch, binary lookups on the
        // filesystem) costs more than it buys: fall back to the whole package
        // (the registry adds it for the uncertainty).
        const MAX_COMMANDS: usize = 64;
        let outer_env = cmd.shell_env.as_ref().unwrap_or(cx.env);
        let mut args = Args::new(cmd, 0, &[]).double_dash(DoubleDash::Word);
        let mut commands = 0;
        let mut worst = Recognition::Full;
        while let Some(arg) = args.next_word_arg() {
            let w = match arg {
                WordArg::Opt { word, .. } | WordArg::Pos { word, .. } => word,
            };
            let recovered;
            let t = if w.dynamic {
                recovered = crate::sources::gha::script::recover_word_source_unknown(
                    w,
                    outer_env,
                    w.assignment_unknown
                        .as_deref()
                        .unwrap_or(cmd.shell_unknown.as_ref()),
                    Some(cx.env),
                );
                recovered.as_str()
            } else {
                w.text.as_str()
            };
            if t.starts_with('-') {
                if !t.contains('=') && VALUE.contains(&t) {
                    let _ = args.take_word();
                }
                continue;
            }
            commands += 1;
            if commands > MAX_COMMANDS {
                out.uncertain(
                    UncertaintyKind::UnknownCommand,
                    format!("concurrently with more than {MAX_COMMANDS} commands"),
                );
                return worse(worst, Recognition::Partial);
            }
            let r = if let Some(s) = t
                .strip_prefix("npm:")
                .or_else(|| t.strip_prefix("pnpm:"))
                .or_else(|| t.strip_prefix("yarn:"))
                .or_else(|| t.strip_prefix("bun:"))
            {
                let name = s.split_whitespace().next().unwrap_or("");
                if name.contains('*') {
                    let pat = name.replace(':', "/");
                    for sc in cx
                        .scripts
                        .iter()
                        .filter(|x| crate::glob::matches(&pat, &x.replace(':', "/")))
                    {
                        out.dep(TaskRef::Local { name: sc.clone() }, "concurrently");
                    }
                } else {
                    out.dep(
                        TaskRef::Local {
                            name: name.to_string(),
                        },
                        "concurrently",
                    );
                }
                Recognition::Full
            } else {
                let mut parsed = crate::shell::parse(t, &cmd.cwd, cx.env);
                for c in &mut parsed.commands {
                    c.repo_root = Some(cx.repo_root.to_path_buf());
                }
                if parsed.expansion_budget_exhausted {
                    out.membership(
                        cx.repo_root.to_path_buf(),
                        "**",
                        "shell expansion budget exhausted",
                    );
                }
                out.uncertainties
                    .extend(parsed.uncertainties.iter().cloned());
                let mut r = if parsed.uncertainties.is_empty() {
                    Recognition::Full
                } else {
                    Recognition::Partial
                };
                for c in &parsed.commands {
                    let rep = registry().recognize(c, cx, out);
                    r = worse(r, rep.recognition);
                }
                r
            };
            worst = worse(worst, r);
        }
        worst
    }
}

/// The less recognized of two results (`Ignored` counts as `Full`).
pub fn worse(a: Recognition, b: Recognition) -> Recognition {
    use Recognition::*;
    match (a, b) {
        (Unknown, _) | (_, Unknown) => Unknown,
        (Partial, _) | (_, Partial) => Partial,
        (Full, _) | (_, Full) => Full,
        _ => Ignored,
    }
}

/// `lerna run x [--scope pkg]`.
pub struct Lerna;

impl Recognizer for Lerna {
    fn id(&self) -> &'static str {
        "lerna"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["lerna"]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("npm", "lerna");
        let args = crate::recognizers::util::Args::new(
            cmd,
            0,
            &[
                "--scope",
                "--ignore",
                "--concurrency",
                "--since",
                "--stream",
            ],
        )
        .collect_all();
        let pos = crate::recognizers::util::positionals(&args);
        match pos.first() {
            Some(&"run") => {
                let Some(name) = pos.get(1) else {
                    return Recognition::Ignored;
                };
                let scopes = crate::recognizers::util::opts(&args, &["--scope"]);
                if scopes.is_empty() || crate::recognizers::util::opt(&args, &["--since"]).is_some()
                {
                    out.dep(
                        TaskRef::All {
                            name: name.to_string(),
                        },
                        "lerna run",
                    );
                } else {
                    for s in scopes {
                        out.dep(filter_ref(s, name), "lerna run");
                    }
                }
                Recognition::Full
            }
            Some(
                &("version" | "publish" | "bootstrap" | "clean" | "link" | "init" | "changed"
                | "diff" | "info" | "list" | "ls"),
            ) => Recognition::Ignored,
            _ => {
                out.uncertain(UncertaintyKind::UnknownCommand, "lerna");
                cx.whole_package(out, "lerna");
                Recognition::Partial
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::{
        registry::{Budget, RecognizeCx, registry},
        shell,
        spec::TaskSpec,
    };

    /// `concurrently` reparses each argument as a command line. When an
    /// oversized expansion left `$CMD` in an argument, the known value the
    /// outer shell would have expanded is recovered instead of losing the
    /// command's output.
    #[test]
    fn concurrently_recovers_a_known_command_variable() {
        let root = std::path::Path::new("/repo");
        let env = BTreeMap::new();
        let command = format!("node gen.js --pad={} > dist/out.js", "x".repeat(4200));
        let script = format!("CMD='{command}'; concurrently \"$CMD\"");
        let parsed = shell::parse(&script, root, &env);
        let __ws = crate::sources::Workspace::from_roots(root, Vec::<String>::new());
        let cx = RecognizeCx {
            workspace: &__ws,
            repo_root: root,
            package_root: root,
            env: &env,
            task_name: None,
            scripts: &[],
            depth: 0,
            budget: &Budget::default(),
            fs: crate::test_fs(),
        };
        let mut out = TaskSpec::default();
        for c in &parsed.commands {
            registry().recognize(c, &cx, &mut out);
        }
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let script = format!("CMD='{command}'; concurrently \"${{CMD-}}\"");
        let parsed = shell::parse(&script, root, &env);
        let mut out = TaskSpec::default();
        for c in &parsed.commands {
            registry().recognize(c, &cx, &mut out);
        }
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
    }
}

#[cfg(test)]
mod recognition_tests {
    use std::path::Path;

    use super::*;
    use crate::{registry::Budget, shell, spec::Word};

    fn cx<'a>(
        root: &'a Path,
        workspace: &'a crate::sources::Workspace,
        env: &'a BTreeMap<String, String>,
        scripts: &'a [String],
        budget: &'a Budget,
    ) -> RecognizeCx<'a> {
        RecognizeCx {
            workspace,
            repo_root: root,
            package_root: root,
            env,
            task_name: None,
            scripts,
            depth: 0,
            budget,
            fs: crate::test_fs(),
        }
    }

    #[test]
    fn dynamic_extra_args_keep_their_word_and_block_in_place() {
        let root = std::env::temp_dir().join(format!("tt-npm-args-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"scripts":{"fmt":"prettier --write ."}}"#,
        )
        .unwrap();
        let env = BTreeMap::new();
        let scripts = vec!["fmt".to_string()];
        let budget = Budget::new();
        let __ws = crate::sources::Workspace::from_roots(&root, Vec::<String>::new());
        let cx = cx(&root, &__ws, &env, &scripts, &budget);
        let plain = shell::parse("pnpm run fmt", &root, &env).commands.remove(0);
        let mut out = TaskSpec::default();
        assert_eq!(
            PackageManager.recognize(&plain, &cx, &mut out),
            Recognition::Full
        );
        assert!(
            out.task_deps.iter().any(|d| d.in_place),
            "{:?}",
            out.task_deps
        );
        let dynamic = shell::parse("pnpm run fmt -- $FILES", &root, &env)
            .commands
            .remove(0);
        let mut out = TaskSpec::default();
        assert_eq!(
            PackageManager.recognize(&dynamic, &cx, &mut out),
            Recognition::Full
        );
        assert!(
            out.task_deps.iter().any(|d| !d.in_place),
            "{:?}",
            out.task_deps
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn too_many_package_manager_args_fall_back() {
        let root = Path::new("/pkg");
        let env = BTreeMap::new();
        let scripts = Vec::new();
        let budget = Budget::new();
        let __ws = crate::sources::Workspace::from_roots(root, Vec::<String>::new());
        let cx = cx(root, &__ws, &env, &scripts, &budget);
        let mut argv = vec![Word::lit("pnpm"), Word::lit("run"), Word::lit("build")];
        for i in 0..=MAX_PM_ARGS {
            argv.push(Word::lit(format!("f{i}")));
        }
        let cmd = Command {
            argv,
            cwd: root.to_path_buf(),
            text: "pnpm run build".into(),
            ..Command::default()
        };
        let mut out = TaskSpec::default();
        assert_eq!(
            PackageManager.recognize(&cmd, &cx, &mut out),
            Recognition::Partial
        );
        assert!(
            out.uncertainties
                .iter()
                .any(|u| u.detail.contains("recognition budget"))
        );
        assert!(
            out.memberships
                .iter()
                .any(|m| m.dir == root && m.pattern == "**")
        );
        assert!(out.task_deps.is_empty(), "{:?}", out.task_deps);
    }

    #[test]
    fn repeated_concurrently_command_stops_with_package_membership() {
        let root = std::env::temp_dir().join(format!("tt-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let env = BTreeMap::new();
        let scripts = Vec::new();
        let budget = Budget::new();
        let __ws = crate::sources::Workspace::from_roots(&root, Vec::<String>::new());
        let cx = cx(&root, &__ws, &env, &scripts, &budget);
        let nested = shell::parse("concurrently \"echo hi\"", &root, &env)
            .commands
            .remove(0);
        let mut out = TaskSpec::default();
        let rep = registry().recognize(&nested, &cx, &mut out);
        assert_eq!(rep.recognition, Recognition::Full);
        assert!(
            out.uncertainties
                .iter()
                .all(|u| !u.detail.contains("recognition budget")),
            "{:?}",
            out.uncertainties
        );
        let cmd = Command {
            argv: vec![Word::lit("concurrently"), Word::lit("concurrently echo")],
            cwd: root.clone(),
            text: "concurrently echo".into(),
            ..Command::default()
        };
        let mut out = TaskSpec::default();
        assert_eq!(
            Concurrently.recognize(&cmd, &cx, &mut out),
            Recognition::Partial
        );
        assert!(
            out.uncertainties
                .iter()
                .any(|u| u.detail.contains("repeated") || u.detail.contains("recognition budget")),
            "{:?}",
            out.uncertainties
        );
        assert!(
            out.memberships
                .iter()
                .any(|m| m.dir == root && m.pattern == "**"),
            "{:?}",
            out.memberships
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
