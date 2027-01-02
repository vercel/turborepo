use std::process::Command;

use turborepo_types::{DependencyOutputsInput, TaskOutputs};

use super::*;

fn git(root: &AbsoluteSystemPath, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(root: &AbsoluteSystemPath, path: &str, contents: &str) {
    let path = root.join_unix_path(RelativeUnixPathBuf::new(path).unwrap());
    path.ensure_dir().unwrap();
    path.create_with_contents(contents).unwrap();
}

async fn repository() -> (tempfile::TempDir, AbsoluteSystemPathBuf, PackageGraph) {
    let tmp = tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let graph = javascript_graph(&root).await;
    git(&root, &["init"]);
    git(&root, &["config", "user.name", "Test"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    write(&root, "packages/app/src/input.txt", "source\n");
    write(&root, "packages/app/dist/LICENSE", "license v1\n");
    write(&root, "packages/app/dist/excluded.txt", "excluded v1\n");
    git(&root, &["add", "."]);
    git(&root, &["commit", "-m", "initial"]);
    (tmp, root, graph)
}

fn definition(outputs: &[&str]) -> TaskDefinition {
    TaskDefinition {
        inputs: TaskInputs::new(vec!["src/**".to_owned(), "!dist/**".to_owned()]),
        outputs: TaskOutputs {
            inclusions: outputs.iter().map(|s| s.to_string()).collect(),
            exclusions: vec!["dist/excluded.txt".to_owned()],
        },
        ..TaskDefinition::default()
    }
}

fn inputs(
    root: &AbsoluteSystemPath,
    graph: &PackageGraph,
    definitions: &HashMap<TaskId<'static>, TaskDefinition>,
    indexed: bool,
    expanded: bool,
) -> PackageInputsHashes {
    let scm = SCM::new(root);
    let index = indexed.then(|| scm.build_repo_index(16).unwrap());
    let scm = match index {
        Some(index) => scm.with_repo_index(std::sync::Arc::new(index)),
        None => scm,
    };
    let tasks: Vec<_> = definitions.keys().cloned().map(TaskNode::Task).collect();
    PackageInputsHashes::calculate_file_hashes(
        &scm,
        tasks.iter(),
        graph,
        definitions,
        root,
        expanded,
    )
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn tracked_outputs_preserve_executable_hashes_before_union() {
    use std::os::unix::fs::PermissionsExt;

    use turborepo_scm::FileHashMode;

    let (_tmp, root, graph) = repository().await;
    let file = root.join_components(&["packages", "app", "dist", "LICENSE"]);
    let package = AnchoredSystemPathBuf::try_from("packages/app").unwrap();
    let output = RelativeUnixPathBuf::new("dist/LICENSE").unwrap();
    for mode in [FileHashMode::ContentOnly, FileHashMode::ExecutableBit] {
        for backend in ["git", "index", "manual"] {
            let scm = if backend == "manual" {
                SCM::Manual(mode)
            } else {
                SCM::new(&root).with_file_hash_mode(mode)
            };
            let task = TaskId::new("app", "build").into_owned();
            for overlap in [false, true] {
                let mut definition = definition(&["dist/**"]);
                if overlap {
                    definition.inputs = TaskInputs::new(vec!["dist/LICENSE".to_owned()]);
                }
                let definitions = HashMap::from([(task.clone(), definition)]);
                let tasks = [TaskNode::Task(task.clone())];
                let mut observed = Vec::new();
                for permissions in [0o644, 0o755, 0o644] {
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(permissions))
                        .unwrap();
                    let indexed_scm = match backend {
                        "index" => Some(scm.clone().with_repo_index(std::sync::Arc::new(
                            scm.build_repo_index(16).unwrap(),
                        ))),
                        _ => None,
                    };
                    let hashes = PackageInputsHashes::calculate_file_hashes(
                        indexed_scm.as_ref().unwrap_or(&scm),
                        tasks.iter(),
                        &graph,
                        &definitions,
                        &root,
                        true,
                    )
                    .unwrap();
                    let actual = hashes.expanded_hashes[&task]
                        .0
                        .iter()
                        .find(|(path, _)| path == &output)
                        .map(|(_, hash)| *hash);
                    let selected = overlap || backend != "manual";
                    let expected = scm
                        .hash_files(
                            &root.resolve(&package),
                            [AnchoredSystemPathBuf::try_from(output.as_str()).unwrap()].into_iter(),
                        )
                        .unwrap();
                    assert_eq!(
                        actual,
                        selected.then_some(expected[&output]),
                        "{mode:?}, {backend}, overlap={overlap}, permissions={permissions:o}"
                    );
                    observed.push(hashes.hashes[&task].clone());
                }
                assert_eq!(observed[0], observed[2]);
                assert_eq!(
                    observed[0] != observed[1],
                    mode == FileHashMode::ExecutableBit && (overlap || backend != "manual"),
                    "{mode:?}, {backend}, overlap={overlap}"
                );
            }
        }
    }
}

#[tokio::test]
async fn tracked_outputs_invalidate_explicit_inputs_without_hashing_generated_outputs() {
    for indexed in [false, true] {
        let (_tmp, root, graph) = repository().await;
        let task = TaskId::new("app", "build").into_owned();
        let definitions = HashMap::from([(task.clone(), definition(&["dist/**"]))]);
        let before = inputs(&root, &graph, &definitions, indexed, true);
        write(&root, "packages/app/dist/generated.txt", "generated\n");
        write(&root, "packages/app/dist/excluded.txt", "excluded v2\n");
        let generated = inputs(&root, &graph, &definitions, indexed, false);
        assert_eq!(before.hashes[&task], generated.hashes[&task]);
        write(&root, "packages/app/dist/LICENSE", "license v2\n");
        let modified = inputs(&root, &graph, &definitions, indexed, false);
        assert_ne!(before.hashes[&task], modified.hashes[&task]);
        git(&root, &["add", "packages/app/dist/LICENSE"]);
        git(&root, &["commit", "-m", "license v2"]);
        let committed = inputs(&root, &graph, &definitions, indexed, false);
        assert_eq!(modified.hashes[&task], committed.hashes[&task]);
        assert!(
            before.expanded_hashes[&task]
                .0
                .iter()
                .any(|(path, _)| path.as_str() == "dist/LICENSE")
        );
    }
}

#[tokio::test]
async fn tracked_outputs_do_not_share_hashes_between_different_output_selections() {
    let (_tmp, root, graph) = repository().await;
    let build = TaskId::new("app", "build").into_owned();
    let check = TaskId::new("app", "check").into_owned();
    let excluded = TaskId::new("app", "excluded").into_owned();
    let mut excluded_definition = definition(&["dist/**"]);
    excluded_definition
        .outputs
        .exclusions
        .push("dist/LICENSE".to_owned());
    let definitions = HashMap::from([
        (build.clone(), definition(&["dist/**"])),
        (check.clone(), definition(&["other/**"])),
        (excluded.clone(), excluded_definition),
    ]);
    let before = inputs(&root, &graph, &definitions, true, false);
    write(&root, "packages/app/dist/LICENSE", "changed\n");
    let after = inputs(&root, &graph, &definitions, true, false);
    assert_ne!(before.hashes[&build], after.hashes[&build]);
    assert_eq!(before.hashes[&check], after.hashes[&check]);
    assert_eq!(before.hashes[&excluded], after.hashes[&excluded]);
}

#[tokio::test]
async fn tracked_outputs_preserve_authored_input_provenance() {
    for indexed in [false, true] {
        let (_tmp, root, graph) = repository().await;
        write(&root, ".gitignore", "node_modules/\n");
        write(
            &root,
            "packages/app/node_modules/data/schema.json",
            "schema v1\n",
        );
        write(
            &root,
            "packages/app/node_modules/data/junk.json",
            "junk v1\n",
        );
        let rescued = TaskId::new("app", "rescued").into_owned();
        let flattened = TaskId::new("app", "flattened").into_owned();
        let excluded = TaskId::new("app", "excluded").into_owned();
        let mut rescued_definition = definition(&["dist/**"]);
        rescued_definition.inputs = TaskInputs {
            globs: vec!["node_modules/data/schema.json".to_owned()],
            derived_globs: vec![
                "!node_modules/**".to_owned(),
                "!package.json".to_owned(),
                "!dist/**".to_owned(),
            ],
            default: true,
            ..TaskInputs::default()
        };
        let mut flattened_definition = rescued_definition.clone();
        flattened_definition.inputs = TaskInputs {
            globs: rescued_definition
                .inputs
                .all_globs()
                .map(str::to_owned)
                .collect(),
            default: true,
            ..TaskInputs::default()
        };
        let mut excluded_definition = rescued_definition.clone();
        excluded_definition
            .outputs
            .exclusions
            .push("dist/LICENSE".to_owned());
        let definitions = HashMap::from([
            (rescued.clone(), rescued_definition),
            (flattened.clone(), flattened_definition),
            (excluded.clone(), excluded_definition),
        ]);
        let before = inputs(&root, &graph, &definitions, indexed, false);
        assert_ne!(before.hashes[&rescued], before.hashes[&flattened]);
        write(
            &root,
            "packages/app/node_modules/data/junk.json",
            "junk v2\n",
        );
        write(&root, "packages/app/dist/generated.txt", "generated\n");
        let unrelated = inputs(&root, &graph, &definitions, indexed, false);
        assert_eq!(before.hashes, unrelated.hashes);
        write(
            &root,
            "packages/app/node_modules/data/schema.json",
            "schema v2\n",
        );
        let authored = inputs(&root, &graph, &definitions, indexed, false);
        assert_ne!(before.hashes[&rescued], authored.hashes[&rescued]);
        assert_ne!(before.hashes[&excluded], authored.hashes[&excluded]);
        assert_eq!(before.hashes[&flattened], authored.hashes[&flattened]);
        write(&root, "packages/app/dist/LICENSE", "license v2\n");
        let output = inputs(&root, &graph, &definitions, indexed, false);
        assert_ne!(authored.hashes[&rescued], output.hashes[&rescued]);
        assert_ne!(authored.hashes[&flattened], output.hashes[&flattened]);
        assert_eq!(authored.hashes[&excluded], output.hashes[&excluded]);
    }
}

#[tokio::test]
async fn tracked_outputs_include_staged_ignored_files_and_drop_deleted_files() {
    for indexed in [false, true] {
        let (_tmp, root, graph) = repository().await;
        let task = TaskId::new("app", "build").into_owned();
        let definitions = HashMap::from([(task.clone(), definition(&["dist"]))]);
        write(&root, ".gitignore", "packages/app/dist/staged.txt\n");
        write(&root, "packages/app/dist/staged.txt", "staged v1\n");
        let before = inputs(&root, &graph, &definitions, indexed, false);
        git(&root, &["add", "-f", "packages/app/dist/staged.txt"]);
        let staged = inputs(&root, &graph, &definitions, indexed, false);
        assert_ne!(before.hashes[&task], staged.hashes[&task]);
        write(&root, "packages/app/dist/staged.txt", "working tree v2\n");
        let modified = inputs(&root, &graph, &definitions, indexed, false);
        assert_ne!(staged.hashes[&task], modified.hashes[&task]);
        std::fs::remove_file(root.join_components(&["packages", "app", "dist", "staged.txt"]))
            .unwrap();
        let deleted = inputs(&root, &graph, &definitions, indexed, false);
        assert_eq!(before.hashes[&task], deleted.hashes[&task]);
        git(
            &root,
            &["rm", "--cached", "-f", "packages/app/dist/staged.txt"],
        );
        write(&root, "packages/app/dist/staged.txt", "no longer tracked\n");
        let untracked = inputs(&root, &graph, &definitions, indexed, false);
        assert_eq!(before.hashes[&task], untracked.hashes[&task]);
    }
}

#[tokio::test]
async fn tracked_outputs_can_reach_outside_the_package() {
    let (_tmp, root, graph) = repository().await;
    write(&root, "shared/LICENSE", "shared v1\n");
    git(&root, &["add", "shared/LICENSE"]);
    let task = TaskId::new("app", "build").into_owned();
    let definitions = HashMap::from([(task.clone(), definition(&["../../shared/**"]))]);
    for indexed in [false, true] {
        write(&root, "shared/LICENSE", "shared v1\n");
        let before = inputs(&root, &graph, &definitions, indexed, false);
        write(&root, "shared/LICENSE", "shared v2\n");
        let after = inputs(&root, &graph, &definitions, indexed, false);
        assert_ne!(before.hashes[&task], after.hashes[&task]);
    }
}

fn deferred_hash(
    root: &AbsoluteSystemPath,
    graph: &PackageGraph,
    task: &TaskId<'static>,
    definition: &TaskDefinition,
) -> String {
    let definitions = HashMap::from([(task.clone(), definition.clone())]);
    let env = EnvironmentVariableMap::default();
    let hasher = TaskHasher::new(
        inputs(root, graph, &definitions, true, false),
        test_hash_config(true),
        &env,
        &crate::global_hash::TEST_GLOBAL_HASHES,
        root,
        EnvironmentVariableMap::default(),
        &[],
    );
    hasher
        .calculate_task_hash_with_deferred_inputs(
            TaskHashRequest {
                task_id: task,
                task_definition: definition,
                package_context: &graph
                    .package_task_context(&PackageName::from("app"))
                    .unwrap(),
                dependency_set: &[],
                telemetry: PackageTaskEventBuilder::new(
                    "app",
                    "build",
                    turborepo_telemetry::Telemetry::default(),
                ),
            },
            DeferredHashInputs {
                scm: &SCM::new(root),
                repo_root: root,
                dependency_output_hashes: None,
                dependency_output_producers: &HashSet::new(),
            },
        )
        .unwrap()
        .hash
}

#[tokio::test]
async fn tracked_outputs_are_inputs_for_deferred_tasks() {
    for task_inputs in [
        TaskInputs {
            eager: false,
            jit_globs: vec!["src/**".to_owned()],
            ..TaskInputs::default()
        },
        TaskInputs {
            globs: vec!["src/**".to_owned()],
            dependency_outputs: Some(DependencyOutputsInput {
                from: None,
                globs: vec!["**".to_owned()],
            }),
            ..TaskInputs::default()
        },
    ] {
        let (_tmp, root, graph) = repository().await;
        let task = TaskId::new("app", "build").into_owned();
        let mut definition = definition(&["dist/**"]);
        definition.inputs = task_inputs;
        let before = deferred_hash(&root, &graph, &task, &definition);
        write(&root, "packages/app/dist/generated.txt", "generated\n");
        assert_eq!(before, deferred_hash(&root, &graph, &task, &definition));
        write(&root, "packages/app/dist/LICENSE", "changed\n");
        assert_ne!(before, deferred_hash(&root, &graph, &task, &definition));
    }
}

#[tokio::test]
async fn shared_declared_inputs_combine_with_distinct_tracked_outputs() {
    let (_tmp, root, graph) = repository().await;
    write(&root, "packages/app/coverage/lcov.info", "untracked\n");

    let build = TaskId::new("app", "build").into_owned();
    let docs = TaskId::new("app", "docs").into_owned();
    let lint = TaskId::new("app", "lint").into_owned();
    let test = TaskId::new("app", "test").into_owned();

    let default_inputs = TaskInputs::default();
    let make_def = |inclusions: &[&str], exclusions: &[&str]| TaskDefinition {
        inputs: default_inputs.clone(),
        outputs: TaskOutputs {
            inclusions: inclusions.iter().map(|s| (*s).to_owned()).collect(),
            exclusions: exclusions.iter().map(|s| (*s).to_owned()).collect(),
        },
        ..TaskDefinition::default()
    };

    let definitions = HashMap::from([
        (
            build.clone(),
            make_def(&["dist/**"], &["dist/excluded.txt"]),
        ),
        (docs.clone(), make_def(&["dist/**"], &["dist/excluded.txt"])),
        (lint.clone(), make_def(&[], &[])),
        (test.clone(), make_def(&["coverage/**"], &[])),
    ]);

    let indexed = inputs(&root, &graph, &definitions, true, true);
    let plain = inputs(&root, &graph, &definitions, false, true);
    assert_eq!(indexed.hashes, plain.hashes);
    assert_eq!(indexed.hashes[&build], indexed.hashes[&docs]);
    assert_eq!(indexed.hashes[&lint], indexed.hashes[&test]);
    assert_eq!(
        indexed.expanded_hashes[&build].0,
        indexed.expanded_hashes[&docs].0
    );
    assert_eq!(
        indexed.expanded_hashes[&lint].0,
        indexed.expanded_hashes[&test].0
    );
    assert!(
        indexed.expanded_hashes[&build]
            .0
            .iter()
            .any(|(path, _)| path.as_str() == "dist/LICENSE")
    );
}
