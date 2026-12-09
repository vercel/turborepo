//! Static wrapper detection for first-party binaries: does a bin run a known
//! tool?
//!
//! Many first-party binaries wrap a tool (`jest-ci` runs jest with a CI
//! reporter, `tsc-emit` runs tsc). A cheap lexical scan of the bin
//! entry and its first-party relative imports (inside the bin's package, at
//! most [`MAX_FILES`] files) collects string literals with the code just before
//! them, and decides:
//!
//! | Evidence | Strength |
//! |---|---|
//! | a tool name as the program of a spawn-like call: `spawn('jest', …)`, `execa('vitest', args)`, `execSync('npx tsc -p x')` | strong |
//! | a tool package's CLI entry loaded or resolved: `require('jest').run(…)`, `require.resolve('jest/bin/jest')`, `import { startVitest } from 'vitest/node'` (library use such as `require('esbuild').build(…)` does not count) | strong |
//! | a bare tool-name literal (`runner: 'jest'`) while some scanned file launches processes (`child_process`, `execa`, `cross-spawn`, `spawn(`) | weak |
//!
//! Tiers, first non-empty wins: strong in the entry file, weak in the entry
//! file, strong in the rest of the closure, weak in the rest. A tier with
//! several tools forwards to each (at most 3). A "tool" is a program some
//! registered recognizer handles, minus package managers, script runners
//! (`node`, `tsx`: their first argument would be the bin's argument), file
//! utilities and words too generic to be evidence.
//!
//! The same scan flags reads relative to the working directory
//! (`process.cwd()`, `INIT_CWD`, `path.resolve('<literal>')`), which the caller
//! covers with a membership.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use turborepo_trace_frameworks::fsx;

use crate::{
    recognizers::{run::package_name, util::resolve_js_file},
    registry::{WRAPPERS, registry},
};

/// Files scanned per bin.
pub const MAX_FILES: usize = 12;
/// Bytes scanned per file.
const MAX_BYTES: usize = 512 * 1024;

/// What the scan found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// Tools the bin runs (registry program names), in tier order.
    pub tools: Vec<&'static str>,
    /// Whether the evidence was only weak.
    pub weak: bool,
    /// Whether some scanned file reads paths relative to the cwd.
    pub cwd: bool,
    /// The files scanned (entry first).
    pub files: Vec<PathBuf>,
    /// Whether the bin's package has more files than were read (the entry
    /// imports more than [`MAX_FILES`]): what the bin runs is then not known
    /// from its sources.
    pub capped: bool,
    /// Whether the entry file forwards its arguments to the program named by
    /// the first one ([`super::forward`]).
    pub forwards: bool,
    /// The files of the bin's package that a scanned file names by a path it
    /// builds from its own location and does not import
    /// (`path.join(__dirname, "reporter.js")`, `require.resolve("./pre.js")`,
    /// `` `${__dirname}/pre.js` ``), with the files of the package that those
    /// import or name in turn. A bin hands such a file to what it starts (a
    /// reporter, a preloaded module): it is part of how the task runs.
    pub named: Vec<PathBuf>,
}

/// Named files followed per bin ([`Scan::named`]). A bin that names more is
/// one whose sources are not all read ([`Scan::capped`]).
const MAX_NAMED: usize = 64;

/// What stands in front of a literal that is joined to the location of its
/// file (`path.join(__dirname, "x")`).
const OWN_LOCATION: [&str; 3] = ["__dirname,", "import.meta.dirname,", "import.meta.url"];

/// A string literal with the code right before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lit {
    /// Value (escapes kept as written; templates with `${}` are skipped).
    pub value: String,
    /// Up to 48 bytes of code before the literal, trailing whitespace removed.
    pub ctx: String,
    /// Up to 16 bytes of source after the literal, whitespace removed.
    pub after: String,
}

/// A lexed JS file: literals, plus the code with comments and string contents
/// removed.
#[derive(Clone, Debug, Default)]
pub struct Lexed {
    /// String literals.
    pub lits: Vec<Lit>,
    /// Code without comments; literals replaced by `""`.
    pub code: String,
    /// The string literals inside the expressions of templates
    /// (`` `--x=${require.resolve("./y.js")}` ``): read only for the files a
    /// bin names ([`Scan::named`]), and no evidence of a tool.
    pub inner: Vec<Lit>,
}

/// Templates inside the expressions of templates are read this deep. The
/// text of a deeper expression is read without its templates: its quoted
/// literals are still found.
const MAX_TEMPLATE_DEPTH: usize = 16;

/// Lexes JS/TS source well enough for literal scanning (no regex-literal
/// detection).
pub fn lex(src: &str) -> Lexed {
    lex_expression(src, 0)
}

/// [`lex`], for the text `depth` template expressions deep.
fn lex_expression(src: &str, depth: usize) -> Lexed {
    let b = src.as_bytes();
    let mut out = Lexed::default();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        if matches!(c, b'\'' | b'"') || (c == b'`' && depth < MAX_TEMPLATE_DEPTH) {
            let start = i + 1;
            let mut j = start;
            let mut interp = false;
            while j < b.len() && b[j] != c {
                if b[j] == b'\\' {
                    j += 1;
                } else if c == b'`' && b[j] == b'$' && b.get(j + 1) == Some(&b'{') {
                    interp = true;
                } else if c != b'`' && b[j] == b'\n' {
                    break;
                }
                j += 1;
            }
            let end = j.min(b.len());
            if interp {
                // `${__dirname}/x`: the path `./x` from the file's directory.
                let text = &src[start..end];
                for marker in ["${__dirname}/", "${import.meta.dirname}/"] {
                    for (at, _) in text.match_indices(marker) {
                        let rest = &text[at + marker.len()..];
                        let stop = rest
                            .find(|c: char| c.is_whitespace() || "$\"',`".contains(c))
                            .unwrap_or(rest.len());
                        if stop > 0 {
                            out.inner.push(Lit {
                                value: format!("./{}", &rest[..stop]),
                                ctx: "__dirname,".to_string(),
                                after: String::new(),
                            });
                        }
                    }
                }
                // The literals of its expressions.
                let mut from = 0;
                while let Some(open) = text[from..].find("${").map(|at| from + at + 2) {
                    let mut depth = 1usize;
                    let close = text[open..]
                        .char_indices()
                        .find(|(_, c)| {
                            match c {
                                '{' => depth += 1,
                                '}' => depth -= 1,
                                _ => {}
                            }
                            depth == 0
                        })
                        .map_or(text.len(), |(at, _)| open + at);
                    let expression = lex_expression(&text[open..close], depth + 1);
                    out.inner.extend(expression.lits);
                    out.inner.extend(expression.inner);
                    from = close;
                }
            }
            if !interp {
                let ctx_start = out.code.len().saturating_sub(48);
                let mut cs = ctx_start;
                while !out.code.is_char_boundary(cs) {
                    cs += 1;
                }
                let after: String = src
                    .get(end + 1..)
                    .unwrap_or("")
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .take(16)
                    .collect();
                out.lits.push(Lit {
                    value: src[start..end].to_string(),
                    ctx: out.code[cs..].trim_end().to_string(),
                    after,
                });
            }
            out.code.push_str("\"\"");
            i = end + 1;
            continue;
        }
        // Copy one UTF-8 char.
        let len = utf8_len(c);
        let e = (i + len).min(b.len());
        out.code.push_str(&src[i..e]);
        i = e;
    }
    out
}

fn utf8_len(c: u8) -> usize {
    match c {
        0xF0..=0xFF => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    }
}

/// Programs that count as tools (see the module docs).
pub fn tools() -> &'static BTreeSet<&'static str> {
    static T: OnceLock<BTreeSet<&'static str>> = OnceLock::new();
    T.get_or_init(|| {
        const DENY: &[&str] = &[
            "node", "nodejs", "bun", "deno", "npm", "pnpm", "yarn", "npx", "pnpx", "bunx",
            "corepack", "python", "python3", "python2", "py", "pypy3", "go", "cargo", "sh", "bash",
            "zsh", "git", "make", "docker", "turbo", "nx", "lerna", "standard", "tap", "lab",
            "tape", "xo", "uvu", "test", "build", "run", "start", "dev", "lint",
        ];
        let mut deny: BTreeSet<&str> = DENY.iter().copied().collect();
        deny.extend(WRAPPERS.iter().copied());
        for r in crate::recognizers::run::recognizers()
            .into_iter()
            .chain(crate::recognizers::fs::recognizers())
        {
            deny.extend(r.programs().iter().copied());
        }
        registry()
            .recognizers()
            .iter()
            .flat_map(|r| r.programs().iter().copied())
            .filter(|p| !deny.contains(p))
            .collect()
    })
}

/// The tool a loaded package provides (`typescript` → `tsc`, `@playwright/test`
/// → `playwright`), if any.
pub fn tool_of_package(pkg: &str) -> Option<&'static str> {
    let mapped = match pkg {
        "typescript" | "@typescript/native-preview" => "tsc",
        p if p.starts_with("@typescript/typescript") => "tsc",
        "@playwright/test" | "playwright" | "playwright-core" => "playwright",
        "jest-cli" | "@jest/core" => "jest",
        "@biomejs/biome" => "biome",
        "webpack-cli" => "webpack",
        "@rspack/cli" | "@rspack/core" => "rspack",
        "@graphql-codegen/cli" => "graphql-codegen",
        "@storybook/cli" => "storybook",
        p => p,
    };
    tools().get(mapped).copied()
}

/// The tool a command string runs (`'jest'`, `'npx tsc -p x'`, `'pnpm exec
/// vitest run'`).
fn tool_of_command(s: &str) -> Option<&'static str> {
    let prog = s.split_whitespace().find(|w| {
        !matches!(
            *w,
            "npx" | "pnpx" | "bunx" | "pnpm" | "yarn" | "exec" | "bun" | "x"
        )
    })?;
    let prog = prog.rsplit('/').next().unwrap_or(prog);
    tools().get(prog).copied()
}

const SPAWN_FNS: &[&str] = &[
    "spawn(",
    "spawnSync(",
    "exec(",
    "execSync(",
    "execFile(",
    "execFileSync(",
    "fork(",
    "execa(",
    "execaSync(",
    "execaCommand(",
    "execaCommandSync(",
    "crossSpawn(",
    "Bun.spawn(",
    "Bun.spawnSync(",
    "$(",
];

/// Programmatic CLI entry points of tool packages.
const CLI_APIS: &[&str] = &["runCLI(", "startVitest(", "createVitest("];

const LOADERS: &[&str] = &[
    "require(",
    "require.resolve(",
    "import.meta.resolve(",
    "import(",
    "from",
    "import",
];

/// Whether `ctx` (code before a literal) ends with one of `words`, at a token
/// boundary.
fn ends_with_any(ctx: &str, words: &[&str]) -> bool {
    words.iter().any(|w| {
        ctx.strip_suffix(w).is_some_and(|before| {
            !before
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$')
                || w.starts_with('.')
                || w.starts_with('$')
        })
    })
}

/// Tools found in one lexed file: (strong, weak).
fn file_tools(lx: &Lexed) -> (Vec<&'static str>, Vec<&'static str>) {
    let mut strong = Vec::new();
    let mut weak = Vec::new();
    for l in &lx.lits {
        let in_spawn = ends_with_any(&l.ctx, SPAWN_FNS);
        let in_loader = ends_with_any(&l.ctx, LOADERS);
        if in_spawn {
            if let Some(t) = tool_of_command(&l.value) {
                strong.push(t);
            }
        } else if in_loader {
            if l.value.starts_with('.') || l.value.starts_with('/') {
                continue;
            }
            let pkg = package_name(&l.value);
            let Some(t) = tool_of_package(pkg) else {
                continue;
            };
            // Only a CLI entry counts, not library use (`require('esbuild').build(…)`).
            let resolve = l.ctx.ends_with("resolve(");
            let sub = &l.value[pkg.len()..];
            let cli_path = sub.contains("/bin")
                || sub.contains("cli")
                || sub.trim_start_matches('/').starts_with(t);
            let cli_call =
                l.after.starts_with(").run(") || CLI_APIS.iter().any(|a| lx.code.contains(a));
            if (resolve && cli_path) || (!resolve && (cli_path || cli_call)) {
                strong.push(t);
            }
        } else if let Some(t) = tools().get(l.value.as_str()) {
            weak.push(*t);
        }
    }
    (strong, weak)
}

/// Whether a lexed file launches processes.
fn launches(lx: &Lexed) -> bool {
    lx.lits.iter().any(|l| {
        ends_with_any(&l.ctx, LOADERS)
            && matches!(
                l.value.as_str(),
                "child_process" | "node:child_process" | "execa" | "cross-spawn" | "zx" | "zx/core"
            )
    }) || [
        "spawn(",
        "spawnSync(",
        "execSync(",
        "execFileSync(",
        "execa(",
        "Bun.spawn",
    ]
    .iter()
    .any(|s| lx.code.contains(s))
}

/// Whether a lexed file reads relative to the cwd.
fn reads_cwd(lx: &Lexed) -> bool {
    lx.code.contains("process.cwd")
        || lx.code.contains("INIT_CWD")
        || lx.lits.iter().any(|l| {
            l.ctx.ends_with("resolve(")
                && !l.ctx.ends_with("require.resolve(")
                && !l.ctx.ends_with("meta.resolve(")
        })
}

/// Relative imports of a lexed file, resolved against `dir`.
fn relative_imports(lx: &Lexed, dir: &Path) -> Vec<PathBuf> {
    lx.lits
        .iter()
        .filter(|l| {
            (l.value.starts_with("./") || l.value.starts_with("../"))
                && ends_with_any(&l.ctx, &["require(", "import(", "from", "import"])
        })
        .map(|l| resolve_js_file(dir, &l.value))
        .collect()
}

/// The files that a lexed file in `dir` names by a path from its own
/// location: a literal handed to `require.resolve` or `import.meta.resolve`
/// that is a relative path, and the literals joined to `__dirname` (each
/// literal that follows the first with a comma is one more part of the
/// path). Only a file that is there counts.
fn named_files(lx: &Lexed, dir: &Path) -> Vec<PathBuf> {
    let mut out = named_by(&lx.lits, dir);
    out.extend(named_by(&lx.inner, dir));
    out
}

fn named_by(lits: &[Lit], dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lits.len() {
        let l = &lits[i];
        i += 1;
        let relative = l.value.starts_with("./") || l.value.starts_with("../");
        let mut path = if relative && ends_with_any(&l.ctx, &["require.resolve(", "meta.resolve("])
        {
            dir.join(&l.value)
        } else if OWN_LOCATION.iter().any(|w| l.ctx.ends_with(w))
            || (relative && ends_with_any(&l.ctx, &["new URL("]))
        {
            let mut path = dir.join(&l.value);
            while let Some(next) = lits.get(i).filter(|n| n.ctx.ends_with("\"\",")) {
                path.push(&next.value);
                i += 1;
            }
            path
        } else {
            continue;
        };
        path = normal(&path);
        if fsx::is_file(&path) {
            out.push(path);
        }
    }
    out
}

/// `path` without its `.` and `..` components.
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

fn dedup(v: Vec<&'static str>) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for t in v {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out.truncate(3);
    out
}

/// Scans the bin `entry` and its relative imports inside `pkg_dir`.
pub fn scan(entry: &Path, pkg_dir: &Path) -> Scan {
    let mut s = Scan::default();
    let mut todo = vec![entry.to_path_buf()];
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let (mut entry_strong, mut entry_weak) = (Vec::new(), Vec::new());
    let (mut rest_strong, mut rest_weak) = (Vec::new(), Vec::new());
    let mut launch = false;
    let mut named: Vec<PathBuf> = Vec::new();
    while let Some(f) = todo.pop() {
        if !seen.insert(f.clone()) {
            continue;
        }
        if s.files.len() >= MAX_FILES {
            s.capped |= f.starts_with(pkg_dir) && fsx::is_file(&f);
            continue;
        }
        if !f.starts_with(pkg_dir) || !fsx::is_file(&f) {
            continue;
        }
        let Ok(bytes) = fsx::read(&f) else { continue };
        let src = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_BYTES)]);
        let lx = lex(&src);
        let (st, wk) = file_tools(&lx);
        if s.files.is_empty() {
            entry_strong = st;
            entry_weak = wk;
            s.forwards = super::forward::forwards(&lx);
        } else {
            rest_strong.extend(st);
            rest_weak.extend(wk);
        }
        launch |= launches(&lx);
        s.cwd |= reads_cwd(&lx);
        let dir = f.parent().unwrap_or(pkg_dir).to_path_buf();
        s.files.push(f);
        named.extend(named_files(&lx, &dir));
        let mut next = relative_imports(&lx, &dir);
        next.reverse();
        todo.extend(next);
    }
    // The files that the scanned ones name, with what those import and name:
    // they say nothing of the tools the bin runs.
    while let Some(f) = named.pop() {
        if !f.starts_with(pkg_dir) || !fsx::is_file(&f) || !seen.insert(f.clone()) {
            continue;
        }
        if s.named.len() >= MAX_NAMED {
            s.capped = true;
            break;
        }
        if matches!(
            f.extension().and_then(|e| e.to_str()),
            Some("js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx")
        ) && let Ok(bytes) = fsx::read(&f)
        {
            let src = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_BYTES)]);
            let lx = lex(&src);
            let dir = f.parent().unwrap_or(pkg_dir).to_path_buf();
            named.extend(named_files(&lx, &dir));
            named.extend(relative_imports(&lx, &dir));
        }
        s.named.push(f);
    }
    s.named.sort();
    let tiers: [(Vec<&'static str>, bool); 4] = [
        (entry_strong, false),
        (if launch { entry_weak } else { Vec::new() }, true),
        (rest_strong, false),
        (if launch { rest_weak } else { Vec::new() }, true),
    ];
    for (t, weak) in tiers {
        if !t.is_empty() {
            s.tools = dedup(t);
            s.weak = weak;
            break;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_files_a_bin_names_by_a_path_from_its_own_location() {
        let dir = std::env::temp_dir().join(format!("tt-bin-named-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = std::fs::canonicalize(&dir).unwrap();
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "tool/bin/run.js",
            "const path = require('node:path');\nconst { spawnSync } = \
             require('node:child_process');\nconst { flags } = require('../src/flags.js');\nconst \
             reporter = path.join(__dirname, '..', 'reporters', 'summary.js');\nconst processor = \
             `--testResultsProcessor=${require.resolve('../support/results.js')}`;\nprocess.env.\
             NODE_OPTIONS = `--require ${__dirname}/../support/pre.js`;\nconst missing = \
             path.join(__dirname, 'missing.js');\nconst outside = path.resolve(__dirname, \
             '../../other/file.js');\nconst word = 'support/unused.js';\nspawnSync('jest', \
             [`--reporters=${reporter}`, ...flags]);\n",
        );
        write("tool/src/flags.js", "module.exports = { flags: [] };\n");
        write(
            "tool/reporters/summary.js",
            "const { format } = require('./format.js');\nconst data = \
             require.resolve('./data.json');\n",
        );
        write("tool/reporters/format.js", "module.exports = {};\n");
        write("tool/reporters/data.json", "{}\n");
        write("tool/support/pre.js", "\n");
        write("tool/support/results.js", "\n");
        write("tool/support/unused.js", "\n");
        write("other/file.js", "\n");
        let scan = scan(&root.join("tool/bin/run.js"), &root.join("tool"));
        let rel = |files: &[PathBuf]| -> Vec<String> {
            files
                .iter()
                .map(|f| f.strip_prefix(&root).unwrap().to_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(rel(&scan.files), ["tool/bin/run.js", "tool/src/flags.js"]);
        assert_eq!(
            rel(&scan.named),
            [
                "tool/reporters/data.json",
                "tool/reporters/format.js",
                "tool/reporters/summary.js",
                "tool/support/pre.js",
                "tool/support/results.js",
            ]
        );
        assert_eq!(scan.tools, ["jest"]);
        assert!(!scan.capped);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lexer() {
        let lx = lex("// 'no'\nconst a = require('./x'); /* \"no\" */ spawn(`jest`, [`${y}`]);");
        let v: Vec<(&str, &str)> = lx
            .lits
            .iter()
            .map(|l| (l.value.as_str(), l.ctx.as_str()))
            .collect();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].0, "./x");
        assert!(v[0].1.ends_with("require("));
        assert_eq!(v[1].0, "jest");
        assert!(v[1].1.ends_with("spawn("));
        assert!(!lx.code.contains("no"));
    }

    #[test]
    fn templates_nested_without_end_are_read_to_a_depth() {
        // Each escaped backtick opens a template in the expression around
        // it: as deep as the text is long.
        let mut src = "`".to_owned();
        src.push_str(&"${\\`".repeat(50_000));
        src.push_str("require('./deep.js')");
        let lx = lex(&src);
        // The quoted literal below the depth that is read is still found.
        assert!(lx.inner.iter().any(|l| l.value == "./deep.js"));
        // A few levels deep, as before.
        let lx = lex("spawn(`a ${f(\\`b ${g('./c.js')}\\`)}`)");
        assert!(lx.inner.iter().any(|l| l.value == "./c.js"));
    }

    #[test]
    fn evidence() {
        let lx = lex(
            "const { spawn } = require('child_process'); spawn('jest', process.argv.slice(2));"
        );
        assert_eq!(file_tools(&lx).0, ["jest"]);
        assert!(launches(&lx));
        let lx = lex(
            "require('jest').run(); require.resolve('vitest/vitest.mjs'); \
             require.resolve('@playwright/test/cli')",
        );
        assert_eq!(file_tools(&lx).0, ["jest", "vitest", "playwright"]);
        // Library use is not a CLI wrapper.
        let lx = lex("const esbuild = require('esbuild'); esbuild.build({}); import('typescript')");
        assert_eq!(file_tools(&lx), (vec![], vec![]));
        let lx = lex("import { startVitest } from 'vitest/node'; await startVitest('test', argv)");
        assert_eq!(file_tools(&lx).0, ["vitest"]);
        let lx = lex("run({ runner: 'jest', name: 'unit' })");
        assert_eq!(file_tools(&lx), (vec![], vec!["jest"]));
        assert!(!launches(&lx));
        let lx = lex("execSync('pnpm exec vitest run')");
        assert_eq!(file_tools(&lx).0, ["vitest"]);
        // Script runners and package managers are not tools.
        let lx = lex("spawn('node', [x]); spawn('pnpm', ['exec', r]); x.exec('tsx')");
        assert_eq!(file_tools(&lx).0, Vec::<&str>::new());
    }

    #[test]
    fn cwd_reads() {
        assert!(reads_cwd(&lex(
            "fs.readFileSync(path.join(process.cwd(), 'a'))"
        )));
        assert!(reads_cwd(&lex("path.resolve('openapi.json')")));
        assert!(!reads_cwd(&lex("require.resolve('reporter/register')")));
        assert!(!reads_cwd(&lex("path.resolve(__dirname, 'a')")));
    }
}
