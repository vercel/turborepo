//! `//go:generate` directives as tasks.
//!
//! In a package whose root has a `go.mod`, every `.go`
//! file below it (Go's `./...` rules: no `vendor`, `testdata`, `_*`, `.*`
//! directories, no nested modules or nested workspace packages) is scanned with
//! a cheap byte search for directives
//! ([`crate::recognizers::codegen::golang::directives`]). Each directive
//! becomes a task `gogenerate:<repo-relative file>:<line>` running in the
//! file's directory with `$GOFILE`, `$GOLINE`, `$GOPACKAGE` and `$DOLLAR` set;
//! the file is its defining file (a config input). The scan itself is not
//! recorded as a discovery observation (see [`GoGenerateSource`]). The command
//! goes through the registry like any script, so `stringer`, `mockgen`, `go run
//! ./gen`, `protoc`, ... are recognized by the code generator recognizers.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use turborepo_trace_core::{UncertaintyKind, fsx};

use crate::{
    recognizers::codegen::golang::{
        MAX_GENERATE_BYTES, MAX_GENERATE_TASKS, descend_go_dir, directive_env, scan_directives,
    },
    sources::{DiscoveredTask, SourceCx, TaskSource},
    spec::TaskId,
};

/// Task sources of this module.
pub fn sources() -> Vec<&'static dyn TaskSource> {
    vec![&GoGenerateSource]
}

/// The `//go:generate` task source.
pub struct GoGenerateSource;

impl TaskSource for GoGenerateSource {
    fn id(&self) -> &'static str {
        "gogenerate"
    }

    fn config_file_names(&self) -> &'static [&'static str] {
        &["go.mod"]
    }

    fn discover(&self, cx: &SourceCx<'_>) -> Vec<DiscoveredTask> {
        let root = &cx.package.dir;
        if !cx.fs.is_file(&root.join("go.mod")) {
            return Vec::new();
        }
        // The scan is not recorded: discovery observations are shared by every task of
        // the package, and a directive task depends only on its own file (a
        // config input) and on what its command reads. Adding or editing a
        // `.go` file re-discovers the package anyway, since the file belongs to
        // it.
        let (scanned, walk_truncated): (Vec<(PathBuf, Vec<u8>)>, bool) =
            turborepo_trace_core::record::pause(|| {
                let mut files = Vec::new();
                let truncated = walk(cx, root, &mut files);
                files.sort();
                let scanned = files
                    .into_iter()
                    .filter_map(|f| {
                        let src = cx.fs.read(&f).ok()?;
                        (memchr::memmem::find(&src, b"//go:generate").is_some()).then_some((f, src))
                    })
                    .collect();
                (scanned, truncated)
            });
        let mut out = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = walk_truncated;
        for (f, src) in scanned {
            if out.len() >= MAX_GENERATE_TASKS || bytes >= MAX_GENERATE_BYTES {
                truncated = true;
                break;
            }
            let scan = scan_directives(&src);
            if scan.truncated {
                truncated = true;
            }
            if scan.directives.is_empty() {
                continue;
            }
            let rel = cx.workspace.rel(&f);
            let dir = f.parent().map(Path::to_path_buf).unwrap_or_default();
            let fname = f
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            for d in scan.directives {
                if out.len() >= MAX_GENERATE_TASKS
                    || bytes.saturating_add(d.command.len()) > MAX_GENERATE_BYTES
                {
                    truncated = true;
                    break;
                }
                bytes += d.command.len();
                let mut t = DiscoveredTask::new(
                    TaskId::other("gogenerate", format!("{rel}:{}", d.line)),
                    format!("{fname}:{}", d.line),
                    dir.clone(),
                );
                t.lines.push(d.command);
                t.env = directive_env(&f, d.line, &src);
                t.files.push(f.clone());
                out.push(t);
            }
        }
        if truncated {
            let mut t = DiscoveredTask::new(
                TaskId::other("gogenerate", format!("{}:walk", cx.workspace.rel(root))),
                "generate",
                root.to_path_buf(),
            );
            t.spec.uncertain(
                UncertaintyKind::PatternTooBroad,
                "go generate discovery stopped early",
            );
            t.spec
                .membership(root.to_path_buf(), "**/*.go", "go generate packages");
            out.push(t);
        }
        out
    }
}

/// `.go` files below `dir` that belong to this package and module. Directory
/// symlinks are not entered. `true` when the walk stopped early.
fn walk(cx: &SourceCx<'_>, root: &Path, out: &mut Vec<PathBuf>) -> bool {
    const MAX_DIRS: usize = 4096;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut seen = HashSet::new();
    let mut listed = 0usize;
    let mut truncated = false;
    while let Some((dir, depth)) = stack.pop() {
        let id = cx.fs.realpath(&dir).unwrap_or_else(|| fsx::normalize(&dir));
        if !seen.insert(id) {
            continue;
        }
        listed += 1;
        if listed > MAX_DIRS {
            truncated = true;
            break;
        }
        let Some(entries) = cx.fs.read_dir(&dir) else {
            continue;
        };
        for (p, is_dir) in entries {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if is_dir {
                if !descend_go_dir(cx.fs, &p, name)
                    || !cx.owns(&p)
                    || cx.fs.is_file(&p.join("go.mod"))
                {
                    continue;
                }
                if depth >= 32 {
                    truncated = true;
                    continue;
                }
                stack.push((p, depth + 1));
            } else if name.ends_with(".go") && !name.starts_with('.') && !name.starts_with('_') {
                out.push(p);
            }
        }
    }
    truncated
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::{
        recognizers::codegen::golang::MAX_GENERATE_BYTES,
        sources::{TaskSource, Workspace},
    };

    #[test]
    fn discovery_records_uncertainty_when_expansion_exceeds_the_budget() {
        let root = std::env::temp_dir().join(format!(
            "tt-gogen-src-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("go.mod"), "module example.com/p\n").unwrap();
        let mut src = String::from("package p\n//go:generate -command a ");
        src.push_str(&"x".repeat(1024));
        src.push('\n');
        for _ in 0..400 {
            src.push_str("//go:generate a\n");
        }
        std::fs::write(root.join("g.go"), src).unwrap();
        let ws = Workspace::from_roots(&root, ["."]);
        let pkg = ws.packages.iter().find(|p| p.rel == ".").unwrap();
        let cx = SourceCx {
            workspace: &ws,
            package: pkg,
            fs: crate::test_fs(),
        };
        let tasks = GoGenerateSource.discover(&cx);
        let lines: usize = tasks
            .iter()
            .map(|t| t.lines.iter().map(|l| l.len()).sum::<usize>())
            .sum();
        assert!(lines <= MAX_GENERATE_BYTES, "{lines}");
        assert!(
            tasks.iter().any(|t| {
                t.spec
                    .uncertainties
                    .iter()
                    .any(|u| u.detail.contains("stopped early"))
            }),
            "{tasks:?}"
        );
        assert!(
            tasks
                .iter()
                .any(|t| { t.spec.memberships.iter().any(|m| m.pattern == "**/*.go") })
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
