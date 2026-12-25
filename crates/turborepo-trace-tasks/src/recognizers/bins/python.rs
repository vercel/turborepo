//! Python console scripts of first-party projects: `[project.scripts]`,
//! `[project.gui-scripts]` and `[tool.poetry.scripts]` entries (`name =
//! "pkg.mod:func"`) of the `pyproject.toml` files from the cwd up to the repo
//! root, plus the members of a uv workspace declared there
//! (`[tool.uv.workspace] members`, one glob level).
//!
//! The module file is found with the module-path heuristic:
//! `<project>/src/<a>/<b>.py`, `<project>/<a>/<b>.py`, or the package
//! `__init__.py`.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use turborepo_trace_core::{Fsx, fsx};
use turborepo_trace_frameworks::iniconf::{IniValue, toml_table_limited};

use crate::{registry::RecognizeCx, spec::Command};

/// A resolved console script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleScript {
    /// The defining `pyproject.toml`.
    pub pyproject: PathBuf,
    /// `pkg.mod:func` as written.
    pub target: String,
    /// The module file, if found.
    pub module_file: Option<PathBuf>,
    /// The most likely module path (a probe when not found).
    pub probe: PathBuf,
}

/// Workspace globs expanded for one lookup, and member pyprojects kept.
const MAX_GLOBS: usize = 64;
const MAX_MEMBERS: usize = 1024;
/// Directory entries read while expanding those globs.
const MAX_DIR_ENTRIES: usize = 4096;

/// A console-script lookup that stopped because a pyproject or its workspace
/// globs exceeded the trace budget. The caller falls back conservatively.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LookupLimited;

/// The console script `name`, if a first-party pyproject declares it.
/// [`Err`] when a pyproject or workspace expansion exceeds the trace budget.
pub fn find(
    name: &str,
    cmd: &Command,
    cx: &RecognizeCx<'_>,
) -> Result<Option<ConsoleScript>, LookupLimited> {
    let start: &Path = if cmd.cwd.starts_with(cx.repo_root) {
        &cmd.cwd
    } else {
        cx.package_root
    };
    let mut projects: Vec<PathBuf> = Vec::new();
    for d in start
        .ancestors()
        .take_while(|d| d.starts_with(cx.repo_root))
    {
        let p = d.join("pyproject.toml");
        if cx.fs.is_file(&p) {
            projects.push(p);
        }
    }
    let mut members: Vec<PathBuf> = Vec::new();
    let mut seen_members: BTreeSet<PathBuf> = BTreeSet::new();
    let mut seen_globs: BTreeSet<(PathBuf, String)> = BTreeSet::new();
    let mut dir_entries = 0usize;
    for p in &projects {
        let Ok(text) = cx.fs.read_to_string(p) else {
            continue;
        };
        let t = toml_table_limited(&text, "tool.uv.workspace").map_err(|_| LookupLimited)?;
        let Some(t) = t else { continue };
        let dir = p.parent().unwrap_or(cx.repo_root);
        for (k, v) in t {
            if k == "members"
                && let IniValue::List(globs) = v
            {
                for g in globs {
                    if seen_globs.len() >= MAX_GLOBS || dir_entries >= MAX_DIR_ENTRIES {
                        return Err(LookupLimited);
                    }
                    if !seen_globs.insert((dir.to_path_buf(), g.clone())) {
                        continue;
                    }
                    let found = expand_one_level(cx.fs, dir, &g);
                    dir_entries += found.len();
                    if dir_entries > MAX_DIR_ENTRIES {
                        return Err(LookupLimited);
                    }
                    for m in found {
                        if seen_members.insert(m.clone()) {
                            members.push(m);
                        }
                        if members.len() > MAX_MEMBERS {
                            return Err(LookupLimited);
                        }
                    }
                }
            }
        }
    }
    let mut seen_projects: BTreeSet<PathBuf> = projects.iter().cloned().collect();
    for m in members {
        if seen_projects.insert(m.clone()) {
            projects.push(m);
        }
    }
    for p in projects {
        let Ok(text) = cx.fs.read_to_string(&p) else {
            continue;
        };
        if text.len() > 1024 * 1024 {
            return Err(LookupLimited);
        }
        for table in [
            "project.scripts",
            "project.gui-scripts",
            "tool.poetry.scripts",
        ] {
            let entries = toml_table_limited(&text, table).map_err(|_| LookupLimited)?;
            let Some(entries) = entries else {
                continue;
            };
            for (k, v) in entries {
                if k != name {
                    continue;
                }
                let IniValue::Str(target) = v else { continue };
                let dir = p.parent().unwrap_or(cx.repo_root).to_path_buf();
                let module = target.split(':').next().unwrap_or("").trim();
                if module.is_empty() || module.starts_with('{') {
                    continue;
                }
                let (module_file, probe) = module_file(cx.fs, &dir, module);
                return Ok(Some(ConsoleScript {
                    pyproject: p.clone(),
                    target: target.clone(),
                    module_file,
                    probe,
                }));
            }
        }
    }
    Ok(None)
}

/// `dir/<glob>` with `*` only in the last segment (`packages/*`), or a plain
/// path; the `pyproject.toml` of each match.
fn expand_one_level(fs: &Fsx, dir: &Path, g: &str) -> Vec<PathBuf> {
    let g = g.trim_end_matches('/');
    match g.rsplit_once('/') {
        Some((parent, "*")) if !parent.contains('*') => fs
            .read_dir(&fsx::join(dir, parent))
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, d)| *d)
            .map(|(p, _)| p.join("pyproject.toml"))
            .filter(|p| fs.is_file(p))
            .collect(),
        _ if g == "*" => fs
            .read_dir(dir)
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, d)| *d)
            .map(|(p, _)| p.join("pyproject.toml"))
            .filter(|p| fs.is_file(p))
            .collect(),
        _ if !g.contains('*') => {
            let p = fsx::join(dir, g).join("pyproject.toml");
            if fs.is_file(&p) { vec![p] } else { Vec::new() }
        }
        _ => Vec::new(),
    }
}

/// The module file of `module` (dotted) under a project directory, and the
/// probe to record when it is missing.
pub fn module_file(fs: &Fsx, dir: &Path, module: &str) -> (Option<PathBuf>, PathBuf) {
    let rel = module.replace('.', "/");
    let mut cands = Vec::new();
    for base in [dir.join("src"), dir.to_path_buf()] {
        cands.push(base.join(format!("{rel}.py")));
        cands.push(base.join(&rel).join("__init__.py"));
    }
    let found = cands.iter().find(|c| fs.is_file(c)).cloned();
    (found, dir.join(format!("{rel}.py")))
}
