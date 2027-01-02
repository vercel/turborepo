#![allow(clippy::unwrap_used, clippy::expect_used)]
#![allow(clippy::disallowed_methods)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Instant,
};

use turborepo_trace_core::{
    Fact, RefFlags, RefKind, Span, Target, TraceOptions, Tracer, UncertaintyKind,
};
use turborepo_trace_lang_rust::{
    RustLanguage,
    macros::{
        FallbackReason, MacroFact, MacroFileNode, MacroRefinementPlan, MacroWorkspaceInput,
        package_dir_from_manifest_path, parse_package_edge_ident, probe_path_on_disk,
        resolve as resolve_macros,
    },
    manifest::Manifest,
};

struct DepInfo {
    root: PathBuf,
    mtime: std::time::SystemTime,
    deps: BTreeSet<PathBuf>,
}

fn unescape_split(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                cur.push(' ');
                chars.next();
            }
            ' ' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn parse_depinfo(path: &Path, ws_root: &Path) -> Option<DepInfo> {
    let text = std::fs::read_to_string(path).ok()?;
    let first = text
        .lines()
        .find(|l| !l.starts_with('#') && l.contains(": "))?;
    let (_, rest) = first.split_once(": ")?;
    let mut deps = BTreeSet::new();
    let mut root = None;
    for d in unescape_split(rest) {
        let p = PathBuf::from(&d);
        let p = if p.is_absolute() { p } else { ws_root.join(p) };
        let p = turborepo_trace_core::fs::normalize(&p);
        if root.is_none() {
            root = Some(p.clone());
        }
        deps.insert(p);
    }
    Some(DepInfo {
        mtime: std::fs::metadata(path).and_then(|m| m.modified()).ok()?,
        root: root?,
        deps,
    })
}

fn collect_depinfo(target: &Path, ws_root: &Path) -> Vec<DepInfo> {
    let mut profile_dirs = vec![target.join("debug")];
    if let Ok(rd) = std::fs::read_dir(target) {
        for entry in rd.filter_map(Result::ok) {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let candidate = entry.path().join("debug");
                if candidate.is_dir() {
                    profile_dirs.push(candidate);
                }
            }
        }
    }

    let mut files = Vec::new();
    for profile in profile_dirs {
        if let Ok(rd) = std::fs::read_dir(profile.join("deps")) {
            files.extend(
                rd.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == "d")),
            );
        }
        if let Ok(rd) = std::fs::read_dir(profile.join("build")) {
            for e in rd.filter_map(Result::ok) {
                if let Ok(inner) = std::fs::read_dir(e.path()) {
                    files.extend(inner.filter_map(Result::ok).map(|e| e.path()).filter(|p| {
                        p.extension().is_some_and(|e| e == "d")
                            && p.file_name().is_some_and(|n| {
                                n.to_string_lossy().starts_with("build_script_build")
                            })
                    }));
                }
            }
        }
    }
    files.sort();
    files
        .iter()
        .filter_map(|f| parse_depinfo(f, ws_root))
        .filter(|d| d.root.extension().is_some_and(|e| e == "rs"))
        .collect()
}

#[derive(Default)]
struct Report {
    crates: usize,
    exact: usize,
    rustc_files: BTreeSet<PathBuf>,
    our_files: BTreeSet<PathBuf>,
    by_category: BTreeMap<&'static str, Vec<(PathBuf, PathBuf)>>,
}

#[test]
#[ignore = "needs a cargo-built project: set TURBO_TRACE_DEBUG_DEPINFO_ROOT"]
fn depinfo_differential() {
    let Some(root) = std::env::var_os("TURBO_TRACE_DEBUG_DEPINFO_ROOT").map(PathBuf::from) else {
        eprintln!("TURBO_TRACE_DEBUG_DEPINFO_ROOT not set; skipping");
        return;
    };
    let root = root.canonicalize().expect("root exists");
    let target = std::env::var_os("TURBO_TRACE_DEBUG_DEPINFO_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let infos = collect_depinfo(&target, &root);
    assert!(
        !infos.is_empty(),
        "no dep-info files below {}",
        target.display()
    );

    let roots: BTreeSet<PathBuf> = infos.iter().map(|d| d.root.clone()).collect();
    let roots: Vec<PathBuf> = roots.into_iter().filter(|r| r.is_file()).collect();
    let tracer = Tracer::builder()
        .base(&root)
        .cwd(&root)
        .language(RustLanguage::new())
        .build()
        .expect("tracer");
    let t0 = Instant::now();
    let trace = tracer.trace(&roots).expect("trace");
    let trace_time = t0.elapsed();

    let mut adj: HashMap<PathBuf, Vec<(PathBuf, bool)>> = HashMap::new();
    let mut uncertain_files: BTreeSet<PathBuf> = BTreeSet::new();
    for e in trace.edges() {
        let Some(from) = trace.path(e.from).map(Path::to_path_buf) else {
            continue;
        };
        if let Some(u) = &e.uncertainty
            && matches!(
                u.kind,
                UncertaintyKind::ComputedSpecifier
                    | UncertaintyKind::GeneratedFile
                    | UncertaintyKind::EnvDependent
                    | UncertaintyKind::UnresolvedSpecifier
                    | UncertaintyKind::PartialSpecifier
            )
            && matches!(e.kind, RefKind::Mod | RefKind::Embed)
        {
            uncertain_files.insert(from.clone());
        }
        let manifest = e.kind == RefKind::Manifest
            && e.phase == turborepo_trace_core::Phase::Build
            && &*e.spec == "workspace Cargo.toml";
        if !matches!(e.kind, RefKind::Mod | RefKind::Embed) && !manifest {
            continue;
        }
        if let Target::File(id) = &e.to
            && let Some(p) = trace.path(*id)
        {
            adj.entry(from)
                .or_default()
                .push((p.to_path_buf(), e.flags.contains(RefFlags::CONDITIONAL)));
        }
    }
    let closure = |r: &Path| -> (BTreeMap<PathBuf, bool>, bool) {
        let mut seen: BTreeMap<PathBuf, bool> = BTreeMap::new();
        let mut stack = vec![(r.to_path_buf(), false)];
        let mut uncertain = false;
        while let Some((p, cond)) = stack.pop() {
            match seen.get(&p) {
                Some(&c) if c <= cond => continue,
                _ => {}
            }
            seen.insert(p.clone(), cond);
            uncertain |= uncertain_files.contains(&p);
            for (q, c) in adj.get(&p).into_iter().flatten() {
                stack.push((q.clone(), cond || *c));
            }
        }
        (seen, uncertain)
    };

    let mut rep = Report::default();
    let mut by_root: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut built: BTreeMap<PathBuf, std::time::SystemTime> = BTreeMap::new();
    for d in &infos {
        by_root
            .entry(d.root.clone())
            .or_default()
            .extend(d.deps.iter().cloned());
        let t = built.entry(d.root.clone()).or_insert(d.mtime);
        *t = (*t).min(d.mtime);
    }
    let newer = |f: &Path, r: &Path| -> bool {
        let m = std::fs::metadata(f).and_then(|m| m.modified()).ok();
        matches!((m, built.get(r)), (Some(m), Some(b)) if m > *b)
    };
    for (r, rustc) in &by_root {
        rep.crates += 1;
        let (ours, uncertain) = closure(r);
        let mut ok = true;
        for f in rustc {
            rep.rustc_files.insert(f.clone());
            if ours.contains_key(f) {
                continue;
            }
            ok = false;
            let cat = if f.components().any(|c| c.as_os_str() == "out")
                && f.starts_with(target.join("debug/build"))
            {
                "generated"
            } else if newer(r, r) || !f.exists() {
                "changed since build"
            } else if uncertain {
                "uncertain (missing)"
            } else {
                "uncategorized (missing)"
            };
            rep.by_category
                .entry(cat)
                .or_default()
                .push((r.clone(), f.clone()));
        }
        for (f, cond) in &ours {
            rep.our_files.insert(f.clone());
            if rustc.contains(f) {
                continue;
            }
            ok = false;
            let cat = if *cond {
                "conditional (extra)"
            } else if newer(f, r) || newer(r, r) {
                "changed since build"
            } else {
                "uncategorized (extra)"
            };
            rep.by_category
                .entry(cat)
                .or_default()
                .push((r.clone(), f.clone()));
        }
        if ok {
            rep.exact += 1;
        }
    }

    let short = |p: &Path| -> String {
        let s = p.display().to_string();
        let home = std::env::var("HOME").unwrap_or_default();
        s.replace(&root.display().to_string(), "<root>")
            .replace(&format!("{home}/.cargo/registry/src/"), "<registry>/")
    };
    println!("dep-info differential for {}", root.display());
    println!(
        "  dep-info files: {}, crate roots: {}, exact matches: {}",
        infos.len(),
        rep.crates,
        rep.exact
    );
    println!(
        "  rustc source files: {}, our module-closure files: {}, trace total files: {}, trace \
         time: {:?}",
        rep.rustc_files.len(),
        rep.our_files.len(),
        trace.files().len(),
        trace_time
    );
    for (cat, items) in &rep.by_category {
        println!("  {cat}: {}", items.len());
        for (r, f) in items.iter().take(40) {
            println!("    {} <- {}", short(f), short(r));
        }
    }
    let missing = rep
        .by_category
        .get("uncategorized (missing)")
        .map_or(0, Vec::len);
    assert_eq!(missing, 0, "rustc read files we did not trace (see above)");
}

#[derive(Debug, PartialEq, Eq)]
struct SelectionAudit {
    must_run: BTreeSet<String>,
    trace_direct: BTreeSet<String>,
    conservative_extra: BTreeSet<String>,
    missed: BTreeSet<String>,
}

struct OracleSnapshot {
    ws_root: PathBuf,
    depinfo_by_root: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    test_roots: BTreeSet<PathBuf>,
    test_dep_libs: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
}

impl OracleSnapshot {
    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(&self.ws_root)
            .expect("path inside workspace")
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn inputs_of(&self, root_rel: &str) -> BTreeSet<String> {
        let root = self.ws_root.join(root_rel);
        self.depinfo_by_root
            .get(&root)
            .into_iter()
            .flatten()
            .filter(|p| p.starts_with(&self.ws_root))
            .map(|p| self.rel(p))
            .collect()
    }

    fn must_run_for_change(&self, changed_rel: &str) -> BTreeSet<String> {
        let changed = turborepo_trace_core::fs::normalize(&self.ws_root.join(changed_rel));
        let mut out = BTreeSet::new();
        for test_root in &self.test_roots {
            let direct = self
                .depinfo_by_root
                .get(test_root)
                .is_some_and(|deps| deps.contains(&changed));
            let via_dep_lib = self.test_dep_libs.get(test_root).is_some_and(|libs| {
                libs.iter().any(|lib| {
                    self.depinfo_by_root
                        .get(lib)
                        .is_some_and(|deps| deps.contains(&changed))
                })
            });
            if direct || via_dep_lib {
                out.insert(self.rel(test_root));
            }
        }
        out
    }
}

struct TraceSnapshot {
    closure_by_root: BTreeMap<String, BTreeSet<String>>,
    uncertain_roots: BTreeSet<String>,
    open_uncertainties: Vec<(String, UncertaintyKind, String)>,
}

impl TraceSnapshot {
    fn audit(&self, oracle: &OracleSnapshot, changed_rel: &str) -> SelectionAudit {
        let must_run = oracle.must_run_for_change(changed_rel);
        let trace_direct: BTreeSet<String> = self
            .closure_by_root
            .iter()
            .filter(|(_, files)| files.contains(changed_rel))
            .map(|(root, _)| root.clone())
            .collect();
        let today_selected: BTreeSet<String> =
            trace_direct.union(&self.uncertain_roots).cloned().collect();
        let conservative_extra = today_selected.difference(&must_run).cloned().collect();
        let missed = must_run.difference(&today_selected).cloned().collect();
        SelectionAudit {
            must_run,
            trace_direct,
            conservative_extra,
            missed,
        }
    }
}

struct MacroWorkspace {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    targets: PathBuf,
    build_seq: usize,
}

fn canonical_root(path: &Path) -> PathBuf {
    let p = path.canonicalize().expect("canonical path");
    #[cfg(windows)]
    {
        if let Some(stripped) = p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
            return turborepo_trace_core::fs::normalize(Path::new(stripped));
        }
    }
    turborepo_trace_core::fs::normalize(&p)
}

impl MacroWorkspace {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = canonical_root(tmp.path());
        let root = base.join("ws");
        let targets = base.join("targets");
        std::fs::create_dir_all(&root).expect("create ws");
        std::fs::create_dir_all(&targets).expect("create targets");
        let ws = Self {
            _tmp: tmp,
            root,
            targets,
            build_seq: 0,
        };
        ws.seed_baseline();
        ws
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(path, content).expect("write fixture file");
    }

    fn remove(&self, rel: &str) {
        std::fs::remove_file(self.root.join(rel)).expect("remove fixture file");
    }

    fn move_path(&self, from_rel: &str, to_rel: &str) {
        let dst = self.root.join(to_rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).expect("create move destination");
        }
        std::fs::rename(self.root.join(from_rel), dst).expect("move fixture path");
    }

    fn seed_baseline(&self) {
        self.write(
            "Cargo.toml",
            r#"[workspace]
resolver = "2"
members = [
    "crates/macro_provider",
    "crates/wrapper",
    "crates/alpha",
    "crates/beta",
    "crates/plain",
    "crates/indirect",
    "crates/unrelated",
]
"#,
        );

        self.write(
            "crates/macro_provider/Cargo.toml",
            r#"[package]
name = "macro_provider"
version = "0.1.0"
edition = "2021"
"#,
        );
        self.write(
            "crates/macro_provider/src/lib.rs",
            r#"#[macro_export]
macro_rules! register {
    () => {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/test_config.trs"));
    };
}

pub fn helper() -> &'static str {
    "helper"
}
"#,
        );

        self.write(
            "crates/wrapper/Cargo.toml",
            r#"[package]
name = "wrapper"
version = "0.1.0"
edition = "2021"

[dependencies]
macro_provider = { path = "../macro_provider" }
"#,
        );
        self.write(
            "crates/wrapper/src/lib.rs",
            r#"pub use macro_provider;
pub use macro_provider::register as register_alias;

#[macro_export]
macro_rules! register_via_wrapper {
    () => {
        $crate::macro_provider::register!();
    };
}
"#,
        );

        self.write(
            "crates/alpha/Cargo.toml",
            r#"[package]
name = "alpha"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
macro_provider = { path = "../macro_provider" }
"#,
        );
        self.write("crates/alpha/src/lib.rs", "");
        self.write(
            "crates/alpha/tests/test_config.trs",
            "const CONFIG_NAME: &str = \"alpha\";\n",
        );
        self.write(
            "crates/alpha/tests/first.rs",
            r#"macro_provider::register!();

#[test]
fn reads_alpha_config() {
    assert_eq!(CONFIG_NAME, "alpha");
}
"#,
        );
        self.write(
            "crates/alpha/tests/second/main.rs",
            r#"mod setup;

#[test]
fn reads_alpha_config_from_submodule() {
    assert_eq!(setup::config_name(), "alpha");
}
"#,
        );
        self.write(
            "crates/alpha/tests/second/setup.rs",
            r#"macro_provider::register!();

pub fn config_name() -> &'static str {
    CONFIG_NAME
}
"#,
        );

        self.write(
            "crates/beta/Cargo.toml",
            r#"[package]
name = "beta"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
macro_provider = { path = "../macro_provider" }
"#,
        );
        self.write("crates/beta/src/lib.rs", "");
        self.write(
            "crates/beta/tests/test_config.trs",
            "const CONFIG_NAME: &str = \"beta\";\n",
        );
        self.write(
            "crates/beta/tests/suite.rs",
            r#"macro_provider::register!();

#[test]
fn reads_beta_config() {
    assert_eq!(CONFIG_NAME, "beta");
}
"#,
        );

        self.write(
            "crates/plain/Cargo.toml",
            r#"[package]
name = "plain"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
macro_provider = { path = "../macro_provider" }
"#,
        );
        self.write("crates/plain/src/lib.rs", "");
        self.write(
            "crates/plain/tests/suite.rs",
            r#"#[test]
fn uses_helper_without_macro() {
    assert_eq!(macro_provider::helper(), "helper");
}
"#,
        );

        self.write(
            "crates/indirect/Cargo.toml",
            r#"[package]
name = "indirect"
version = "0.1.0"
edition = "2021"

[dev-dependencies]
wrapper = { path = "../wrapper" }
"#,
        );
        self.write("crates/indirect/src/lib.rs", "");
        self.write(
            "crates/indirect/tests/test_config.trs",
            "include!(\"extra_config.trs\");\n",
        );
        self.write(
            "crates/indirect/tests/extra_config.trs",
            "const CONFIG_NAME: &str = \"indirect\";\n",
        );
        self.write(
            "crates/indirect/tests/suite.rs",
            r#"wrapper::register_via_wrapper!();

#[test]
fn reads_indirect_config() {
    assert_eq!(CONFIG_NAME, "indirect");
}
"#,
        );
        self.write(
            "crates/indirect/tests/reexport.rs",
            r#"wrapper::register_alias!();

#[test]
fn reads_reexported_macro_config() {
    assert_eq!(CONFIG_NAME, "indirect");
}
"#,
        );

        self.write(
            "crates/unrelated/Cargo.toml",
            r#"[package]
name = "unrelated"
version = "0.1.0"
edition = "2021"
"#,
        );
        self.write("crates/unrelated/src/lib.rs", "");
        self.write(
            "crates/unrelated/tests/suite.rs",
            r#"#[test]
fn stays_independent() {
    assert_eq!(2 + 2, 4);
}
"#,
        );
        self.write("docs/notes.md", "baseline\n");
    }

    fn fresh_target_dir(&mut self) -> PathBuf {
        let dir = self.targets.join(format!("build-{}", self.build_seq));
        self.build_seq += 1;
        dir
    }

    fn cargo_cmd(&self, target_dir: &Path, args: &[&str]) -> Output {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        Command::new(cargo)
            .current_dir(&self.root)
            .env("CARGO_TARGET_DIR", target_dir)
            .env("CARGO_INCREMENTAL", "0")
            // Run rustc directly so external wrappers do not alter emitted .d files.
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .args(args)
            .output()
            .expect("invoke cargo")
    }

    fn run_cargo(&mut self, args: &[&str]) -> Output {
        let target_dir = self.fresh_target_dir();
        self.cargo_cmd(&target_dir, args)
    }

    fn compile_oracle(&mut self) -> OracleSnapshot {
        let target_dir = self.fresh_target_dir();
        let build = self.cargo_cmd(
            &target_dir,
            &["test", "--workspace", "--no-run", "--offline"],
        );
        assert!(
            build.status.success(),
            "cargo test --workspace --no-run failed:\n{}",
            String::from_utf8_lossy(&build.stderr)
        );

        let mut depinfo_by_root: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
        for info in collect_depinfo(&target_dir, &self.root) {
            depinfo_by_root
                .entry(info.root)
                .or_default()
                .extend(info.deps);
        }
        assert!(
            !depinfo_by_root.is_empty(),
            "no dep-info files collected under {}",
            target_dir.display()
        );

        let meta_out = self.cargo_cmd(
            &target_dir,
            &[
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--offline",
            ],
        );
        assert!(
            meta_out.status.success(),
            "cargo metadata failed:\n{}",
            String::from_utf8_lossy(&meta_out.stderr)
        );
        let meta: serde_json::Value =
            serde_json::from_slice(&meta_out.stdout).expect("parse cargo metadata");

        let mut lib_by_pkg: HashMap<String, PathBuf> = HashMap::new();
        let mut normal_deps: HashMap<String, Vec<String>> = HashMap::new();
        let mut dev_deps: HashMap<String, Vec<String>> = HashMap::new();
        let mut pkg_tests: Vec<(String, PathBuf)> = Vec::new();

        for pkg in meta["packages"].as_array().expect("packages array") {
            let name = pkg["name"].as_str().expect("pkg name").to_owned();
            for dep in pkg["dependencies"].as_array().expect("deps array") {
                let dep_name = dep["name"].as_str().expect("dep name").to_owned();
                match dep["kind"].as_str() {
                    None => normal_deps.entry(name.clone()).or_default().push(dep_name),
                    Some("dev") => dev_deps.entry(name.clone()).or_default().push(dep_name),
                    _ => {}
                }
            }
            for target in pkg["targets"].as_array().expect("targets array") {
                let kinds: Vec<&str> = target["kind"]
                    .as_array()
                    .expect("kinds array")
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect();
                let src_path = turborepo_trace_core::fs::normalize(Path::new(
                    target["src_path"].as_str().expect("src_path"),
                ));
                if kinds.contains(&"lib") {
                    lib_by_pkg.insert(name.clone(), src_path.clone());
                }
                if kinds.contains(&"test") {
                    pkg_tests.push((name.clone(), src_path));
                }
            }
        }

        let mut test_roots = BTreeSet::new();
        let mut test_dep_libs = BTreeMap::new();
        for (pkg_name, test_root) in pkg_tests {
            test_roots.insert(test_root.clone());
            let mut visited_pkgs = BTreeSet::new();
            let mut queue = VecDeque::new();
            visited_pkgs.insert(pkg_name.clone());
            for dep in normal_deps
                .get(&pkg_name)
                .into_iter()
                .flatten()
                .chain(dev_deps.get(&pkg_name).into_iter().flatten())
            {
                if visited_pkgs.insert(dep.clone()) {
                    queue.push_back(dep.clone());
                }
            }
            while let Some(cur) = queue.pop_front() {
                for dep in normal_deps.get(&cur).into_iter().flatten() {
                    if visited_pkgs.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
            let libs: BTreeSet<PathBuf> = visited_pkgs
                .iter()
                .filter_map(|p| lib_by_pkg.get(p).cloned())
                .collect();
            test_dep_libs.insert(test_root, libs);
        }

        OracleSnapshot {
            ws_root: self.root.clone(),
            depinfo_by_root,
            test_roots,
            test_dep_libs,
        }
    }

    fn trace_snapshot(&self, oracle: &OracleSnapshot) -> TraceSnapshot {
        let roots: Vec<PathBuf> = oracle.test_roots.iter().cloned().collect();
        let tracer = Tracer::builder()
            .base(&self.root)
            .cwd(&self.root)
            .confined(true)
            .language(RustLanguage::new())
            .build()
            .expect("build tracer");
        let trace = tracer.trace(&roots).expect("trace workspace test roots");

        let rel = |p: &Path| -> String {
            p.strip_prefix(&self.root)
                .expect("traced path inside workspace")
                .to_string_lossy()
                .replace('\\', "/")
        };

        let mut open_uncertainties = Vec::new();
        let mut uncertain_files = BTreeSet::new();
        for (file_id, u, _) in trace.uncertainties() {
            if u.scope.is_none()
                && let Some(p) = trace.path(file_id)
                && p.starts_with(&self.root)
            {
                let file_rel = rel(p);
                uncertain_files.insert(file_rel.clone());
                open_uncertainties.push((file_rel, u.kind, u.detail.to_string()));
            }
        }

        let mut closure_by_root = BTreeMap::new();
        let mut uncertain_roots = BTreeSet::new();
        for root in &roots {
            let idx = trace.entry_index(root).expect("entry index");
            let root_rel = rel(root);
            let files: BTreeSet<String> = trace
                .entry_files(idx)
                .filter(|p| p.starts_with(&self.root))
                .map(&rel)
                .collect();
            if files.iter().any(|f| uncertain_files.contains(f)) {
                uncertain_roots.insert(root_rel.clone());
            }
            closure_by_root.insert(root_rel, files);
        }

        TraceSnapshot {
            closure_by_root,
            uncertain_roots,
            open_uncertainties,
        }
    }

    fn trace_snapshot_shadow(
        &self,
        oracle: &OracleSnapshot,
        stale_graph: bool,
    ) -> (TraceSnapshot, MacroRefinementPlan) {
        let roots: Vec<PathBuf> = oracle.test_roots.iter().cloned().collect();
        let tracer = Tracer::builder()
            .base(&self.root)
            .cwd(&self.root)
            .confined(true)
            .language(RustLanguage::new())
            .build()
            .expect("build tracer");
        let trace = tracer.trace(&roots).expect("trace workspace test roots");

        let rel = |p: &Path| -> String {
            p.strip_prefix(&self.root)
                .expect("traced path inside workspace")
                .to_string_lossy()
                .replace('\\', "/")
        };

        // Dense workspace file index for `macros::resolve`.
        let mut idx_by_fid = HashMap::new();
        let mut fids = Vec::new();
        for fid in trace.file_ids() {
            if let Some(p) = trace.path(fid)
                && p.starts_with(&self.root)
            {
                let idx = fids.len();
                idx_by_fid.insert(fid, idx);
                fids.push((fid, p.to_path_buf(), rel(p)));
            }
        }

        // Pre-group outgoing edges and uncertainties by dense index.
        let n = fids.len();
        let mut out_edges: Vec<Vec<&turborepo_trace_core::Edge>> = vec![Vec::new(); n];
        for e in trace.edges() {
            if let Some(&from) = idx_by_fid.get(&e.from) {
                out_edges[from].push(e);
            }
        }
        let mut uncs_by_idx: Vec<Vec<&turborepo_trace_core::Uncertainty>> = vec![Vec::new(); n];
        for (fid, u, _) in trace.uncertainties() {
            if let Some(&idx) = idx_by_fid.get(&fid) {
                uncs_by_idx[idx].push(u);
            }
        }

        let mut proc_macro_cache: HashMap<String, Option<bool>> = HashMap::new();
        let mut files = Vec::with_capacity(n);
        for (idx, &(fid, ref abs, ref path_rel)) in fids.iter().enumerate() {
            let is_rust = trace.language(fid).is_some_and(|l| l.0 == "rust");
            let facts: Vec<MacroFact> = if is_rust {
                tracer
                    .extract(abs)
                    .map(|ex| {
                        ex.facts
                            .iter()
                            .filter_map(|f| MacroFact::decode(f))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            let mut macro_inc_spans: HashSet<Span> = HashSet::new();
            for fact in &facts {
                if let MacroFact::Def(d) = fact {
                    for inc in &d.includes {
                        macro_inc_spans.insert(inc.span());
                    }
                }
            }

            let mut package_dir = None;
            let mut has_package_edge = false;
            let mut package_deps = Vec::new();
            let mut seen_deps = HashSet::new();
            let mut mod_children = Vec::new();
            let mut embed_children = Vec::new();

            for e in &out_edges[idx] {
                let Target::File(to_fid) = e.to else {
                    continue;
                };
                let Some(&to_idx) = idx_by_fid.get(&to_fid) else {
                    continue;
                };
                match e.kind {
                    RefKind::Manifest if &*e.spec == "Cargo.toml" => {
                        package_dir = package_dir_from_manifest_path(&fids[to_idx].2);
                    }
                    RefKind::Package => {
                        has_package_edge = true;
                        if let Some(ident) = parse_package_edge_ident(&e.spec)
                            && seen_deps.insert((ident.clone(), to_idx))
                        {
                            package_deps.push((ident, to_idx));
                        }
                    }
                    RefKind::Mod => {
                        mod_children.push(to_idx);
                        embed_children.push((to_idx, Some(e.span)));
                    }
                    RefKind::Embed => {
                        embed_children.push((to_idx, Some(e.span)));
                        let to_is_rust = trace.language(to_fid).is_some_and(|l| l.0 == "rust");
                        if to_is_rust && !macro_inc_spans.contains(&e.span) {
                            mod_children.push(to_idx);
                        }
                    }
                    _ => {}
                }
            }

            let mut is_proc_macro_crate = false;
            if is_rust && let Some(dir) = package_dir.as_deref() {
                let parsed = *proc_macro_cache.entry(dir.to_owned()).or_insert_with(|| {
                    let manifest_path = if dir.is_empty() {
                        self.root.join("Cargo.toml")
                    } else {
                        self.root.join(dir).join("Cargo.toml")
                    };
                    let mdir = manifest_path.parent().unwrap_or(&self.root);
                    std::fs::read_to_string(&manifest_path)
                        .ok()
                        .and_then(|text| Manifest::parse(mdir, &text).ok())
                        .map(|m| m.lib.as_ref().is_some_and(|l| l.proc_macro))
                });
                match parsed {
                    Some(is_pm) => is_proc_macro_crate = is_pm,
                    None => package_dir = None,
                }
            }

            let mut unresolved_spans = Vec::new();
            let mut has_parse_incomplete = false;
            for u in &uncs_by_idx[idx] {
                match u.kind {
                    UncertaintyKind::UnresolvedSpecifier => unresolved_spans.push(u.span),
                    UncertaintyKind::ParseIncomplete => has_parse_incomplete = true,
                    _ => {}
                }
            }

            files.push(MacroFileNode {
                path: path_rel.clone(),
                is_rust,
                is_crate_root: has_package_edge,
                package_dir,
                is_proc_macro_crate,
                facts,
                has_parse_incomplete,
                package_deps,
                mod_children,
                embed_children,
                unresolved_spans,
            });
        }

        let probe = |p: &str| probe_path_on_disk(&self.root, p);
        let plan = resolve_macros(&MacroWorkspaceInput {
            stale_graph,
            files,
            options: TraceOptions::default(),
            probe_file: &probe,
        });

        // Build refined open uncertainties: base uncertainties minus exact dropped
        // spans, plus fallback uncertainties from the refinement plan.
        let mut open_uncertainties = Vec::new();
        let mut uncertain_files = BTreeSet::new();
        for (idx, uncs) in uncs_by_idx.iter().enumerate() {
            for u in uncs {
                if u.scope.is_some() {
                    continue;
                }
                if u.kind == UncertaintyKind::UnresolvedSpecifier
                    && plan.drop_uncertainties.contains(&(idx, u.span))
                {
                    continue;
                }
                let file_rel = fids[idx].2.clone();
                uncertain_files.insert(file_rel.clone());
                open_uncertainties.push((file_rel, u.kind, u.detail.to_string()));
            }
        }
        for (idx, _reason, detail) in &plan.fallback_uncertainties {
            let file_rel = fids[*idx].2.clone();
            uncertain_files.insert(file_rel.clone());
            open_uncertainties.push((
                file_rel,
                UncertaintyKind::UnresolvedSpecifier,
                detail.clone(),
            ));
        }

        // Compute per-root file closure respecting cut decoy edges and attributed
        // inputs.
        let mut closure_by_root = BTreeMap::new();
        let mut uncertain_roots = BTreeSet::new();
        for root in &roots {
            let root_fid = trace.file_id(root).expect("root file id");
            let root_idx = idx_by_fid[&root_fid];
            let root_rel = rel(root);

            let mut visited = HashSet::new();
            let mut queue = VecDeque::new();
            visited.insert(root_idx);
            queue.push_back(root_idx);
            while let Some(cur) = queue.pop_front() {
                for e in &out_edges[cur] {
                    if let Target::File(to_fid) = e.to
                        && let Some(&to_idx) = idx_by_fid.get(&to_fid)
                        && !plan.cut_decoy_edges.contains(&(cur, to_idx))
                        && visited.insert(to_idx)
                    {
                        queue.push_back(to_idx);
                    }
                }
            }

            let mut files_set: BTreeSet<String> =
                visited.iter().map(|&idx| fids[idx].2.clone()).collect();
            for &idx in &visited {
                if let Some(attr) = plan.attributions.get(&idx) {
                    files_set.extend(attr.inputs.iter().cloned());
                    files_set.extend(attr.probes.iter().cloned());
                }
            }
            if files_set.iter().any(|f| uncertain_files.contains(f)) {
                uncertain_roots.insert(root_rel.clone());
            }
            closure_by_root.insert(root_rel, files_set);
        }

        (
            TraceSnapshot {
                closure_by_root,
                uncertain_roots,
                open_uncertainties,
            },
            plan,
        )
    }
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn macro_include_depinfo_separates_invoking_consumers_and_records_today_overselection() {
    let mut ws = MacroWorkspace::new();

    let pass = ws.run_cargo(&["test", "--workspace", "--offline"]);
    assert!(
        pass.status.success(),
        "baseline workspace tests should pass:\n{}\n{}",
        String::from_utf8_lossy(&pass.stdout),
        String::from_utf8_lossy(&pass.stderr)
    );

    let oracle = ws.compile_oracle();
    let trace = ws.trace_snapshot(&oracle);

    assert!(
        !oracle
            .inputs_of("crates/macro_provider/src/lib.rs")
            .iter()
            .any(|p| p.ends_with("test_config.trs"))
    );
    assert!(
        !oracle
            .inputs_of("crates/wrapper/src/lib.rs")
            .iter()
            .any(|p| p.ends_with("test_config.trs"))
    );
    assert!(
        !oracle
            .inputs_of("crates/alpha/src/lib.rs")
            .iter()
            .any(|p| p.ends_with("test_config.trs"))
    );
    assert_eq!(
        oracle.inputs_of("crates/alpha/tests/first.rs"),
        set(&[
            "crates/alpha/tests/first.rs",
            "crates/alpha/tests/test_config.trs",
        ])
    );
    assert_eq!(
        oracle.inputs_of("crates/alpha/tests/second/main.rs"),
        set(&[
            "crates/alpha/tests/second/main.rs",
            "crates/alpha/tests/second/setup.rs",
            "crates/alpha/tests/test_config.trs",
        ])
    );
    assert_eq!(
        oracle.inputs_of("crates/beta/tests/suite.rs"),
        set(&[
            "crates/beta/tests/suite.rs",
            "crates/beta/tests/test_config.trs",
        ])
    );
    assert_eq!(
        oracle.inputs_of("crates/plain/tests/suite.rs"),
        set(&["crates/plain/tests/suite.rs"])
    );
    assert_eq!(
        oracle.inputs_of("crates/indirect/tests/suite.rs"),
        set(&[
            "crates/indirect/tests/suite.rs",
            "crates/indirect/tests/test_config.trs",
            "crates/indirect/tests/extra_config.trs",
        ])
    );
    assert_eq!(
        oracle.inputs_of("crates/indirect/tests/reexport.rs"),
        set(&[
            "crates/indirect/tests/reexport.rs",
            "crates/indirect/tests/test_config.trs",
            "crates/indirect/tests/extra_config.trs",
        ])
    );
    assert_eq!(
        oracle.inputs_of("crates/unrelated/tests/suite.rs"),
        set(&["crates/unrelated/tests/suite.rs"])
    );

    assert_eq!(
        trace.open_uncertainties.len(),
        1,
        "{:?}",
        trace.open_uncertainties
    );
    assert_eq!(
        trace.open_uncertainties[0].0,
        "crates/macro_provider/src/lib.rs"
    );
    assert_eq!(
        trace.open_uncertainties[0].1,
        UncertaintyKind::UnresolvedSpecifier
    );
    assert!(
        trace.open_uncertainties[0]
            .2
            .replace('\\', "/")
            .contains("crates/macro_provider/tests/test_config.trs"),
        "unexpected uncertainty detail: {}",
        trace.open_uncertainties[0].2
    );
    let all_macro_dependents = set(&[
        "crates/alpha/tests/first.rs",
        "crates/alpha/tests/second/main.rs",
        "crates/beta/tests/suite.rs",
        "crates/indirect/tests/reexport.rs",
        "crates/indirect/tests/suite.rs",
        "crates/plain/tests/suite.rs",
    ]);
    assert_eq!(trace.uncertain_roots, all_macro_dependents);

    assert_eq!(
        trace.audit(&oracle, "crates/alpha/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/beta/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace.audit(&oracle, "crates/beta/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&["crates/beta/tests/suite.rs"]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace.audit(&oracle, "crates/indirect/tests/extra_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
            ]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/beta/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace.audit(&oracle, "crates/alpha/tests/first.rs"),
        SelectionAudit {
            must_run: set(&["crates/alpha/tests/first.rs"]),
            trace_direct: set(&["crates/alpha/tests/first.rs"]),
            conservative_extra: set(&[
                "crates/alpha/tests/second/main.rs",
                "crates/beta/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace.audit(&oracle, "crates/wrapper/src/lib.rs"),
        SelectionAudit {
            must_run: set(&[
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
            ]),
            trace_direct: set(&[
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
            ]),
            conservative_extra: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/beta/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace.audit(&oracle, "crates/macro_provider/src/lib.rs"),
        SelectionAudit {
            must_run: all_macro_dependents.clone(),
            trace_direct: all_macro_dependents.clone(),
            conservative_extra: set(&[]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace.audit(&oracle, "crates/unrelated/tests/suite.rs"),
        SelectionAudit {
            must_run: set(&["crates/unrelated/tests/suite.rs"]),
            trace_direct: set(&["crates/unrelated/tests/suite.rs"]),
            conservative_extra: all_macro_dependents.clone(),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace.audit(&oracle, "docs/notes.md"),
        SelectionAudit {
            must_run: set(&[]),
            trace_direct: set(&[]),
            conservative_extra: all_macro_dependents,
            missed: set(&[]),
        }
    );

    ws.write(
        "crates/alpha/tests/test_config.trs",
        "const CONFIG_NAME: &str = \"mutated\";\n",
    );
    let alpha_target = ws.fresh_target_dir();
    for (bin, test_name) in [
        ("first", "reads_alpha_config"),
        ("second", "reads_alpha_config_from_submodule"),
    ] {
        let out = ws.cargo_cmd(
            &alpha_target,
            &["test", "-p", "alpha", "--test", bin, "--offline"],
        );
        assert!(
            !out.status.success(),
            "mutating alpha's config must fail alpha test binary `{bin}`"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let expected_line = format!("test {test_name} ... FAILED");
        assert!(
            stdout.contains(&expected_line),
            "expected `{expected_line}` in `{bin}` output:\n{stdout}"
        );
    }
    let others_pass = ws.run_cargo(&[
        "test",
        "-p",
        "beta",
        "-p",
        "plain",
        "-p",
        "indirect",
        "-p",
        "unrelated",
        "--offline",
    ]);
    assert!(
        others_pass.status.success(),
        "mutating alpha's config must not break other consumers:\n{}\n{}",
        String::from_utf8_lossy(&others_pass.stdout),
        String::from_utf8_lossy(&others_pass.stderr)
    );
}

#[test]
fn macro_include_missing_and_defining_crate_decoy_targets() {
    let mut ws = MacroWorkspace::new();

    let oracle_before = ws.compile_oracle();
    let trace_before = ws.trace_snapshot(&oracle_before);
    assert_eq!(
        trace_before.audit(&oracle_before, "crates/beta/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&["crates/beta/tests/suite.rs"]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );

    ws.remove("crates/beta/tests/test_config.trs");
    let beta_missing = ws.run_cargo(&["test", "-p", "beta", "--no-run", "--offline"]);
    assert!(
        !beta_missing.status.success(),
        "beta must fail to compile when its invoked test_config.trs is missing"
    );
    let stderr = String::from_utf8_lossy(&beta_missing.stderr);
    assert!(
        stderr.contains("test_config.trs"),
        "expected missing test_config.trs diagnostic, got:\n{stderr}"
    );
    let others_compile = ws.run_cargo(&[
        "test",
        "-p",
        "alpha",
        "-p",
        "plain",
        "-p",
        "indirect",
        "-p",
        "unrelated",
        "--no-run",
        "--offline",
    ]);
    assert!(
        others_compile.status.success(),
        "other consumers must still compile when beta's config is missing:\n{}",
        String::from_utf8_lossy(&others_compile.stderr)
    );

    ws.write(
        "crates/beta/tests/test_config.trs",
        "const CONFIG_NAME: &str = \"beta\";\n",
    );
    ws.write(
        "crates/macro_provider/tests/test_config.trs",
        "const CONFIG_NAME: &str = \"decoy\";\n",
    );

    let oracle = ws.compile_oracle();
    let trace = ws.trace_snapshot(&oracle);

    assert!(
        !oracle
            .inputs_of("crates/macro_provider/src/lib.rs")
            .contains("crates/macro_provider/tests/test_config.trs")
    );
    assert!(
        !oracle
            .inputs_of("crates/alpha/tests/first.rs")
            .contains("crates/macro_provider/tests/test_config.trs")
    );
    assert!(
        oracle
            .inputs_of("crates/alpha/tests/first.rs")
            .contains("crates/alpha/tests/test_config.trs")
    );
    assert!(
        trace.open_uncertainties.is_empty(),
        "decoy file in defining crate clears today's uncertainty: {:?}",
        trace.open_uncertainties
    );
    assert_eq!(
        trace.audit(&oracle, "crates/alpha/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            trace_direct: set(&[]),
            conservative_extra: set(&[]),
            missed: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
        }
    );
    assert_eq!(
        trace.audit(&oracle, "crates/beta/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&["crates/beta/tests/suite.rs"]),
            trace_direct: set(&[]),
            conservative_extra: set(&[]),
            missed: set(&["crates/beta/tests/suite.rs"]),
        }
    );
    assert_eq!(
        trace.audit(&oracle, "crates/macro_provider/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[]),
            trace_direct: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/beta/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            conservative_extra: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/beta/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
}

#[test]
fn macro_include_added_and_moved_targets() {
    let mut ws = MacroWorkspace::new();

    ws.write(
        "crates/plain/tests/test_config.trs",
        "const CONFIG_NAME: &str = \"plain\";\n",
    );
    let oracle_uninvoked = ws.compile_oracle();
    assert_eq!(
        oracle_uninvoked.inputs_of("crates/plain/tests/suite.rs"),
        set(&["crates/plain/tests/suite.rs"])
    );
    assert_eq!(
        oracle_uninvoked.must_run_for_change("crates/plain/tests/test_config.trs"),
        set(&[])
    );

    ws.write(
        "crates/plain/tests/suite.rs",
        r#"macro_provider::register!();

#[test]
fn reads_added_plain_config() {
    assert_eq!(macro_provider::helper(), "helper");
    assert_eq!(CONFIG_NAME, "plain");
}
"#,
    );
    ws.write(
        "crates/alpha/tests/third.rs",
        r#"macro_provider::register!();

#[test]
fn third_alpha_binary() {
    assert_eq!(CONFIG_NAME, "alpha");
}
"#,
    );

    let oracle_added = ws.compile_oracle();
    let trace_added = ws.trace_snapshot(&oracle_added);
    assert_eq!(
        oracle_added.inputs_of("crates/plain/tests/suite.rs"),
        set(&[
            "crates/plain/tests/suite.rs",
            "crates/plain/tests/test_config.trs",
        ])
    );
    assert_eq!(
        trace_added.audit(&oracle_added, "crates/plain/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&["crates/plain/tests/suite.rs"]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
                "crates/beta/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace_added.audit(&oracle_added, "crates/alpha/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
            ]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/beta/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace_added.audit(&oracle_added, "crates/beta/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&["crates/beta/tests/suite.rs"]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace_added.audit(&oracle_added, "crates/alpha/tests/first.rs"),
        SelectionAudit {
            must_run: set(&["crates/alpha/tests/first.rs"]),
            trace_direct: set(&["crates/alpha/tests/first.rs"]),
            conservative_extra: set(&[
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
                "crates/beta/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace_added.audit(&oracle_added, "crates/indirect/tests/extra_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
            ]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
                "crates/beta/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );

    ws.move_path("crates/beta", "crates/beta_moved");
    ws.write(
        "Cargo.toml",
        r#"[workspace]
resolver = "2"
members = [
    "crates/macro_provider",
    "crates/wrapper",
    "crates/alpha",
    "crates/beta_moved",
    "crates/plain",
    "crates/indirect",
    "crates/unrelated",
]
"#,
    );
    ws.move_path(
        "crates/alpha/tests/first.rs",
        "crates/alpha/tests/nested_first/main.rs",
    );
    ws.move_path(
        "crates/indirect/tests/extra_config.trs",
        "crates/indirect/tests/sub/moved_extra.trs",
    );
    ws.write(
        "crates/indirect/tests/test_config.trs",
        "include!(\"sub/moved_extra.trs\");\n",
    );

    let pass = ws.run_cargo(&["test", "--workspace", "--offline"]);
    assert!(
        pass.status.success(),
        "moved workspace tests should pass:\n{}\n{}",
        String::from_utf8_lossy(&pass.stdout),
        String::from_utf8_lossy(&pass.stderr)
    );

    let oracle_moved = ws.compile_oracle();
    let trace_moved = ws.trace_snapshot(&oracle_moved);

    assert_eq!(
        oracle_moved.inputs_of("crates/beta_moved/tests/suite.rs"),
        set(&[
            "crates/beta_moved/tests/suite.rs",
            "crates/beta_moved/tests/test_config.trs",
        ])
    );
    assert_eq!(
        oracle_moved.must_run_for_change("crates/beta/tests/test_config.trs"),
        set(&[])
    );
    assert_eq!(
        trace_moved.audit(&oracle_moved, "crates/beta_moved/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&["crates/beta_moved/tests/suite.rs"]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/alpha/tests/nested_first/main.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );

    assert_eq!(
        oracle_moved.inputs_of("crates/alpha/tests/nested_first/main.rs"),
        set(&[
            "crates/alpha/tests/nested_first/main.rs",
            "crates/alpha/tests/test_config.trs",
        ])
    );
    assert_eq!(
        oracle_moved.must_run_for_change("crates/alpha/tests/first.rs"),
        set(&[])
    );
    assert_eq!(
        trace_moved.audit(&oracle_moved, "crates/alpha/tests/nested_first/main.rs"),
        SelectionAudit {
            must_run: set(&["crates/alpha/tests/nested_first/main.rs"]),
            trace_direct: set(&["crates/alpha/tests/nested_first/main.rs"]),
            conservative_extra: set(&[
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
                "crates/beta_moved/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        trace_moved.audit(&oracle_moved, "crates/alpha/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/nested_first/main.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
            ]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/beta_moved/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );

    assert_eq!(
        oracle_moved.inputs_of("crates/indirect/tests/suite.rs"),
        set(&[
            "crates/indirect/tests/suite.rs",
            "crates/indirect/tests/test_config.trs",
            "crates/indirect/tests/sub/moved_extra.trs",
        ])
    );
    assert_eq!(
        oracle_moved.inputs_of("crates/indirect/tests/reexport.rs"),
        set(&[
            "crates/indirect/tests/reexport.rs",
            "crates/indirect/tests/test_config.trs",
            "crates/indirect/tests/sub/moved_extra.trs",
        ])
    );
    assert_eq!(
        oracle_moved.must_run_for_change("crates/indirect/tests/extra_config.trs"),
        set(&[])
    );
    assert_eq!(
        trace_moved.audit(&oracle_moved, "crates/indirect/tests/sub/moved_extra.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
            ]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/alpha/tests/nested_first/main.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
                "crates/beta_moved/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
}

#[test]
fn shadow_macro_refinement_narrows_config_and_unrelated_edits_without_misses() {
    let mut ws = MacroWorkspace::new();
    let oracle = ws.compile_oracle();
    let baseline = ws.trace_snapshot(&oracle);
    let (shadow, plan) = ws.trace_snapshot_shadow(&oracle, false);

    assert_eq!(plan.decisions.len(), 1);
    assert_eq!(plan.decisions[0].macro_name, "register");
    assert_eq!(plan.decisions[0].kept_live, None);
    assert!(
        plan.decisions[0].proven_sites >= 4,
        "expected proven sites for alpha (first, second/setup), beta, and indirect/reexport, got \
         {:?}",
        plan.decisions[0]
    );

    // Baseline over-selects all 6 macro_provider consumers on an unrelated file.
    assert_eq!(
        baseline
            .audit(&oracle, "crates/unrelated/src/lib.rs")
            .conservative_extra
            .len(),
        6
    );

    // Shadow refinement drops macro_provider's open uncertainty while keeping the
    // nested-expansion consumer (`indirect/tests/suite.rs` via
    // `register_via_wrapper!`) conservatively live.
    assert_eq!(
        shadow.audit(&oracle, "crates/macro_provider/src/lib.rs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/beta/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            trace_direct: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/beta/tests/suite.rs",
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            conservative_extra: set(&[]),
            missed: set(&[]),
        }
    );

    assert_eq!(
        shadow.audit(&oracle, "crates/alpha/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            trace_direct: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );

    assert_eq!(
        shadow.audit(&oracle, "crates/beta/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&["crates/beta/tests/suite.rs"]),
            trace_direct: set(&["crates/beta/tests/suite.rs"]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );

    assert_eq!(
        shadow.audit(&oracle, "crates/indirect/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
            ]),
            trace_direct: set(&["crates/indirect/tests/reexport.rs"]),
            conservative_extra: set(&[]),
            missed: set(&[]),
        }
    );

    assert_eq!(
        shadow.audit(&oracle, "crates/indirect/tests/extra_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
            ]),
            trace_direct: set(&["crates/indirect/tests/reexport.rs"]),
            conservative_extra: set(&[]),
            missed: set(&[]),
        }
    );

    assert_eq!(
        shadow.audit(&oracle, "crates/unrelated/src/lib.rs"),
        SelectionAudit {
            must_run: set(&["crates/unrelated/tests/suite.rs"]),
            trace_direct: set(&["crates/unrelated/tests/suite.rs"]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );

    assert_eq!(
        shadow.audit(&oracle, "README.md"),
        SelectionAudit {
            must_run: set(&[]),
            trace_direct: set(&[]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );
}

#[test]
fn shadow_macro_refinement_eliminates_defining_crate_decoy_misses() {
    let mut ws = MacroWorkspace::new();
    ws.write(
        "crates/macro_provider/tests/test_config.trs",
        "pub const LABEL: &str = \"defining-crate-decoy\";\n",
    );

    let oracle = ws.compile_oracle();
    let baseline = ws.trace_snapshot(&oracle);
    let (shadow, plan) = ws.trace_snapshot_shadow(&oracle, false);

    // Baseline falsely resolves to the decoy and misses alpha/beta config edits.
    assert_eq!(
        baseline
            .audit(&oracle, "crates/alpha/tests/test_config.trs")
            .missed,
        set(&[
            "crates/alpha/tests/first.rs",
            "crates/alpha/tests/second/main.rs",
        ])
    );
    assert_eq!(
        baseline
            .audit(&oracle, "crates/beta/tests/test_config.trs")
            .missed,
        set(&["crates/beta/tests/suite.rs"])
    );

    // Shadow refinement cuts the false decoy edge and attributes every proven
    // caller.
    assert!(
        !plan.cut_decoy_edges.is_empty(),
        "expected false defining-crate decoy edge to be cut"
    );
    assert_eq!(
        shadow.audit(&oracle, "crates/alpha/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            trace_direct: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        shadow.audit(&oracle, "crates/beta/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&["crates/beta/tests/suite.rs"]),
            trace_direct: set(&["crates/beta/tests/suite.rs"]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );
    // Editing the decoy itself no longer falsely pulls in alpha, beta, or plain.
    assert_eq!(
        shadow.audit(&oracle, "crates/macro_provider/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[]),
            trace_direct: set(&[]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );
}

#[test]
fn shadow_macro_refinement_invalidates_on_added_removed_and_moved_files_and_invocations() {
    let mut ws = MacroWorkspace::new();

    // 1. Add a new test target invoking the macro.
    ws.write(
        "crates/alpha/tests/third.rs",
        r#"macro_provider::register!();

#[test]
fn alpha_third_reads_config() {
    assert_eq!(CONFIG_NAME, "alpha");
}
"#,
    );
    let oracle_added = ws.compile_oracle();
    let (shadow_added, _) = ws.trace_snapshot_shadow(&oracle_added, false);
    assert_eq!(
        shadow_added.audit(&oracle_added, "crates/alpha/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
            ]),
            trace_direct: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
                "crates/alpha/tests/third.rs",
            ]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );

    // 2. Remove the invocation from `third.rs`: membership drops `third.rs`.
    ws.write(
        "crates/alpha/tests/third.rs",
        r#"#[test]
fn alpha_third_plain() {
    assert_eq!(macro_provider::helper(), "helper");
}
"#,
    );
    let oracle_removed = ws.compile_oracle();
    let (shadow_removed, _) = ws.trace_snapshot_shadow(&oracle_removed, false);
    assert_eq!(
        shadow_removed.audit(&oracle_removed, "crates/alpha/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            trace_direct: set(&[
                "crates/alpha/tests/first.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );

    // 3. Move package `beta`, test target `first.rs`, and transitive config
    //    `extra_config.trs`.
    ws.move_path("crates/beta", "crates/beta_moved");
    ws.write(
        "Cargo.toml",
        r#"[workspace]
resolver = "2"
members = [
    "crates/macro_provider",
    "crates/wrapper",
    "crates/alpha",
    "crates/beta_moved",
    "crates/plain",
    "crates/indirect",
    "crates/unrelated",
]
"#,
    );
    ws.move_path(
        "crates/alpha/tests/first.rs",
        "crates/alpha/tests/nested_first/main.rs",
    );
    ws.move_path(
        "crates/indirect/tests/extra_config.trs",
        "crates/indirect/tests/sub/moved_extra.trs",
    );
    ws.write(
        "crates/indirect/tests/test_config.trs",
        "include!(\"sub/moved_extra.trs\");\n",
    );

    let oracle_moved = ws.compile_oracle();
    let (shadow_moved, _) = ws.trace_snapshot_shadow(&oracle_moved, false);
    assert_eq!(
        shadow_moved.audit(&oracle_moved, "crates/beta_moved/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&["crates/beta_moved/tests/suite.rs"]),
            trace_direct: set(&["crates/beta_moved/tests/suite.rs"]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        shadow_moved.audit(&oracle_moved, "crates/beta/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[]),
            trace_direct: set(&[]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        shadow_moved.audit(&oracle_moved, "crates/indirect/tests/sub/moved_extra.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/indirect/tests/reexport.rs",
                "crates/indirect/tests/suite.rs",
            ]),
            trace_direct: set(&["crates/indirect/tests/reexport.rs"]),
            conservative_extra: set(&[]),
            missed: set(&[]),
        }
    );
    assert_eq!(
        shadow_moved.audit(&oracle_moved, "crates/alpha/tests/test_config.trs"),
        SelectionAudit {
            must_run: set(&[
                "crates/alpha/tests/nested_first/main.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            trace_direct: set(&[
                "crates/alpha/tests/nested_first/main.rs",
                "crates/alpha/tests/second/main.rs",
            ]),
            conservative_extra: set(&["crates/indirect/tests/suite.rs"]),
            missed: set(&[]),
        }
    );
}

#[test]
fn shadow_macro_refinement_preserves_independent_witnesses_and_fallbacks() {
    // 1. Stale graph forces full conservative fallback (drops nothing).
    let mut ws = MacroWorkspace::new();
    let oracle = ws.compile_oracle();
    let (shadow_stale, plan_stale) = ws.trace_snapshot_shadow(&oracle, true);
    assert!(plan_stale.drop_uncertainties.is_empty());
    assert_eq!(
        plan_stale.decisions[0].kept_live,
        Some(FallbackReason::StaleEvidence)
    );
    assert_eq!(
        shadow_stale
            .audit(&oracle, "README.md")
            .conservative_extra
            .len(),
        6
    );

    // 2. Unknown caller (`#[macro_use]`) stays live while proven callers still
    //    narrow.
    ws.write(
        "crates/plain/tests/suite.rs",
        r#"#[macro_use]
extern crate macro_provider;

#[test]
fn plain_macro_use_is_opaque() {
    assert_eq!(macro_provider::helper(), "helper");
}
"#,
    );
    let oracle_mu = ws.compile_oracle();
    let (shadow_mu, plan_mu) = ws.trace_snapshot_shadow(&oracle_mu, false);
    assert!(
        plan_mu
            .fallback_uncertainties
            .iter()
            .any(|(_, r, _)| *r == FallbackReason::UnknownCaller),
        "expected UnknownCaller fallback for #[macro_use], got {:?}",
        plan_mu.fallback_uncertainties
    );
    assert_eq!(
        shadow_mu.audit(&oracle_mu, "README.md"),
        SelectionAudit {
            must_run: set(&[]),
            trace_direct: set(&[]),
            conservative_extra: set(&[
                "crates/indirect/tests/suite.rs",
                "crates/plain/tests/suite.rs",
            ]),
            missed: set(&[]),
        }
    );
    // Alpha and beta are still cleanly narrowed.
    assert_eq!(
        shadow_mu
            .audit(&oracle_mu, "crates/alpha/tests/test_config.trs")
            .missed,
        set(&[])
    );
    assert!(
        !shadow_mu
            .audit(&oracle_mu, "crates/alpha/tests/test_config.trs")
            .conservative_extra
            .contains("crates/beta/tests/suite.rs")
    );

    // 3. Independent witness on `macro_provider/src/lib.rs` (outside the macro) is
    //    retained even though the macro's own `UnresolvedSpecifier` is dropped.
    let mut ws_indep = MacroWorkspace::new();
    ws_indep.write(
        "crates/macro_provider/src/lib.rs",
        r#"#[macro_export]
macro_rules! register {
    () => {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/test_config.trs"));
    };
}

#[cfg(feature = "nonexistent_extra_witness")]
const EXTRA: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/never_exists.txt"));

pub fn helper() -> &'static str {
    "helper"
}
"#,
    );
    let oracle_indep = ws_indep.compile_oracle();
    let (shadow_indep, plan_indep) = ws_indep.trace_snapshot_shadow(&oracle_indep, false);
    // The macro's span was dropped, but the independent witness stays open.
    assert_eq!(plan_indep.drop_uncertainties.len(), 1);
    assert!(
        shadow_indep.open_uncertainties.iter().any(|(f, k, d)| {
            f == "crates/macro_provider/src/lib.rs"
                && *k == UncertaintyKind::UnresolvedSpecifier
                && d.contains("never_exists.txt")
        }),
        "independent witness must remain open, got {:?}",
        shadow_indep.open_uncertainties
    );
    // Every consumer stays live due to the independent witness.
    assert_eq!(
        shadow_indep
            .audit(&oracle_indep, "README.md")
            .conservative_extra
            .len(),
        6
    );

    // 4. Custom-path macro (metavariable in include path) stays completely live.
    let mut ws_custom = MacroWorkspace::new();
    ws_custom.write(
        "crates/macro_provider/src/lib.rs",
        r#"#[macro_export]
macro_rules! register {
    ($rel:literal) => {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), $rel));
    };
    () => {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/test_config.trs"));
    };
}

pub fn helper() -> &'static str {
    "helper"
}
"#,
    );
    let oracle_custom = ws_custom.compile_oracle();
    let (shadow_custom, plan_custom) = ws_custom.trace_snapshot_shadow(&oracle_custom, false);
    assert!(plan_custom.drop_uncertainties.is_empty());
    assert_eq!(
        plan_custom.decisions[0].kept_live,
        Some(FallbackReason::CustomPath)
    );
    assert_eq!(
        shadow_custom
            .audit(&oracle_custom, "README.md")
            .conservative_extra
            .len(),
        6
    );
}
