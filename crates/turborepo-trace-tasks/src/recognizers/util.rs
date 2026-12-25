//! Helpers shared by recognizers (also usable by other modules' recognizers).

use std::path::{Path, PathBuf};

use turborepo_trace_core::{Fsx, UncertaintyKind, fsx};
use turborepo_trace_frameworks::jsconfig;
use turborepo_trace_lang_js::extract::config::ConfigVal;

use crate::spec::{Command, EntryLang, Membership, TaskSpec};

/// Simple argv option scanner: knows which options take a value.
pub struct Args<'a> {
    words: Vec<&'a str>,
    i: usize,
    with_value: &'a [&'a str],
}

/// One scanned item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Arg<'a> {
    /// `--name value`, `--name=value`, `-n value`, `-nvalue` is not split. The
    /// name keeps its dashes.
    Opt(&'a str, Option<&'a str>),
    /// A positional argument (everything after `--` is positional too).
    Pos(&'a str),
}

impl<'a> Args<'a> {
    /// Scans the arguments of `cmd` from index `skip` (0 = first argument after
    /// the program). `with_value` lists options that take a separate value
    /// (`-p`, `--config`).
    pub fn new(cmd: &'a Command, skip: usize, with_value: &'a [&'a str]) -> Args<'a> {
        Args {
            words: cmd.args().skip(skip).collect(),
            i: 0,
            with_value,
        }
    }

    /// All items.
    pub fn collect_all(mut self) -> Vec<Arg<'a>> {
        let mut out = Vec::new();
        let mut rest = false;
        while let Some(w) = self.words.get(self.i).copied() {
            self.i += 1;
            if rest {
                out.push(Arg::Pos(w));
                continue;
            }
            if w == "--" {
                rest = true;
                continue;
            }
            if w.starts_with('-') && w.len() > 1 {
                if let Some((n, v)) = w.split_once('=') {
                    out.push(Arg::Opt(n, Some(v)));
                } else if self.with_value.contains(&w) {
                    let v = self.words.get(self.i).copied();
                    self.i += 1;
                    out.push(Arg::Opt(w, v));
                } else {
                    out.push(Arg::Opt(w, None));
                }
            } else {
                out.push(Arg::Pos(w));
            }
        }
        out
    }
}

/// The value of option `names` (first occurrence) among `args`.
pub fn opt<'a>(args: &[Arg<'a>], names: &[&str]) -> Option<&'a str> {
    args.iter().find_map(|a| match a {
        Arg::Opt(n, v) if names.contains(n) => *v,
        _ => None,
    })
}

/// Every value of option `names`.
pub fn opts<'a>(args: &[Arg<'a>], names: &[&str]) -> Vec<&'a str> {
    args.iter()
        .filter_map(|a| match a {
            Arg::Opt(n, v) if names.contains(n) => *v,
            _ => None,
        })
        .collect()
}

/// Whether flag `names` is present.
pub fn flag(args: &[Arg<'_>], names: &[&str]) -> bool {
    args.iter()
        .any(|a| matches!(a, Arg::Opt(n, _) if names.contains(n)))
}

/// Positional arguments.
pub fn positionals<'a>(args: &[Arg<'a>]) -> Vec<&'a str> {
    args.iter()
        .filter_map(|a| match a {
            Arg::Pos(p) => Some(*p),
            _ => None,
        })
        .collect()
}

/// Adds a path argument as an input: a glob becomes a membership of the cwd, a
/// directory a `**` membership, anything else (existing or not) an input file.
pub fn add_path_input(fs: &Fsx, cmd: &Command, arg: &str, reason: &str, out: &mut TaskSpec) {
    if arg.contains('$') || arg.contains('`') {
        // A computed path: the registry adds the package directory for dynamic words.
        return;
    }
    if crate::glob::is_glob(arg) {
        add_glob(fs, &cmd.cwd, arg, reason, out);
        return;
    }
    let p = cmd.path(arg);
    if out.written.contains(&p) {
        // An absolute path the command writes out: not looked up where it lands on this
        // machine. A directory that it may name inside the repository is a membership,
        // like a directory inside; the files it may name are the input's readings.
        for (dir, _) in fs.readings(&p) {
            if fs.is_dir(&dir) {
                out.membership(dir, "**", reason);
            }
        }
        out.input(p);
    } else if fs.is_dir(&p) {
        out.membership(p, "**", reason);
    } else {
        out.input(p);
    }
}

/// Excluding globs one task keeps across its memberships. A negation is
/// copied into every membership of a directory that contains it, and both
/// lists come from the analyzed command or config, so N glob arguments and N
/// negations ask for N² globs from a few KiB of input. Real commands keep a
/// few dozen pairs at most.
const MAX_TASK_EXCLUDES: usize = 4096;

/// The exclusions the task may still keep, counting the ones its memberships
/// already hold. Counting stops once the budget is gone, so a spent task is
/// not walked in full again.
fn excludes_left(out: &TaskSpec) -> usize {
    let mut kept = 0;
    for m in &out.memberships {
        kept += m.exclude.len();
        if kept >= MAX_TASK_EXCLUDES {
            return 0;
        }
    }
    MAX_TASK_EXCLUDES - kept
}

/// Adds a glob (relative to `base`, or absolute) as a membership rooted at its
/// static prefix. A leading `!` adds an exclude to every membership whose
/// directory contains it instead, up to [`MAX_TASK_EXCLUDES`].
pub fn add_glob(fs: &Fsx, base: &Path, pattern: &str, reason: &str, out: &mut TaskSpec) {
    if let Some(neg) = pattern.strip_prefix('!') {
        let (prefix, rest) = crate::glob::split_static_prefix(neg);
        let dir = fsx::join(base, prefix);
        // Exclude from every membership whose dir contains it. Past the budget a
        // negation is dropped: its memberships then cover files the command does
        // not read as well, and cover nothing less.
        let mut left = excludes_left(out);
        if left == 0 {
            // The negation that spent the budget recorded why.
            return;
        }
        for m in out
            .memberships
            .iter_mut()
            .filter(|m| dir.starts_with(&m.dir))
        {
            let rel = dir.strip_prefix(&m.dir).unwrap_or(Path::new(""));
            let rel = rel.to_string_lossy();
            let pat = match (rel.is_empty(), rest.is_empty()) {
                (true, _) => rest.to_string(),
                (false, true) => rel.to_string(),
                (false, false) => format!("{rel}/{rest}"),
            };
            if !pat.is_empty() {
                if left == 0 {
                    break;
                }
                left -= 1;
                m.exclude.push(pat);
            }
        }
        if left == 0 {
            out.uncertain(
                UncertaintyKind::PatternTooBroad,
                format!(
                    "more than {MAX_TASK_EXCLUDES} exclusions in this task; the memberships keep \
                     no further exclusions, so files the command does not read are inputs too"
                ),
            );
        }
        return;
    }
    let (prefix, rest) = crate::glob::split_static_prefix(pattern);
    let dir = fsx::join(base, prefix);
    if rest.is_empty() {
        if fs.is_dir(&dir) {
            out.membership(dir, "**", reason);
        } else {
            out.input(dir);
        }
    } else {
        out.memberships.push(Membership::new(dir, rest, reason));
    }
}

/// Adds existing-file positional arguments as inputs (for programs whose
/// arguments are mostly paths), skipping words that look like options or
/// values.
pub fn add_existing_files(fs: &Fsx, cmd: &Command, words: &[&str], out: &mut TaskSpec) {
    for w in words {
        if w.starts_with('-') || w.is_empty() {
            continue;
        }
        let p = cmd.path(w);
        if fs.is_file(&p) {
            out.input(p);
        }
    }
}

/// Finds the first existing config among `names` in `dir`.
pub fn find_config(fs: &Fsx, dir: &Path, names: &[&str]) -> Option<PathBuf> {
    fs.first_existing(dir, names)
}

/// The nearest ancestor of `dir` (inclusive) containing `name`, stopping at
/// `stop` (inclusive) when given.
pub fn find_up(fs: &Fsx, dir: &Path, name: &str, stop: Option<&Path>) -> Option<PathBuf> {
    let mut d = Some(dir);
    while let Some(x) = d {
        let p = x.join(name);
        if fs.is_file(&p) {
            return Some(p);
        }
        if stop.is_some_and(|s| s == x) {
            return None;
        }
        d = x.parent();
    }
    None
}

/// Adds a code config file: it is a config, and a JS entry (so what it imports
/// counts).
pub fn add_code_config(p: &Path, out: &mut TaskSpec) {
    out.config(p.to_path_buf());
    if EntryLang::of(p) == EntryLang::Js {
        out.entry(p.to_path_buf(), EntryLang::Js);
    }
}

/// Loads a JS/TS/JSON config with the lang-js config evaluator: the value plus
/// every file read (added as configs; code files also as entries).
pub fn load_js_config(fs: &Fsx, p: &Path, out: &mut TaskSpec) -> Option<ConfigVal> {
    let l = jsconfig::load(fs, p, jsconfig::LoadOptions::default());
    for f in &l.files {
        out.config(f.clone());
    }
    for f in &l.code_files {
        out.entry(f.clone(), EntryLang::Js);
    }
    l.value
}

/// The string values of a config value (a string, an array of strings, the
/// values of an object, alternatives); `complete` is false when some part was
/// not a string.
pub fn strings(v: &ConfigVal) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut complete = true;
    collect_strings(v, &mut out, &mut complete, 0);
    (out, complete)
}

fn collect_strings(v: &ConfigVal, out: &mut Vec<String>, complete: &mut bool, depth: usize) {
    if depth > 8 {
        *complete = false;
        return;
    }
    match v {
        ConfigVal::Null => {}
        ConfigVal::Arr(a) => a
            .iter()
            .for_each(|x| collect_strings(x, out, complete, depth + 1)),
        ConfigVal::Alts(a) => a
            .iter()
            .for_each(|x| collect_strings(x, out, complete, depth + 1)),
        ConfigVal::Obj(o) => {
            for (_, x) in &o.entries {
                collect_strings(x, out, complete, depth + 1);
            }
        }
        ConfigVal::CwdPath(v) => match v.as_str() {
            Some(s) => out.push(s.to_string()),
            None => *complete = false,
        },
        other => match other.as_str() {
            Some(s) => out.push(s.to_string()),
            None => *complete = false,
        },
    }
}

/// Resolves a module-like entry (`./src/index.ts`, `src/index`) against `dir`:
/// exact, with a JS/TS extension, or an `index` file. Returns the plain join
/// when nothing exists (a probe).
pub fn resolve_js_file(fs: &Fsx, dir: &Path, spec: &str) -> PathBuf {
    let base = fsx::join(dir, spec);
    if fs.is_file(&base) {
        return base;
    }
    let s = base.to_string_lossy().into_owned();
    for e in ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"] {
        let p = PathBuf::from(format!("{s}.{e}"));
        if fs.is_file(&p) {
            return p;
        }
    }
    for e in ["ts", "tsx", "js", "jsx", "mjs", "cjs"] {
        let p = base.join(format!("index.{e}"));
        if fs.is_file(&p) {
            return p;
        }
    }
    base
}

/// Whether `s` looks like a file path rather than a bare package or script
/// name.
pub fn is_pathish(s: &str) -> bool {
    s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with('/')
        || s.contains('/')
        || [
            ".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".tsx", ".jsx", ".py", ".go", ".sh",
        ]
        .iter()
        .any(|e| s.ends_with(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn excludes(out: &TaskSpec) -> usize {
        out.memberships.iter().map(|m| m.exclude.len()).sum()
    }

    fn broad_notes(out: &TaskSpec) -> usize {
        out.uncertainties
            .iter()
            .filter(|u| u.kind == UncertaintyKind::PatternTooBroad)
            .count()
    }

    /// A script of N glob arguments and N negations used to keep N² exclusion
    /// globs. The memberships stay, so the task still reads every file it read.
    #[test]
    fn negations_stay_within_the_exclusion_budget() {
        let base = Path::new("/repo/packages/app");
        let mut out = TaskSpec::default();
        let n = 1000;
        for i in 0..n {
            add_glob(
                crate::test_fs(),
                base,
                &format!("src/*{i}.ts"),
                "test files",
                &mut out,
            );
        }
        for i in 0..n {
            add_glob(
                crate::test_fs(),
                base,
                &format!("!src/x{i}.ts"),
                "test files",
                &mut out,
            );
        }
        assert!(excludes(&out) <= MAX_TASK_EXCLUDES, "{}", excludes(&out));
        assert_eq!(out.memberships.len(), n, "no membership was dropped");
        assert_eq!(broad_notes(&out), 1, "{:?}", out.uncertainties);
    }

    /// The same script written as one repeated glob: the duplicates are
    /// separate memberships until `normalize`, so they must not multiply
    /// the exclusions either.
    #[test]
    fn repeated_positive_globs_do_not_multiply_exclusions() {
        let base = Path::new("/repo/packages/app");
        let mut out = TaskSpec::default();
        let n = 1000;
        for _ in 0..n {
            add_glob(crate::test_fs(), base, "src/*.ts", "test files", &mut out);
        }
        for i in 0..n {
            add_glob(
                crate::test_fs(),
                base,
                &format!("!src/x{i}.ts"),
                "test files",
                &mut out,
            );
        }
        assert!(excludes(&out) <= MAX_TASK_EXCLUDES, "{}", excludes(&out));
        assert_eq!(broad_notes(&out), 1, "{:?}", out.uncertainties);
    }

    /// An ordinary command keeps every negation on every membership it reaches,
    /// and no note about a budget.
    #[test]
    fn ordinary_negations_apply_everywhere() {
        let base = Path::new("/repo/packages/app");
        let mut out = TaskSpec::default();
        add_glob(
            crate::test_fs(),
            base,
            "src/**/*.ts",
            "test files",
            &mut out,
        );
        add_glob(
            crate::test_fs(),
            base,
            "src/lib/**/*.ts",
            "test files",
            &mut out,
        );
        add_glob(
            crate::test_fs(),
            base,
            "!src/lib/gen",
            "test files",
            &mut out,
        );
        let got: Vec<&[String]> = out.memberships.iter().map(|m| &m.exclude[..]).collect();
        assert_eq!(
            got,
            [
                ["lib/gen".to_string()].as_slice(),
                ["gen".to_string()].as_slice()
            ],
            "{:?}",
            out.memberships
        );
        assert_eq!(broad_notes(&out), 0, "{:?}", out.uncertainties);
    }
}
