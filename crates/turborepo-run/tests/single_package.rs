#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{collections::BTreeMap, fs, path::Path};

use turbopath::AbsoluteSystemPathBuf;
use turborepo_config::ResolvedConfig;
use turborepo_ecosystems::inference::{RepoMode, RepoState};
use turborepo_run::{
    Error as RunError, RunBuilderInput,
    builder::RunBuilder,
    opts::{Ambient, Opts, RunInvocation},
};
use turborepo_run_summary::{CacheOutcome, CacheSource, RunReport};
use turborepo_signals::SignalHandler;
use turborepo_style::ColorConfig;
use turborepo_task_graph::TaskNode;
use turborepo_task_id::{PackageName, TaskId};
use turborepo_telemetry::{Telemetry, events::command::CommandEventBuilder};
use turborepo_testkit::TestRepo;
use turborepo_types::{DryRunMode, OutputLogsMode, TaskDefinition};

struct SinglePackageRunResult {
    resolved_single_package: bool,
    filtered_pkgs: Vec<PackageName>,
    package_manager: Option<String>,
    planned_tasks: Vec<TaskId<'static>>,
    dependencies: BTreeMap<String, Vec<String>>,
    task_definitions: BTreeMap<String, TaskDefinition>,
    dot: String,
    exit_code: i32,
    report: RunReport,
}

fn fixture_repo(fixture: &str, package_manager: &str) -> TestRepo {
    TestRepo::builder()
        .fixture(fixture)
        .package_manager(package_manager)
        .build()
        .expect("build test repository")
}

fn run_in_process(
    repo_root: &Path,
    tasks: &[&str],
    single_package: bool,
    filter: &[&str],
    dry_run: Option<DryRunMode>,
) -> Result<SinglePackageRunResult, RunError> {
    let repo_root = AbsoluteSystemPathBuf::try_from(repo_root).expect("valid repo root");
    let invocation = RunInvocation {
        tasks: tasks.iter().map(|task| (*task).to_owned()).collect(),
        single_package,
        filter: filter.iter().map(|pattern| (*pattern).to_owned()).collect(),
        dry_run,
        output_logs: dry_run.is_none().then_some(OutputLogsMode::None),
        ..Default::default()
    };
    let opts = Opts::new(
        &repo_root,
        &invocation,
        ResolvedConfig::default(),
        Ambient::default(),
    )
    .expect("resolve run options");

    let input = RunBuilderInput {
        repo_root,
        color_config: ColorConfig::new(true),
        opts,
        version: "test",
        managed_environment: None,
        root_config: None,
        credential_provider: None,
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("create tokio runtime");

    runtime.block_on(async move {
        let handler = SignalHandler::new(futures::stream::pending());
        let (run, analytics) = RunBuilder::new(input, None)?
            .with_report()
            .build(
                &handler,
                CommandEventBuilder::new("run", Telemetry::default()),
            )
            .await?;

        let plan = run.plan();
        let resolved_single_package = plan.opts().run_opts.single_package;

        let mut filtered_pkgs: Vec<PackageName> = plan.filtered_pkgs().iter().cloned().collect();
        filtered_pkgs.sort();

        let package_manager = plan
            .pkg_dep_graph()
            .javascript()
            .package_manager()
            .map(|pm| pm.name().to_owned());

        let mut planned_tasks: Vec<TaskId<'static>> = plan
            .engine()
            .tasks()
            .filter_map(|node| match node {
                TaskNode::Task(id) => Some(id.clone()),
                TaskNode::Root => None,
            })
            .collect();
        planned_tasks.sort();

        let mut dependencies = BTreeMap::new();
        let mut task_definitions = BTreeMap::new();
        for task_id in &planned_tasks {
            let mut deps: Vec<String> = plan
                .engine()
                .dependencies(task_id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|node| match node {
                    TaskNode::Task(dep) => Some(dep.to_string()),
                    TaskNode::Root => None,
                })
                .collect();
            deps.sort();
            dependencies.insert(task_id.to_string(), deps);
            if let Some(def) = plan.engine().task_definition(task_id) {
                task_definitions.insert(task_id.to_string(), def.clone());
            }
        }

        let mut dot = Vec::new();
        plan.engine()
            .dot_graph(&mut dot, resolved_single_package)
            .expect("render dot graph");
        let dot = String::from_utf8(dot).expect("valid utf8 dot graph");

        let result = run.run(None, false).await;
        handler.close().await;
        if let Some(analytics) = analytics {
            analytics.close_with_timeout().await;
        }
        let exit_code = result?;
        let report = run.report().expect("run finished with report");

        Ok(SinglePackageRunResult {
            resolved_single_package,
            filtered_pkgs,
            package_manager,
            planned_tasks,
            dependencies,
            task_definitions,
            dot,
            exit_code,
            report,
        })
    })
}

fn inferred_single_package(repo_root: &Path) -> bool {
    let abs = AbsoluteSystemPathBuf::try_from(repo_root).expect("valid repo root");
    let state = RepoState::infer(&abs).expect("infer repo state");
    assert_eq!(state.root, abs);
    matches!(state.mode, RepoMode::SinglePackage)
}

#[test]
fn inferred_single_package_resolves_task_identity_scope_and_graph() {
    let repo = fixture_repo("single_package", "npm@10.5.0");
    let inferred_flag = inferred_single_package(repo.root());
    assert!(
        inferred_flag,
        "single_package fixture should infer RepoMode::SinglePackage"
    );

    let result = run_in_process(
        repo.root(),
        &["test"],
        inferred_flag,
        &[],
        Some(DryRunMode::Json),
    )
    .expect("inferred single-package dry run");

    assert_eq!(result.exit_code, 0);
    assert!(result.resolved_single_package);
    assert_eq!(result.filtered_pkgs, vec![PackageName::Root]);
    assert_eq!(
        result.planned_tasks,
        vec![TaskId::new("//", "build"), TaskId::new("//", "test")]
    );
    assert_eq!(
        result.dependencies,
        BTreeMap::from([
            ("//#build".to_owned(), vec![]),
            ("//#test".to_owned(), vec!["//#build".to_owned()]),
        ])
    );
    assert!(result.dot.contains("digraph {"));
    assert!(result.dot.contains(r#""[root] test" -> "[root] build""#));
    assert!(
        result
            .dot
            .contains(r#""[root] build" -> "[root] ___ROOT___""#)
    );

    let build = result.report.task("//#build").expect("build task summary");
    assert_eq!(build.task, "build");
    assert_eq!(build.package, "//");
    assert_eq!(build.shared.command, "echo building > foo.txt");
    assert_eq!(build.shared.outputs, Some(vec!["foo.txt".to_owned()]));
    assert!(result.task_definitions["//#build"].cache);
    assert!(build.shared.log_file.is_some());
    assert_eq!(build.shared.dependencies, Vec::<TaskId<'static>>::new());
    assert_eq!(build.shared.dependents, vec![TaskId::new("//", "test")]);

    let test = result.report.task("//#test").expect("test task summary");
    assert_eq!(test.task, "test");
    assert_eq!(test.package, "//");
    assert_eq!(test.shared.command, "cat foo.txt");
    assert_eq!(test.shared.outputs, None);
    assert!(result.task_definitions["//#test"].cache);
    assert!(test.shared.log_file.is_some());
    assert_eq!(test.shared.dependencies, vec![TaskId::new("//", "build")]);
    assert_eq!(test.shared.dependents, Vec::<TaskId<'static>>::new());

    // A git-range filter with no changes narrows single-package scope to empty
    // while keeping single-package mode resolved.
    let no_changes = run_in_process(
        repo.root(),
        &["build"],
        inferred_flag,
        &["[main]"],
        Some(DryRunMode::Json),
    )
    .expect("filtered single-package dry run");
    assert!(no_changes.resolved_single_package);
    assert!(no_changes.filtered_pkgs.is_empty());
    assert!(no_changes.planned_tasks.is_empty());
    assert!(no_changes.report.tasks().is_empty());

    // Without single-package mode, unqualified "test"/"build" in root turbo.json
    // are not root tasks (//#build, //#test), so no tasks are planned for root.
    let non_single = run_in_process(repo.root(), &["test"], false, &[], Some(DryRunMode::Json))
        .expect("non-single-package dry run");
    assert!(!non_single.resolved_single_package);
    assert!(non_single.planned_tasks.is_empty());
    assert!(non_single.report.tasks().is_empty());
}

#[test]
fn single_package_inference_resolves_across_package_managers() {
    for (spec, expected_name) in [
        ("npm@10.5.0", "npm"),
        ("yarn@1.22.17", "yarn"),
        ("pnpm@8.0.0", "pnpm"),
    ] {
        let repo = fixture_repo("single_package", spec);
        let inferred = inferred_single_package(repo.root());
        assert!(inferred, "{spec} should infer RepoMode::SinglePackage");

        let result = run_in_process(
            repo.root(),
            &["build"],
            inferred,
            &[],
            Some(DryRunMode::Json),
        )
        .unwrap_or_else(|err| panic!("single-package dry run failed for {spec}: {err}"));

        assert_eq!(result.exit_code, 0, "{spec}");
        assert!(result.resolved_single_package, "{spec}");
        assert_eq!(
            result.package_manager.as_deref(),
            Some(expected_name),
            "{spec}"
        );
        assert_eq!(result.filtered_pkgs, vec![PackageName::Root], "{spec}");
        assert_eq!(
            result.planned_tasks,
            vec![TaskId::new("//", "build")],
            "{spec}"
        );

        let build = result.report.task("//#build").expect("build task summary");
        assert_eq!(build.task, "build", "{spec}");
        assert_eq!(build.package, "//", "{spec}");
        assert_eq!(build.shared.command, "echo building > foo.txt", "{spec}");
        assert_eq!(
            build.shared.outputs,
            Some(vec!["foo.txt".to_owned()]),
            "{spec}"
        );
        assert!(result.task_definitions["//#build"].cache, "{spec}");
    }
}

#[test]
fn single_package_with_deps_executes_caches_and_restores_outputs() {
    let repo = fixture_repo("single_package", "npm@10.5.0");
    let inferred = inferred_single_package(repo.root());
    assert!(inferred);

    let first = run_in_process(repo.root(), &["test"], inferred, &[], None)
        .expect("first single-package run");
    assert_eq!(first.exit_code, 0);
    assert!(first.resolved_single_package);
    assert_eq!(first.report.attempted(), 2);
    assert_eq!(first.report.success(), 2);
    assert_eq!(first.report.cached(), 0);
    assert_eq!(first.report.failed(), 0);
    assert!(!first.report.full_turbo());
    assert_eq!(
        first.report.task("//#build").unwrap().shared.cache.status(),
        CacheOutcome::Miss
    );
    assert_eq!(
        first.report.task("//#test").unwrap().shared.cache.status(),
        CacheOutcome::Miss
    );
    assert!(
        !repo.root().join(".turbo/runs").exists(),
        ".turbo/runs should not exist without --summarize"
    );
    let output_file = repo.root().join("foo.txt");
    assert_eq!(fs::read_to_string(&output_file).unwrap().trim(), "building");

    // Remove build output to verify the cached second run restores it.
    fs::remove_file(&output_file).unwrap();

    let second =
        run_in_process(repo.root(), &["test"], true, &[], None).expect("second single-package run");
    assert_eq!(second.exit_code, 0);
    assert_eq!(second.report.attempted(), 2);
    assert_eq!(second.report.cached(), 2);
    assert_eq!(second.report.success(), 0);
    assert_eq!(second.report.failed(), 0);
    assert!(second.report.full_turbo());
    for task_id in ["//#build", "//#test"] {
        let cache = &second.report.task(task_id).unwrap().shared.cache;
        assert_eq!(cache.status(), CacheOutcome::Hit, "{task_id}");
        assert_eq!(cache.source(), Some(CacheSource::Local), "{task_id}");
    }
    assert_eq!(fs::read_to_string(&output_file).unwrap().trim(), "building");
}

#[test]
fn no_config_single_package_infers_scripts_graph_and_bypasses_cache() {
    let repo = fixture_repo("single_package", "npm@10.5.0");
    fs::remove_file(repo.root().join("turbo.json")).unwrap();
    repo.git(&["commit", "-am", "Delete turbo config", "--quiet"])
        .expect("commit deleted turbo.json");

    let inferred = inferred_single_package(repo.root());
    assert!(
        inferred,
        "single_package without turbo.json should still infer RepoMode::SinglePackage"
    );

    // Without single-package mode (or allowNoTurboJson), missing turbo.json errors.
    let err = run_in_process(repo.root(), &["build"], false, &[], Some(DryRunMode::Json))
        .err()
        .expect("non-single-package run without turbo.json should fail");
    assert!(
        matches!(err, RunError::Configuration(_)),
        "expected configuration error without turbo.json, got: {err:?}"
    );

    let first = run_in_process(repo.root(), &["build"], inferred, &[], None)
        .expect("first no-config single-package run");
    assert_eq!(first.exit_code, 0);
    assert!(first.resolved_single_package);
    assert_eq!(first.filtered_pkgs, vec![PackageName::Root]);
    assert_eq!(first.planned_tasks, vec![TaskId::new("//", "build")]);
    assert!(first.dot.contains("digraph {"));
    assert!(
        first
            .dot
            .contains(r#""[root] build" -> "[root] ___ROOT___""#)
    );
    assert_eq!(first.report.attempted(), 1);
    assert_eq!(first.report.cached(), 0);
    assert!(!first.report.full_turbo());

    let build1 = first.report.task("//#build").expect("build summary");
    assert!(!first.task_definitions["//#build"].cache);
    assert_eq!(build1.shared.outputs, None);
    assert_eq!(build1.shared.log_file, None);
    assert_eq!(build1.shared.cache.status(), CacheOutcome::Miss);

    let second = run_in_process(repo.root(), &["build"], true, &[], None)
        .expect("second no-config single-package run");
    assert_eq!(second.exit_code, 0);
    assert_eq!(second.report.attempted(), 1);
    assert_eq!(second.report.cached(), 0);
    assert!(!second.report.full_turbo());
    let build2 = second.report.task("//#build").expect("build summary");
    assert!(!second.task_definitions["//#build"].cache);
    assert_eq!(build2.shared.cache.status(), CacheOutcome::Miss);
}

#[test]
fn monorepo_inferred_vs_explicit_single_package_changes_scope_and_task_identity() {
    let tempdir = tempfile::tempdir().unwrap();
    let root = tempdir.path();

    fs::write(
        root.join("package.json"),
        r#"{
  "name": "monorepo-root",
  "private": true,
  "packageManager": "npm@10.5.0",
  "workspaces": ["packages/*"],
  "scripts": {
    "build": "echo root-build"
  }
}"#,
    )
    .unwrap();
    fs::create_dir_all(root.join("packages/app")).unwrap();
    fs::write(
        root.join("packages/app/package.json"),
        r#"{
  "name": "app",
  "version": "1.0.0",
  "scripts": {
    "build": "echo app-build"
  }
}"#,
    )
    .unwrap();
    fs::write(
        root.join("package-lock.json"),
        r#"{
  "name": "monorepo-root",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": { "name": "monorepo-root", "workspaces": ["packages/*"] },
    "node_modules/app": { "resolved": "packages/app", "link": true },
    "packages/app": { "name": "app", "version": "1.0.0" }
  }
}"#,
    )
    .unwrap();
    fs::write(root.join("turbo.json"), r#"{"tasks":{"build":{}}}"#).unwrap();

    // Inferred mode detects the workspace and schedules package-scoped tasks.
    let inferred_flag = inferred_single_package(root);
    assert!(
        !inferred_flag,
        "workspace repo should infer RepoMode::MultiPackage"
    );

    let inferred = run_in_process(root, &["build"], inferred_flag, &[], Some(DryRunMode::Json))
        .expect("inferred monorepo dry run");
    assert!(!inferred.resolved_single_package);
    assert!(inferred.filtered_pkgs.contains(&PackageName::from("app")));
    assert_eq!(inferred.planned_tasks, vec![TaskId::new("app", "build")]);
    assert!(inferred.dot.contains(r#""[root] app#build""#));
    let app_build = inferred.report.task("app#build").expect("app#build task");
    assert_eq!(app_build.package, "app");
    assert_eq!(app_build.shared.command, "echo app-build");

    // Explicit --single-package collapses scope to root and targets the root
    // script.
    let explicit = run_in_process(root, &["build"], true, &[], Some(DryRunMode::Json))
        .expect("explicit single-package dry run on workspace repo");
    assert!(explicit.resolved_single_package);
    assert_eq!(explicit.filtered_pkgs, vec![PackageName::Root]);
    assert_eq!(explicit.planned_tasks, vec![TaskId::new("//", "build")]);
    assert!(
        explicit
            .dot
            .contains(r#""[root] build" -> "[root] ___ROOT___""#)
    );
    assert!(!explicit.dot.contains("app#build"));
    let root_build = explicit.report.task("//#build").expect("//#build task");
    assert_eq!(root_build.package, "//");
    assert_eq!(root_build.shared.command, "echo root-build");
}
