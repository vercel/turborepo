//! Test runners: the real config path from the command line goes to the
//! existing framework adapters ([`turborepo_trace_frameworks`]), whose inputs
//! become the task's inputs.
//!
//! | Program | Config | Adapter |
//! |---|---|---|
//! | `jest` | `-c/--config`, else `jest.config.*` / `package.json#jest` up from the cwd | [`turborepo_trace_frameworks::jest`] |
//! | `vitest` | `-c/--config`, `--root`, else `vitest.config.*` / `vite.config.*` | [`turborepo_trace_frameworks::vitest`] |
//! | `pytest`, `py.test` | `-c`, else the nearest `pytest.ini` / `pyproject.toml` / `tox.ini` / `setup.cfg` | [`turborepo_trace_frameworks::pytest`] |
//! | `playwright test` | `-c/--config`, else `playwright.config.*` | [`turborepo_trace_frameworks::playwright`] |
//! | `go test`, `gotestsum`, `go tool gotestsum` | packages (`./...`), `testdata/**`, in the directory of `-C` | none (package directories) |
//! | `cargo test/build/check/clippy/run/bench/doc/nextest` | `--manifest-path`, else the workspace | none (workspace sources) |
//! | `mocha`, `ava`, `tap`, `uvu`, `karma`, `cypress run` | config files, positional globs | none |
//!
//! The test files themselves (and through the graph, their closures) are
//! memberships of the adapter's discovery roots. `c8`, `nyc` and `istanbul
//! cover` wrap another command.

use std::{collections::HashSet, path::Path};

use turborepo_trace_core::{Fsx, UncertaintyKind, fsx};
use turborepo_trace_frameworks::{Framework, FrameworkInputs, Target as FwTarget};

use crate::{
    recognizers::{
        run::{go_module_configs, go_package_arg, package_name},
        util::{
            Args, WordArg, add_code_config, add_glob, find_config, find_up, flag, opt, opts,
            positionals, resolve_js_file,
        },
    },
    registry::{MAX_DEPTH, Recognition, RecognizeCx, Recognizer, registry},
    spec::{Command, EntryLang, TaskSpec},
};

/// The recognizers of this module.
pub fn recognizers() -> Vec<&'static dyn Recognizer> {
    vec![
        &Jest,
        &Vitest,
        &Pytest,
        &Playwright,
        &GoTest,
        &Cargo,
        &GenericTest,
        &Coverage,
    ]
}

/// Adds a framework adapter's inputs to `out`; returns false if it had
/// uncertainties.
pub fn add_framework_inputs(fs: &Fsx, fi: &FrameworkInputs, out: &mut TaskSpec) -> bool {
    let mut complete = true;
    if let Some(c) = &fi.config_file {
        add_code_config(c, out);
        // The runner's config defines how the task runs its tests ([`crate::runs`]): a
        // config named with `-c` is not the one the tests' own discovery finds.
        out.defines(c.clone());
    }
    for u in &fi.uncertainties {
        complete = false;
        out.uncertain(u.kind, format!("{}: {}", fi.framework, u.detail));
    }
    if fi.projects.is_empty()
        && let Some(dir) = fi.config_file.as_deref().and_then(Path::parent)
    {
        // An unreadable config: its directory at least.
        out.test_run(fi.framework, dir);
    }
    // Inputs stop at this many projects. The rest still run: a change to the
    // job that invokes the runner has to select those tests, and an uncertainty
    // is only an input.
    const MAX_PROJECTS: usize = 256;
    if fi.projects.len() > MAX_PROJECTS {
        out.uncertain(
            UncertaintyKind::PatternTooBroad,
            format!(
                "{}: {} projects exceed the trace budget",
                fi.framework,
                fi.projects.len()
            ),
        );
    }
    for (index, p) in fi.projects.iter().enumerate() {
        if p.discovery.roots.is_empty() {
            out.test_run(fi.framework, p.root_dir.clone());
        }
        for r in &p.discovery.roots {
            out.test_run(fi.framework, r.clone());
        }
        if index >= MAX_PROJECTS {
            continue;
        }
        if let Some(c) = &p.config_file {
            add_code_config(c, out);
            out.defines(c.clone());
        }
        for c in &p.global.config_files {
            out.config(c.clone());
        }
        for e in &p.global.js_entries {
            out.entry(e.clone(), EntryLang::Js);
        }
        for e in &p.global.entries {
            match &e.target {
                FwTarget::Path(p) => out.entry(p.clone(), EntryLang::of(p)),
                FwTarget::Module { request, from_dir } => {
                    if turborepo_trace_frameworks::common::is_path_request(request) {
                        out.entry(resolve_js_file(fs, from_dir, request), EntryLang::Js);
                    } else {
                        out.tool("npm", package_name(request));
                    }
                }
            }
        }
        for pr in &p.global.probes {
            out.input(pr.clone());
        }
        for m in &p.global.memberships {
            out.membership(m.dir.clone(), m.pattern.clone(), m.reason.clone());
        }
        let exts = &p.discovery.extensions;
        // Globs relative to a base (vitest): one membership per include, when our glob
        // syntax covers them (no extglobs).
        if let Some(base) = &p.discovery.glob_base
            && !p.discovery.include.is_empty()
            && p.discovery.include.iter().all(
                |t| matches!(t, turborepo_trace_frameworks::TestPattern::Glob(g) if !is_extglob(g)),
            )
        {
            for t in &p.discovery.include {
                if let turborepo_trace_frameworks::TestPattern::Glob(g) = t {
                    add_glob(fs, base, g, &format!("{} test files", fi.framework), out);
                }
            }
            for u in &p.uncertainties {
                complete = false;
                out.uncertain(u.kind, format!("{}: {}", fi.framework, u.detail));
            }
            continue;
        }
        let pattern = if exts.is_empty() {
            "**".to_string()
        } else if exts.len() == 1 {
            format!("**/*.{}", exts[0])
        } else {
            format!("**/*.{{{}}}", exts.join(","))
        };
        let roots = if p.discovery.roots.is_empty() {
            vec![p.root_dir.clone()]
        } else {
            p.discovery.roots.clone()
        };
        for r in roots {
            if !r.as_os_str().is_empty() {
                out.membership(r, pattern.clone(), format!("{} test files", fi.framework));
            }
        }
        for u in &p.uncertainties {
            complete = false;
            out.uncertain(u.kind, format!("{}: {}", fi.framework, u.detail));
        }
    }
    complete
}

/// Whether a glob uses extglob syntax (`?(x)`, `+(x)`, `@(x)`, `!(x)`, `*(x)`).
fn is_extglob(g: &str) -> bool {
    g.contains("?(") || g.contains("+(") || g.contains("@(") || g.contains("!(") || g.contains("*(")
}

fn up_to_package<'a>(cmd: &'a Command, cx: &'a RecognizeCx<'_>) -> impl Iterator<Item = &'a Path> {
    let stop = if cmd.cwd.starts_with(cx.package_root) {
        cx.package_root
    } else {
        cx.repo_root
    };
    cmd.cwd.ancestors().take_while(move |d| d.starts_with(stop))
}

/// `jest`.
pub struct Jest;

impl Recognizer for Jest {
    fn id(&self) -> &'static str {
        "jest"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["jest", "craco-test"]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("npm", "jest");
        let args = Args::new(
            cmd,
            0,
            &[
                "-c",
                "--config",
                "--rootDir",
                "--roots",
                "--testPathPattern",
                "--testPathPatterns",
                "-t",
                "--testNamePattern",
                "--maxWorkers",
                "-w",
                "--shard",
                "--outputFile",
                "--reporters",
                "--coverageDirectory",
                "--selectProjects",
                "--testTimeout",
                "--env",
                "--testEnvironment",
                "--setupFiles",
                "--setupFilesAfterEnv",
                "--coverageReporters",
            ],
        )
        .collect_all();
        if let Some(o) = opt(&args, &["--outputFile"]) {
            out.output(cmd.path(o));
        }
        if let Some(o) = opt(&args, &["--coverageDirectory"]) {
            out.output(cmd.path(o));
        }
        let config = match opt(&args, &["-c", "--config"]) {
            Some(c) if c.trim_start().starts_with('{') => {
                out.uncertain(
                    UncertaintyKind::ParseIncomplete,
                    "jest --config with inline JSON",
                );
                out.test_run("jest", cx.repo_root);
                cx.whole_package(out, "jest inline config");
                return Recognition::Partial;
            }
            Some(c) => Some(cmd.path(c)),
            None => up_to_package(cmd, cx)
                .find_map(|d| turborepo_trace_frameworks::jest::config_in_dir(cx.fs, d)),
        };
        match config {
            Some(c) => {
                let fi = turborepo_trace_frameworks::jest::Jest.load(&c, cx.fs);
                if add_framework_inputs(cx.fs, &fi, out) {
                    Recognition::Full
                } else {
                    Recognition::Partial
                }
            }
            None => {
                // Defaults: rootDir is the cwd.
                let root = opt(&args, &["--rootDir"])
                    .map(|r| cmd.path(r))
                    .unwrap_or_else(|| cmd.cwd.clone());
                out.test_run("jest", root.clone());
                out.membership(
                    root.clone(),
                    "**/*.{js,jsx,ts,tsx,mjs,cjs,json,snap}",
                    "jest default test files",
                );
                out.input(root.join("package.json"));
                for n in turborepo_trace_frameworks::jest::Jest.config_file_names() {
                    out.input(root.join(n));
                }
                if let Some(b) = find_up(cx.fs, &root, "babel.config.js", Some(cx.repo_root)) {
                    add_code_config(&b, out);
                }
                Recognition::Full
            }
        }
    }
}

const VITEST_CONFIGS: &[&str] = &[
    "vitest.config.ts",
    "vitest.config.mts",
    "vitest.config.cts",
    "vitest.config.js",
    "vitest.config.mjs",
    "vitest.config.cjs",
    "vitest.workspace.ts",
    "vitest.workspace.js",
    "vitest.workspace.json",
    "vite.config.ts",
    "vite.config.mts",
    "vite.config.cts",
    "vite.config.js",
    "vite.config.mjs",
    "vite.config.cjs",
];

/// `vitest`.
pub struct Vitest;

impl Recognizer for Vitest {
    fn id(&self) -> &'static str {
        "vitest"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["vitest"]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("npm", "vitest");
        let args = Args::new(
            cmd,
            0,
            &[
                "-c",
                "--config",
                "-r",
                "--root",
                "--dir",
                "--project",
                "--workspace",
                "--outputFile",
                "--reporter",
                "--environment",
                "--pool",
                "--shard",
                "-t",
                "--testNamePattern",
                "--mode",
                "--coverage.reportsDirectory",
            ],
        )
        .collect_all();
        if let Some(o) = opt(&args, &["--outputFile"]) {
            out.output(cmd.path(o));
        }
        let root = opt(&args, &["-r", "--root"])
            .map(|r| cmd.path(r))
            .unwrap_or_else(|| cmd.cwd.clone());
        let config = match opt(&args, &["-c", "--config"]) {
            Some(c) => Some(cmd.path(c)),
            None => find_config(cx.fs, &root, VITEST_CONFIGS),
        };
        for n in VITEST_CONFIGS {
            out.input(root.join(n));
        }
        match config {
            Some(c) => {
                let fi = turborepo_trace_frameworks::vitest::Vitest.load(&c, cx.fs);
                let complete = add_framework_inputs(cx.fs, &fi, out);
                if let Some(d) = opt(&args, &["--dir"]) {
                    out.test_run("vitest", cmd.path(d));
                    out.membership(cmd.path(d), "**", "vitest --dir");
                }
                if complete {
                    Recognition::Full
                } else {
                    Recognition::Partial
                }
            }
            None => {
                out.test_run("vitest", root.clone());
                out.membership(
                    root,
                    "**/*.{test,spec}.{js,jsx,ts,tsx,mjs,cjs,mts,cts}",
                    "vitest default test files",
                );
                out.membership(
                    cmd.cwd.clone(),
                    "**/*.{js,jsx,ts,tsx,mjs,cjs,mts,cts,snap}",
                    "vitest default sources",
                );
                Recognition::Full
            }
        }
    }
}

/// `pytest`, `py.test`.
pub struct Pytest;

impl Recognizer for Pytest {
    fn id(&self) -> &'static str {
        "pytest"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["pytest", "py.test"]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("pypi", "pytest");
        let args = Args::new(
            cmd,
            0,
            &[
                "-c",
                "--config-file",
                "--rootdir",
                "-p",
                "--confcutdir",
                "-k",
                "-m",
                "--junitxml",
                "--junit-xml",
                "--cov",
                "--cov-report",
                "--cov-config",
                "-n",
                "--numprocesses",
                "--basetemp",
                "--ignore",
                "--deselect",
                "--durations",
                "--maxfail",
                "-o",
                "--override-ini",
                "--import-mode",
                "--tb",
                "-W",
                "--log-file",
                "--html",
            ],
        )
        .collect_all();
        for o in [
            opt(&args, &["--junitxml", "--junit-xml"]),
            opt(&args, &["--html"]),
            opt(&args, &["--log-file"]),
        ]
        .into_iter()
        .flatten()
        {
            out.output(cmd.path(o));
        }
        if let Some(c) = opt(&args, &["--cov-config"]) {
            out.config(cmd.path(c));
        }
        let config = match opt(&args, &["-c", "--config-file"]) {
            Some(c) => Some(cmd.path(c)),
            None => turborepo_trace_frameworks::pytest_config_for(
                cx.fs,
                &cmd.cwd.join("__turbotrace_probe__.py"),
            ),
        };
        // Without the pytest adapter (feature `python`), what the run reads is unknown.
        let mut complete = turborepo_trace_frameworks::PYTHON;
        if let Some(c) = &config
            && let Some(fi) = turborepo_trace_frameworks::pytest_inputs(cx.fs, c)
        {
            complete = add_framework_inputs(cx.fs, &fi, out);
        }
        for p in [
            "pytest.ini",
            "pyproject.toml",
            "tox.ini",
            "setup.cfg",
            ".pytest.ini",
        ] {
            out.input(cmd.cwd.join(p));
        }
        let pos = positionals(&args);
        if pos.is_empty() && config.is_none() {
            out.test_run("pytest", cmd.cwd.clone());
            out.membership(cmd.cwd.clone(), "**/*.py", "pytest default discovery");
        }
        for p in pos {
            let path_part = p.split("::").next().unwrap_or(p);
            let (stat, _) = crate::glob::split_static_prefix(path_part);
            out.test_run("pytest", cmd.path(stat.trim_end_matches('/')));
            if crate::glob::is_glob(path_part) {
                add_glob(cx.fs, &cmd.cwd, path_part, "pytest paths", out);
                continue;
            }
            let abs = cmd.path(path_part);
            if cx.fs.is_dir(&abs) {
                out.membership(abs, "**/*.py", "pytest paths");
            } else {
                out.entry(abs, EntryLang::Python);
            }
        }
        for plugin in crate::recognizers::util::opts(&args, &["-p"]) {
            if !plugin.starts_with("no:") {
                out.tool("pypi", plugin);
            }
        }
        let _ = cx;
        if complete {
            Recognition::Full
        } else {
            Recognition::Partial
        }
    }
}

const PLAYWRIGHT_CONFIGS: &[&str] = &[
    "playwright.config.ts",
    "playwright.config.js",
    "playwright.config.mts",
    "playwright.config.mjs",
    "playwright.config.cts",
    "playwright.config.cjs",
];

/// `playwright test`.
pub struct Playwright;

impl Recognizer for Playwright {
    fn id(&self) -> &'static str {
        "playwright"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["playwright"]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("npm", "@playwright/test");
        let args = Args::new(
            cmd,
            0,
            &[
                "-c",
                "--config",
                "--project",
                "-g",
                "--grep",
                "--output",
                "--reporter",
                "-j",
                "--workers",
                "--shard",
                "--retries",
                "--timeout",
            ],
        )
        .collect_all();
        let pos = positionals(&args);
        if pos.first() != Some(&"test") {
            // `playwright install`, `show-report`, `codegen`.
            return Recognition::Ignored;
        }
        let config = match opt(&args, &["-c", "--config"]) {
            Some(c) => Some(cmd.path(c)),
            None => find_config(cx.fs, &cmd.cwd, PLAYWRIGHT_CONFIGS),
        };
        let mut complete = true;
        match &config {
            Some(c) => {
                let fi = turborepo_trace_frameworks::playwright::Playwright.load(c, cx.fs);
                complete = add_framework_inputs(cx.fs, &fi, out);
            }
            None => {
                out.test_run("playwright", cmd.cwd.clone());
                out.membership(
                    cmd.cwd.clone(),
                    "**/*.{spec,test}.{js,ts,mjs,mts}",
                    "playwright default tests",
                );
            }
        }
        // End-to-end tests exercise the app through URLs, not imports.
        out.uncertain(
            UncertaintyKind::UnknownCommand,
            "playwright tests reach the app over HTTP",
        );
        cx.whole_package(out, "playwright tests reach the app over HTTP");
        let _ = complete;
        Recognition::Partial
    }
}

/// `go test`, also through `gotestsum`.
pub struct GoTest;

/// A command that starts `go test`.
enum GoLaunch {
    /// Written as `go test [-C <dir>] <arguments>`.
    Test(Vec<crate::spec::Word>),
    /// `gotestsum --raw-command -- <program>`: the tests are started by a
    /// program of the repository's own.
    Raw,
}

/// `-args`, `--args`: the rest of a `go test` command line goes to the test
/// binary, and names no packages.
fn is_test_binary_args(word: &str) -> bool {
    matches!(word, "-args" | "--args")
}

/// What `cmd` starts when it is a form of `go test`:
///
/// | Command | As |
/// |---|---|
/// | `go test <args>`, `go -C <dir> test <args>` | itself |
/// | `gotestsum [options]` | `go test ./...` (gotestsum's default), or the packages of `--packages` |
/// | `gotestsum [options] -- <args>` | `go test <args>`, with the packages of `--packages` |
/// | `go tool gotestsum …`, `go run gotest.tools/gotestsum[@version] …` | `gotestsum …` |
/// | `gotestsum --raw-command -- go test <args>` | `go test <args>` |
/// | `gotestsum --raw-command -- <another program>` | [`GoLaunch::Raw`] |
///
/// gotestsum puts the packages of `--packages` before `-args`: what follows
/// `-args` belongs to the test binary.
fn go_launch(cmd: &Command) -> Option<GoLaunch> {
    go_launch_of(cmd, false)
}

/// [`go_launch`]; `raw` for the command of `--raw-command`, which is read as
/// `go test` only when it is written as `go test`: a gotestsum that starts
/// another gotestsum is a program of its own, so the reading ends after one
/// step however long the command line is.
fn go_launch_of(cmd: &Command, raw: bool) -> Option<GoLaunch> {
    use crate::spec::Word;
    let lit = |words: &[&str]| words.iter().map(|w| Word::lit(*w)).collect::<Vec<_>>();
    let rebuilt = |chdir: &[Word], rest: Vec<Word>| {
        let mut argv = lit(&["go", "test"]);
        argv.extend(chdir.iter().cloned());
        argv.extend(rest);
        argv
    };
    let argv = &cmd.argv;
    let (chdir, words): (&[Word], &[Word]) = match cmd.program_name()? {
        "go" => {
            // `go -C <dir> <command>`: the directory the command runs in.
            let at = match argv.get(1).map(|w| w.text.as_str()) {
                Some("-C") if argv.len() > 3 => 3,
                Some(w) if w.starts_with("-C=") => 2,
                _ => 1,
            };
            let chdir = &argv[1..at];
            let is_gotestsum = |w: &Word| {
                let name = w.text.split('@').next().unwrap_or(&w.text);
                name.rsplit('/').next() == Some("gotestsum")
            };
            match argv.get(at).map(|w| w.text.as_str())? {
                "test" => return Some(GoLaunch::Test(rebuilt(chdir, argv[at + 1..].to_vec()))),
                "tool" | "run" if !raw && argv.get(at + 1).is_some_and(is_gotestsum) => {
                    (chdir, &argv[at + 2..])
                }
                _ => return None,
            }
        }
        "gotestsum" if !raw => (&[], &argv[1..]),
        _ => return None,
    };
    // `gotestsum [options] [-- <go test arguments>]`.
    let split = words.iter().position(|w| w.text == "--");
    let (options, args) = match split {
        Some(i) => (&words[..i], Some(&words[i + 1..])),
        None => (words, None),
    };
    if options.iter().any(|w| w.text == "--raw-command") {
        // Only a command that starts with `go` can be `go test`: no copy of another.
        let is_go = args
            .and_then(<[Word]>::first)
            .is_some_and(|w| !w.dynamic && w.text.rsplit('/').next() == Some("go"));
        if !is_go || !chdir.is_empty() {
            return Some(GoLaunch::Raw);
        }
        let sub = cmd.shifted(argv.len() - args.map_or(0, <[Word]>::len));
        return match (sub.program_name(), go_launch_of(&sub, true)) {
            (Some("go"), Some(launch @ GoLaunch::Test(_))) => Some(launch),
            _ => Some(GoLaunch::Raw),
        };
    }
    // `--packages <list>`, `--packages=<list>`: space-separated.
    let mut packages: Vec<Word> = Vec::new();
    for (i, w) in options.iter().enumerate() {
        let list = match w.text.strip_prefix("--packages=") {
            Some(list) => Some((list, w.dynamic)),
            None if w.text == "--packages" => {
                options.get(i + 1).map(|v| (v.text.as_str(), v.dynamic))
            }
            None => None,
        };
        if let Some((list, dynamic)) = list {
            packages.extend(list.split_whitespace().map(|p| Word {
                dynamic,
                ..Word::lit(p)
            }));
        }
    }
    let mut rest = args.map(<[Word]>::to_vec).unwrap_or_default();
    if args.is_none() && packages.is_empty() {
        packages = lit(&["./..."]);
    }
    let at = rest
        .iter()
        .position(|w| is_test_binary_args(&w.text))
        .unwrap_or(rest.len());
    rest.splice(at..at, packages);
    Some(GoLaunch::Test(rebuilt(chdir, rest)))
}

impl Recognizer for GoTest {
    fn id(&self) -> &'static str {
        "gotest"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["go", "gotestsum"]
    }
    fn matches(&self, cmd: &Command, _fs: &Fsx) -> bool {
        go_launch(cmd).is_some()
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("system", "go");
        let cmd = match go_launch(cmd) {
            Some(GoLaunch::Test(argv)) => Command {
                argv,
                ..cmd.clone()
            },
            Some(GoLaunch::Raw) | None => {
                // Which tests start is up to the program: the task runs whole.
                let why = "`gotestsum --raw-command` starts tests with a program of its own";
                out.runs_unknown(why);
                cx.whole_package(out, why);
                return Recognition::Partial;
            }
        };
        go_module_configs(cx.fs, &cmd.cwd, cx.repo_root, out);
        let words: Vec<&str> = cmd.args().skip(1).collect();
        let stop = words
            .iter()
            .position(|w| is_test_binary_args(w))
            .unwrap_or(words.len());
        let args = Args::new(
            &cmd,
            1,
            &[
                "-run",
                "-tags",
                "-count",
                "-timeout",
                "-p",
                "-parallel",
                "-coverprofile",
                "-cpuprofile",
                "-memprofile",
                "-bench",
                "-benchtime",
                "-covermode",
                "-coverpkg",
                "-exec",
                "-ldflags",
                "-gcflags",
                "-mod",
                "-o",
                "-skip",
                "-C",
                "-shuffle",
                "-outputdir",
                "-vet",
            ],
        )
        .collect_all();
        // What follows `-args` belongs to the test binary, so only a package the words
        // before it name counts. Indexed once: a lookup per positional, not a scan of
        // the words for each one of them.
        let package_words: HashSet<&str> = words[..stop].iter().copied().collect();
        let mut pos: Vec<&str> = positionals(&args)
            .into_iter()
            .filter(|p| package_words.contains(p))
            .collect();
        for o in [
            opt(&args, &["-coverprofile"]),
            opt(&args, &["-cpuprofile"]),
            opt(&args, &["-memprofile"]),
            opt(&args, &["-o"]),
        ]
        .into_iter()
        .flatten()
        {
            out.output(cmd.path(o));
        }
        let base = opt(&args, &["-C"])
            .map(|d| cmd.path(d))
            .unwrap_or_else(|| cmd.cwd.clone());
        // A computed package argument (`go test "$1" "$@"`) names packages the command
        // line does not say: the one of the working directory or any below it.
        let computed_values: HashSet<&str> = cmd
            .argv
            .iter()
            .filter(|w| w.dynamic)
            .map(|w| w.text.as_str())
            .collect();
        if pos.iter().any(|p| computed_values.contains(p)) {
            pos.retain(|p| !computed_values.contains(p));
            for all in [".", "./..."] {
                if !pos.contains(&all) {
                    pos.push(all);
                }
            }
        }
        if pos.is_empty() {
            pos.push(".");
        }
        // A `..` path is only known to stay inside when no word computes anything.
        let computes_a_word = words.iter().any(|w| w.contains('$'));
        let mut partial = false;
        for p in pos {
            partial |= go_package_arg(&base, p, out);
            // The tests this run executes ([`crate::runs`]): the package directories; an
            // import path could be any package of the repository.
            let run_dir = p.strip_suffix("...").unwrap_or(p).trim_end_matches('/');
            let relative = run_dir.is_empty()
                || run_dir == "."
                || run_dir.starts_with("./")
                || (run_dir.starts_with("../") && !computes_a_word);
            if relative {
                out.test_run("gotest", fsx::join(&base, run_dir));
            } else {
                out.test_run("gotest", cx.repo_root);
            }
            if let Some(dir) = p.strip_suffix("/...") {
                out.membership(fsx::join(&base, dir), "**/testdata/**", "go test testdata");
            } else if p == "." || p.starts_with("./") || p.starts_with("../") {
                out.membership(
                    fsx::join(&base, p).join("testdata"),
                    "**",
                    "go test testdata",
                );
            }
        }
        if partial {
            Recognition::Partial
        } else {
            Recognition::Full
        }
    }
}

/// `cargo test|build|check|clippy|run|bench|doc|nextest|fmt|install`.
pub struct Cargo;

impl Recognizer for Cargo {
    fn id(&self) -> &'static str {
        "cargo"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["cargo"]
    }
    fn matches(&self, cmd: &Command, _fs: &Fsx) -> bool {
        cmd.program_name() == Some("cargo")
            && matches!(
                cmd.args()
                    .find(|a| !a.starts_with('+') && !a.starts_with('-')),
                Some(
                    "test"
                        | "t"
                        | "build"
                        | "b"
                        | "check"
                        | "c"
                        | "clippy"
                        | "run"
                        | "r"
                        | "bench"
                        | "doc"
                        | "d"
                        | "nextest"
                        | "fmt"
                        | "install"
                        | "fetch"
                        | "metadata"
                        | "tree"
                        | "publish"
                        | "package"
                        | "llvm-cov"
                        | "insta"
                        | "deny"
                        | "audit"
                        | "machete"
                )
            )
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        out.tool("system", "cargo");
        let args = Args::new(
            cmd,
            0,
            &[
                "-p",
                "--package",
                "--manifest-path",
                "--target",
                "--target-dir",
                "--features",
                "-F",
                "--bin",
                "--example",
                "--test",
                "--bench",
                "-j",
                "--jobs",
                "--profile",
                "--exclude",
                "--config",
                "-Z",
                "--color",
                "--message-format",
            ],
        )
        .collect_all();
        let manifest = match opt(&args, &["--manifest-path"]) {
            Some(m) => Some(cmd.path(m)),
            None => find_up(cx.fs, &cmd.cwd, "Cargo.toml", Some(cx.repo_root)),
        };
        let Some(manifest) = manifest else {
            out.uncertain(
                UncertaintyKind::UnknownCommand,
                "cargo without a Cargo.toml",
            );
            cx.whole_package(out, "cargo without a Cargo.toml");
            return Recognition::Partial;
        };
        let crate_dir = manifest.parent().unwrap_or(&cmd.cwd).to_path_buf();
        let root = crate::sources::cargo_alias::workspace_root(cx.fs, &crate_dir, cx.repo_root)
            .unwrap_or_else(|| crate_dir.clone());
        let sub = positionals(&args).first().copied().unwrap_or("");
        if matches!(
            sub,
            "fetch" | "metadata" | "tree" | "install" | "audit" | "deny" | "machete"
        ) {
            out.config(root.join("Cargo.lock"));
            return Recognition::Ignored;
        }
        out.config(manifest.clone());
        out.config(root.join("Cargo.lock"));
        out.config(root.join("Cargo.toml"));
        for n in [
            ".cargo/config.toml",
            ".cargo/config",
            "rust-toolchain.toml",
            "rust-toolchain",
            "clippy.toml",
            ".clippy.toml",
            "rustfmt.toml",
            ".rustfmt.toml",
        ] {
            out.input(root.join(n));
        }
        // rustfmt and Clippy search past workspace boundaries. Record missing
        // candidates too: adding a nearer config changes what the tool reads.
        let inherited = match sub {
            "fmt" => Some(["rustfmt.toml", ".rustfmt.toml"]),
            "clippy" => Some(["clippy.toml", ".clippy.toml"]),
            _ => None,
        };
        if let Some(names) = inherited {
            for dir in crate_dir
                .ancestors()
                .take_while(|p| p.starts_with(cx.repo_root))
            {
                if dir != root {
                    for name in names {
                        out.input(dir.join(name));
                    }
                }
            }
        }
        out.membership(root.clone(), "**/*.rs", "cargo workspace sources");
        out.membership(root.clone(), "**/Cargo.toml", "cargo workspace manifests");
        if sub != "fmt" {
            // Build scripts and tests read arbitrary files (include_str!, fixtures).
            out.membership(
                root.clone(),
                "**/{build.rs,*.proto,*.c,*.h}",
                "cargo build inputs",
            );
            if matches!(
                sub,
                "test" | "t" | "nextest" | "bench" | "insta" | "llvm-cov"
            ) {
                // `-p <crate>` naming the crate of the manifest the command finds (a
                // task of the crate: turbo's `cargo test --package=<crate>`) starts
                // that crate's tests only.
                let packages = opts(&args, &["-p", "--package"]);
                let own = packages.len() == 1
                    && !flag(&args, &["--workspace", "--all"])
                    && cx
                        .fs
                        .read_to_string(&manifest)
                        .ok()
                        .and_then(|s| s.parse::<toml::Table>().ok())
                        .and_then(|t| Some(t.get("package")?.get("name")?.as_str()? == packages[0]))
                        .unwrap_or(false);
                out.test_run(
                    "cargo-test",
                    if own { crate_dir.clone() } else { root.clone() },
                );
                out.membership(
                    root.clone(),
                    "**/{tests,benches,fixtures,testdata,snapshots}/**",
                    "cargo test data",
                );
            }
        }
        if matches!(sub, "build" | "b" | "run" | "r" | "doc" | "d" | "package") {
            out.output(
                opt(&args, &["--target-dir"])
                    .map(|t| cmd.path(t))
                    .unwrap_or_else(|| root.join("target")),
            );
        }
        Recognition::Full
    }
}

/// `mocha`, `ava`, `tap`, `uvu`, `karma`, `cypress run`, `jasmine`, `bun
/// test`-style runners without an adapter: config files plus positional test
/// globs (default: `test/`).
pub struct GenericTest;

impl Recognizer for GenericTest {
    fn id(&self) -> &'static str {
        "test-runner"
    }
    fn programs(&self) -> &'static [&'static str] {
        &[
            "mocha",
            "ava",
            "tap",
            "uvu",
            "karma",
            "cypress",
            "jasmine",
            "tape",
            "lab",
            "node-tap",
            "wdio",
            "storybook",
            "test-storybook",
            "start-storybook",
            "build-storybook",
        ]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        let prog = cmd.program_name().unwrap_or("");
        out.tool("npm", prog);
        let args = Args::new(
            cmd,
            0,
            &[
                "-r",
                "--require",
                "--config",
                "-c",
                "--reporter",
                "-R",
                "--timeout",
                "-t",
                "--spec",
                "-s",
                "--browser",
                "-b",
                "--project",
                "-P",
                "--env",
                "-e",
                "--ignore",
                "--extension",
                "--file",
                "-g",
                "--grep",
                "--port",
                "-p",
                "-o",
                "--output-dir",
                "--config-dir",
                "--static-dir",
            ],
        )
        .collect_all();
        let configs: &[&str] = match prog {
            "mocha" => &[
                ".mocharc.js",
                ".mocharc.cjs",
                ".mocharc.json",
                ".mocharc.jsonc",
                ".mocharc.yml",
                ".mocharc.yaml",
            ],
            "ava" => &["ava.config.js", "ava.config.cjs", "ava.config.mjs"],
            "karma" => &["karma.conf.js", "karma.conf.ts", "karma.conf.cjs"],
            "cypress" => &[
                "cypress.config.ts",
                "cypress.config.js",
                "cypress.config.mjs",
                "cypress.config.cjs",
                "cypress.json",
            ],
            "tap" | "node-tap" => &[".taprc", ".taprc.yml"],
            "jasmine" => &["spec/support/jasmine.json", "jasmine.json"],
            "wdio" => &["wdio.conf.ts", "wdio.conf.js"],
            _ => &[],
        };
        for c in configs {
            let p = cmd.cwd.join(c);
            if cx.fs.is_file(&p) {
                add_code_config(&p, out);
            }
        }
        if let Some(c) = opt(&args, &["--config", "-c", "--config-dir"]) {
            let p = cmd.path(c);
            if cx.fs.is_dir(&p) {
                out.membership(p, "**", format!("{prog} config dir"));
            } else {
                add_code_config(&p, out);
            }
        }
        for r in crate::recognizers::util::opts(&args, &["-r", "--require", "--file"]) {
            if r.starts_with('.') || r.starts_with('/') {
                out.entry(resolve_js_file(cx.fs, &cmd.cwd, r), EntryLang::Js);
            } else {
                out.tool("npm", package_name(r));
            }
        }
        if let Some(o) = opt(&args, &["-o", "--output-dir"]) {
            out.output(cmd.path(o));
        }
        let mut pos: Vec<&str> = positionals(&args);
        if prog == "cypress" || prog == "storybook" {
            if prog == "storybook" && pos.first() == Some(&"build") {
                out.output(cmd.path("storybook-static"));
            }
            pos.retain(|p| !matches!(*p, "run" | "open" | "dev" | "build" | "component" | "e2e"));
        }
        pos.extend(crate::recognizers::util::opts(&args, &["--spec", "-s"]));
        if !prog.contains("storybook") || prog == "test-storybook" {
            out.test_run(prog, cmd.cwd.clone());
        }
        if pos.is_empty() {
            match prog {
                "cypress" => out.membership(cmd.cwd.join("cypress"), "**", "cypress default dir"),
                "storybook" | "start-storybook" | "build-storybook" | "test-storybook" => {
                    out.membership(cmd.cwd.join(".storybook"), "**", "storybook config");
                    cx.whole_package(out, "storybook stories");
                }
                _ => {
                    out.membership(
                        cmd.cwd.join("test"),
                        "**",
                        format!("{prog} default test dir"),
                    );
                    out.membership(
                        cmd.cwd.join("spec"),
                        "**",
                        format!("{prog} default test dir"),
                    );
                }
            }
        }
        for p in pos {
            if crate::glob::is_glob(p) {
                add_glob(cx.fs, &cmd.cwd, p, &format!("{prog} test files"), out);
            } else {
                let abs = cmd.path(p);
                if cx.fs.is_dir(&abs) {
                    out.membership(abs, "**", format!("{prog} test files"));
                } else {
                    out.entry(abs.clone(), EntryLang::of(&abs));
                }
            }
        }
        Recognition::Full
    }
}

/// `c8 …`, `nyc …`, `istanbul cover …`: coverage wrappers around another
/// command.
pub struct Coverage;

/// The base name of the program at `index` in `cmd`'s arguments (`c8` for
/// `./node_modules/.bin/c8`), empty when there is no word there.
fn program_at(cmd: &Command, index: usize) -> &str {
    cmd.argv
        .get(index)
        .map_or("", |w| w.text.rsplit('/').next().unwrap_or_default())
}

/// Where the command a coverage wrapper wraps starts, relative to the wrapper
/// at `start`, or `None` when it runs none (`c8 report`, `nyc
/// check-coverage`).
fn wrapped_index(cmd: &Command, start: usize) -> Option<usize> {
    // Skip options (values attached with `=` or known value options).
    const VALUE: &[&str] = &[
        "-r",
        "--reporter",
        "--reports-dir",
        "-o",
        "--temp-directory",
        "--include",
        "-n",
        "--exclude",
        "-x",
        "--extension",
        "-e",
        "--src",
        "--report-dir",
        "--cwd",
        "--check-coverage",
        "--lines",
        "--branches",
        "--functions",
        "--statements",
    ];
    let skip = if program_at(cmd, start) == "istanbul"
        && cmd.argv.get(start + 1).is_some_and(|w| w.text == "cover")
    {
        start + 1
    } else {
        start
    };
    let mut args = Args::new(cmd, skip, VALUE);
    while let Some(arg) = args.next_word_arg() {
        let (at, word) = match arg {
            WordArg::Opt { .. } => continue,
            WordArg::Pos { at, word } => (at, word),
        };
        let w = word.text.as_str();
        if w == "-" && !args.after_double_dash() {
            continue;
        }
        return match w {
            "report" | "check-coverage" | "merge" | "instrument" => None,
            _ => Some(at - start),
        };
    }
    None
}

impl Recognizer for Coverage {
    fn id(&self) -> &'static str {
        "coverage"
    }
    fn programs(&self) -> &'static [&'static str] {
        &["c8", "nyc", "istanbul"]
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        // `c8 c8 jest` is one command line, not a nesting: the chain is unwrapped
        // by moving along `cmd`'s own words, so one wrapper costs nothing and no
        // level keeps a copy of the remaining arguments. [`MAX_DEPTH`] already
        // holds this recognizer's own level, which is the first wrapper's, so each
        // further wrapper consumed is one more level; past the bound the chain is
        // an uncertainty.
        let mut start = 0;
        let mut wrappers = 0;
        loop {
            let prog = program_at(cmd, start);
            out.tool("npm", prog);
            for n in [".c8rc", ".c8rc.json", ".nycrc", ".nycrc.json", ".nycrc.yml"] {
                out.input(cmd.cwd.join(n));
            }
            let Some(i) = wrapped_index(cmd, start) else {
                return Recognition::Ignored;
            };
            out.output(cmd.cwd.join("coverage"));
            out.output(cmd.cwd.join(".nyc_output"));
            start += i;
            wrappers += 1;
            let inner_depth = cx.depth + wrappers - 1;
            if inner_depth >= MAX_DEPTH {
                out.uncertain(
                    UncertaintyKind::UnknownCommand,
                    format!("`{}` nested too deeply", cmd.text.trim()),
                );
                return Recognition::Partial;
            }
            if self.programs().contains(&program_at(cmd, start)) {
                continue;
            }
            let deeper = RecognizeCx {
                depth: inner_depth,
                ..*cx
            };
            return registry()
                .recognize(&cmd.shifted(start), &deeper, out)
                .recognition;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use turborepo_trace_frameworks::{FrameworkInputs, Project, TestDiscovery};

    use super::add_framework_inputs;
    use crate::spec::{TaskSpec, TestRun};

    /// A Jest config the adapter accepts (its project budget is 1,024) still
    /// runs the project past this slice. That project must stay a run: a
    /// change to the invoking job selects the tests the job runs, and an
    /// uncertainty alone does not.
    #[test]
    fn a_project_past_the_expansion_cap_stays_a_run() {
        let mut projects = Vec::new();
        for i in 0..257 {
            let dir = PathBuf::from(format!("/repo/proj-{i}"));
            projects.push(Project {
                name: format!("p{i}"),
                root_dir: dir.clone(),
                discovery: TestDiscovery {
                    roots: vec![dir],
                    ..TestDiscovery::default()
                },
                ..Project::default()
            });
        }
        let fi = FrameworkInputs {
            framework: "jest",
            projects,
            ..FrameworkInputs::default()
        };
        let mut spec = TaskSpec::default();
        add_framework_inputs(crate::test_fs(), &fi, &mut spec);
        let omitted = PathBuf::from("/repo/proj-256");
        assert!(
            spec.runs.iter().any(|r| matches!(
                r,
                TestRun::Tests { framework, dir } if framework == "jest" && dir == &omitted
            )),
            "project 257 must remain a run, not only an input"
        );
    }
}
