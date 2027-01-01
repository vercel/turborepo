use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use proptest::prelude::*;
use serde_json::{Value, json};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_ecosystems::repository_loader::{LoadOptions, RepositoryLoader};
use turborepo_repository::package_graph::PackageName;
use turborepo_style::ColorConfig;
use turborepo_task_graph::{BuilderError, EngineBuilder, TurboJsonLoader as EngineTurboJsonLoader};
use turborepo_telemetry::{Telemetry, events::command::CommandEventBuilder};
use turborepo_turbo_json::{FutureFlags, RootConfig, TurboJson, TurboJsonLoader, TurboJsonReader};

use crate::{DEFAULT_OUTPUT_DIR, PruneInput};

#[derive(Clone, Debug)]
struct PruneRunOptions {
    docker: bool,
    production: bool,
    output_dir: String,
    use_gitignore: bool,
}

impl Default for PruneRunOptions {
    fn default() -> Self {
        Self {
            docker: false,
            production: false,
            output_dir: DEFAULT_OUTPUT_DIR.to_string(),
            use_gitignore: false,
        }
    }
}

fn load_root_turbo_config(
    repo_root: &AbsoluteSystemPath,
) -> (AbsoluteSystemPathBuf, Option<RootConfig>, FutureFlags) {
    let json_path = repo_root.join_component("turbo.json");
    let jsonc_path = repo_root.join_component("turbo.jsonc");
    let root_turbo_json_path = if jsonc_path.exists() && !json_path.exists() {
        jsonc_path
    } else {
        json_path
    };
    let root_config = RootConfig::read(repo_root, &root_turbo_json_path).unwrap();
    let future_flags = root_config
        .as_ref()
        .map(RootConfig::future_flags)
        .unwrap_or_default();
    (root_turbo_json_path, root_config, future_flags)
}

async fn run_prune(dir: &Path, scope: &[&str], options: PruneRunOptions) {
    let repo_root = AbsoluteSystemPathBuf::try_from(dir).unwrap();
    let (root_turbo_json_path, root_config, future_flags) = load_root_turbo_config(&repo_root);
    let input = PruneInput {
        repo_root,
        color_config: ColorConfig::new(true),
        scope: scope.iter().map(|s| (*s).to_string()).collect(),
        docker: options.docker,
        production: options.production,
        output_dir: options.output_dir,
        use_gitignore: options.use_gitignore,
        allow_missing_package_manager: false,
        future_flags,
        probe_env: Default::default(),
        root_turbo_json_path,
        root_config,
    };
    crate::prune(
        input,
        CommandEventBuilder::new("prune", Telemetry::default()),
    )
    .await
    .unwrap();
}

struct TestTurboJsonLoader(TurboJsonLoader);

impl EngineTurboJsonLoader for TestTurboJsonLoader {
    fn load(&self, package: &PackageName) -> Result<Option<&TurboJson>, BuilderError> {
        self.0.load(package).map_err(BuilderError::from)
    }
}

struct LoadedTaskGraph {
    workspace_names: Vec<String>,
    task_envs: BTreeMap<(String, String), Vec<String>>,
}

async fn load_task_graph(dir: &Path, filter_workspaces: Option<&[&str]>) -> LoadedTaskGraph {
    let repo_root = AbsoluteSystemPathBuf::try_from(dir).unwrap();
    let (root_turbo_json_path, root_config, future_flags) = load_root_turbo_config(&repo_root);
    let loader = RepositoryLoader::new(&future_flags);
    let observation = loader.observe_root(&repo_root).unwrap();
    let package_graph = loader.load(observation, LoadOptions::new()).await.unwrap();
    let turbo_json_loader = TestTurboJsonLoader(TurboJsonLoader::workspace(
        TurboJsonReader::new(repo_root.clone()).with_root_config(root_config),
        root_turbo_json_path,
        package_graph.package_scope_directories(),
    ));
    let all_workspaces: Vec<PackageName> = package_graph
        .package_scope_directories()
        .filter_map(|(name, _)| (!matches!(name, PackageName::Root)).then_some(name))
        .collect();
    let mut workspace_names: Vec<String> = all_workspaces.iter().map(ToString::to_string).collect();
    workspace_names.sort();
    let engine_workspaces = match filter_workspaces {
        Some(names) => names.iter().map(|name| PackageName::from(*name)).collect(),
        None => all_workspaces,
    };
    let engine = EngineBuilder::new(&repo_root, &package_graph, &turbo_json_loader, false)
        .with_future_flags(future_flags)
        .with_workspaces(engine_workspaces)
        .add_all_tasks()
        .build()
        .unwrap();
    let task_envs = engine
        .task_definitions()
        .iter()
        .map(|(id, def)| {
            (
                (id.package().to_string(), id.task().to_string()),
                def.env.clone(),
            )
        })
        .collect();
    LoadedTaskGraph {
        workspace_names,
        task_envs,
    }
}

fn write_file(root: &Path, rel: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn ls_dir(dir: &Path) -> Vec<String> {
    let mut entries: Vec<String> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read_dir {}: {err}", dir.display()))
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    entries.sort();
    entries
}

fn collect_relative_files(root: &Path) -> BTreeSet<String> {
    fn walk(base: &Path, current: &Path, out: &mut BTreeSet<String>) {
        for entry in fs::read_dir(current).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                walk(base, &path, out);
            } else if meta.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel);
            }
        }
    }

    let mut files = BTreeSet::new();
    walk(root, root, &mut files);
    files
}

fn collect_tree_inventory(root: &Path) -> BTreeMap<String, (&'static str, bool)> {
    fn walk(base: &Path, current: &Path, out: &mut BTreeMap<String, (&'static str, bool)>) {
        for entry in fs::read_dir(current).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                out.insert(rel, ("dir", false));
                walk(base, &path, out);
            } else if meta.is_file() {
                out.insert(rel, ("file", meta.permissions().readonly()));
            }
        }
    }

    let mut inventory = BTreeMap::new();
    walk(root, root, &mut inventory);
    inventory
}

fn json_keys(contents: &str) -> Vec<String> {
    let value: Value = serde_json::from_str(contents).unwrap();
    value.as_object().unwrap().keys().cloned().collect()
}

const PATCH_CONTENT: &str =
    "diff --git a/index.js b/index.js\n--- a/index.js\n+++ b/index.js\n@@ -1 +1,2 @@\n+// patch\n";

const MONOREPO_ROOT_LOCKFILE: &str = r#"lockfileVersion: 5.4

patchedDependencies:
  is-number@7.0.0:
    hash: 4fcx2ubzko3upkndnus4sjwpd4
    path: patches/is-number@7.0.0.patch

importers:

  .:
    specifiers:
      util: workspace:*
    devDependencies:
      util: link:packages/util

  apps/docs:
    specifiers:
      shared: workspace:*
    dependencies:
      shared: link:../../packages/shared

  apps/web:
    specifiers:
      is-number: ^7.0.0
      shared: workspace:*
    dependencies:
      is-number: 7.0.0_4fcx2ubzko3upkndnus4sjwpd4
      shared: link:../../packages/shared

  packages/shared:
    specifiers: {}

  packages/util:
    specifiers: {}

packages:

  /is-number/7.0.0_4fcx2ubzko3upkndnus4sjwpd4:
    resolution: {integrity: sha512-41Cifkg6e8TylSpdtTpeLVMqvSBEVzTttHvERD741+pnZ8ANv0004MRL43QKPDlK9cGvNp6NZWZUBlbGXYxxng==}
    engines: {node: '>=0.12.0'}
    dev: false
    patched: true
"#;

const MONOREPO_ROOT_PACKAGE_JSON: &str = r#"{
  "name": "monorepo",
  "packageManager": "pnpm@7.25.1",
  "devDependencies": {
    "util": "workspace:*"
  },
  "pnpm": {
    "patchedDependencies": {
      "is-number@7.0.0": "patches/is-number@7.0.0.patch"
    }
  }
}
"#;

fn setup_monorepo_with_root_dep(dir: &Path) {
    write_file(dir, "package.json", MONOREPO_ROOT_PACKAGE_JSON);
    write_file(
        dir,
        "pnpm-workspace.yaml",
        "packages:\n  - \"apps/*\"\n  - \"packages/*\"\n",
    );
    write_file(dir, "pnpm-lock.yaml", MONOREPO_ROOT_LOCKFILE);
    write_file(dir, "patches/is-number@7.0.0.patch", PATCH_CONTENT);
    write_file(dir, ".npmrc", "auto-install-peers=true\n");
    write_file(
        dir,
        "turbo.json",
        r#"{
  "$schema": "https://turborepo.dev/schema.json",
  "tasks": {
    "build": {
      "outputs": []
    },
    // Root tasks
    "web#gen": {
      "outputs": ["gen.txt"]
    },
    "web#build": {
      "dependsOn": ["web#gen"]
    }
  },
  "ui": "stream"
}
"#,
    );
    write_file(
        dir,
        "apps/web/package.json",
        r#"{
  "name": "web",
  "scripts": {
    "gen": "echo 'generated' > gen.txt",
    "build": "echo 'building'"
  },
  "dependencies": {
    "is-number": "^7.0.0",
    "shared": "workspace:*"
  }
}
"#,
    );
    write_file(
        dir,
        "apps/docs/package.json",
        r#"{
  "name": "docs",
  "dependencies": {
    "shared": "workspace:*"
  },
  "scripts": {
    "new-task": "echo building"
  }
}
"#,
    );
    write_file(
        dir,
        "apps/docs/turbo.json",
        r#"{
  "extends": ["//"],
  "tasks": {
    "new-task": {}
  }
}
"#,
    );
    write_file(
        dir,
        "packages/shared/package.json",
        r#"{
  "name": "shared",
  "scripts": {
    "build": "echo 'building'"
  }
}
"#,
    );
    write_file(
        dir,
        "packages/util/package.json",
        r#"{
  "name": "util",
  "scripts": {
    "build": "echo 'building'"
  }
}
"#,
    );
}

#[derive(Clone, Copy, Debug)]
enum ConfigFormat {
    Json,
    Jsonc,
}

impl ConfigFormat {
    fn filename(self) -> &'static str {
        match self {
            Self::Json => "turbo.json",
            Self::Jsonc => "turbo.jsonc",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum BinShape {
    None,
    SingleString,
    ObjectWithEscapingEntry,
}

#[derive(Clone, Copy, Debug)]
struct LayoutScenario {
    docker: bool,
    production: bool,
    config_format: ConfigFormat,
    prune_includes_global_files: bool,
    include_root_only_additional_files: bool,
    include_docker_additional_files: bool,
    bin_shape: BinShape,
    external_out_dir: bool,
}

fn layout_scenario_strategy() -> impl Strategy<Value = LayoutScenario> {
    (
        any::<bool>(),
        any::<bool>(),
        prop_oneof![Just(ConfigFormat::Json), Just(ConfigFormat::Jsonc)],
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        prop_oneof![
            Just(BinShape::None),
            Just(BinShape::SingleString),
            Just(BinShape::ObjectWithEscapingEntry),
        ],
        any::<bool>(),
    )
        .prop_map(
            |(
                docker,
                production,
                config_format,
                prune_includes_global_files,
                include_root_only_additional_files,
                include_docker_additional_files,
                bin_shape,
                external_out_dir,
            )| LayoutScenario {
                docker,
                production,
                config_format,
                prune_includes_global_files,
                include_root_only_additional_files,
                include_docker_additional_files,
                bin_shape,
                external_out_dir,
            },
        )
}

fn assert_layout_scenario(scenario: LayoutScenario) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(verify_layout_scenario(scenario));
}

async fn verify_layout_scenario(scenario: LayoutScenario) {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_monorepo_with_root_dep(dir);
    fs::remove_file(dir.join(".npmrc")).unwrap();
    fs::remove_file(dir.join("turbo.json")).unwrap();

    write_file(dir, "apps/web/src/index.js", "export const web = true;\n");
    write_file(
        dir,
        "apps/web/turbo.json",
        r#"{"extends":["//"],"tasks":{"build":{}}}"#,
    );
    write_file(
        dir,
        "packages/shared/src/index.js",
        "export const shared = true;\n",
    );
    write_file(
        dir,
        "packages/util/src/index.js",
        "export const util = true;\n",
    );

    write_file(dir, "tsconfig.json", r#"{"compilerOptions":{}}"#);
    write_file(dir, "config/base.json", r#"{"base":true}"#);
    write_file(dir, "config/ignore-me.md", "excluded by negation glob\n");

    let mut turbo_config = json!({
        "globalDependencies": ["tsconfig.json", "*.json", "config/**", "!config/**/*.md"],
        "tasks": {
            "build": { "outputs": [], "envMode": "loose" },
            "web#gen": { "outputs": ["gen.txt"] },
            "web#build": { "dependsOn": ["web#gen"] },
            "docs#new-task": {}
        }
    });
    if scenario.prune_includes_global_files {
        turbo_config["futureFlags"] = json!({ "pruneIncludesGlobalFiles": true });
    }
    let mut turbo_config_text = serde_json::to_string_pretty(&turbo_config).unwrap();
    if matches!(scenario.config_format, ConfigFormat::Jsonc) {
        turbo_config_text = format!("// Root turbo jsonc config\n{turbo_config_text}");
    }
    write_file(dir, scenario.config_format.filename(), turbo_config_text);

    if scenario.include_root_only_additional_files {
        write_file(dir, ".gitattributes", "* text=auto\n");
        write_file(dir, ".gitignore", "dist/\n");
    }
    if scenario.include_docker_additional_files {
        write_file(dir, ".npmrc", "script-shell=bash\nupdate-notifier=false\n");
        write_file(dir, ".yarnrc.yml", "nodeLinker: node-modules\n");
        write_file(dir, "bunfig.toml", "[install]\nexact = true\n");
        write_file(dir, ".yarn/plugins/custom.cjs", "module.exports = {};\n");
        write_file(dir, ".yarn/releases/yarn.cjs", "// release\n");
    }

    let mut expected_shared_full_bins = Vec::new();
    let mut expected_shared_json_stubs = Vec::new();
    match scenario.bin_shape {
        BinShape::None => {}
        BinShape::SingleString => {
            write_file(
                dir,
                "packages/shared/package.json",
                json!({
                    "name": "shared",
                    "bin": "bin/cli.js",
                    "scripts": { "build": "echo 'building'" }
                })
                .to_string(),
            );
            write_file(
                dir,
                "packages/shared/bin/cli.js",
                "console.log('shared-cli');\n",
            );
            expected_shared_full_bins.push("packages/shared/bin/cli.js");
            expected_shared_json_stubs.push("packages/shared/bin/cli.js");
        }
        BinShape::ObjectWithEscapingEntry => {
            write_file(
                dir,
                "packages/shared/package.json",
                json!({
                    "name": "shared",
                    "bin": {
                        "shared-tool": "bin/shared-tool.js",
                        "nested-tool": "nested/tool.js",
                        "escaping-tool": "../escaped.js"
                    },
                    "scripts": { "build": "echo 'building'" }
                })
                .to_string(),
            );
            write_file(
                dir,
                "packages/shared/bin/shared-tool.js",
                "console.log('shared-tool');\n",
            );
            write_file(
                dir,
                "packages/shared/nested/tool.js",
                "console.log('nested-tool');\n",
            );
            expected_shared_full_bins.extend([
                "packages/shared/bin/shared-tool.js",
                "packages/shared/nested/tool.js",
            ]);
            expected_shared_json_stubs.extend([
                "packages/shared/bin/shared-tool.js",
                "packages/shared/nested/tool.js",
            ]);
        }
    }

    let original_root_keys = json_keys(&fs::read_to_string(dir.join("package.json")).unwrap());

    let external_dir = scenario
        .external_out_dir
        .then(|| tempfile::tempdir().unwrap());
    let out_dir_arg = match &external_dir {
        Some(ext) => ext.path().display().to_string(),
        None => DEFAULT_OUTPUT_DIR.to_string(),
    };
    let out_root = match &external_dir {
        Some(ext) => ext.path().to_path_buf(),
        None => dir.join(DEFAULT_OUTPUT_DIR),
    };

    run_prune(
        dir,
        &["web"],
        PruneRunOptions {
            docker: scenario.docker,
            production: scenario.production,
            output_dir: out_dir_arg,
            use_gitignore: false,
        },
    )
    .await;

    let mut expected_full: BTreeSet<String> = [
        "package.json",
        "pnpm-workspace.yaml",
        "patches/is-number@7.0.0.patch",
        scenario.config_format.filename(),
        "apps/web/package.json",
        "apps/web/src/index.js",
        "apps/web/turbo.json",
        "packages/shared/package.json",
        "packages/shared/src/index.js",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    if !scenario.production {
        expected_full.insert("packages/util/package.json".to_string());
        expected_full.insert("packages/util/src/index.js".to_string());
    }
    if !scenario.docker {
        expected_full.insert("pnpm-lock.yaml".to_string());
    }
    for bin in &expected_shared_full_bins {
        expected_full.insert((*bin).to_string());
    }
    if scenario.include_root_only_additional_files {
        expected_full.insert(".gitattributes".to_string());
        expected_full.insert(".gitignore".to_string());
    }
    if scenario.include_docker_additional_files {
        for rel in [
            ".npmrc",
            ".yarnrc.yml",
            "bunfig.toml",
            ".yarn/plugins/custom.cjs",
            ".yarn/releases/yarn.cjs",
        ] {
            expected_full.insert(rel.to_string());
        }
    }
    if scenario.prune_includes_global_files {
        expected_full.insert("tsconfig.json".to_string());
        expected_full.insert("config/base.json".to_string());
    }

    let full_root = if scenario.docker {
        out_root.join("full")
    } else {
        out_root.clone()
    };

    assert_eq!(
        collect_relative_files(&full_root),
        expected_full,
        "full layer file set mismatch for {scenario:?}"
    );

    let full_pkg_raw = fs::read_to_string(full_root.join("package.json")).unwrap();
    assert_eq!(json_keys(&full_pkg_raw), original_root_keys);
    let full_pkg: Value = serde_json::from_str(&full_pkg_raw).unwrap();
    assert_eq!(
        full_pkg["pnpm"]["patchedDependencies"]["is-number@7.0.0"],
        "patches/is-number@7.0.0.patch"
    );

    let pruned_turbo: Value = serde_json::from_str(
        &fs::read_to_string(full_root.join(scenario.config_format.filename())).unwrap(),
    )
    .unwrap();
    let tasks = pruned_turbo["tasks"].as_object().unwrap();
    assert!(tasks.contains_key("build"));
    assert!(tasks.contains_key("web#build"));
    assert!(tasks.contains_key("web#gen"));
    assert!(
        !tasks.contains_key("docs#new-task"),
        "pruned turbo config must drop unreferenced workspace tasks even when `*.json` is in \
         globalDependencies"
    );
    assert_eq!(pruned_turbo["tasks"]["build"]["envMode"], "loose");

    for bin in &expected_shared_full_bins {
        assert_eq!(
            fs::read(full_root.join(bin)).unwrap(),
            fs::read(dir.join(bin)).unwrap(),
            "full layer bin {bin} should match source"
        );
    }

    if scenario.docker {
        assert_eq!(
            ls_dir(&out_root),
            vec!["full", "json", "pnpm-lock.yaml", "pnpm-workspace.yaml"]
        );

        let mut expected_json: BTreeSet<String> = [
            "package.json",
            "pnpm-lock.yaml",
            "pnpm-workspace.yaml",
            "patches/is-number@7.0.0.patch",
            "apps/web/package.json",
            "packages/shared/package.json",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        if !scenario.production {
            expected_json.insert("packages/util/package.json".to_string());
        }
        for stub in &expected_shared_json_stubs {
            expected_json.insert((*stub).to_string());
        }
        if scenario.include_docker_additional_files {
            for rel in [
                ".npmrc",
                ".yarnrc.yml",
                "bunfig.toml",
                ".yarn/plugins/custom.cjs",
                ".yarn/releases/yarn.cjs",
            ] {
                expected_json.insert(rel.to_string());
            }
        }
        if scenario.prune_includes_global_files {
            expected_json.insert("tsconfig.json".to_string());
            expected_json.insert("config/base.json".to_string());
        }

        let json_root = out_root.join("json");
        assert_eq!(
            collect_relative_files(&json_root),
            expected_json,
            "docker json layer file set mismatch for {scenario:?}"
        );
        assert!(!json_root.join(".gitignore").exists());
        assert!(!json_root.join(".gitattributes").exists());
        assert!(!json_root.join(scenario.config_format.filename()).exists());
        assert!(!json_root.join("packages/escaped.js").exists());

        for stub in &expected_shared_json_stubs {
            assert_eq!(
                fs::metadata(json_root.join(stub)).unwrap().len(),
                0,
                "docker json bin stub {stub} must be 0 bytes"
            );
        }

        assert_eq!(
            fs::read(out_root.join("pnpm-lock.yaml")).unwrap(),
            fs::read(json_root.join("pnpm-lock.yaml")).unwrap()
        );
        assert_eq!(
            fs::read(out_root.join("pnpm-workspace.yaml")).unwrap(),
            fs::read(json_root.join("pnpm-workspace.yaml")).unwrap()
        );
        assert_eq!(
            fs::read(out_root.join("pnpm-workspace.yaml")).unwrap(),
            fs::read(full_root.join("pnpm-workspace.yaml")).unwrap()
        );
        assert_eq!(
            json_keys(&fs::read_to_string(json_root.join("package.json")).unwrap()),
            original_root_keys
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn prop_output_layout_invariants(scenario in layout_scenario_strategy()) {
        assert_layout_scenario(scenario);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    #[ignore = "extended layout exploration"]
    fn extended_output_layout_invariants(scenario in layout_scenario_strategy()) {
        assert_layout_scenario(scenario);
    }
}

#[tokio::test]
async fn layout_deterministic_matrix_boundaries() {
    for scenario in [
        LayoutScenario {
            docker: true,
            production: false,
            config_format: ConfigFormat::Jsonc,
            prune_includes_global_files: true,
            include_root_only_additional_files: true,
            include_docker_additional_files: true,
            bin_shape: BinShape::ObjectWithEscapingEntry,
            external_out_dir: true,
        },
        LayoutScenario {
            docker: false,
            production: false,
            config_format: ConfigFormat::Json,
            prune_includes_global_files: false,
            include_root_only_additional_files: false,
            include_docker_additional_files: false,
            bin_shape: BinShape::SingleString,
            external_out_dir: false,
        },
        LayoutScenario {
            docker: false,
            production: true,
            config_format: ConfigFormat::Jsonc,
            prune_includes_global_files: true,
            include_root_only_additional_files: true,
            include_docker_additional_files: false,
            bin_shape: BinShape::None,
            external_out_dir: true,
        },
    ] {
        verify_layout_scenario(scenario).await;
    }
}

#[tokio::test]
async fn layout_standard_and_docker_inventory_matches_monorepo_with_root_dep() {
    for docker in [false, true] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_monorepo_with_root_dep(dir);

        run_prune(
            dir,
            &["web"],
            PruneRunOptions {
                docker,
                ..Default::default()
            },
        )
        .await;

        let out = dir.join("out");
        let common_entries: BTreeMap<String, (&'static str, bool)> = [
            (".npmrc", ("file", false)),
            ("apps", ("dir", false)),
            ("apps/web", ("dir", false)),
            ("apps/web/package.json", ("file", false)),
            ("package.json", ("file", false)),
            ("packages", ("dir", false)),
            ("packages/shared", ("dir", false)),
            ("packages/shared/package.json", ("file", false)),
            ("packages/util", ("dir", false)),
            ("packages/util/package.json", ("file", false)),
            ("patches", ("dir", false)),
            ("patches/is-number@7.0.0.patch", ("file", false)),
            ("pnpm-workspace.yaml", ("file", false)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

        if docker {
            assert_eq!(
                ls_dir(&out),
                vec!["full", "json", "pnpm-lock.yaml", "pnpm-workspace.yaml"]
            );
            assert_eq!(
                ls_dir(&out.join("json")),
                vec![
                    ".npmrc",
                    "apps",
                    "package.json",
                    "packages",
                    "patches",
                    "pnpm-lock.yaml",
                    "pnpm-workspace.yaml",
                ]
            );
            assert_eq!(
                ls_dir(&out.join("full")),
                vec![
                    ".npmrc",
                    "apps",
                    "package.json",
                    "packages",
                    "patches",
                    "pnpm-workspace.yaml",
                    "turbo.json",
                ]
            );

            let mut expected_full = common_entries.clone();
            expected_full.insert("turbo.json".to_string(), ("file", false));
            assert_eq!(collect_tree_inventory(&out.join("full")), expected_full);

            let mut expected_json = common_entries;
            expected_json.insert("pnpm-lock.yaml".to_string(), ("file", false));
            assert_eq!(collect_tree_inventory(&out.join("json")), expected_json);

            let pkg_json: Value =
                serde_json::from_str(&fs::read_to_string(out.join("json/package.json")).unwrap())
                    .unwrap();
            assert_eq!(
                pkg_json["pnpm"]["patchedDependencies"]["is-number@7.0.0"],
                "patches/is-number@7.0.0.patch"
            );
        } else {
            let mut expected_std = common_entries;
            expected_std.insert("pnpm-lock.yaml".to_string(), ("file", false));
            expected_std.insert("turbo.json".to_string(), ("file", false));
            assert_eq!(collect_tree_inventory(&out), expected_std);
        }
    }
}

#[tokio::test]
async fn layout_preserves_turbo_json_env_mode_remote_cache_and_builds_valid_engine() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_monorepo_with_root_dep(dir);

    run_prune(dir, &["docs"], PruneRunOptions::default()).await;
    let pruned_turbo: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("out/turbo.json")).unwrap()).unwrap();
    assert!(pruned_turbo["tasks"]["build"].is_object());

    let loaded = load_task_graph(&dir.join("out"), None).await;
    assert_eq!(loaded.workspace_names, vec!["docs", "shared", "util"]);

    fs::remove_dir_all(dir.join("out")).unwrap();
    let mut turbo: Value = json!({
        "$schema": "https://turborepo.dev/schema.json",
        "remoteCache": {
            "enabled": true,
            "timeout": 1000,
            "apiUrl": "my-domain.com/cache"
        },
        "tasks": {
            "build": { "envMode": "loose", "outputs": [] },
            "web#gen": { "outputs": ["gen.txt"] },
            "web#build": { "dependsOn": ["web#gen"] }
        },
        "ui": "stream"
    });
    write_file(
        dir,
        "turbo.json",
        serde_json::to_string_pretty(&turbo).unwrap(),
    );
    run_prune(
        dir,
        &["docs"],
        PruneRunOptions {
            docker: true,
            ..Default::default()
        },
    )
    .await;
    let pruned: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("out/full/turbo.json")).unwrap())
            .unwrap();
    assert_eq!(pruned["remoteCache"]["enabled"], true);
    assert_eq!(pruned["remoteCache"]["timeout"], 1000);
    assert_eq!(pruned["remoteCache"]["apiUrl"], "my-domain.com/cache");
    assert_eq!(pruned["tasks"]["build"]["envMode"], "loose");

    fs::remove_dir_all(dir.join("out")).unwrap();
    turbo["remoteCache"]["enabled"] = json!(false);
    write_file(
        dir,
        "turbo.json",
        serde_json::to_string_pretty(&turbo).unwrap(),
    );
    run_prune(dir, &["docs"], PruneRunOptions::default()).await;
    let pruned: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("out/turbo.json")).unwrap()).unwrap();
    assert_eq!(pruned["remoteCache"]["enabled"], false);
}

#[tokio::test]
async fn layout_gitignore_honors_root_anchoring_and_nested_ignore_without_overmatching() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_monorepo_with_root_dep(dir);

    write_file(
        dir,
        "apps/web/src/api/coverage/test.js",
        "console.log('covered');\n",
    );
    write_file(dir, "apps/web/src/api/.gitignore", "ignored.js\n");
    write_file(dir, "apps/web/src/api/ignored.js", "ignored\n");
    write_file(dir, ".gitignore", "/apps/web/coverage\n");

    run_prune(
        dir,
        &["web"],
        PruneRunOptions {
            use_gitignore: true,
            ..Default::default()
        },
    )
    .await;

    assert!(
        dir.join("out/apps/web/src/api/coverage/test.js").exists(),
        "nested coverage file should not match root-anchored coverage ignore entry"
    );
    assert!(
        !dir.join("out/apps/web/src/api/ignored.js").exists(),
        "workspace-local .gitignore entries should still be respected"
    );
}

fn setup_task_aware_prune(dir: &Path, flag: Option<bool>) {
    let root = json!({
        "name": "task-aware-prune",
        "private": true,
        "packageManager": "npm@10.5.0",
        "workspaces": ["packages/*"],
        "dependencies": {"root-dep": "*"}
    });
    let mut lock_packages = serde_json::Map::new();
    lock_packages.insert(String::new(), root.clone());
    write_file(dir, "package.json", root.to_string());
    for name in [
        "web",
        "install",
        "dev-only",
        "tool",
        "leaf",
        "tool-install",
        "peer",
        "optional-peer",
        "final",
        "root-dep",
        "root-tool",
        "unrelated",
        "config",
    ] {
        let mut package = json!({
            "name": name,
            "version": "1.0.0",
            "scripts": {"build": "echo built", "generate": "echo generated", "prepare": "echo prepared"}
        });
        if name == "web" {
            package["dependencies"] = json!({"install": "*"});
            package["devDependencies"] = json!({"dev-only": "*"});
        } else if name == "tool" {
            package["dependencies"] = json!({"tool-install": "*"});
            package["peerDependencies"] = json!({"peer": "*", "optional-peer": "*"});
            package["peerDependenciesMeta"] = json!({"optional-peer": {"optional": true}});
        }
        let path = format!("packages/{name}");
        write_file(dir, &format!("{path}/package.json"), package.to_string());
        lock_packages.insert(path.clone(), package);
        lock_packages.insert(
            format!("node_modules/{name}"),
            json!({"resolved": path, "link": true}),
        );
    }
    write_file(
        dir,
        "package-lock.json",
        json!({
            "name": "task-aware-prune",
            "lockfileVersion": 3,
            "requires": true,
            "packages": lock_packages
        })
        .to_string(),
    );
    let mut config = json!({"tasks": {
        "build": {}, "generate": {}, "prepare": {},
        "web#build": {"dependsOn": ["tool#generate"]},
        "tool#generate": {"dependsOn": ["leaf#generate"]},
        "leaf#generate": {"dependsOn": ["web#prepare"]},
        "web#prepare": {"dependsOn": ["//#prepare"]},
        "//#prepare": {"dependsOn": ["root-tool#generate"]},
        "//#unrelated": {"dependsOn": ["missing#build"]},
        "unrelated#build": {"dependsOn": ["missing#build"]}
    }});
    if let Some(flag) = flag {
        config["futureFlags"] = json!({"affectedUsingTaskInputs": flag});
    }
    write_file(dir, "turbo.json", config.to_string());
    write_file(
        dir,
        "packages/tool-install/turbo.json",
        json!({
            "extends": ["//"],
            "tasks": {"extra": {"dependsOn": ["final#generate"]}}
        })
        .to_string(),
    );
    write_file(dir, "packages/unrelated/turbo.json", "not JSON");
    write_file(dir, ".gitignore", "node_modules\nout\n");
}

#[tokio::test]
async fn task_aware_flag_off_preserves_package_closure() {
    for (flag, production) in [(None, false), (Some(false), true)] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_task_aware_prune(dir, flag);
        write_file(dir, "packages/web/turbo.json", "not JSON");

        run_prune(
            dir,
            &["web"],
            PruneRunOptions {
                production,
                ..Default::default()
            },
        )
        .await;

        let mut expected = vec!["install", "root-dep", "web"];
        if !production {
            expected.insert(0, "dev-only");
        }
        assert_eq!(ls_dir(&dir.join("out/packages")), expected);
    }
}

#[tokio::test]
async fn task_aware_fixed_point_materializes_layout_and_valid_engine() {
    for production in [false, true] {
        for docker in [false, true] {
            let tempdir = tempfile::tempdir().unwrap();
            let dir = tempdir.path();
            setup_task_aware_prune(dir, Some(true));

            run_prune(
                dir,
                &["web"],
                PruneRunOptions {
                    production,
                    docker,
                    ..Default::default()
                },
            )
            .await;

            let mut expected = vec![
                "final",
                "install",
                "leaf",
                "peer",
                "root-dep",
                "root-tool",
                "tool",
                "tool-install",
                "web",
            ];
            if !production {
                expected.insert(0, "dev-only");
            }
            let out = dir.join(if docker { "out/full" } else { "out" });
            assert_eq!(ls_dir(&out.join("packages")), expected);
            if docker {
                assert_eq!(ls_dir(&dir.join("out/json/packages")), expected);
            }

            let loaded = load_task_graph(&out, None).await;
            assert!(
                loaded
                    .task_envs
                    .contains_key(&("web".to_string(), "build".to_string())),
                "pruned engine should resolve web#build (production={production}, docker={docker})"
            );
            assert!(
                loaded
                    .task_envs
                    .contains_key(&("final".to_string(), "generate".to_string())),
                "pruned engine should include transitive task owner final#generate"
            );
        }
    }
}

#[tokio::test]
async fn task_aware_inherited_package_configuration_materializes_config_owner() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_task_aware_prune(dir, Some(true));
    write_file(
        dir,
        "packages/config/turbo.json",
        json!({
            "extends": ["//"],
            "tasks": {"build": {"dependsOn": ["leaf#generate"]}}
        })
        .to_string(),
    );
    write_file(
        dir,
        "packages/web/turbo.json",
        json!({
            "extends": ["//", "config"],
            "tasks": {"build": {"dependsOn": ["$TURBO_EXTENDS$", "final#generate"]}}
        })
        .to_string(),
    );

    run_prune(dir, &["web"], PruneRunOptions::default()).await;

    assert_eq!(
        ls_dir(&dir.join("out/packages")),
        [
            "config",
            "dev-only",
            "final",
            "install",
            "leaf",
            "root-dep",
            "root-tool",
            "web",
        ]
    );
    assert!(dir.join("out/packages/config/turbo.json").is_file());

    let loaded = load_task_graph(&dir.join("out"), Some(&["web"])).await;
    assert!(
        loaded
            .task_envs
            .contains_key(&("web".to_string(), "build".to_string()))
    );
    assert!(
        loaded
            .task_envs
            .contains_key(&("leaf".to_string(), "generate".to_string()))
    );
    assert!(
        loaded
            .task_envs
            .contains_key(&("final".to_string(), "generate".to_string()))
    );
}

fn add_rust_members(dir: &Path, names: &[&str]) {
    write_file(
        dir,
        "Cargo.toml",
        r#"[workspace]
members = ["crates/*"]
resolver = "2"
[workspace.metadata]
name = "rust-workspace"
"#,
    );
    let mut lock = String::from("version = 4\n");
    for name in names {
        write_file(dir, &format!("crates/{name}/src/lib.rs"), "");
        let package = format!("name = \"{name}\"\nversion = \"1.0.0\"\n");
        write_file(
            dir,
            &format!("crates/{name}/Cargo.toml"),
            format!("[package]\n{package}"),
        );
        lock.push_str(&format!("[[package]]\n{package}"));
    }
    write_file(dir, "Cargo.lock", lock);
}

#[tokio::test]
async fn shared_names_keep_only_required_javascript_peers() {
    for production in [false, true] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_task_aware_prune(dir, None);
        add_rust_members(dir, &["peer", "optional-peer"]);
        write_file(
            dir,
            "turbo.json",
            r#"{"futureFlags":{"experimentalCargoWorkspaces":true},"tasks":{}}"#,
        );

        run_prune(
            dir,
            &["tool"],
            PruneRunOptions {
                production,
                ..Default::default()
            },
        )
        .await;

        let out = dir.join("out");
        assert!(out.join("packages/peer/package.json").is_file());
        assert!(!out.join("packages/optional-peer").exists());
        assert!(!out.join("crates").exists());
    }
}

#[tokio::test]
async fn shared_names_inherit_declaring_toolchains_config() {
    for docker in [false, true] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_task_aware_prune(dir, Some(true));
        add_rust_members(dir, &["config"]);
        fs::remove_file(dir.join("packages/unrelated/turbo.json")).unwrap();
        write_file(
            dir,
            "turbo.json",
            json!({
                "futureFlags": {
                    "experimentalCargoWorkspaces": true,
                    "affectedUsingTaskInputs": true
                },
                "tasks": {}
            })
            .to_string(),
        );
        write_file(
            dir,
            "packages/config/turbo.json",
            r#"{"extends":["//"],"tasks":{"build":{"env":["INHERITED"]}}}"#,
        );
        write_file(
            dir,
            "packages/web/turbo.json",
            r#"{"extends":["//","config"]}"#,
        );

        let before = load_task_graph(dir, Some(&["web"])).await;
        assert_eq!(
            before
                .task_envs
                .get(&("web".to_string(), "build".to_string())),
            Some(&vec!["INHERITED".to_string()])
        );

        write_file(
            dir,
            "packages/web/turbo.json",
            r#"{"extends":["//","javascript:config"]}"#,
        );
        run_prune(
            dir,
            &["web"],
            PruneRunOptions {
                docker,
                ..Default::default()
            },
        )
        .await;

        let out = dir.join(if docker { "out/full" } else { "out" });
        assert!(out.join("packages/config/turbo.json").is_file());
        assert!(!out.join("crates/config").exists());

        let pruned = load_task_graph(&out, Some(&["web"])).await;
        assert_eq!(
            pruned
                .task_envs
                .get(&("web".to_string(), "build".to_string())),
            Some(&vec!["INHERITED".to_string()])
        );
    }
}

const VLT_LOCKFILE: &str = r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~is-buffer@2.0.5": [2,"is-buffer"],
    "~npm~kind-of@6.0.3": [0,"kind-of"],
    "~npm~left-pad@1.3.0": [0,"left-pad"]
  },
  "edges": {
    "workspace~packages+app is-buffer": "dev ^2.0.5 ~npm~is-buffer@2.0.5",
    "workspace~packages+app devtool": "dev workspace:* workspace~packages+devtool",
    "workspace~packages+app lib": "prod workspace:* workspace~packages+lib",
    "workspace~packages+devtool kind-of": "prod ^6.0.3 ~npm~kind-of@6.0.3",
    "workspace~packages+other left-pad": "prod ^1.3.0 ~npm~left-pad@1.3.0"
  }
}
"#;

fn setup_vlt_prune(dir: &Path) {
    write_file(
        dir,
        "package.json",
        json!({"name": "vlt-prune", "private": true, "packageManager": "vlt@1.8.0"}).to_string(),
    );
    write_file(
        dir,
        "vlt.json",
        json!({"workspaces": ["packages/*"]}).to_string(),
    );
    write_file(
        dir,
        "turbo.json",
        json!({"tasks": {"build": {}}}).to_string(),
    );
    write_file(dir, "vlt-lock.json", VLT_LOCKFILE);
    for (name, dependencies) in [
        (
            "app",
            json!({
                "dependencies": {"lib": "workspace:*"},
                "devDependencies": {"is-buffer": "^2.0.5", "devtool": "workspace:*"}
            }),
        ),
        ("lib", json!({})),
        ("devtool", json!({"dependencies": {"kind-of": "^6.0.3"}})),
        ("other", json!({"dependencies": {"left-pad": "^1.3.0"}})),
    ] {
        let mut package = json!({"name": name, "version": "1.0.0"});
        package
            .as_object_mut()
            .unwrap()
            .extend(dependencies.as_object().unwrap().clone());
        write_file(
            dir,
            &format!("packages/{name}/package.json"),
            package.to_string(),
        );
    }
}

fn setup_vlt_project(
    dir: &Path,
    vlt_json: Option<Value>,
    root: Value,
    lockfile: &str,
    workspaces: &[(&str, Value)],
) {
    let merge = |mut manifest: Value, extra: &Value| {
        manifest
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        manifest.to_string()
    };
    write_file(
        dir,
        "package.json",
        merge(
            json!({"name": "vlt-prune", "private": true, "packageManager": "vlt@1.9.0"}),
            &root,
        ),
    );
    if let Some(vlt_json) = vlt_json {
        write_file(dir, "vlt.json", vlt_json.to_string());
    }
    write_file(
        dir,
        "turbo.json",
        json!({"tasks": {"build": {}}}).to_string(),
    );
    write_file(dir, "vlt-lock.json", lockfile);
    for (name, manifest) in workspaces {
        write_file(
            dir,
            &format!("packages/{name}/package.json"),
            merge(json!({"name": name, "version": "1.0.0"}), manifest),
        );
    }
}

fn vlt_workspaces() -> Option<Value> {
    Some(json!({"workspaces": ["packages/*"]}))
}

#[tokio::test]
async fn vlt_standard_docker_and_production_layout() {
    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_prune(dir);

        run_prune(dir, &["app"], PruneRunOptions::default()).await;
        let out = dir.join("out");
        assert_eq!(ls_dir(&out.join("packages")), ["app", "devtool", "lib"]);
        assert_eq!(
            fs::read_to_string(out.join("vlt.json")).unwrap(),
            fs::read_to_string(dir.join("vlt.json")).unwrap()
        );
        assert_eq!(
            fs::read_to_string(out.join("vlt-lock.json")).unwrap(),
            r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~is-buffer@2.0.5": [2,"is-buffer"],
    "~npm~kind-of@6.0.3": [0,"kind-of"]
  },
  "edges": {
    "workspace~packages+app is-buffer": "dev ^2.0.5 ~npm~is-buffer@2.0.5",
    "workspace~packages+app devtool": "dev workspace:* workspace~packages+devtool",
    "workspace~packages+app lib": "prod workspace:* workspace~packages+lib",
    "workspace~packages+devtool kind-of": "prod ^6.0.3 ~npm~kind-of@6.0.3"
  }
}
"#
        );
    }

    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_prune(dir);

        run_prune(
            dir,
            &["app"],
            PruneRunOptions {
                docker: true,
                ..Default::default()
            },
        )
        .await;
        let out = dir.join("out");
        assert_eq!(
            ls_dir(&out.join("json/packages")),
            ["app", "devtool", "lib"]
        );
        assert_eq!(
            fs::read_to_string(out.join("json/vlt-lock.json")).unwrap(),
            fs::read_to_string(out.join("vlt-lock.json")).unwrap()
        );
        assert!(!out.join("full/vlt-lock.json").exists());
        for copy in ["json/vlt.json", "full/vlt.json"] {
            assert_eq!(
                fs::read_to_string(out.join(copy)).unwrap(),
                fs::read_to_string(dir.join("vlt.json")).unwrap(),
                "{copy}"
            );
        }
    }

    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_prune(dir);

        run_prune(
            dir,
            &["app"],
            PruneRunOptions {
                production: true,
                ..Default::default()
            },
        )
        .await;
        let out = dir.join("out");
        assert_eq!(ls_dir(&out.join("packages")), ["app", "lib"]);
        let app: Value = serde_json::from_str(
            &fs::read_to_string(out.join("packages/app/package.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(app["devDependencies"], json!({"is-buffer": "^2.0.5"}));
        assert_eq!(
            fs::read_to_string(out.join("vlt-lock.json")).unwrap(),
            r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~is-buffer@2.0.5": [2,"is-buffer"]
  },
  "edges": {
    "workspace~packages+app is-buffer": "dev ^2.0.5 ~npm~is-buffer@2.0.5",
    "workspace~packages+app lib": "prod workspace:* workspace~packages+lib"
  }
}
"#
        );
    }

    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_project(
            dir,
            vlt_workspaces(),
            json!({}),
            r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~kind-of@6.0.3": [0,"kind-of"]
  },
  "edges": {
    "workspace~packages+app devtool": "dev ^1.0.0 workspace~packages+devtool",
    "workspace~packages+devtool kind-of": "prod ^6.0.3 ~npm~kind-of@6.0.3"
  }
}
"#,
            &[
                ("app", json!({"devDependencies": {"devtool": "^1.0.0"}})),
                ("devtool", json!({"dependencies": {"kind-of": "^6.0.3"}})),
            ],
        );

        run_prune(
            dir,
            &["app"],
            PruneRunOptions {
                production: true,
                ..Default::default()
            },
        )
        .await;
        let out = dir.join("out");
        assert_eq!(ls_dir(&out.join("packages")), ["app"]);
        let app: Value = serde_json::from_str(
            &fs::read_to_string(out.join("packages/app/package.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(app.get("devDependencies"), None);
        assert_eq!(
            fs::read_to_string(out.join("vlt-lock.json")).unwrap(),
            r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {},
  "edges": {}
}
"#
        );
    }
}

const VLT_LINKS_LOCKFILE: &str = r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~is-odd@3.0.1": [0,"is-odd"],
    "~npm~kind-of@6.0.3": [0,"kind-of"],
    "~npm~left-pad@1.3.0": [1,"left-pad"]
  },
  "edges": {
    "workspace~packages+app is-odd": "prod ^3.0.1 ~npm~is-odd@3.0.1",
    "workspace~packages+req kind-of": "peer ^6.0.3 ~npm~kind-of@6.0.3",
    "workspace~packages+ui left-pad": "peerOptional ^1.3.0 ~npm~left-pad@1.3.0",
    "~npm~is-odd@3.0.1 is-number": "prod ^6.0.0 workspace~packages+is-number"
  }
}
"#;

fn setup_vlt_links(dir: &Path) {
    setup_vlt_project(
        dir,
        vlt_workspaces(),
        json!({}),
        VLT_LINKS_LOCKFILE,
        &[
            ("app", json!({"dependencies": {"is-odd": "^3.0.1"}})),
            ("is-number", json!({"version": "6.0.0"})),
            (
                "ui",
                json!({
                    "peerDependencies": {"left-pad": "^1.3.0"},
                    "peerDependenciesMeta": {"left-pad": {"optional": true}}
                }),
            ),
            ("req", json!({"peerDependencies": {"kind-of": "^6.0.3"}})),
        ],
    );
}

#[tokio::test]
async fn vlt_peers_registry_links_and_root_flags() {
    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_links(dir);

        run_prune(dir, &["ui"], PruneRunOptions::default()).await;
        let out = dir.join("out");
        assert_eq!(ls_dir(&out.join("packages")), ["ui"]);
        assert_eq!(
            fs::read_to_string(out.join("vlt-lock.json")).unwrap(),
            r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~left-pad@1.3.0": [1,"left-pad"]
  },
  "edges": {
    "workspace~packages+ui left-pad": "peerOptional ^1.3.0 ~npm~left-pad@1.3.0"
  }
}
"#
        );
    }

    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_links(dir);

        run_prune(dir, &["req"], PruneRunOptions::default()).await;
        let lockfile = fs::read_to_string(dir.join("out/vlt-lock.json")).unwrap();
        assert!(lockfile.contains(r#""~npm~kind-of@6.0.3": [0,"kind-of"]"#));
        assert!(lockfile.contains(r#""workspace~packages+req kind-of""#));
        assert!(!lockfile.contains("left-pad"));
    }

    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_links(dir);

        run_prune(dir, &["app"], PruneRunOptions::default()).await;
        let out = dir.join("out");
        assert_eq!(ls_dir(&out.join("packages")), ["app", "is-number"]);
        assert_eq!(
            fs::read_to_string(out.join("vlt-lock.json")).unwrap(),
            r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~is-odd@3.0.1": [0,"is-odd"]
  },
  "edges": {
    "workspace~packages+app is-odd": "prod ^3.0.1 ~npm~is-odd@3.0.1",
    "~npm~is-odd@3.0.1 is-number": "prod ^6.0.0 workspace~packages+is-number"
  }
}
"#
        );
    }

    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_project(
            dir,
            vlt_workspaces(),
            json!({
                "devDependencies": {"turbo": "2.5.4"},
                "optionalDependencies": {"fsevents": "^2.3.3"}
            }),
            r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~left-pad@1.3.0": [0,"left-pad"],
    "~npm~turbo@2.5.4": [2,"turbo"]
  },
  "edges": {
    "file~_d fsevents": "optional ^2.3.3 MISSING",
    "file~_d turbo": "dev 2.5.4 ~npm~turbo@2.5.4",
    "workspace~packages+app left-pad": "dev ^1.3.0 ~npm~left-pad@1.3.0",
    "workspace~packages+other left-pad": "prod ^1.3.0 ~npm~left-pad@1.3.0"
  }
}
"#,
            &[
                ("app", json!({"devDependencies": {"left-pad": "^1.3.0"}})),
                ("other", json!({"dependencies": {"left-pad": "^1.3.0"}})),
            ],
        );

        run_prune(dir, &["app"], PruneRunOptions::default()).await;
        assert_eq!(
            fs::read_to_string(dir.join("out/vlt-lock.json")).unwrap(),
            r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~left-pad@1.3.0": [2,"left-pad"],
    "~npm~turbo@2.5.4": [2,"turbo"]
  },
  "edges": {
    "file~_d fsevents": "optional ^2.3.3 MISSING",
    "file~_d turbo": "dev 2.5.4 ~npm~turbo@2.5.4",
    "workspace~packages+app left-pad": "dev ^1.3.0 ~npm~left-pad@1.3.0"
  }
}
"#
        );
    }
}

#[tokio::test]
async fn vlt_workspace_manifest_sources() {
    const VLT_SMALL_LOCKFILE: &str = r#"{
  "lockfileVersion": 1,
  "options": {},
  "nodes": {
    "~npm~left-pad@1.3.0": [0,"left-pad"]
  },
  "edges": {
    "workspace~packages+app left-pad": "prod ^1.3.0 ~npm~left-pad@1.3.0"
  }
}
"#;

    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_project(
            dir,
            None,
            json!({"workspaces": ["packages/*"]}),
            VLT_SMALL_LOCKFILE,
            &[
                ("app", json!({"dependencies": {"left-pad": "^1.3.0"}})),
                ("other", json!({})),
            ],
        );

        run_prune(dir, &["app"], PruneRunOptions::default()).await;
        let out = dir.join("out");
        assert_eq!(ls_dir(&out.join("packages")), ["app"]);
        assert_eq!(
            fs::read_to_string(out.join("vlt-lock.json")).unwrap(),
            VLT_SMALL_LOCKFILE
        );
        assert!(!out.join("vlt.json").exists());
        assert!(!out.join("pnpm-workspace.yaml").exists());
    }

    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_vlt_project(
            dir,
            None,
            json!({}),
            VLT_SMALL_LOCKFILE,
            &[
                ("app", json!({"dependencies": {"left-pad": "^1.3.0"}})),
                ("other", json!({})),
            ],
        );
        let pnpm_workspace = "packages:\n  - \"packages/*\"\n";
        write_file(dir, "pnpm-workspace.yaml", pnpm_workspace);

        run_prune(dir, &["app"], PruneRunOptions::default()).await;
        let out = dir.join("out");
        assert_eq!(ls_dir(&out.join("packages")), ["app"]);
        assert_eq!(
            fs::read_to_string(out.join("pnpm-workspace.yaml")).unwrap(),
            pnpm_workspace
        );
    }
}

async fn prune_vlt_with_shared_names(target: &str) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup_vlt_prune(dir);
    let manifest = dir.join("package.json");
    let mut root: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    root["devDependencies"] = json!({"devtool": "^1.0.0", "lib": "workspace:*"});
    fs::write(manifest, root.to_string()).unwrap();
    add_rust_members(dir, &["lib", "devtool"]);
    write_file(
        dir,
        "turbo.json",
        json!({
            "futureFlags": {"experimentalCargoWorkspaces": true},
            "tasks": {
                "javascript:app#build": {"dependsOn": ["lib#build"]},
                "lib#build": {"env": ["SHARED"]},
                "javascript:lib#build": {"cache": false},
                "rust:lib#build": {"outputs": ["target/**"]},
                "devtool#build": {}
            }
        })
        .to_string(),
    );
    run_prune(
        dir,
        &[target],
        PruneRunOptions {
            production: true,
            ..Default::default()
        },
    )
    .await;
    temp
}

#[tokio::test]
async fn vlt_shared_names_targets_task_keys_and_dev_workspace_stripping() {
    for (target, js, rust) in [
        ("lib", true, true),
        ("javascript:lib", true, false),
        ("rust:lib", false, true),
        ("javascript:app", true, false),
    ] {
        let temp = prune_vlt_with_shared_names(target).await;
        let out = temp.path().join("out");
        assert_eq!(
            out.join("packages/lib/package.json").is_file(),
            js,
            "{target}"
        );
        assert_eq!(
            out.join("crates/lib/Cargo.toml").is_file(),
            rust,
            "{target}"
        );
        assert_eq!(
            out.join("packages/app/package.json").is_file(),
            target == "javascript:app",
            "{target}"
        );
    }

    let temp = prune_vlt_with_shared_names("app").await;
    let out = temp.path().join("out");
    let config: Value = serde_json::from_slice(&fs::read(out.join("turbo.json")).unwrap()).unwrap();
    assert_eq!(
        config["tasks"],
        json!({
            "javascript:app#build": {"dependsOn": ["lib#build"]},
            "lib#build": {"env": ["SHARED"]},
            "javascript:lib#build": {"cache": false}
        })
    );

    assert_eq!(ls_dir(&out.join("packages")), ["app", "lib"]);
    let root: Value = serde_json::from_slice(&fs::read(out.join("package.json")).unwrap()).unwrap();
    assert_eq!(root["devDependencies"], json!({"lib": "workspace:*"}));
    let app: Value =
        serde_json::from_slice(&fs::read(out.join("packages/app/package.json")).unwrap()).unwrap();
    assert_eq!(app["devDependencies"], json!({"is-buffer": "^2.0.5"}));
}

/// Regression for #14372: pnpm cleans workspace catalogs before checking a
/// frozen lockfile, so snapshots from removed importers must not survive prune.
#[tokio::test]
async fn pnpm_catalog_snapshots_regression_14372() {
    for catalog_prune in [None, Some(false), Some(true)] {
        for docker in [false, true] {
            let tempdir = tempfile::tempdir().unwrap();
            let dir = tempdir.path();
            write_file(
                dir,
                "package.json",
                r#"{"name":"repo","private":true,"packageManager":"pnpm@12.9.1",
                    "devDependencies":{"is-odd":"catalog:tools"}}"#,
            );
            for (app, dependency) in [("app-a", "is-number"), ("app-b", "is-odd")] {
                write_file(
                    dir,
                    &format!("apps/{app}/package.json"),
                    json!({"name": app, "dependencies": {dependency: "catalog:"}}).to_string(),
                );
            }
            let mut workspace = String::from(
                "packages:\n  - apps/*\ncatalog:\n  is-number: 7.0.0\n  is-odd: \
                 3.0.1\ncatalogs:\n  tools:\n    is-odd: 3.0.1\n",
            );
            if let Some(enabled) = catalog_prune {
                workspace.push_str(&format!("catalogPrune: {enabled}\n"));
            }
            write_file(dir, "pnpm-workspace.yaml", &workspace);
            let lockfile = r#"lockfileVersion: '9.0'
settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false
catalogs:
  default:
    is-number: {specifier: 7.0.0, version: 7.0.0}
    is-odd: {specifier: 3.0.1, version: 3.0.1}
  tools:
    is-odd: {specifier: 3.0.1, version: 3.0.1}
importers:
  .:
    devDependencies:
      is-odd: {specifier: 'catalog:tools', version: 3.0.1}
  apps/app-a:
    dependencies:
      is-number: {specifier: 'catalog:', version: 7.0.0}
  apps/app-b:
    dependencies:
      is-odd: {specifier: 'catalog:', version: 3.0.1}
packages:
  is-number@6.0.0:
    resolution: {integrity: sha512-test}
  is-number@7.0.0:
    resolution: {integrity: sha512-test}
  is-odd@3.0.1:
    resolution: {integrity: sha512-test}
snapshots:
  is-number@6.0.0: {}
  is-number@7.0.0: {}
  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0
"#;
            write_file(dir, "pnpm-lock.yaml", lockfile);

            run_prune(
                dir,
                &["app-a"],
                PruneRunOptions {
                    docker,
                    ..Default::default()
                },
            )
            .await;

            let contents = fs::read_to_string(dir.join("out/pnpm-lock.yaml")).unwrap();
            let catalogs = contents
                .split("catalogs:\n")
                .nth(1)
                .unwrap()
                .split("\nimporters:")
                .next()
                .unwrap();
            assert_eq!(
                catalogs.trim(),
                r#"default:
    is-number:
      specifier: 7.0.0
      version: 7.0.0
  tools:
    is-odd:
      specifier: 3.0.1
      version: 3.0.1"#
            );
            assert!(!contents.contains("apps/app-b:"));
            assert!(contents.contains("is-odd@3.0.1:"));
            let expected_workspace = workspace.replace("  - apps/*", "- apps/*");
            let workspace_paths = if docker {
                vec![
                    "out/pnpm-workspace.yaml",
                    "out/full/pnpm-workspace.yaml",
                    "out/json/pnpm-workspace.yaml",
                ]
            } else {
                vec!["out/pnpm-workspace.yaml"]
            };
            for path in workspace_paths {
                let actual = fs::read_to_string(dir.join(path)).unwrap();
                assert_eq!(actual, expected_workspace, "workspace config in {path}");
            }
            if docker {
                assert_eq!(
                    fs::read_to_string(dir.join("out/json/pnpm-lock.yaml")).unwrap(),
                    contents
                );
            }
            assert_eq!(
                fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap(),
                lockfile
            );
        }
    }
}

/// Unlike catalogs, pnpm prunes release-age exclusions after installation, and
/// they do not participate in frozen-lockfile validation.
#[tokio::test]
async fn pnpm_minimum_release_age_exclude_prune() {
    for exclude_prune in [None, Some(false), Some(true)] {
        for docker in [false, true] {
            let tempdir = tempfile::tempdir().unwrap();
            let dir = tempdir.path();
            write_file(
                dir,
                "package.json",
                r#"{"name":"repo","private":true,"packageManager":"pnpm@12.9.1"}"#,
            );
            for (app, dependency, version) in [
                ("app-a", "is-odd", "3.0.1"),
                ("app-b", "is-number", "7.0.0"),
            ] {
                write_file(
                    dir,
                    &format!("apps/{app}/package.json"),
                    json!({"name": app, "dependencies": {dependency: version}}).to_string(),
                );
            }
            let mut workspace = String::from(
                r#"packages:
- apps/*
minimumReleaseAge: 2880
minimumReleaseAgeExclude:
- is-odd
- is-odd@3.0.1
- is-number@6.0.0
- is-number@7.0.0
- is-number@6.0.0 || 7.0.0
- '@scope/unused@1.0.0'
- '@scope/*'
"#,
            );
            if let Some(enabled) = exclude_prune {
                workspace.push_str(&format!("minimumReleaseAgeExcludePrune: {enabled}\n"));
            }
            write_file(dir, "pnpm-workspace.yaml", &workspace);
            let lockfile = r#"lockfileVersion: '9.0'
settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false
importers:
  .: {}
  apps/app-a:
    dependencies:
      is-odd: {specifier: 3.0.1, version: 3.0.1}
  apps/app-b:
    dependencies:
      is-number: {specifier: 7.0.0, version: 7.0.0}
packages:
  is-number@6.0.0:
    resolution: {integrity: sha512-test}
  is-number@7.0.0:
    resolution: {integrity: sha512-test}
  is-odd@3.0.1:
    resolution: {integrity: sha512-test}
snapshots:
  is-number@6.0.0: {}
  is-number@7.0.0: {}
  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0
"#;
            write_file(dir, "pnpm-lock.yaml", lockfile);

            run_prune(
                dir,
                &["app-a"],
                PruneRunOptions {
                    docker,
                    ..Default::default()
                },
            )
            .await;

            let contents = fs::read_to_string(dir.join("out/pnpm-lock.yaml")).unwrap();
            assert!(contents.contains("apps/app-a:"));
            assert!(!contents.contains("apps/app-b:"));
            assert!(contents.contains("is-odd@3.0.1:"));
            assert!(contents.contains("is-number@6.0.0:"));
            assert!(!contents.contains("is-number@7.0.0:"));
            let workspace_paths = if docker {
                vec![
                    "out/pnpm-workspace.yaml",
                    "out/full/pnpm-workspace.yaml",
                    "out/json/pnpm-workspace.yaml",
                ]
            } else {
                vec!["out/pnpm-workspace.yaml"]
            };
            for path in workspace_paths {
                let actual = fs::read_to_string(dir.join(path)).unwrap();
                assert_eq!(actual, workspace, "workspace config in {path}");
            }
            if docker {
                assert_eq!(
                    fs::read_to_string(dir.join("out/json/pnpm-lock.yaml")).unwrap(),
                    contents
                );
            }
            assert_eq!(
                fs::read_to_string(dir.join("pnpm-workspace.yaml")).unwrap(),
                workspace
            );
            assert_eq!(
                fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap(),
                lockfile
            );
        }
    }
}

#[tokio::test]
async fn pnpm_workspace_patched_dependencies_filtered_in_docker() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_monorepo_with_root_dep(dir);

    write_file(
        dir,
        "pnpm-workspace.yaml",
        r#"packages:
  - "apps/*"
  - "packages/*"

patchedDependencies:
  is-number@7.0.0: patches/is-number@7.0.0.patch
  is-odd@3.0.1: patches/is-odd@3.0.1.patch
"#,
    );
    write_file(
        dir,
        "patches/is-odd@3.0.1.patch",
        "patch for out-of-closure dependency\n",
    );
    let lockfile = fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap();
    write_file(
        dir,
        "pnpm-lock.yaml",
        lockfile.replace(
            "patchedDependencies:\n  is-number@7.0.0:",
            "patchedDependencies:\n  is-odd@3.0.1:\n    hash: unusedpatchhash\n    path: \
             patches/is-odd@3.0.1.patch\n  is-number@7.0.0:",
        ),
    );

    run_prune(
        dir,
        &["web"],
        PruneRunOptions {
            docker: true,
            ..Default::default()
        },
    )
    .await;

    for workspace_yaml in [
        "out/pnpm-workspace.yaml",
        "out/json/pnpm-workspace.yaml",
        "out/full/pnpm-workspace.yaml",
    ] {
        let contents = fs::read_to_string(dir.join(workspace_yaml)).unwrap();
        assert!(
            contents.contains("is-number@7.0.0"),
            "{workspace_yaml} should retain in-closure patch:\n{contents}"
        );
        assert!(
            !contents.contains("is-odd@3.0.1"),
            "{workspace_yaml} should drop out-of-closure patch:\n{contents}"
        );
    }
}

/// Regression test for https://github.com/vercel/turborepo/issues/13301:
/// pnpm supports semver ranges in `patchedDependencies` keys.
#[tokio::test]
async fn pnpm_version_range_patches_regression_13301() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();
    setup_monorepo_with_root_dep(dir);

    for file in ["pnpm-lock.yaml", "package.json"] {
        let path = dir.join(file);
        let contents = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            contents
                .replace("is-number@7.0.0:", "is-number@<=7.0.0:")
                .replace("\"is-number@7.0.0\"", "\"is-number@<=7.0.0\""),
        )
        .unwrap();
    }

    run_prune(
        dir,
        &["web"],
        PruneRunOptions {
            docker: true,
            ..Default::default()
        },
    )
    .await;

    let pruned_lockfile = fs::read_to_string(dir.join("out/pnpm-lock.yaml")).unwrap();
    assert!(
        pruned_lockfile.contains("is-number@<=7.0.0"),
        "pruned lockfile should retain range patch key:\n{pruned_lockfile}"
    );
    let pkg_json: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("out/json/package.json")).unwrap())
            .unwrap();
    assert_eq!(
        pkg_json["pnpm"]["patchedDependencies"]["is-number@<=7.0.0"],
        "patches/is-number@7.0.0.patch"
    );
    assert!(dir.join("out/json/patches/is-number@7.0.0.patch").exists());
}

fn setup_pnpm_per_workspace_lockfile(dir: &Path) {
    write_file(dir, ".npmrc", "shared-workspace-lockfile=false\n");
    write_file(
        dir,
        "package.json",
        r#"{"name":"pnpm-per-workspace-lockfile","private":true,"packageManager":"pnpm@9.15.0"}"#,
    );
    write_file(
        dir,
        "pnpm-workspace.yaml",
        "packages:\n  - \"apps/*\"\n  - \"packages/*\"\n",
    );
    write_file(dir, "turbo.json", r#"{ "tasks": { "build": {} } }"#);
    write_file(
        dir,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  \
         excludeLinksFromLockfile: false\n\nimporters:\n\n  .: {}\n",
    );
    write_file(
        dir,
        "apps/web/package.json",
        r#"{"name":"web","version":"1.0.0","private":true,"dependencies":{"@repo/ui":"workspace:*","is-odd":"^3.0.1"}}"#,
    );
    write_file(
        dir,
        "apps/web/pnpm-lock.yaml",
        "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      '@repo/ui': \
         {specifier: workspace:*, version: link:../../packages/ui}\n      is-odd: {specifier: \
         ^3.0.1, version: 3.0.1}\npackages:\n  is-odd@3.0.1:\n    resolution: {integrity: \
         sha512-test}\nsnapshots:\n  is-odd@3.0.1: {}\n",
    );
    write_file(
        dir,
        "apps/docs/package.json",
        r#"{"name":"docs","version":"1.0.0","private":true,"dependencies":{"@repo/ui":"workspace:*","is-even":"^1.0.0"}}"#,
    );
    write_file(
        dir,
        "apps/docs/pnpm-lock.yaml",
        "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      '@repo/ui': \
         {specifier: workspace:*, version: link:../../packages/ui}\n      is-even: {specifier: \
         ^1.0.0, version: 1.0.0}\n",
    );
    write_file(
        dir,
        "packages/ui/package.json",
        r#"{"name":"@repo/ui","version":"0.1.0","private":true,"dependencies":{"@repo/config":"workspace:*","lodash":"^4.17.21"}}"#,
    );
    write_file(
        dir,
        "packages/ui/pnpm-lock.yaml",
        "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      '@repo/config': \
         {specifier: workspace:*, version: link:../config}\n      lodash: {specifier: ^4.17.21, \
         version: 4.17.23}\npackages:\n  lodash@4.17.23:\n    resolution: {integrity: \
         sha512-test}\nsnapshots:\n  lodash@4.17.23: {}\n",
    );
    write_file(
        dir,
        "packages/config/package.json",
        r#"{"name":"@repo/config","version":"0.1.0","private":true}"#,
    );
    write_file(
        dir,
        "packages/config/pnpm-lock.yaml",
        "lockfileVersion: '9.0'\nimporters:\n  .: {}\n",
    );
}

#[tokio::test]
async fn pnpm_per_workspace_lockfile_standard_and_docker() {
    for docker in [false, true] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_pnpm_per_workspace_lockfile(dir);

        run_prune(
            dir,
            &["web"],
            PruneRunOptions {
                docker,
                ..Default::default()
            },
        )
        .await;

        let root_lockfile = fs::read_to_string(dir.join("out/pnpm-lock.yaml")).unwrap();
        assert!(root_lockfile.contains(".: {}"));

        if docker {
            for layer in ["out/full", "out/json"] {
                assert!(dir.join(layer).join("apps/web/pnpm-lock.yaml").exists());
                assert!(dir.join(layer).join("packages/ui/pnpm-lock.yaml").exists());
                assert!(
                    dir.join(layer)
                        .join("packages/config/pnpm-lock.yaml")
                        .exists()
                );
                assert!(!dir.join(layer).join("apps/docs").exists());
                let npmrc = fs::read_to_string(dir.join(layer).join(".npmrc")).unwrap();
                assert!(npmrc.contains("shared-workspace-lockfile=false"));
            }
            let json_lockfile = fs::read_to_string(dir.join("out/json/pnpm-lock.yaml")).unwrap();
            assert!(json_lockfile.contains(".: {}"));
        } else {
            assert!(dir.join("out/apps/web/pnpm-lock.yaml").exists());
            assert!(dir.join("out/packages/ui/pnpm-lock.yaml").exists());
            assert!(dir.join("out/packages/config/pnpm-lock.yaml").exists());
            assert!(!dir.join("out/apps/docs").exists());
            let npmrc = fs::read_to_string(dir.join("out/.npmrc")).unwrap();
            assert!(npmrc.contains("shared-workspace-lockfile=false"));
        }
    }
}

#[tokio::test]
async fn pnpm_v11_multi_document_lockfile() {
    let tempdir = tempfile::tempdir().unwrap();
    let dir = tempdir.path();

    write_file(
        dir,
        "package.json",
        r#"{"name":"pnpm-v11-multi-document-lockfile","private":true,"packageManager":"pnpm@11.0.0-rc.0"}"#,
    );
    write_file(
        dir,
        "pnpm-workspace.yaml",
        "packages:\n  - \"apps/*\"\n  - \"packages/*\"\n",
    );
    write_file(dir, "turbo.json", r#"{ "tasks": { "build": {} } }"#);
    write_file(
        dir,
        "apps/web/package.json",
        r#"{"name":"web","version":"1.0.0","private":true,"dependencies":{"@repo/ui":"workspace:*","is-odd":"^3.0.1"}}"#,
    );
    write_file(
        dir,
        "apps/docs/package.json",
        r#"{"name":"docs","version":"1.0.0","private":true,"dependencies":{"@repo/ui":"workspace:*","is-even":"^1.0.0"}}"#,
    );
    write_file(
        dir,
        "packages/ui/package.json",
        r#"{"name":"@repo/ui","version":"0.1.0","private":true,"dependencies":{"@repo/config":"workspace:*","lodash":"^4.17.21"}}"#,
    );
    write_file(
        dir,
        "packages/config/package.json",
        r#"{"name":"@repo/config","version":"0.1.0","private":true}"#,
    );
    write_file(
        dir,
        "pnpm-lock.yaml",
        r#"---
lockfileVersion: '9.0'

importers:

  .:
    configDependencies:
      my-configs:
        specifier: 1.0.0
        version: 1.0.0+sha512-deadbeef
    packageManagerDependencies:
      pnpm:
        specifier: 11.0.0-rc.0
        version: 11.0.0-rc.0

packages:

  'my-configs@1.0.0+sha512-deadbeef':
    resolution: {integrity: sha512-deadbeef}

  pnpm@11.0.0-rc.0:
    resolution: {integrity: sha512-test}
    engines: {node: '>=22.13'}
    hasBin: true

snapshots:

  'my-configs@1.0.0+sha512-deadbeef': {}

  pnpm@11.0.0-rc.0: {}

---
lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .: {}

  apps/docs:
    dependencies:
      '@repo/ui':
        specifier: workspace:*
        version: link:../../packages/ui
      is-even:
        specifier: ^1.0.0
        version: 1.0.0

  apps/web:
    dependencies:
      '@repo/ui':
        specifier: workspace:*
        version: link:../../packages/ui
      is-odd:
        specifier: ^3.0.1
        version: 3.0.1

  packages/config: {}

  packages/ui:
    dependencies:
      '@repo/config':
        specifier: workspace:*
        version: link:../config
      lodash:
        specifier: ^4.17.21
        version: 4.17.23

packages:

  is-even@1.0.0:
    resolution: {integrity: sha512-test}

  is-odd@3.0.1:
    resolution: {integrity: sha512-test}

  lodash@4.17.23:
    resolution: {integrity: sha512-test}

snapshots:

  is-even@1.0.0: {}

  is-odd@3.0.1: {}

  lodash@4.17.23: {}
"#,
    );

    run_prune(dir, &["web"], PruneRunOptions::default()).await;

    assert!(!dir.join("out/apps/docs").exists());
    let root_lockfile = fs::read_to_string(dir.join("out/pnpm-lock.yaml")).unwrap();
    assert!(root_lockfile.starts_with("---\nlockfileVersion: '9.0'\n"));
    assert_eq!(root_lockfile.matches("lockfileVersion: '9.0'").count(), 2);
    assert!(root_lockfile.contains("configDependencies:"));
    assert!(root_lockfile.contains("packageManagerDependencies:"));
    assert!(root_lockfile.contains("my-configs:"));
    assert!(
        root_lockfile.contains("apps/web:")
            && root_lockfile.contains("packages/ui:")
            && root_lockfile.contains("packages/config:")
    );
    assert!(!root_lockfile.contains("apps/docs:"));
}

/// Regressions for https://github.com/vercel/turborepo/issues/14426 and
/// https://github.com/vercel/turborepo/issues/14469.
#[tokio::test]
async fn npm_patches_regression_14426_and_14469() {
    const PATCH: &str = "patches/is-number@7.0.0.patch";
    for app in ["web", "docs"] {
        for docker in [false, true] {
            let tempdir = tempfile::tempdir().unwrap();
            let dir = tempdir.path();
            write_file(
                dir,
                "package.json",
                json!({
                    "name": "npm-patches",
                    "private": true,
                    "packageManager": "npm@12.2.0",
                    "workspaces": ["apps/*"],
                    "patchedDependencies": {
                        "is-number@7.0.0": PATCH
                    }
                })
                .to_string(),
            );
            write_file(
                dir,
                "apps/web/package.json",
                r#"{"name":"web","dependencies":{"is-number":"7.0.0"}}"#,
            );
            write_file(
                dir,
                "apps/docs/package.json",
                r#"{"name":"docs","dependencies":{"ms":"2.1.3"}}"#,
            );
            write_file(dir, PATCH, PATCH_CONTENT);
            let original_lockfile_json = json!({
                "name": "npm-patches",
                "lockfileVersion": 4,
                "requires": true,
                "packages": {
                    "": {"name": "npm-patches", "workspaces": ["apps/*"]},
                    "apps/docs": {"dependencies": {"ms": "2.1.3"}},
                    "apps/web": {"dependencies": {"is-number": "7.0.0"}},
                    "node_modules/docs": {"resolved": "apps/docs", "link": true},
                    "node_modules/web": {"resolved": "apps/web", "link": true},
                    "node_modules/is-number": {
                        "version": "7.0.0",
                        "resolved": "https://registry.npmjs.org/is-number/-/is-number-7.0.0.tgz",
                        "integrity": "sha512-41Cifkg6e8TylSpdtTpeLVMqvSBEVzTttHvERD741+pnZ8ANv0004MRL43QKPDlK9cGvNp6NZWZUBlbGXYxxng==",
                        "patched": {
                            "integrity": "sha512-1meitgO+Pr75C2lUgmnWmhcV0Mg6vZSZEIZ/wUYr4fD0BbI3puWEvNv+9Xwo9YoA7oAH/vcXP2xDDyUal+4q9g==",
                            "path": PATCH
                        }
                    },
                    "node_modules/ms": {
                        "version": "2.1.3",
                        "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
                        "integrity": "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==",
                        "peerDependencies": {"is-number": "^7.0.0"},
                        "peerDependenciesMeta": {"is-number": {"optional": true}}
                    }
                }
            });
            write_file(
                dir,
                "package-lock.json",
                serde_json::to_vec(&original_lockfile_json).unwrap(),
            );
            let original_manifest = fs::read(dir.join("package.json")).unwrap();
            let original_lockfile = fs::read(dir.join("package-lock.json")).unwrap();
            let original_patch = fs::read(dir.join(PATCH)).unwrap();

            run_prune(
                dir,
                &[app],
                PruneRunOptions {
                    docker,
                    ..Default::default()
                },
            )
            .await;

            let retains_patch = app == "web";
            let roots = if docker {
                vec!["out/json", "out/full"]
            } else {
                vec!["out"]
            };
            for root in roots {
                let root = dir.join(root);
                let manifest: Value =
                    serde_json::from_slice(&fs::read(root.join("package.json")).unwrap()).unwrap();
                let expected = if retains_patch {
                    json!({"is-number@7.0.0": PATCH})
                } else {
                    json!({})
                };
                assert_eq!(manifest["patchedDependencies"], expected);
                assert_eq!(root.join(PATCH).exists(), retains_patch);
                if retains_patch {
                    assert_eq!(fs::read(root.join(PATCH)).unwrap(), original_patch);
                }
                assert_eq!(ls_dir(&root.join("apps")), [app]);
            }
            let pruned_lockfile = fs::read(dir.join("out/package-lock.json")).unwrap();
            let lockfile: Value = serde_json::from_slice(&pruned_lockfile).unwrap();
            assert_eq!(lockfile["lockfileVersion"], 4);
            if retains_patch {
                assert_eq!(
                    lockfile["packages"]["node_modules/is-number"]["patched"],
                    original_lockfile_json["packages"]["node_modules/is-number"]["patched"]
                );
            } else {
                assert!(lockfile["packages"].get("node_modules/is-number").is_none());
            }
            if docker {
                assert_eq!(
                    fs::read(dir.join("out/json/package-lock.json")).unwrap(),
                    pruned_lockfile
                );
            }
            assert_eq!(
                fs::read(dir.join("package.json")).unwrap(),
                original_manifest
            );
            assert_eq!(
                fs::read(dir.join("package-lock.json")).unwrap(),
                original_lockfile
            );
            assert_eq!(fs::read(dir.join(PATCH)).unwrap(), original_patch);
        }
    }
}

fn setup_yarn_berry_resolutions(dir: &Path, include_yarnrc: bool) {
    if include_yarnrc {
        write_file(dir, ".yarnrc.yml", "nodeLinker: \"node-modules\"\n");
    }
    write_file(
        dir,
        "package.json",
        r#"{
  "name": "prune-resolutions",
  "packageManager": "yarn@3.3.0",
  "workspaces": ["packages/**"],
  "resolutions": {
    "is-even/is-odd": "3.0.0",
    "is-number": "6.0.0"
  }
}
"#,
    );
    write_file(
        dir,
        "packages/a/package.json",
        r#"{"name":"a","dependencies":{"is-even":"^1.0.0"}}"#,
    );
    write_file(
        dir,
        "packages/b/package.json",
        r#"{"name":"b","dependencies":{"is-odd":"^3.0.1"}}"#,
    );
    write_file(
        dir,
        "yarn.lock",
        r#"# This file is generated by running "yarn install" inside your project.
# Manual changes might be lost - proceed with caution!

__metadata:
  version: 6
  cacheKey: 8

"a@workspace:packages/a":
  version: 0.0.0-use.local
  resolution: "a@workspace:packages/a"
  dependencies:
    is-even: ^1.0.0
  languageName: unknown
  linkType: soft

"b@workspace:packages/b":
  version: 0.0.0-use.local
  resolution: "b@workspace:packages/b"
  dependencies:
    is-odd: ^3.0.1
  languageName: unknown
  linkType: soft

"is-even@npm:^1.0.0":
  version: 1.0.0
  resolution: "is-even@npm:1.0.0"
  dependencies:
    is-odd: ^0.1.2
  checksum: 0267545d7cb6724aee249e88942cf22f6263aa006cd9bf83c2ddbb2a1d47280e8c4d72b2d50e38bd3575df717c993904b44153cc1772a55dabca250ca40cc4f7
  languageName: node
  linkType: hard

"is-number@npm:6.0.0":
  version: 6.0.0
  resolution: "is-number@npm:6.0.0"
  checksum: f73bfced022128b5684bf77e0266a74e5222522bbc40f81cc1e949170c774a3c14b59a208be025d2d97a9c6b79c7c45fe351ab1c2c780872464fdedde0ae067a
  languageName: node
  linkType: hard

"is-odd@npm:3.0.0":
  version: 3.0.0
  resolution: "is-odd@npm:3.0.0"
  dependencies:
    is-number: ^6.0.0
  checksum: 1b0614ce1d6af841a5c04980cb8f9a44594444e448b35b5afd05c0aed5ce297e131f898412c42cdbe2e9b24551488e3f5d12a5917395ca42e2a0bc5518893642
  languageName: node
  linkType: hard

"is-odd@npm:^3.0.1":
  version: 3.0.1
  resolution: "is-odd@npm:3.0.1"
  dependencies:
    is-number: ^6.0.0
  checksum: 4e2b20764dd2296bafe44823d127f281c7039b37d2feaf5caffc1bf162502ef2920bcd4ad171490f371d3f15f52232c763a8ffc0b3633d4c83385fe20f3493af
  languageName: node
  linkType: hard

"prune-resolutions@workspace:.":
  version: 0.0.0-use.local
  resolution: "prune-resolutions@workspace:."
  languageName: unknown
  linkType: soft
"#,
    );
}

#[tokio::test]
async fn yarn_berry_resolutions_and_pnp_layout() {
    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_yarn_berry_resolutions(dir, true);

        run_prune(dir, &["a"], PruneRunOptions::default()).await;
        let yarn_lock = fs::read_to_string(dir.join("out/yarn.lock")).unwrap();
        assert!(yarn_lock.contains("\"is-odd@npm:3.0.0\":"));
        assert!(yarn_lock.contains("resolution: \"is-odd@npm:3.0.0\""));

        run_prune(dir, &["b"], PruneRunOptions::default()).await;
        let yarn_lock = fs::read_to_string(dir.join("out/yarn.lock")).unwrap();
        assert!(yarn_lock.contains("\"is-odd@npm:^3.0.1\":"));
        assert!(yarn_lock.contains("resolution: \"is-odd@npm:3.0.1\""));
    }

    {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup_yarn_berry_resolutions(dir, false);
        write_file(dir, ".pnp.cjs", "// generated pnp loader\n");

        run_prune(dir, &["a"], PruneRunOptions::default()).await;
        let out_entries = ls_dir(&dir.join("out"));
        assert!(
            !out_entries.contains(&".pnp.cjs".to_string()),
            ".pnp.cjs should not be in output: {out_entries:?}"
        );
        assert_eq!(out_entries, vec!["package.json", "packages", "yarn.lock"]);
    }
}
