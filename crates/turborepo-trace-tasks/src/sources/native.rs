//! turbo's native packages: Cargo crates and uv projects that are turbo
//! packages of their own, behind the root `turbo.json`'s `futureFlags`
//! (`experimentalCargoWorkspaces`, `experimentalPythonWorkspaces`).
//!
//! Such a package has no `package.json` scripts: turbo derives its tasks from
//! the toolchain. Without this source, the `turbo.json` definitions of these
//! tasks ([`super::turbo`], which only augment a task some source defines)
//! would be dropped, and with them their `dependsOn` and `outputs`.
//!
//! Cargo (`experimentalCargoWorkspaces`, a `Cargo.toml` at the repository
//! root): every crate gets the tasks turbo registers, with turbo's commands
//! (turbo runs them at the repository root; here in the crate's directory,
//! where cargo finds the same workspace, and the crate's own manifest names the
//! crate whose tests `cargo test --package=<crate>` starts):
//!
//! | Task | Command |
//! |---|---|
//! | `build` | `cargo build --package=<crate> --locked` |
//! | `test` | `cargo test --package=<crate> --locked` |
//! | `check` | `cargo check --package=<crate> --locked` |
//! | `lint` | `cargo clippy --package=<crate> --locked` |
//! | `format` | `cargo fmt --package=<crate>` |
//! | `run`, `dev` (a crate with a binary) | `cargo run --package=<crate> --locked` |
//!
//! Use the host's Cargo membership when available: a fixture manifest is not
//! a workspace task. Without a host, conservatively keep all crates.
//! turbo gives `run` and
//! `dev` to a crate with exactly one binary; here to every crate with a binary.
//! The workspace's own tasks (`<workspace>#test`: `cargo test --workspace`) run
//! the same tests as the crates' tasks, and are not read: the trace has no
//! package for them besides the root's.
//!
//! Go (`experimentalGoWorkspaces`, a `go.work` at the repository root): every
//! module the `go.work` uses gets turbo's tasks, run in the module's directory
//! (turbo's name of the package is the module path's last element, with a
//! trailing major version kept: `api/v2`):
//!
//! | Task | Command |
//! |---|---|
//! | `build` | `go build <main package>`, else `go build ./...` |
//! | `test` | `go test ./...` |
//! | `lint` | `go vet ./...` |
//! | `format` | `go fmt ./...` |
//! | `dev` (a module with one main package) | `go run <main package>` |
//!
//! turbo asks `go list` for the main packages; here a package is a directory of
//! the module (not `testdata`, `vendor`, `.`- or `_`-prefixed, nor another
//! module) with a `.go` file that is no test, and it is a main package when one
//! of those files says `package main` (build constraints are not evaluated). A
//! module with exactly one main package is runnable: its build writes the
//! binary into the module's directory (`<dir>/<name>`, `<name>.exe`), which is
//! an output of the task. What the scan asked of the tree (the directories it
//! listed, the files it looked at) keys the package's tasks
//! ([`super::with_decided_by`]), and is no input of them; a `.go` file whose
//! package clause changes alone does not discover the tasks again.
//!
//! uv (`experimentalPythonWorkspaces`, a `pyproject.toml` at the repository
//! root): `turbo trace` does not analyze Python, so only the tasks that start
//! tests are read, so that they are reported as tasks the selection does not
//! cover: `test` of a project that declares `pytest` (a dependency or a
//! dependency group of its own: `uv run --active --frozen --package <project>
//! pytest <dir>`), and of the workspace when the root project declares it (`uv
//! run --active --frozen --all-packages pytest`, a task of the root package).
//! The other tasks turbo derives for uv projects (`build`, `format`, `check`,
//! `lint` and the tool tasks below them) start no tests, and are not read.
//!
//! A package with a `package.json` is a JavaScript package, never a native one.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use turborepo_trace_core::Fsx;

use crate::sources::{DiscoveredTask, SourceCx, TaskSource, taskfile::repo_rel, turbo::read_turbo};

/// Task sources of this module.
pub fn sources() -> Vec<&'static dyn TaskSource> {
    vec![&Native]
}

/// The tasks of turbo's native packages.
pub struct Native;

/// Which native package kinds the root `turbo.json` turns on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Flags {
    cargo: bool,
    python: bool,
    go: bool,
}

fn flags(fs: &Fsx, root: &Path) -> Flags {
    let Some((_, Some(v))) = read_turbo(fs, root) else {
        return Flags::default();
    };
    let on =
        |k: &str| v.get("futureFlags").and_then(|f| f.get(k)) == Some(&serde_json::json!(true));
    Flags {
        cargo: on("experimentalCargoWorkspaces"),
        python: on("experimentalPythonWorkspaces"),
        go: on("experimentalGoWorkspaces"),
    }
}

fn read_toml(fs: &Fsx, p: &Path) -> Option<toml::Table> {
    toml::from_str(&fs.read_to_string(p).ok()?).ok()
}

/// The crate in `dir`, if it is a native package: its name and manifest.
fn crate_at(fs: &Fsx, root: &Path, dir: &Path) -> Option<(String, toml::Table)> {
    if !fs.is_file(&root.join("Cargo.toml")) {
        return None;
    }
    let m = read_toml(fs, &dir.join("Cargo.toml"))?;
    let name = m.get("package")?.get("name")?.as_str()?.to_owned();
    Some((name, m))
}

/// The uv project in `dir`, if it is a native package: its name and manifest.
fn project_at(fs: &Fsx, root: &Path, dir: &Path) -> Option<(String, toml::Table)> {
    if !fs.is_file(&root.join("pyproject.toml")) {
        return None;
    }
    let m = read_toml(fs, &dir.join("pyproject.toml"))?;
    let name = m.get("project")?.get("name")?.as_str()?.to_owned();
    Some((name, m))
}

/// The directories (repository-relative) a `go.work` uses.
fn go_work_uses(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut block = false;
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or("").trim();
        let entry = if block {
            if line == ")" {
                block = false;
                continue;
            }
            line
        } else if let Some(rest) = line.strip_prefix("use") {
            let rest = rest.trim();
            if rest == "(" {
                block = true;
                continue;
            }
            if rest.is_empty() || !line[3..].starts_with([' ', '\t']) {
                continue;
            }
            rest
        } else {
            continue;
        };
        let entry = entry.trim_matches('"');
        if !entry.is_empty() {
            out.push(super::norm_rel(entry));
        }
    }
    out
}

/// The directories a `go.work` with the text `text` uses ([`go_work_uses`]),
/// as a set. Every package of a repository asks about the same file: the last
/// text is parsed once.
fn go_work_members(text: &str) -> std::sync::Arc<std::collections::HashSet<String>> {
    type Parsed = (String, std::sync::Arc<std::collections::HashSet<String>>);
    static LAST: std::sync::Mutex<Option<Parsed>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((of, members)) = last.as_ref()
        && of == text
    {
        return members.clone();
    }
    let members = std::sync::Arc::new(go_work_uses(text).into_iter().collect());
    *last = Some((text.to_owned(), std::sync::Arc::clone(&members)));
    members
}

/// The module in `dir`, if it is a native package: its module path.
fn module_at(fs: &Fsx, root: &Path, dir: &Path) -> Option<String> {
    // A directory without a `go.mod` is no module, whatever the workspace file
    // says: it is not read for it.
    if !fs.is_file(&dir.join("go.mod")) {
        return None;
    }
    let work = fs.read_to_string(root.join("go.work")).ok()?;
    let rel = repo_rel(root, dir);
    if !go_work_members(&work).contains(&rel) {
        return None;
    }
    let m = fs.read_to_string(dir.join("go.mod")).ok()?;
    m.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("module")?;
        let path = rest.trim().trim_matches('"');
        (rest.starts_with([' ', '\t']) && !path.is_empty()).then(|| path.to_owned())
    })
}

/// `vN` with N >= 2 and no leading zero (Go's major version element).
fn is_version_element(e: &str) -> bool {
    e.strip_prefix('v').is_some_and(|v| {
        !v.is_empty() && v != "1" && !v.starts_with('0') && v.bytes().all(|b| b.is_ascii_digit())
    })
}

/// turbo's name of a Go module's package: the last element of the module path,
/// with a trailing major version kept (`example.com/api/v2`: `api/v2`).
fn go_package_name(module: &str) -> String {
    let Some((prefix, last)) = module.rsplit_once('/') else {
        return module.to_owned();
    };
    if is_version_element(last) {
        module[prefix.rfind('/').map_or(0, |i| i + 1)..].to_owned()
    } else {
        last.to_owned()
    }
}

/// The name `go build` gives the binary of the package at `import`: its last
/// element, skipping a trailing major version.
fn binary_name(import: &str) -> String {
    let mut parts = import.rsplit('/');
    let last = parts.next().unwrap_or(import);
    if is_version_element(last) {
        parts.next().unwrap_or(last).to_owned()
    } else {
        last.to_owned()
    }
}

/// The main packages of the module in `dir` (`.` or `./<rel>`), sorted.
fn main_packages(fs: &Fsx, dir: &Path) -> Vec<String> {
    fn walk(fs: &Fsx, module: &Path, d: &Path, out: &mut Vec<String>) {
        let Some(entries) = fs.read_dir(d) else {
            return;
        };
        let mut main = false;
        for (p, is_dir) in &entries {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if *is_dir {
                if name.starts_with(['.', '_'])
                    || matches!(name, "testdata" | "vendor")
                    || fs.is_file(&p.join("go.mod"))
                    // `./...` does not follow a symbolic link to a directory.
                    || fs.is_link(p)
                {
                    continue;
                }
                walk(fs, module, p, out);
            } else if !main
                && name.ends_with(".go")
                && !name.ends_with("_test.go")
                && !name.starts_with(['.', '_'])
                && fs
                    .read_to_string(p)
                    .is_ok_and(|src| package_clause(&src) == Some("main"))
            {
                main = true;
            }
        }
        if main {
            let rel = d
                .strip_prefix(module)
                .map(|r| r.to_string_lossy().replace('\\', "/"));
            out.push(match rel {
                Ok(r) if !r.is_empty() => format!("./{r}"),
                _ => ".".to_owned(),
            });
        }
    }
    let mut out = Vec::new();
    walk(fs, dir, dir, &mut out);
    out.sort();
    out
}

/// The package name of a Go source file's `package` clause.
fn package_clause(src: &str) -> Option<&str> {
    let mut in_block = false;
    for line in src.lines() {
        let mut l = line.trim();
        if in_block {
            match l.find("*/") {
                Some(i) => {
                    in_block = false;
                    l = l[i + 2..].trim();
                }
                None => continue,
            }
        }
        if l.starts_with("/*") {
            match l.find("*/") {
                Some(i) => l = l[i + 2..].trim(),
                None => {
                    in_block = true;
                    continue;
                }
            }
        }
        if l.is_empty() || l.starts_with("//") {
            continue;
        }
        let rest = l.strip_prefix("package")?;
        return rest
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == ';' || c == '/')
            .next()
            .filter(|n| !n.is_empty());
    }
    None
}

/// The tasks turbo derives for the Go module `module` in `dir`.
fn go_tasks(cx: &SourceCx<'_>, dir: &Path, module: &str) -> Vec<DiscoveredTask> {
    let manifest = dir.join("go.mod");
    let mains = main_packages(cx.fs, dir);
    let target = (mains.len() == 1).then(|| mains[0].clone());
    let task = |name: &str, line: String| {
        let mut t = DiscoveredTask::new(cx.script_id(name), name, dir);
        t.lines.push(line);
        t.files.push(manifest.clone());
        t
    };
    let mut build = task(
        "build",
        format!("go build {}", target.as_deref().unwrap_or("./...")),
    );
    if let Some(target) = &target {
        let import = match target.as_str() {
            "." => module.to_owned(),
            t => format!("{module}/{}", t.trim_start_matches("./")),
        };
        let name = binary_name(&import);
        for n in [name.clone(), format!("{name}.exe")] {
            build.spec.output(dir.join(n));
        }
    }
    let mut out = vec![
        build,
        task("test", "go test ./...".to_owned()),
        task("lint", "go vet ./...".to_owned()),
        task("format", "go fmt ./...".to_owned()),
    ];
    if let Some(target) = &target {
        out.push(task("dev", format!("go run {target}")));
    }
    out
}

/// turbo's name of the native package in `dir` (the crate's or the project's
/// name), when the root `turbo.json` turns its kind on and `dir` has no
/// `package.json`.
pub fn package_name(fs: &Fsx, root: &Path, dir: &Path) -> Option<String> {
    if fs.is_file(&dir.join("package.json")) {
        return None;
    }
    let f = flags(fs, root);
    f.cargo
        .then(|| crate_at(fs, root, dir))
        .flatten()
        .or_else(|| f.python.then(|| project_at(fs, root, dir)).flatten())
        .map(|(name, _)| name)
        .or_else(|| {
            f.go.then(|| module_at(fs, root, dir))
                .flatten()
                .map(|m| go_package_name(&m))
        })
}

/// Whether the crate in `dir` has a binary target (`src/main.rs`, `src/bin/`,
/// a `[[bin]]` table).
fn has_binary(fs: &Fsx, dir: &Path, m: &toml::Table) -> bool {
    m.get("bin")
        .and_then(|b| b.as_array())
        .is_some_and(|b| !b.is_empty())
        || fs.is_file(&dir.join("src/main.rs"))
        || fs.is_dir(&dir.join("src/bin"))
}

/// The normalized names of the dependencies a pyproject declares itself: its
/// project's dependencies, `tool.uv.dev-dependencies` and every dependency
/// group (as turbo reads tool declarations). A dependency with an environment
/// marker (`pytest; python_version >= '3.12'`) declares no tool: turbo derives
/// no task from it.
fn declared(m: &toml::Table) -> Vec<String> {
    let strings = |v: Option<&toml::Value>| -> Vec<String> {
        v.and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|d| d.as_str().map(str::to_owned))
            .collect()
    };
    let mut all = strings(m.get("project").and_then(|p| p.get("dependencies")));
    all.extend(strings(
        m.get("tool")
            .and_then(|t| t.get("uv"))
            .and_then(|u| u.get("dev-dependencies")),
    ));
    if let Some(groups) = m.get("dependency-groups").and_then(|g| g.as_table()) {
        for g in groups.values() {
            all.extend(strings(Some(g)));
        }
    }
    all.iter()
        .filter(|d| !d.contains(';'))
        .filter_map(|d| {
            let d = d.trim_start();
            let end = d
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
                .unwrap_or(d.len());
            (end > 0).then(|| d[..end].to_ascii_lowercase().replace(['_', '.'], "-"))
        })
        .collect()
}

/// One dependency's normalized name, or `None` for an environment marker.
fn dependency_name(dependency: &str) -> Option<String> {
    if dependency.contains(';') {
        return None;
    }
    let dependency = dependency.trim_start();
    let end = dependency
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(dependency.len());
    (end > 0).then(|| {
        dependency[..end]
            .to_ascii_lowercase()
            .replace(['_', '.'], "-")
    })
}

/// The normalized names of an array of dependency declarations.
fn dependency_names(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|dependency| dependency.as_str())
        .filter_map(dependency_name)
        .collect()
}

/// A project name as uv and turbo compare it (PEP 503): lowercase, with runs of
/// `-`, `_` and `.` collapsed to one `-`.
fn normalize_project_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !separator && !normalized.is_empty() {
                normalized.push('-');
            }
            separator = true;
        } else {
            normalized.push(c.to_ascii_lowercase());
            separator = false;
        }
    }
    normalized
}

/// The dependency groups uv activates by default: `[tool.uv].default-groups`
/// (`all`, or a list), else `dev`.
fn default_groups(m: &toml::Table) -> HashSet<String> {
    match m
        .get("tool")
        .and_then(|t| t.get("uv"))
        .and_then(|u| u.get("default-groups"))
    {
        Some(toml::Value::String(value)) if value == "all" => {
            let mut groups: HashSet<String> = m
                .get("dependency-groups")
                .and_then(|g| g.as_table())
                .map(|g| g.keys().cloned().collect())
                .unwrap_or_default();
            groups.insert("dev".to_string());
            groups
        }
        Some(toml::Value::Array(values)) => values
            .iter()
            .filter_map(toml::Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => HashSet::from(["dev".to_string()]),
    }
}

/// The groups that name pytest, directly or through `{ include-group = "…" }`
/// entries. Each group is resolved once against the whole table, so a
/// contributor-controlled include graph that reaches one subgroup by many paths
/// costs its edges rather than one walk per path through it.
fn pytest_groups(groups: &toml::Table) -> HashSet<&str> {
    let mut declares: HashMap<&str, bool> = HashMap::with_capacity(groups.len());
    let mut includers: HashMap<&str, Vec<&str>> = HashMap::new();
    for (name, value) in groups {
        let mut pytest = false;
        for entry in value.as_array().into_iter().flatten() {
            if let Some(dependency) = entry.as_str() {
                pytest |= dependency_name(dependency).is_some_and(|name| name == "pytest");
            } else if let Some(included) = entry.get("include-group").and_then(toml::Value::as_str)
            {
                includers.entry(included).or_default().push(name.as_str());
            }
        }
        declares.insert(name.as_str(), pytest);
    }

    // A group either declares pytest or it does not, so handing each group that
    // does to the groups including it settles every group, cycles included, in
    // work bounded by the edges.
    let mut pending: Vec<&str> = groups.keys().map(String::as_str).collect();
    while let Some(name) = pending.pop() {
        if !declares.get(name).copied().unwrap_or(false) {
            continue;
        }
        for &includer in includers.get(name).into_iter().flatten() {
            if !declares.insert(includer, true).unwrap_or(false) {
                pending.push(includer);
            }
        }
    }

    declares
        .into_iter()
        .filter(|(_, pytest)| *pytest)
        .map(|(name, _)| name)
        .collect()
}

/// The non-default dependency group that declares pytest, if that is where
/// turbo takes the declaration from: a project dependency wins, then a default
/// group, then the first non-default group.
fn pytest_group(m: &toml::Table) -> Option<String> {
    let project = m.get("project").and_then(|p| p.get("dependencies"));
    if dependency_names(project).iter().any(|d| d == "pytest") {
        return None;
    }
    let default = default_groups(m);
    let dev = m
        .get("tool")
        .and_then(|t| t.get("uv"))
        .and_then(|u| u.get("dev-dependencies"));
    if dependency_names(dev).iter().any(|d| d == "pytest") {
        return (!default.contains("dev")).then(|| "dev".to_string());
    }
    let groups = m.get("dependency-groups").and_then(|g| g.as_table())?;
    let declaring = pytest_groups(groups);
    let mut best: Option<(u8, String)> = None;
    for name in groups
        .keys()
        .filter(|name| declaring.contains(name.as_str()))
    {
        let rank = if default.contains(name) { 1 } else { 2 };
        let candidate = (rank, name.clone());
        if best.as_ref().is_none_or(|current| candidate < *current) {
            best = Some(candidate);
        }
    }
    best.and_then(|(rank, name)| (rank == 2).then_some(name))
}

impl TaskSource for Native {
    fn id(&self) -> &'static str {
        "native"
    }

    /// None: discovery lists no directory. What it reads (the root
    /// `turbo.json`, the package's manifest) and the paths it finds missing
    /// (`src/main.rs`, `src/bin`) are its observations, so a change to them
    /// discovers the package's tasks again; without the future flags it
    /// observes nothing beyond the root `turbo.json`, which the
    /// `turbo.json` source reads too.
    fn config_file_names(&self) -> &'static [&'static str] {
        &[]
    }

    fn discover(&self, cx: &SourceCx<'_>) -> Vec<DiscoveredTask> {
        let (root, dir) = (&cx.workspace.root, &cx.package.dir);
        if cx.fs.is_file(&dir.join("package.json")) && dir != root {
            return Vec::new();
        }
        let f = flags(cx.fs, root);
        if !(f.cargo || f.python || f.go) {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut go = Vec::new();
        let mut task = |name: &str, line: String, file: &Path, cwd: &Path| {
            let mut t = DiscoveredTask::new(cx.script_id(name), name, cwd);
            t.lines.push(line);
            t.files.push(file.to_path_buf());
            out.push(t);
        };
        let no_package_json = !cx.fs.is_file(&dir.join("package.json"));
        if f.cargo
            && no_package_json
            && cx
                .workspace
                .cargo_members
                .as_ref()
                .is_none_or(|members| members.contains(&cx.package.rel))
            && let Some((name, m)) = crate_at(cx.fs, root, dir)
        {
            let manifest = dir.join("Cargo.toml");
            for (task_name, sub) in [
                ("build", "build"),
                ("test", "test"),
                ("check", "check"),
                ("lint", "clippy"),
            ] {
                task(
                    task_name,
                    format!("cargo {sub} --package={name} --locked"),
                    &manifest,
                    dir,
                );
            }
            task(
                "format",
                format!("cargo fmt --package={name}"),
                &manifest,
                dir,
            );
            if has_binary(cx.fs, dir, &m) {
                for task_name in ["run", "dev"] {
                    task(
                        task_name,
                        format!("cargo run --package={name} --locked"),
                        &manifest,
                        dir,
                    );
                }
            }
        }
        if f.go
            && no_package_json
            && let Some(module) = module_at(cx.fs, root, dir)
        {
            // The scan's listings and reads key the tasks and are no input of them.
            let found = turborepo_trace_core::record::pause(|| {
                super::with_decided_by(cx.fs, || go_tasks(cx, dir, &module))
            });
            go = found;
        }
        if f.python {
            let manifest = dir.join("pyproject.toml");
            let pytest = |m: &toml::Table| declared(m).iter().any(|d| d == "pytest");
            let root_manifest = (dir == root).then(|| read_toml(cx.fs, &manifest)).flatten();
            let workspace_root = root_manifest.as_ref().is_some_and(|m| {
                m.get("tool")
                    .and_then(|t| t.get("uv"))
                    .and_then(|u| u.get("workspace"))
                    .is_some()
            });
            if dir == root && workspace_root {
                if let Some(m) = &root_manifest
                    && pytest(m)
                {
                    task(
                        "test",
                        "uv run --active --frozen --all-packages pytest".to_owned(),
                        &manifest,
                        root,
                    );
                }
            } else if no_package_json
                && let Some((name, m)) = project_at(cx.fs, root, dir)
                && pytest(&m)
            {
                let name = normalize_project_name(&name);
                let rel = repo_rel(root, dir);
                let mut command = format!("uv run --active --frozen --package {name}");
                if let Some(group) = pytest_group(&m) {
                    command.push_str(&format!(" --no-default-groups --group {group}"));
                }
                command.push_str(&format!(" pytest {rel}"));
                task("test", command, &manifest, root);
            }
        }
        out.extend(go);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_names_are_normalized() {
        let m: toml::Table = toml::from_str(
            "[project]\nname = \"a\"\ndependencies = [\"PyTest>=8\", \
             \"requests\"]\n[dependency-groups]\ndev = [\"ruff\", { include-group = \"x\" }]\n",
        )
        .unwrap();
        assert_eq!(declared(&m), ["pytest", "requests", "ruff"]);
    }

    #[test]
    fn a_dependency_with_an_environment_marker_declares_no_tool() {
        let m: toml::Table = toml::from_str(
            "[project]\nname = \"a\"\ndependencies = [\"pytest; python_version >= '3.12'\", \
             \"requests\"]\n[dependency-groups]\ntest = [\"pytest ; sys_platform == \
             'linux'\"]\n[tool.uv]\ndev-dependencies = [\"pytest>=8; implementation_name == \
             'cpython'\"]\n",
        )
        .unwrap();
        assert_eq!(declared(&m), ["requests"]);
    }

    #[test]
    fn project_names_are_normalized() {
        assert_eq!(normalize_project_name("Py_Lib"), "py-lib");
        assert_eq!(normalize_project_name("py..lib"), "py-lib");
        assert_eq!(normalize_project_name("py-lib"), "py-lib");
    }

    #[test]
    fn a_non_default_group_activates_for_pytest() {
        let test_group: toml::Table =
            toml::from_str("[dependency-groups]\ntest = [\"pytest\"]\n").unwrap();
        assert_eq!(pytest_group(&test_group), Some("test".to_string()));

        let dev_group: toml::Table =
            toml::from_str("[dependency-groups]\ndev = [\"pytest\"]\n").unwrap();
        assert_eq!(pytest_group(&dev_group), None);

        let default_test: toml::Table = toml::from_str(
            "[dependency-groups]\ntest = [\"pytest\"]\n[tool.uv]\ndefault-groups = [\"test\"]\n",
        )
        .unwrap();
        assert_eq!(pytest_group(&default_test), None);

        let project: toml::Table = toml::from_str(
            "[project]\nname = \"a\"\ndependencies = [\"pytest\"]\n[dependency-groups]\ntest = \
             [\"pytest\"]\n",
        )
        .unwrap();
        assert_eq!(pytest_group(&project), None);
    }

    #[test]
    fn an_included_group_declares_pytest() {
        let m: toml::Table = toml::from_str(
            "[dependency-groups]\ntest = [{ include-group = \"base\" }]\nbase = [\"pytest\"]\n",
        )
        .unwrap();
        assert_eq!(pytest_group(&m), Some("base".to_string()));
    }

    /// Each group includes the next one twice, so the cheapest manifest that
    /// reaches the pytest declaration has 2^40 paths to it. Resolved per group,
    /// this test returns; resolved per path, it never does.
    #[test]
    fn an_include_graph_resolves_each_group_once() {
        let depth = 40;
        let mut text = String::from("[dependency-groups]\n");
        for level in 0..depth {
            let included = level + 1;
            text.push_str(&format!(
                "g{level} = [{{ include-group = \"g{included}\" }}, {{ include-group = \
                 \"g{included}\" }}]\n"
            ));
        }
        text.push_str(&format!("g{depth} = [\"pytest\"]\n"));

        let m: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(pytest_group(&m), Some("g0".to_string()));
    }

    #[test]
    fn the_members_of_a_go_workspace_follow_its_text() {
        let first = "go 1.22\nuse (\n\t./services/billing\n\t./packages/math\n)\n";
        for _ in 0..2 {
            let members = go_work_members(first);
            assert!(members.contains("services/billing") && members.contains("packages/math"));
            assert!(!members.contains("apps/web"));
        }
        let members = go_work_members("go 1.22\nuse ./apps/web\n");
        assert!(members.contains("apps/web") && !members.contains("packages/math"));
        assert!(go_work_members(first).contains("packages/math"));
    }

    #[test]
    fn go_names_and_clauses() {
        assert_eq!(go_package_name("example.com/api/v2"), "api/v2");
        assert_eq!(go_package_name("example.com/api"), "api");
        assert_eq!(binary_name("example.com/api/v2"), "api");
        assert_eq!(
            package_clause("/* a\n b */\n// c\npackage main // x\n"),
            Some("main")
        );
        assert_eq!(package_clause("package lib;"), Some("lib"));
        assert_eq!(
            go_work_uses("go 1.22\nuse ./a\nuse (\n\t./b // c\n\t\"./c\"\n)\n"),
            ["a", "b", "c"]
        );
    }
}
