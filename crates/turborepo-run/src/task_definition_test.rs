use anyhow::Result;
use biome_json_parser::JsonParserOptions;
use pretty_assertions::assert_eq;
use test_case::test_case;
use turbopath::RelativeUnixPath;
use turborepo_errors::{Spanned, json::deserialize_from_json_str};
use turborepo_task_graph::TaskDefinitionFromProcessed;
use turborepo_turbo_json::{RawTaskDefinition, raw::RawTaskInput};
use turborepo_types::{TaskDefinition, TaskInputs, TaskOutputs};

fn raw_input(value: &str) -> RawTaskInput {
    RawTaskInput::String(turborepo_unescape::UnescapedString::from(value.to_string()))
}

// This test stays with turborepo-run because it uses TaskDefinition::from_raw
// which requires turborepo-task-graph (and turborepo-turbo-json cannot depend
// on turborepo-task-graph due to the reverse dependency).
#[test_case(
        "{}",
        RawTaskDefinition::default(),
        TaskDefinition::default()
    ; "empty task definition")]
#[test_case(
        r#"{ "persistent": false }"#,
        RawTaskDefinition {
            persistent: Some(Spanned::new(false).with_range(16..21)),
            ..RawTaskDefinition::default()
        },
        TaskDefinition::default()
    ; "just persistent"
    )]
#[test_case(
        r#"{
          "dependsOn": ["cli#build"],
          "env": ["OS"],
          "passThroughEnv": ["AWS_SECRET_KEY"],
          "outputs": ["package/a/dist"],
          "cache": false,
          "inputs": ["package/a/src/**"],
          "outputLogs": "full",
          "persistent": true,
          "interactive": true,
          "interruptible": true
        }"#,
        RawTaskDefinition {
            tags: None,
            extends: None,
            description: None,
            depends_on: Some(Spanned::new(vec![Spanned::<turborepo_unescape::UnescapedString>::new("cli#build".into()).with_range(26..37)]).with_range(25..38)),
            env: Some(vec![Spanned::<turborepo_unescape::UnescapedString>::new("OS".into()).with_range(58..62)]),
            pass_through_env: Some(vec![Spanned::<turborepo_unescape::UnescapedString>::new("AWS_SECRET_KEY".into()).with_range(94..110)]),
            outputs: Some(vec![Spanned::<turborepo_unescape::UnescapedString>::new("package/a/dist".into()).with_range(135..151)]),
            cache: Some(Spanned::new(false).with_range(173..178)),
            inputs: Some(vec![Spanned::new(raw_input("package/a/src/**")).with_range(201..219)]),
            output_logs: Some(Spanned::new(turborepo_types::OutputLogsMode::Full).with_range(246..252)),
            persistent: Some(Spanned::new(true).with_range(278..282)),
            interactive: Some(Spanned::new(true).with_range(309..313)),
            interruptible: Some(Spanned::new(true).with_range(342..346)),
            env_mode: None,
            with: None,
            experimental_ci: None,
            command: None,
        },
        TaskDefinition {
          tags: vec![],
          env: vec!["OS".to_string()],
          outputs: TaskOutputs {
              inclusions: vec!["package/a/dist".to_string()],
              exclusions: vec![],
          },
          cache: false,
          inputs: TaskInputs::new(vec!["package/a/src/**".to_string()]),
          output_logs: turborepo_types::OutputLogsMode::Full,
          pass_through_env: Some(vec!["AWS_SECRET_KEY".to_string()]),
          task_dependencies: vec![Spanned::<turborepo_task_id::TaskName<'_>>::new("cli#build".into()).with_range(26..37)],
          topological_dependencies: vec![],
          persistent: true,
          interactive: true,
          interruptible: true,
          env_mode: None,
          with: None,
          experimental_ci: None,
          command: None,
          added_args: vec![],
          cargo_test_binaries: Default::default(),
        }
      ; "full"
    )]
#[test_case(
        r#"{
              "dependsOn": ["cli#build"],
              "env": ["OS"],
              "passThroughEnv": ["AWS_SECRET_KEY"],
              "outputs": ["package\\a\\dist"],
              "cache": false,
              "inputs": ["package\\a\\src\\**"],
              "outputLogs": "full",
              "persistent": true,
              "interruptible": true
            }"#,
        RawTaskDefinition {
            tags: None,
            extends: None,
            description: None,
            depends_on: Some(Spanned::new(vec![Spanned::<turborepo_unescape::UnescapedString>::new("cli#build".into()).with_range(30..41)]).with_range(29..42)),
            env: Some(vec![Spanned::<turborepo_unescape::UnescapedString>::new("OS".into()).with_range(66..70)]),
            pass_through_env: Some(vec![Spanned::<turborepo_unescape::UnescapedString>::new("AWS_SECRET_KEY".into()).with_range(106..122)]),
            outputs: Some(vec![Spanned::<turborepo_unescape::UnescapedString>::new("package\\a\\dist".into()).with_range(151..169)]),
            cache: Some(Spanned::new(false).with_range(195..200)),
            inputs: Some(vec![Spanned::new(raw_input("package\\a\\src\\**")).with_range(227..248)]),
            output_logs: Some(Spanned::new(turborepo_types::OutputLogsMode::Full).with_range(279..285)),
            persistent: Some(Spanned::new(true).with_range(315..319)),
            interruptible: Some(Spanned::new(true).with_range(352..356)),
            interactive: None,
            env_mode: None,
            with: None,
            experimental_ci: None,
            command: None,
        },
        TaskDefinition {
            tags: vec![],
            env: vec!["OS".to_string()],
            outputs: TaskOutputs {
                inclusions: vec!["package\\a\\dist".to_string()],
                exclusions: vec![],
            },
            cache: false,
            inputs: TaskInputs::new(vec!["package\\a\\src\\**".to_string()]),
            output_logs: turborepo_types::OutputLogsMode::Full,
            pass_through_env: Some(vec!["AWS_SECRET_KEY".to_string()]),
            task_dependencies: vec![Spanned::<turborepo_task_id::TaskName<'_>>::new("cli#build".into()).with_range(30..41)],
            topological_dependencies: vec![],
            persistent: true,
            interruptible: true,
            interactive: false,
            env_mode: None,
            with: None,
            experimental_ci: None,
            command: None,
            added_args: vec![],
            cargo_test_binaries: Default::default(),
        }
      ; "full (windows)"
    )]
#[test_case(
        r#"{
            "inputs": ["$TURBO_ROOT$/config.txt"],
            "outputs": ["$TURBO_ROOT$/coverage/**", "!$TURBO_ROOT$/coverage/index.html"]
        }"#,
        RawTaskDefinition {
            inputs: Some(vec![Spanned::new(raw_input("$TURBO_ROOT$/config.txt")).with_range(25..50)]),
            outputs: Some(vec![
                Spanned::new(turborepo_unescape::UnescapedString::from("$TURBO_ROOT$/coverage/**")).with_range(77..103),
                Spanned::new(turborepo_unescape::UnescapedString::from("!$TURBO_ROOT$/coverage/index.html")).with_range(105..140),
            ]),
            ..RawTaskDefinition::default()
        },
        TaskDefinition {
            inputs: TaskInputs::new(vec!["../../config.txt".to_owned()]),
            outputs: TaskOutputs {
                inclusions: vec!["../../coverage/**".to_owned()],
                exclusions: vec!["../../coverage/index.html".to_owned()],
            },
            ..TaskDefinition::default()
        }
    ; "turbo root"
    )]
#[test_case(
        r#"{
            "with": ["proxy"]
        }"#,
        RawTaskDefinition {
            with: Some(vec![
                Spanned::new(turborepo_unescape::UnescapedString::from("proxy")).with_range(23..30),
            ]),
            ..RawTaskDefinition::default()
        },
        TaskDefinition {
            with: Some(vec![Spanned::new(turborepo_task_id::TaskName::from("proxy")).with_range(23..30)]),
            ..TaskDefinition::default()
        }
    ; "with task"
    )]
fn test_deserialize_task_definition(
    task_definition_content: &str,
    expected_raw_task_definition: RawTaskDefinition,
    expected_task_definition: TaskDefinition,
) -> Result<()> {
    let (deserialized, _) = deserialize_from_json_str(
        task_definition_content,
        JsonParserOptions::default().with_allow_comments(),
        "turbo.json",
    );
    let raw_task_definition: RawTaskDefinition = deserialized.unwrap();
    assert_eq!(raw_task_definition, expected_raw_task_definition);

    let task_definition =
        TaskDefinition::from_raw(raw_task_definition, RelativeUnixPath::new("../..").unwrap())?;
    assert_eq!(task_definition, expected_task_definition);

    Ok(())
}
