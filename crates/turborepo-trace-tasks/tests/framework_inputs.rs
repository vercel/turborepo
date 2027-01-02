#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use turborepo_trace_core::{DirCache, Fsx, Observations, UncertaintyKind, fsx};
use turborepo_trace_frameworks::{
    Framework, FrameworkInputs, Target as FwTarget, TestPattern,
    jest::Jest,
    nextjs::{LoadOptions as NextLoadOptions, NextApp},
    nodetest,
    pattern::CompiledPattern,
    playwright::Playwright,
    vitest::Vitest,
};
use turborepo_trace_tasks::{
    Options, Task, TaskSet, discover_with_fs,
    registry::Recognition,
    sources::Workspace,
    spec::{Membership, TaskId, TestRun},
};

fn framework_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures/frameworks")
        .canonicalize()
        .expect("framework fixtures dir")
}

fn recording_fs() -> Fsx {
    Fsx::new(Arc::new(DirCache::with_recording()))
}

fn plain_fs() -> Fsx {
    Fsx::new(Arc::new(DirCache::new()))
}

fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let meta = std::fs::symlink_metadata(entry.path()).unwrap();
        let target = dst.join(entry.file_name());
        if meta.file_type().is_symlink() {
            #[cfg(unix)]
            {
                let link_target = std::fs::read_link(entry.path()).unwrap();
                std::os::unix::fs::symlink(&link_target, &target).unwrap();
            }
            #[cfg(windows)]
            {
                let link_target = std::fs::read_link(entry.path()).unwrap();
                if entry.path().is_dir() {
                    std::os::windows::fs::symlink_dir(&link_target, &target).unwrap();
                } else {
                    std::os::windows::fs::symlink_file(&link_target, &target).unwrap();
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                let resolved = entry.path().canonicalize().unwrap();
                if resolved.is_dir() {
                    copy_tree(&resolved, &target);
                } else {
                    std::fs::copy(&resolved, &target).unwrap();
                }
            }
        } else if meta.is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn stage_fixture(name: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    copy_tree(&framework_fixtures().join(name), tmp.path());
    let root = tmp.path().canonicalize().unwrap();
    (tmp, root)
}

fn write_file(root: &Path, rel: &str, contents: &str) -> PathBuf {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&p, contents).unwrap();
    fsx::normalize(&p)
}

fn set_scripts(pkg_dir: &Path, fallback_name: &str, scripts: &[(&str, &str)]) {
    let manifest_path = pkg_dir.join("package.json");
    let mut doc: serde_json::Value = std::fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({ "name": fallback_name, "private": true }));
    let obj = doc.as_object_mut().expect("package.json object");
    let mut map = serde_json::Map::new();
    for (k, v) in scripts {
        map.insert((*k).to_owned(), serde_json::Value::String((*v).to_owned()));
    }
    obj.insert("scripts".to_owned(), serde_json::Value::Object(map));
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
}

fn discover_single(root: &Path) -> (Workspace, TaskSet) {
    let ws = common::workspace(root);
    let fs = recording_fs();
    let set = discover_with_fs(&fs, &ws, &Options::default());
    (ws, set)
}

fn task<'a>(set: &'a TaskSet, pkg_rel: &str, name: &str) -> &'a Task {
    let id = TaskId::script(pkg_rel, name);
    set.get(&id).unwrap_or_else(|| {
        let have: Vec<String> = set.tasks.iter().map(|t| t.id.to_string()).collect();
        panic!("missing task `{id}`; discovered: {have:?}")
    })
}

fn load_next_app(root: &Path) -> NextApp {
    let package_name = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_owned));
    let model = turborepo_trace_testkit::repo_model(root);
    let microfrontends = model
        .get()
        .microfrontends(root, root, package_name.as_deref());
    NextApp::load_with(
        &plain_fs(),
        root,
        &NextLoadOptions {
            microfrontends: Some(microfrontends),
            ..Default::default()
        },
    )
}

fn path_in_observations(obs: &Observations, path: &Path) -> bool {
    let p = fsx::normalize(path);
    if obs.reads.iter().any(|r| fsx::normalize(r) == p)
        || obs.path_reads.iter().any(|r| fsx::normalize(r) == p)
        || obs.view_reads.iter().any(|r| fsx::normalize(r) == p)
        || obs.loader_reads.iter().any(|r| fsx::normalize(r) == p)
        || obs.missing.iter().any(|m| {
            let m = fsx::normalize(m);
            m == p || p.starts_with(&m) || m.starts_with(&p)
        })
        || obs.listings.iter().any(|(dir, pat)| {
            let dir = fsx::normalize(dir);
            if let Ok(rel) = p.strip_prefix(&dir) {
                if pat == "**" {
                    return true;
                }
                CompiledPattern::new(&TestPattern::Glob(pat.clone()))
                    .matches(&rel.to_string_lossy().replace('\\', "/"))
            } else {
                false
            }
        })
    {
        return true;
    }
    obs.key.iter().any(|k| path_in_observations(k, &p))
}

fn membership_covers(m: &Membership, ws: &Workspace, path: &Path) -> bool {
    let dir = fsx::normalize(&m.dir);
    let p = fsx::normalize(path);
    let Ok(rel) = p.strip_prefix(&dir) else {
        return false;
    };
    if m.own {
        let in_nested_member = ws
            .packages
            .iter()
            .filter(|pkg| pkg.dir != dir && pkg.dir.starts_with(&dir))
            .any(|pkg| p.starts_with(&pkg.dir));
        if in_nested_member {
            return false;
        }
    }
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let included = if m.pattern == "**" || m.pattern == "**/*" {
        true
    } else {
        CompiledPattern::new(&TestPattern::Glob(m.pattern.clone())).matches(&rel_str)
    };
    if !included {
        return false;
    }
    !m.exclude
        .iter()
        .any(|ex| CompiledPattern::new(&TestPattern::Glob(ex.clone())).matches(&rel_str))
}

/// Independent selection oracle: returns true when mutating or creating `path`
/// selects `task` through its discovered spec or recorded filesystem
/// observations.
fn selects_path(task: &Task, ws: &Workspace, path: &Path) -> bool {
    let p = fsx::normalize(path);
    if task.spec.configs.iter().any(|c| fsx::normalize(c) == p)
        || task.spec.definition.iter().any(|d| fsx::normalize(d) == p)
        || task.spec.entries.iter().any(|e| {
            let ep = fsx::normalize(&e.path);
            ep == p || p.starts_with(&ep)
        })
        || task.spec.inputs.iter().any(|i| {
            let ip = fsx::normalize(i);
            ip == p || p.starts_with(&ip)
        })
        || task
            .spec
            .memberships
            .iter()
            .any(|m| membership_covers(m, ws, &p))
    {
        return true;
    }
    path_in_observations(&task.observations, &p)
}

fn spec_covers_path(task: &Task, ws: &Workspace, path: &Path) -> bool {
    let p = fsx::normalize(path);
    task.spec.configs.iter().any(|c| fsx::normalize(c) == p)
        || task.spec.definition.iter().any(|d| fsx::normalize(d) == p)
        || task.spec.entries.iter().any(|e| {
            let ep = fsx::normalize(&e.path);
            ep == p || p.starts_with(&ep)
        })
        || task.spec.inputs.iter().any(|i| {
            let ip = fsx::normalize(i);
            ip == p || p.starts_with(&ip)
        })
        || task
            .spec
            .memberships
            .iter()
            .any(|m| membership_covers(m, ws, &p))
}

fn runs_cover_test_file(task: &Task, framework: &str, test_file: &Path) -> bool {
    let tf = fsx::normalize(test_file);
    task.spec.runs.iter().any(|r| match r {
        TestRun::Tests { framework: fw, dir } if fw == framework => {
            let d = fsx::normalize(dir);
            tf.starts_with(&d) || tf == d
        }
        TestRun::Tests { framework: fw, .. } if fw == nodetest::UNMAPPED => true,
        TestRun::Unknown { .. } | TestRun::Computed { .. } => true,
        _ => false,
    })
}

fn assert_discovered_matches_framework_inputs(
    task: &Task,
    ws: &Workspace,
    recognizer: &str,
    fi: &FrameworkInputs,
    always_partial: bool,
) {
    assert!(
        task.commands
            .iter()
            .any(|c| c.recognizer == Some(recognizer)),
        "expected recognizer `{recognizer}` for {}, got {:?}",
        task.id,
        task.commands
    );

    let expect_partial = always_partial || fi.is_partial();
    if expect_partial {
        assert_ne!(
            task.recognition(),
            Recognition::Full,
            "partial framework inputs must not yield Full recognition for {}",
            task.id
        );
    } else {
        assert_eq!(
            task.recognition(),
            Recognition::Full,
            "complete framework inputs should yield Full recognition for {}; uncertainties={:?}",
            task.id,
            task.spec.uncertainties
        );
    }

    if let Some(cfg) = &fi.config_file {
        let cfg = fsx::normalize(cfg);
        assert!(
            task.spec.configs.iter().any(|c| fsx::normalize(c) == cfg),
            "missing top-level config {} in {:?}",
            cfg.display(),
            task.spec.configs
        );
        assert!(
            task.spec
                .definition
                .iter()
                .any(|d| fsx::normalize(d) == cfg),
            "missing top-level config {} in definition {:?}",
            cfg.display(),
            task.spec.definition
        );
    }

    for u in &fi.uncertainties {
        assert!(
            task.spec
                .uncertainties
                .iter()
                .any(|tu| tu.kind == u.kind && tu.detail.contains(&u.detail)),
            "missing top-level uncertainty {u:?} in {:?}",
            task.spec.uncertainties
        );
    }

    let enum_fs = plain_fs();
    for p in &fi.projects {
        if let Some(cfg) = &p.config_file {
            let cfg = fsx::normalize(cfg);
            assert!(
                task.spec.configs.iter().any(|c| fsx::normalize(c) == cfg),
                "missing project config {} in {:?}",
                cfg.display(),
                task.spec.configs
            );
            assert!(
                task.spec
                    .definition
                    .iter()
                    .any(|d| fsx::normalize(d) == cfg),
                "missing project config {} in definition {:?}",
                cfg.display(),
                task.spec.definition
            );
        }

        for cfg in &p.global.config_files {
            let cfg = fsx::normalize(cfg);
            assert!(
                task.spec.configs.iter().any(|c| fsx::normalize(c) == cfg),
                "missing global config {} in {:?}",
                cfg.display(),
                task.spec.configs
            );
        }

        for entry in &p.global.js_entries {
            let entry = fsx::normalize(entry);
            assert!(
                task.spec
                    .entries
                    .iter()
                    .any(|e| fsx::normalize(&e.path) == entry),
                "missing js_entry {} in {:?}",
                entry.display(),
                task.spec.entries
            );
        }

        for entry in &p.global.entries {
            if let FwTarget::Path(path) = &entry.target {
                let path = fsx::normalize(path);
                assert!(
                    task.spec
                        .entries
                        .iter()
                        .any(|e| fsx::normalize(&e.path) == path),
                    "missing path entry {} in {:?}",
                    path.display(),
                    task.spec.entries
                );
            }
        }

        for probe in &p.global.probes {
            let probe = fsx::normalize(probe);
            assert!(
                task.spec.inputs.iter().any(|i| fsx::normalize(i) == probe),
                "missing probe {} in {:?}",
                probe.display(),
                task.spec.inputs
            );
        }

        let expected_roots: Vec<PathBuf> = if p.discovery.roots.is_empty() {
            vec![fsx::normalize(&p.root_dir)]
        } else {
            p.discovery
                .roots
                .iter()
                .map(|r| fsx::normalize(r))
                .collect()
        };
        for root in &expected_roots {
            assert!(
                task.spec.runs.iter().any(|r| matches!(
                    r,
                    TestRun::Tests { framework, dir }
                        if framework == fi.framework && fsx::normalize(dir) == *root
                )),
                "missing TestRun::Tests({}, {}) in {:?}",
                fi.framework,
                root.display(),
                task.spec.runs
            );
        }

        for u in &p.uncertainties {
            assert!(
                task.spec
                    .uncertainties
                    .iter()
                    .any(|tu| tu.kind == u.kind && tu.detail.contains(&u.detail)),
                "missing project uncertainty {u:?} in {:?}",
                task.spec.uncertainties
            );
        }

        // Conservative selection: every real test file discovered by the
        // framework must be covered by both task spec inputs/memberships and
        // task test runs.
        for test_file in p.discovery.enumerate(&enum_fs) {
            assert!(
                spec_covers_path(task, ws, &test_file),
                "task {} spec failed to select enumerated test {}",
                task.id,
                test_file.display()
            );
            assert!(
                runs_cover_test_file(task, fi.framework, &test_file),
                "task {} runs failed to cover enumerated test {} (runs={:?})",
                task.id,
                test_file.display(),
                task.spec.runs
            );
        }
    }
}

fn assert_provenance_tracks(
    task: &Task,
    pkg_dir: &Path,
    expected_read_files: &[PathBuf],
    expected_missing_probes: &[PathBuf],
) {
    assert!(
        task.sources.contains(&"npm"),
        "expected npm source on {}, got {:?}",
        task.id,
        task.sources
    );
    let manifest = fsx::normalize(&pkg_dir.join("package.json"));
    assert!(
        task.files.iter().any(|f| fsx::normalize(f) == manifest),
        "expected {} in task.files {:?}",
        manifest.display(),
        task.files
    );
    for read in expected_read_files {
        assert!(
            path_in_observations(&task.observations, read),
            "expected {} in task.observations (reads={:?}, missing={:?})",
            read.display(),
            task.observations.reads,
            task.observations.missing
        );
    }
    for probe in expected_missing_probes {
        let in_inputs = task
            .spec
            .inputs
            .iter()
            .any(|i| fsx::normalize(i) == fsx::normalize(probe));
        let in_obs = path_in_observations(&task.observations, probe);
        assert!(
            in_inputs || in_obs,
            "expected missing config probe {} in spec.inputs or observations",
            probe.display()
        );
    }
}

#[test]
fn literal_jest_fixtures_match_framework_inputs() {
    for (fixture_name, config_rel, scripts, expected_helpers) in [
        (
            "jest-basic",
            "jest.config.js",
            vec![
                ("test", "jest"),
                ("test:cfg", "jest -c jest.config.js"),
                ("test:wrapped", "cross-env CI=1 pnpm exec jest"),
            ],
            vec!["jest.config.js", "jest.base.js"],
        ),
        (
            "jest-projects",
            "jest.config.js",
            vec![("test", "jest")],
            vec!["jest.config.js", "packages/a/jest.config.ts"],
        ),
        (
            "jest-rootdir",
            "config/jest.config.mjs",
            vec![("test", "jest -c config/jest.config.mjs")],
            vec!["config/jest.config.mjs", "config/preset.json"],
        ),
        (
            "jest-next-async",
            "jest.config.ts",
            vec![("test", "jest")],
            vec!["jest.config.ts"],
        ),
    ] {
        let (_tmp, root) = stage_fixture(fixture_name);
        set_scripts(&root, fixture_name, &scripts);
        let fi = Jest.load(&root.join(config_rel), &plain_fs());
        assert!(
            !fi.is_partial(),
            "{fixture_name} expected complete FrameworkInputs, got {:?}",
            fi.uncertainties
        );

        let (ws, set) = discover_single(&root);
        let expected_reads: Vec<PathBuf> = expected_helpers.iter().map(|r| root.join(r)).collect();

        for (script_name, _) in &scripts {
            let t = task(&set, ".", script_name);
            assert_discovered_matches_framework_inputs(t, &ws, "jest", &fi, false);
            assert_provenance_tracks(t, &root, &expected_reads, &[]);
            for read in &expected_reads {
                assert!(
                    selects_path(t, &ws, read),
                    "{fixture_name}#{script_name} must select {}",
                    read.display()
                );
            }
        }
    }
}

#[test]
fn literal_vitest_fixtures_match_framework_inputs() {
    for (fixture_name, config_rel, scripts, expected_helpers) in [
        (
            "vitest-alias",
            "vitest.config.ts",
            vec![
                ("test", "vitest run"),
                ("test:cfg", "vitest run --config vitest.config.ts"),
            ],
            vec!["vitest.config.ts", "vite.config.ts"],
        ),
        (
            "vitest-workspace",
            "vitest.workspace.ts",
            vec![("test", "vitest run")],
            vec![
                "vitest.workspace.ts",
                "vitest.shared.ts",
                "packages/web/vitest.config.mts",
            ],
        ),
    ] {
        let (_tmp, root) = stage_fixture(fixture_name);
        set_scripts(&root, fixture_name, &scripts);
        let fi = Vitest.load(&root.join(config_rel), &plain_fs());
        assert!(
            !fi.is_partial(),
            "{fixture_name} expected complete FrameworkInputs, got {:?}",
            fi.uncertainties
        );

        let (ws, set) = discover_single(&root);
        let expected_reads: Vec<PathBuf> = expected_helpers.iter().map(|r| root.join(r)).collect();

        for (script_name, _) in &scripts {
            let t = task(&set, ".", script_name);
            assert_discovered_matches_framework_inputs(t, &ws, "vitest", &fi, false);
            assert_provenance_tracks(t, &root, &expected_reads, &[]);
            for read in &expected_reads {
                assert!(
                    selects_path(t, &ws, read),
                    "{fixture_name}#{script_name} must select {}",
                    read.display()
                );
            }
        }
    }
}

#[cfg(feature = "python")]
#[test]
fn literal_pytest_fixture_matches_framework_inputs() {
    let (_tmp, root) = stage_fixture("pytest-basic");
    set_scripts(
        &root,
        "pytest-basic",
        &[("test", "pytest"), ("test:cfg", "pytest -c pyproject.toml")],
    );
    let cfg = root.join("pyproject.toml");
    let fi = turborepo_trace_frameworks::pytest_inputs(&plain_fs(), &cfg)
        .expect("python feature enabled");
    assert!(!fi.is_partial(), "{:?}", fi.uncertainties);

    let (ws, set) = discover_single(&root);
    let expected_reads = vec![cfg.clone()];
    let expected_probes = vec![root.join("pytest.ini")];

    for script_name in ["test", "test:cfg"] {
        let t = task(&set, ".", script_name);
        assert_discovered_matches_framework_inputs(t, &ws, "pytest", &fi, false);
        assert_provenance_tracks(t, &root, &expected_reads, &expected_probes);
        assert!(selects_path(t, &ws, &root.join("tests/test_a.py")));
        assert!(selects_path(t, &ws, &root.join("tests/unit/test_b.py")));
        assert!(selects_path(t, &ws, &root.join("tests/unit/check_c.py")));
        assert!(selects_path(t, &ws, &root.join("pyproject.toml")));
        assert!(selects_path(t, &ws, &root.join("pytest.ini")));
    }
}

#[test]
fn literal_playwright_factory_matches_framework_inputs_with_http_fallback() {
    let (_tmp, root) = stage_fixture("playwright-factory");
    for (app_rel, cfg_rel, expect_fw_partial, expected_factory_files) in [
        (
            "apps/docs",
            "apps/docs/playwright.config.ts",
            true,
            vec![
                "apps/docs/playwright.config.ts",
                "packages/browser-kit/src/preset.ts",
            ],
        ),
        (
            "apps/plain",
            "apps/plain/playwright.config.ts",
            false,
            vec!["apps/plain/playwright.config.ts"],
        ),
    ] {
        set_scripts(&root.join(app_rel), app_rel, &[("e2e", "playwright test")]);
        let fi = Playwright.load(&root.join(cfg_rel), &plain_fs());
        assert_eq!(
            fi.is_partial(),
            expect_fw_partial,
            "{app_rel} partial mismatch: {:?}",
            fi.uncertainties
        );

        let (ws, set) = discover_single(&root);
        let t = task(&set, app_rel, "e2e");
        // Playwright always remains Partial with whole-package fallback because
        // tests reach the running application over HTTP.
        assert_discovered_matches_framework_inputs(t, &ws, "playwright", &fi, true);
        let expected_reads: Vec<PathBuf> = expected_factory_files
            .iter()
            .map(|r| root.join(r))
            .collect();
        assert_provenance_tracks(t, &root.join(app_rel), &expected_reads, &[]);
        for read in &expected_reads {
            assert!(
                selects_path(t, &ws, read),
                "{app_rel}#e2e must select {}",
                read.display()
            );
        }
        // HTTP fallback conservatively selects arbitrary files inside the app.
        assert!(selects_path(
            t,
            &ws,
            &root.join(app_rel).join("src/unlisted-app-file.ts")
        ));
    }
}

#[test]
fn literal_next_app_matches_next_framework_inputs() {
    let (_tmp, root) = stage_fixture("next-app");
    set_scripts(&root, "next-app", &[("build", "next build")]);
    let app = load_next_app(&root);
    let fi = app.framework_inputs();
    let (ws, set) = discover_single(&root);
    let t = task(&set, ".", "build");

    assert_eq!(
        t.recognition(),
        Recognition::Full,
        "{:?}",
        t.spec.uncertainties
    );
    assert!(t.commands.iter().any(|c| c.recognizer == Some("next")));
    assert!(
        t.spec
            .outputs
            .iter()
            .any(|o| fsx::normalize(&o.path) == fsx::normalize(&root.join(".next"))),
        "missing .next output in {:?}",
        t.spec.outputs
    );

    if let Some(cfg) = &app.config.file {
        assert!(
            t.spec
                .configs
                .iter()
                .any(|c| fsx::normalize(c) == fsx::normalize(cfg))
        );
    }
    for cfg in &app.config.files {
        assert!(
            t.spec
                .configs
                .iter()
                .any(|c| fsx::normalize(c) == fsx::normalize(cfg)),
            "missing next config file {} in {:?}",
            cfg.display(),
            t.spec.configs
        );
    }
    for code in &app.config.code_files {
        assert!(
            t.spec
                .entries
                .iter()
                .any(|e| fsx::normalize(&e.path) == fsx::normalize(code)),
            "missing next config code entry {} in {:?}",
            code.display(),
            t.spec.entries
        );
    }
    for proj in &fi.projects {
        for entry in &proj.global.js_entries {
            assert!(
                t.spec
                    .entries
                    .iter()
                    .any(|e| fsx::normalize(&e.path) == fsx::normalize(entry)),
                "missing next global entry {} in {:?}",
                entry.display(),
                t.spec.entries
            );
        }
    }
    for route in &app.table.routes {
        let route_path = fsx::normalize(&root.join(&route.file));
        assert!(
            t.spec
                .entries
                .iter()
                .any(|e| fsx::normalize(&e.path) == route_path),
            "missing route entry {} in {:?}",
            route_path.display(),
            t.spec.entries
        );
        assert!(selects_path(t, &ws, &route_path));
    }

    assert_provenance_tracks(
        t,
        &root,
        &[root.join("next.config.ts"), root.join("redirects.mjs")],
        &[],
    );
    assert!(selects_path(t, &ws, &root.join("redirects.mjs")));
    assert!(selects_path(t, &ws, &root.join("middleware.ts")));
    assert!(selects_path(t, &ws, &root.join("instrumentation.ts")));
}

#[test]
fn literal_vs_computed_commands_on_real_framework_fixtures() {
    // Jest: literal vs computed config / inline JSON / command substitution /
    // dynamic runner.
    {
        let (_tmp, root) = stage_fixture("jest-basic");
        set_scripts(
            &root,
            "jest-basic",
            &[
                ("test:literal", "jest"),
                ("test:computed-cfg", "jest -c \"$JEST_CFG\""),
                ("test:inline-json", "jest --config '{\"rootDir\":\".\"}'"),
                ("test:cmd-sub", "jest $(echo -c jest.config.js)"),
                ("test:eval", "eval \"jest\""),
                ("test:dynamic-bin", "$RUNNER --ci"),
                ("test:computed-script", "pnpm run \"$TARGET_SCRIPT\""),
            ],
        );
        let (ws, set) = discover_single(&root);
        let literal = task(&set, ".", "test:literal");
        assert_eq!(literal.recognition(), Recognition::Full);
        assert!(literal.spec.uncertainties.is_empty());

        let arbitrary = root.join("src/unlisted-arbitrary-file.ts");
        for (name, expected_max_rec) in [
            ("test:computed-cfg", Recognition::Partial),
            ("test:inline-json", Recognition::Partial),
            ("test:cmd-sub", Recognition::Partial),
            ("test:eval", Recognition::Partial),
            ("test:dynamic-bin", Recognition::Unknown),
            ("test:computed-script", Recognition::Partial),
        ] {
            let t = task(&set, ".", name);
            assert!(
                t.line_recognition.iter().any(|r| *r != Recognition::Full),
                "computed command `{name}` must not have Full line recognition: {:?}",
                t.line_recognition
            );
            if expected_max_rec == Recognition::Unknown {
                assert_eq!(t.recognition(), Recognition::Unknown, "{name}");
            }
            assert!(
                !t.spec.uncertainties.is_empty(),
                "computed command `{name}` must record uncertainty"
            );
            assert!(
                selects_path(t, &ws, &arbitrary),
                "computed command `{name}` must conservatively select arbitrary package files"
            );
        }

        // Inline JSON keeps a jest test run at root; dynamic script records
        // TestRun::Computed.
        let inline = task(&set, ".", "test:inline-json");
        assert!(
            runs_cover_test_file(inline, "jest", &root.join("src/__tests__/db.test.ts")),
            "inline JSON jest must cover test files in runs: {:?}",
            inline.spec.runs
        );
        let computed_script = task(&set, ".", "test:computed-script");
        assert!(
            computed_script
                .spec
                .runs
                .iter()
                .any(|r| matches!(r, TestRun::Computed { .. } | TestRun::Unknown { .. })),
            "computed pnpm run must emit conservative TestRun: {:?}",
            computed_script.spec.runs
        );
    }

    // Vitest: literal vs computed config path.
    {
        let (_tmp, root) = stage_fixture("vitest-alias");
        set_scripts(
            &root,
            "vitest-alias",
            &[
                ("test:literal", "vitest run"),
                ("test:computed", "vitest run --config \"$VITEST_CFG\""),
            ],
        );
        let (ws, set) = discover_single(&root);
        assert_eq!(
            task(&set, ".", "test:literal").recognition(),
            Recognition::Full
        );
        let computed = task(&set, ".", "test:computed");
        assert_ne!(computed.recognition(), Recognition::Full);
        assert!(!computed.spec.uncertainties.is_empty());
        assert!(selects_path(
            computed,
            &ws,
            &root.join("src/new-unrelated.ts")
        ));
    }

    // Pytest: literal vs computed config path.
    #[cfg(feature = "python")]
    {
        let (_tmp, root) = stage_fixture("pytest-basic");
        set_scripts(
            &root,
            "pytest-basic",
            &[
                ("test:literal", "pytest"),
                ("test:computed", "pytest -c \"$PYTEST_CFG\""),
            ],
        );
        let (ws, set) = discover_single(&root);
        assert_eq!(
            task(&set, ".", "test:literal").recognition(),
            Recognition::Full
        );
        let computed = task(&set, ".", "test:computed");
        assert_ne!(computed.recognition(), Recognition::Full);
        assert!(!computed.spec.uncertainties.is_empty());
        assert!(selects_path(computed, &ws, &root.join("src/demo/extra.py")));
    }

    // Playwright: literal config vs computed config path.
    {
        let (_tmp, root) = stage_fixture("playwright-factory");
        let app = root.join("apps/plain");
        set_scripts(
            &app,
            "plain",
            &[
                ("e2e:literal", "playwright test"),
                ("e2e:computed", "playwright test -c \"$PW_CFG\""),
            ],
        );
        let (ws, set) = discover_single(&root);
        let literal = task(&set, "apps/plain", "e2e:literal");
        assert!(
            literal
                .spec
                .definition
                .iter()
                .any(|d| fsx::normalize(d) == fsx::normalize(&app.join("playwright.config.ts")))
        );
        assert!(runs_cover_test_file(
            literal,
            "playwright",
            &app.join("e2e/home.e2e.ts")
        ));

        let computed = task(&set, "apps/plain", "e2e:computed");
        assert_ne!(computed.recognition(), Recognition::Full);
        assert!(
            computed
                .spec
                .uncertainties
                .iter()
                .any(|u| u.kind != UncertaintyKind::UnknownCommand),
            "computed playwright config should record dynamic-argument uncertainty: {:?}",
            computed.spec.uncertainties
        );
        assert!(selects_path(computed, &ws, &app.join("src/arbitrary.ts")));
    }

    // Next: literal vs computed app dir.
    {
        let (_tmp, root) = stage_fixture("next-app");
        set_scripts(
            &root,
            "next-app",
            &[
                ("build:literal", "next build"),
                ("build:computed", "next build \"$APP_DIR\""),
            ],
        );
        let (ws, set) = discover_single(&root);
        assert_eq!(
            task(&set, ".", "build:literal").recognition(),
            Recognition::Full
        );
        let computed = task(&set, ".", "build:computed");
        assert_ne!(computed.recognition(), Recognition::Full);
        assert!(!computed.spec.uncertainties.is_empty());
        assert!(selects_path(computed, &ws, &root.join("lib/other.ts")));
    }
}

#[test]
fn literal_vs_computed_node_test_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_file(
        &root,
        "tests/unit.test.mjs",
        "import test from 'node:test';\n",
    );
    write_file(&root, "tests/setup.mjs", "export const ready = true;\n");
    write_file(
        &root,
        "tsconfig.json",
        r#"{"compilerOptions":{"outDir":"dist"},"include":["src/**/*.ts"]}"#,
    );
    write_file(&root, "src/a.ts", "export const a = 1;\n");
    set_scripts(
        &root,
        "node-test-pkg",
        &[
            (
                "test:literal",
                "node --import ./tests/setup.mjs --test 'tests/*.test.mjs'",
            ),
            ("test:computed-glob", "node --test \"$TEST_GLOB\""),
            (
                "test:computed-opts",
                "NODE_OPTIONS=\"$EXTRA_OPTS\" node --test 'tests/*.test.mjs'",
            ),
            (
                "test:built-before",
                "tsc -p tsconfig.json && node --test 'dist/*.test.js'",
            ),
            ("test:subshell", "sh -c \"node --test 'tests/*.test.mjs'\""),
        ],
    );

    // Compare literal script against turborepo_trace_frameworks::nodetest directly.
    let fw_scripts = nodetest::manifest_scripts(&plain_fs(), &root.join("package.json"));
    let (_, literal_fw_runs) = fw_scripts
        .iter()
        .find(|(name, _)| name == "test:literal")
        .expect("nodetest manifest_scripts reads test:literal");
    let expected_globs: BTreeSet<PathBuf> = literal_fw_runs
        .iter()
        .flat_map(|r| r.launch_globs())
        .map(|g| fsx::normalize(&g))
        .collect();
    assert!(!expected_globs.is_empty());

    let (ws, set) = discover_single(&root);
    let literal = task(&set, ".", "test:literal");
    let got_globs: BTreeSet<PathBuf> = literal
        .spec
        .runs
        .iter()
        .filter_map(|r| match r {
            TestRun::Tests { framework, dir } if framework == nodetest::ID => {
                Some(fsx::normalize(dir))
            }
            _ => None,
        })
        .collect();
    assert_eq!(got_globs, expected_globs);
    assert!(
        !literal.spec.runs.iter().any(
            |r| matches!(r, TestRun::Tests { framework, .. } if framework == nodetest::UNMAPPED)
        )
    );
    assert_provenance_tracks(literal, &root, &[], &[]);

    // Computed / built-before / subshell variants must degrade to
    // node-test-unmapped.
    for name in [
        "test:computed-glob",
        "test:computed-opts",
        "test:built-before",
        "test:subshell",
    ] {
        let t = task(&set, ".", name);
        assert!(
            t.spec.runs.iter().any(|r| matches!(
                r,
                TestRun::Tests { framework, .. } if framework == nodetest::UNMAPPED
            )),
            "`{name}` must degrade to node-test-unmapped, got {:?}",
            t.spec.runs
        );
        assert!(runs_cover_test_file(
            t,
            nodetest::ID,
            &root.join("tests/unit.test.mjs")
        ));
    }
    assert!(selects_path(
        task(&set, ".", "test:computed-glob"),
        &ws,
        &root.join("tests/any-other.mjs")
    ));
}

#[test]
fn changed_framework_config_and_helpers_trigger_provenance_and_update_discovery() {
    {
        let (_tmp, root) = stage_fixture("jest-basic");
        set_scripts(&root, "jest-basic", &[("test", "jest")]);
        let (ws, before_set) = discover_single(&root);
        let before = task(&before_set, ".", "test");
        let cfg_path = root.join("jest.config.js");
        let base_path = root.join("jest.base.js");
        assert!(selects_path(before, &ws, &cfg_path));
        assert!(selects_path(before, &ws, &base_path));
        assert_provenance_tracks(before, &root, &[cfg_path.clone(), base_path.clone()], &[]);

        let added_setup = write_file(&root, "test-utils/from-base.ts", "export {};\n");
        let base_src = std::fs::read_to_string(&base_path).unwrap();
        let mutated_base = base_src.replace(
            "module.exports = {",
            "module.exports = {\n  setupFilesAfterEnv: ['<rootDir>/test-utils/from-base.ts'],",
        );
        assert_ne!(base_src, mutated_base);
        std::fs::write(&base_path, mutated_base).unwrap();

        let fi_after_base = Jest.load(&cfg_path, &plain_fs());
        let (ws2, after_base_set) = discover_single(&root);
        let after_base = task(&after_base_set, ".", "test");
        assert_discovered_matches_framework_inputs(after_base, &ws2, "jest", &fi_after_base, false);
        assert!(selects_path(after_base, &ws2, &added_setup));

        std::fs::write(
            &cfg_path,
            "module.exports = { testMatch: process.env.DYNAMIC_MATCH.split(',') };\n",
        )
        .unwrap();
        let fi_degraded = Jest.load(&cfg_path, &plain_fs());
        assert!(fi_degraded.is_partial());
        let (ws3, degraded_set) = discover_single(&root);
        let degraded = task(&degraded_set, ".", "test");
        assert_discovered_matches_framework_inputs(degraded, &ws3, "jest", &fi_degraded, false);
        assert!(selects_path(
            degraded,
            &ws3,
            &root.join("src/random-new.ts")
        ));
    }

    {
        let (_tmp, root) = stage_fixture("vitest-alias");
        set_scripts(&root, "vitest-alias", &[("test", "vitest run")]);
        let cfg_path = root.join("vitest.config.ts");
        let vite_path = root.join("vite.config.ts");
        let (ws, before_set) = discover_single(&root);
        let before = task(&before_set, ".", "test");
        assert!(selects_path(before, &ws, &cfg_path));
        assert!(selects_path(before, &ws, &vite_path));
        assert_provenance_tracks(before, &root, &[cfg_path.clone(), vite_path.clone()], &[]);

        let extra_setup = write_file(&root, "test/extra-setup.ts", "export {};\n");
        let cfg_src = std::fs::read_to_string(&cfg_path).unwrap();
        let updated_cfg = cfg_src.replace(
            "setupFiles: ['./test/setup.ts']",
            "setupFiles: ['./test/setup.ts', './test/extra-setup.ts']",
        );
        assert_ne!(cfg_src, updated_cfg);
        std::fs::write(&cfg_path, updated_cfg).unwrap();

        let fi_after = Vitest.load(&cfg_path, &plain_fs());
        let (ws2, after_set) = discover_single(&root);
        let after = task(&after_set, ".", "test");
        assert_discovered_matches_framework_inputs(after, &ws2, "vitest", &fi_after, false);
        assert!(selects_path(after, &ws2, &extra_setup));
    }

    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_file(&root, "src/a.test.ts", "test('a', () => {});\n");
        set_scripts(
            &root,
            "missing-cfg",
            &[("test:jest", "jest"), ("test:vitest", "vitest run")],
        );
        let (ws, before_set) = discover_single(&root);
        let jest_before = task(&before_set, ".", "test:jest");
        let vitest_before = task(&before_set, ".", "test:vitest");
        let new_jest_cfg = root.join("jest.config.js");
        let new_vitest_cfg = root.join("vitest.config.ts");

        assert_provenance_tracks(jest_before, &root, &[], std::slice::from_ref(&new_jest_cfg));
        assert!(selects_path(jest_before, &ws, &new_jest_cfg));
        assert_provenance_tracks(
            vitest_before,
            &root,
            &[],
            std::slice::from_ref(&new_vitest_cfg),
        );
        assert!(selects_path(vitest_before, &ws, &new_vitest_cfg));

        let jest_setup = write_file(&root, "setup-jest.ts", "export {};\n");
        let vitest_setup = write_file(&root, "setup-vitest.ts", "export {};\n");
        write_file(
            &root,
            "jest.config.js",
            "module.exports = { setupFiles: ['<rootDir>/setup-jest.ts'] };\n",
        );
        write_file(
            &root,
            "vitest.config.ts",
            "export default { test: { setupFiles: ['./setup-vitest.ts'] } };\n",
        );

        let fi_jest = Jest.load(&new_jest_cfg, &plain_fs());
        let fi_vitest = Vitest.load(&new_vitest_cfg, &plain_fs());
        let (ws2, after_set) = discover_single(&root);
        let jest_after = task(&after_set, ".", "test:jest");
        let vitest_after = task(&after_set, ".", "test:vitest");

        assert_discovered_matches_framework_inputs(jest_after, &ws2, "jest", &fi_jest, false);
        assert!(selects_path(jest_after, &ws2, &jest_setup));
        assert_discovered_matches_framework_inputs(vitest_after, &ws2, "vitest", &fi_vitest, false);
        assert!(selects_path(vitest_after, &ws2, &vitest_setup));
    }

    #[cfg(feature = "python")]
    {
        let (_tmp, root) = stage_fixture("pytest-basic");
        set_scripts(&root, "pytest-basic", &[("test", "pytest")]);
        let (ws, before_set) = discover_single(&root);
        let before = task(&before_set, ".", "test");
        let pytest_ini = root.join("pytest.ini");
        assert_provenance_tracks(
            before,
            &root,
            &[root.join("pyproject.toml")],
            std::slice::from_ref(&pytest_ini),
        );
        assert!(selects_path(before, &ws, &pytest_ini));

        write_file(&root, "extra_tests/test_new.py", "def test_new(): pass\n");
        write_file(&root, "pytest.ini", "[pytest]\ntestpaths = extra_tests\n");

        let fi_after = turborepo_trace_frameworks::pytest_inputs(&plain_fs(), &pytest_ini)
            .expect("pytest.ini inputs");
        let (ws2, after_set) = discover_single(&root);
        let after = task(&after_set, ".", "test");
        assert_discovered_matches_framework_inputs(after, &ws2, "pytest", &fi_after, false);
        assert!(selects_path(
            after,
            &ws2,
            &root.join("extra_tests/test_new.py")
        ));
    }

    {
        let (_tmp, root) = stage_fixture("playwright-factory");
        let app = root.join("apps/docs");
        set_scripts(&app, "docs", &[("e2e", "playwright test")]);
        let preset_path = root.join("packages/browser-kit/src/preset.ts");
        let (ws, before_set) = discover_single(&root);
        let before = task(&before_set, "apps/docs", "e2e");
        assert!(selects_path(before, &ws, &preset_path));
        assert_provenance_tracks(
            before,
            &app,
            &[app.join("playwright.config.ts"), preset_path.clone()],
            &[],
        );

        write_file(&app, "alt-e2e/smoke.spec.ts", "export {};\n");
        let preset_src = std::fs::read_to_string(&preset_path).unwrap();
        let updated_preset = preset_src.replace("testDir: './'", "testDir: './alt-e2e'");
        assert_ne!(preset_src, updated_preset);
        std::fs::write(&preset_path, updated_preset).unwrap();

        let fi_after = Playwright.load(&app.join("playwright.config.ts"), &plain_fs());
        let (ws2, after_set) = discover_single(&root);
        let after = task(&after_set, "apps/docs", "e2e");
        assert_discovered_matches_framework_inputs(after, &ws2, "playwright", &fi_after, true);
        assert!(runs_cover_test_file(
            after,
            "playwright",
            &app.join("alt-e2e/smoke.spec.ts")
        ));
    }

    {
        let (_tmp, root) = stage_fixture("next-app");
        set_scripts(&root, "next-app", &[("build", "next build")]);
        let (ws, before_set) = discover_single(&root);
        let before = task(&before_set, ".", "build");
        let redirects = root.join("redirects.mjs");
        assert!(selects_path(before, &ws, &redirects));
        assert_provenance_tracks(
            before,
            &root,
            &[root.join("next.config.ts"), redirects.clone()],
            &[],
        );

        let added_page = write_file(
            &root,
            "app/new-route/page.tsx",
            "export default () => null;\n",
        );
        let app_after = load_next_app(&root);
        let (ws2, after_set) = discover_single(&root);
        let after = task(&after_set, ".", "build");
        assert!(
            app_after
                .table
                .routes
                .iter()
                .any(|r| fsx::normalize(&root.join(&r.file)) == added_page)
        );
        assert!(selects_path(after, &ws2, &added_page));
    }
}

#[test]
fn partial_framework_fixtures_and_missing_configs_fall_back_conservatively() {
    // Partial Jest fixtures.
    for (fixture_name, sample_file) in [
        ("jest-preset-missing", "lib/x.js"),
        ("jest-unknown-testmatch", "src/a.test.js"),
        ("jest-testmatch-partly-unknown", "src/a.test.js"),
    ] {
        let (_tmp, root) = stage_fixture(fixture_name);
        set_scripts(&root, fixture_name, &[("test", "jest")]);
        let fi = Jest.load(&root.join("jest.config.js"), &plain_fs());
        assert!(fi.is_partial(), "{fixture_name} must be partial");

        let (ws, set) = discover_single(&root);
        let t = task(&set, ".", "test");
        assert_discovered_matches_framework_inputs(t, &ws, "jest", &fi, false);
        assert!(selects_path(t, &ws, &root.join(sample_file)));
        assert!(selects_path(t, &ws, &root.join("untracked/new-file.js")));
    }

    // Partial Vitest fixture (`vitest-plugins-unknown`).
    {
        let (_tmp, root) = stage_fixture("vitest-plugins-unknown");
        set_scripts(&root, "vitest-plugins-unknown", &[("test", "vitest run")]);
        let fi = Vitest.load(&root.join("vitest.config.ts"), &plain_fs());
        assert!(fi.is_partial(), "vitest-plugins-unknown must be partial");

        let (ws, set) = discover_single(&root);
        let t = task(&set, ".", "test");
        assert_discovered_matches_framework_inputs(t, &ws, "vitest", &fi, false);
        assert!(selects_path(t, &ws, &root.join("src/b.test.ts")));
        assert!(selects_path(t, &ws, &root.join("src/unlisted.ts")));
    }

    // Partial Playwright factory fixtures (`apps/opaque` and `apps/unlinked`).
    {
        let (_tmp, root) = stage_fixture("playwright-factory");
        for app_rel in ["apps/opaque", "apps/unlinked"] {
            set_scripts(&root.join(app_rel), app_rel, &[("e2e", "playwright test")]);
            let cfg = root.join(app_rel).join("playwright.config.ts");
            let fi = Playwright.load(&cfg, &plain_fs());
            assert!(fi.is_partial(), "{app_rel} must have factory uncertainties");

            let (ws, set) = discover_single(&root);
            let t = task(&set, app_rel, "e2e");
            assert_discovered_matches_framework_inputs(t, &ws, "playwright", &fi, true);
            assert!(selects_path(
                t,
                &ws,
                &root.join(app_rel).join("anything.ts")
            ));
        }
    }

    // Missing Next app + unknown command fall back conservatively.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        set_scripts(
            &root,
            "empty-pkg",
            &[
                ("build", "next build"),
                ("custom", "mystery-runner --all"),
                ("e2e", "playwright test"),
            ],
        );
        let (ws, set) = discover_single(&root);

        let next_build = task(&set, ".", "build");
        assert_eq!(next_build.recognition(), Recognition::Partial);
        assert!(
            next_build
                .spec
                .uncertainties
                .iter()
                .any(|u| u.detail.contains("no app found"))
        );
        assert!(selects_path(next_build, &ws, &root.join("anything.ts")));

        let custom = task(&set, ".", "custom");
        assert_eq!(custom.recognition(), Recognition::Unknown);
        assert!(
            custom
                .spec
                .uncertainties
                .iter()
                .any(|u| u.kind == UncertaintyKind::UnknownCommand)
        );
        assert!(selects_path(custom, &ws, &root.join("anything.ts")));

        let e2e = task(&set, ".", "e2e");
        assert_eq!(e2e.recognition(), Recognition::Partial);
        assert!(runs_cover_test_file(
            e2e,
            "playwright",
            &root.join("tests/home.spec.ts")
        ));
        assert!(selects_path(e2e, &ws, &root.join("anything.ts")));
    }
}

#[test]
fn root_and_member_fallback_selection_scoping() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_file(
        &root,
        "package.json",
        &serde_json::json!({
            "name": "mono",
            "private": true,
            "workspaces": ["packages/*"],
            "scripts": {
                "root:unknown": "unknown-root-tool --check",
                "root:cross": "unknown-root-tool packages/partial",
                "root:computed": "cd \"$TARGET_DIR\" && jest",
                "root:computed-arg": "node \"$SCRIPT_PATH\""
            }
        })
        .to_string(),
    );
    write_file(&root, "root-only.ts", "export const root = true;\n");

    let member_partial = root.join("packages/partial");
    copy_tree(
        &framework_fixtures().join("jest-preset-missing"),
        &member_partial,
    );
    set_scripts(&member_partial, "@mono/partial", &[("test", "jest")]);

    let ws = Workspace::from_roots(&root, ["packages/partial"]);
    let fs = recording_fs();
    let set = discover_with_fs(&fs, &ws, &Options::default());

    let root_file = root.join("root-only.ts");
    let member_file = member_partial.join("lib/x.js");
    let member_new_file = member_partial.join("lib/brand-new.js");

    // Root fallback that does not name a member narrows to root-owned files (`own
    // == true`).
    let root_unknown = task(&set, ".", "root:unknown");
    assert_eq!(root_unknown.recognition(), Recognition::Unknown);
    assert!(
        root_unknown
            .spec
            .memberships
            .iter()
            .any(|m| fsx::normalize(&m.dir) == root && m.pattern == "**" && m.own),
        "expected root own fallback membership, got {:?}",
        root_unknown.spec.memberships
    );
    assert!(selects_path(root_unknown, &ws, &root_file));
    assert!(
        !selects_path(root_unknown, &ws, &member_new_file),
        "root own fallback should not select unrelated member files"
    );

    // Root fallback referencing a member or using computed directory/file args
    // stays workspace-wide.
    for name in ["root:cross", "root:computed", "root:computed-arg"] {
        let t = task(&set, ".", name);
        assert!(selects_path(t, &ws, &root_file), "{name} selects root");
        assert!(
            selects_path(t, &ws, &member_new_file),
            "{name} conservatively selects member files"
        );
    }

    // Member partial framework fallback covers its own package, not root-only
    // files.
    let partial_test = task(&set, "packages/partial", "test");
    assert_eq!(partial_test.recognition(), Recognition::Partial);
    assert!(selects_path(partial_test, &ws, &member_file));
    assert!(selects_path(partial_test, &ws, &member_new_file));
    assert!(
        !selects_path(partial_test, &ws, &root_file),
        "member package fallback must not claim unrelated root files"
    );
}
