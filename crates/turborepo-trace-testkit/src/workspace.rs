//! The workspace package directories a repository declares, for tests that
//! build an engine workspace from a fixture without Turborepo's package graph.
//!
//! The same declaration grammar the host reads: `workspaces` in the root
//! `package.json` (an array or `{ "packages": [...] }`) and `packages:` in
//! `pnpm-workspace.yaml`, with `!` exclusions and glob braces.

use std::path::Path;

use turborepo_trace_core::path_glob::Glob;

/// The directories below `root` whose `package.json` is a workspace member, in
/// sorted order, relative to `root` and `/`-separated.
pub fn declared_workspace_dirs(root: &Path) -> Vec<String> {
    let root_manifest = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let mut patterns = Vec::new();
    if let Some(m) = &root_manifest {
        match m.get("workspaces") {
            Some(serde_json::Value::Array(a)) => {
                patterns.extend(a.iter().filter_map(|v| v.as_str().map(str::to_owned)));
            }
            Some(serde_json::Value::Object(o)) => {
                if let Some(a) = o.get("packages").and_then(|v| v.as_array()) {
                    patterns.extend(a.iter().filter_map(|v| v.as_str().map(str::to_owned)));
                }
            }
            _ => {}
        }
    }
    if let Ok(y) = std::fs::read_to_string(root.join("pnpm-workspace.yaml")) {
        patterns.extend(pnpm_packages(&y));
    }
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    for p in &patterns {
        let p = p.trim();
        let (excluded, p) = match p.strip_prefix('!') {
            Some(n) => (true, n.trim()),
            None => (false, p),
        };
        let p = p.trim_start_matches("./").trim_end_matches('/');
        if p.is_empty() {
            continue;
        }
        if let Ok(g) = Glob::new(p) {
            if excluded {
                exclude.push(g);
            } else {
                include.push(g);
            }
        }
    }
    if include.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if !ft.is_dir() {
                continue;
            }
            let name = e.file_name();
            if matches!(name.to_str(), Some(".git" | "node_modules" | ".turbotrace")) {
                continue;
            }
            let p = e.path();
            let Ok(rel) = p.strip_prefix(root) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if include.iter().any(|g| g.matches(&rel))
                && !exclude.iter().any(|g| g.matches(&rel))
                && p.join("package.json").is_file()
            {
                out.push(rel);
            }
            stack.push(p);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The `packages:` list of a `pnpm-workspace.yaml` (block sequence or flow
/// sequence).
fn pnpm_packages(yaml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_packages = false;
    for line in yaml.lines() {
        let no_comment = match line.find(" #") {
            Some(i) => &line[..i],
            None if line.trim_start().starts_with('#') => "",
            None => line,
        };
        let t = no_comment.trim();
        if t.is_empty() {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if !indented {
            in_packages = false;
            if let Some(rest) = t.strip_prefix("packages:") {
                let rest = rest.trim();
                if let Some(flow) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                    out.extend(flow.split(',').map(unquote).filter(|s| !s.is_empty()));
                } else {
                    in_packages = true;
                }
            }
            continue;
        }
        if in_packages && let Some(item) = t.strip_prefix('-') {
            out.push(unquote(item));
        }
    }
    out
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches(|c| c == '\'' || c == '"').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn braces_in_workspace_patterns_are_expanded() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        std::fs::write(
            root.join("package.json"),
            r#"{"workspaces":["packages/{a,b}","tools/*"]}"#,
        )
        .unwrap();
        for dir in ["packages/a", "packages/b", "packages/c", "tools/gen"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("package.json"), "{}").unwrap();
        }
        assert_eq!(
            declared_workspace_dirs(root),
            ["packages/a", "packages/b", "tools/gen"]
        );
    }

    #[test]
    fn pnpm_exclusions_and_flow_lists_are_read() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - '!packages/skip'\n",
        )
        .unwrap();
        for dir in ["packages/keep", "packages/skip"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("package.json"), "{}").unwrap();
        }
        assert_eq!(declared_workspace_dirs(root), ["packages/keep"]);
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages: [apps/*, 'tools']\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("apps/web")).unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("tools")).unwrap();
        std::fs::write(root.join("tools/package.json"), "{}").unwrap();
        assert_eq!(declared_workspace_dirs(root), ["apps/web", "tools"]);
    }
}
