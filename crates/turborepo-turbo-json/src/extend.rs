//! Module for code related to "extends" behavior for task definitions

use turborepo_errors::Spanned;
use turborepo_task_id::TaskName;

use crate::{
    TaskConfig,
    processed::{Inheritable, ProcessedCommand, ProcessedInputs},
    task_fields::{DependsOnEntry, EnvPattern, Glob},
};

/// Merges one field of a `TaskConfig` when another definition is layered on
/// top.
pub(crate) trait MergeField {
    fn merge_field(&mut self, other: Self);
}

impl<T> MergeField for Option<Spanned<T>> {
    fn merge_field(&mut self, other: Self) {
        if other.is_some() {
            *self = other;
        }
    }
}

impl MergeField for Option<ProcessedCommand> {
    fn merge_field(&mut self, other: Self) {
        if other.is_some() {
            *self = other;
        }
    }
}

impl<T: InheritableValue> MergeField for Option<Inheritable<T>> {
    fn merge_field(&mut self, other: Self) {
        let Some(other) = other else {
            return;
        };
        let this = self.get_or_insert_with(Inheritable::default);
        if other.extends {
            this.value.inherit(other.value);
        } else {
            this.value = other.value;
        }
        this.extends = other.extends;
    }
}

/// The payload of an `Inheritable` field when a child asks to extend it.
pub(crate) trait InheritableValue: Default {
    fn inherit(&mut self, other: Self);
}

/// One item of an inheritable list.
pub(crate) trait InheritableItem: Sized {
    fn inherit_items(this: &mut Vec<Self>, other: Vec<Self>) {
        this.extend(other);
    }
}

impl<T: InheritableItem> InheritableValue for Vec<T> {
    fn inherit(&mut self, other: Self) {
        T::inherit_items(self, other);
    }
}

impl InheritableItem for String {}
impl InheritableItem for Spanned<DependsOnEntry> {}
impl InheritableItem for Glob {}
impl InheritableItem for Spanned<TaskName<'static>> {}
impl InheritableItem for EnvPattern {
    fn inherit_items(this: &mut Vec<Self>, other: Vec<Self>) {
        this.extend(other);
        this.sort();
        this.dedup();
    }
}

impl ProcessedInputs {
    /// Whether these inputs hash every git-tracked file in the package at
    /// startup: either via `$TURBO_DEFAULT$`, or because no startup or JIT
    /// globs narrow the default (`inputs` omitted or `[]`).
    fn includes_default_files(&self) -> bool {
        self.default || (self.globs.is_empty() && self.jit_globs.is_empty() && !self.jit_default)
    }
}

impl InheritableValue for ProcessedInputs {
    fn inherit(&mut self, other: Self) {
        // Appended globs would otherwise narrow an implicit "all files"
        // parent down to just the child's globs.
        self.default = self.includes_default_files() || other.default;
        self.globs.extend(other.globs);
        self.jit_globs.extend(other.jit_globs);
        self.jit_default = self.jit_default || other.jit_default;
        if other.dependency_outputs.is_some() {
            self.dependency_outputs = other.dependency_outputs;
        }
        self.legacy_startup = self.legacy_startup || other.legacy_startup;
        self.structured_startup = self.structured_startup || other.structured_startup;
        self.structured_jit = self.structured_jit || other.structured_jit;
        self.structured_dependency_outputs =
            self.structured_dependency_outputs || other.structured_dependency_outputs;
    }
}

impl FromIterator<TaskConfig> for TaskConfig {
    fn from_iter<T: IntoIterator<Item = TaskConfig>>(iter: T) -> Self {
        iter.into_iter()
            .fold(TaskConfig::default(), |mut def, other| {
                def.merge(other);
                def
            })
    }
}

#[cfg(test)]
mod test {
    use turborepo_errors::Spanned;
    use turborepo_types::{EnvMode, OutputLogsMode};
    use turborepo_unescape::UnescapedString;

    use super::*;
    use crate::{
        HasConfigBeyondExtends, RawTaskDefinition,
        future_flags::FutureFlags,
        processed::{Inheritable, ProcessedInputs},
        task_fields::{DependsOnEntry, EnvPattern, Glob},
    };

    // Shared test fixtures
    fn create_base_task() -> TaskConfig {
        TaskConfig {
            tags: None,
            extends: None,
            description: None,
            cache: Some(Spanned::new(true)),
            persistent: Some(Spanned::new(false)),
            outputs: Some(outputs(&["dist/**"])),
            inputs: Some(
                ProcessedInputs::new_legacy(
                    vec![Spanned::new(UnescapedString::from("src/**"))],
                    &FutureFlags::default(),
                )
                .unwrap(),
            ),
            env: Some(env(&["NODE_ENV"])),
            depends_on: None,
            pass_through_env: None,
            output_logs: None,
            interruptible: None,
            interactive: None,
            env_mode: None,
            with: None,
            experimental_ci: None,
            command: None,
        }
    }

    fn create_override_task() -> TaskConfig {
        TaskConfig {
            tags: None,
            extends: None,
            description: None,
            cache: Some(Spanned::new(false)),
            persistent: Some(Spanned::new(true)),
            outputs: Some(outputs(&["build/**"])),
            inputs: Some(
                ProcessedInputs::new_legacy(
                    vec![Spanned::new(UnescapedString::from("lib/**"))],
                    &FutureFlags::default(),
                )
                .unwrap(),
            ),
            env: Some(env(&["PROD_ENV"])),
            output_logs: Some(Spanned::new(OutputLogsMode::Full)),
            interruptible: Some(Spanned::new(true)),
            depends_on: None,
            pass_through_env: None,
            interactive: None,
            env_mode: None,
            with: None,
            experimental_ci: None,
            command: None,
        }
    }

    fn create_partial_task() -> TaskConfig {
        TaskConfig {
            tags: None,
            extends: None,
            description: None,
            persistent: Some(Spanned::new(true)),
            output_logs: Some(Spanned::new(OutputLogsMode::HashOnly)),
            cache: None,
            outputs: None,
            inputs: None,
            env: None,
            depends_on: None,
            pass_through_env: None,
            interruptible: None,
            interactive: None,
            env_mode: None,
            with: None,
            experimental_ci: None,
            command: None,
        }
    }

    fn outputs(globs: &[&str]) -> Inheritable<Vec<Glob>> {
        Inheritable {
            value: globs
                .iter()
                .map(|glob| {
                    Glob::parse_output(Spanned::new(UnescapedString::from(glob.to_string())))
                        .unwrap()
                })
                .collect(),
            extends: false,
        }
    }

    fn env(vars: &[&str]) -> Inheritable<Vec<EnvPattern>> {
        env_with(vars, false)
    }

    fn env_with(vars: &[&str], extends: bool) -> Inheritable<Vec<EnvPattern>> {
        Inheritable {
            value: vars.iter().map(|var| EnvPattern::from(*var)).collect(),
            extends,
        }
    }

    fn dep(value: &str) -> Spanned<DependsOnEntry> {
        DependsOnEntry::parse(Spanned::new(UnescapedString::from(value.to_string()))).unwrap()
    }

    #[test]
    fn test_command_merges_atomically() {
        use crate::processed::ProcessedCommand;

        let argv = |items: &[&str]| {
            ProcessedCommand::Argv(Spanned::new(
                items.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            ))
        };
        let map = |entries: &[(&str, &[&str])]| {
            ProcessedCommand::PerToolchain(Spanned::new(
                entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.to_string(),
                            v.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                        )
                    })
                    .collect::<Vec<_>>(),
            ))
        };

        // More specific definition's whole value wins: argv replaced by
        // opt-out, map replaced by argv — never appended or deep-merged.
        let mut base = create_base_task();
        base.command = Some(argv(&["cargo", "test"]));
        let mut other = create_base_task();
        other.command = Some(ProcessedCommand::OptOut(Spanned::new(())));
        base.merge(other);
        assert!(matches!(base.command, Some(ProcessedCommand::OptOut(_))));

        let mut base = create_base_task();
        base.command = Some(map(&[("rust", &["cargo", "test"])]));
        let mut other = create_base_task();
        other.command = Some(argv(&["vitest", "run"]));
        base.merge(other.clone());
        assert_eq!(base.command, other.command);

        // A definition without `command` inherits it untouched.
        let mut base = create_base_task();
        base.command = Some(argv(&["vitest"]));
        let expected = base.command.clone();
        base.merge(create_base_task());
        assert_eq!(base.command, expected);
    }

    #[test]
    fn test_other_takes_priority() {
        let mut base = create_base_task();
        let override_task = create_override_task();

        // Store original values for comparison
        let original_cache = base.cache.clone();
        let original_persistent = base.persistent.clone();
        let original_outputs = base.outputs.clone();

        // Perform merge
        base.merge(override_task.clone());

        // All fields from override_task should take priority
        assert_eq!(base.cache, override_task.cache);
        assert_eq!(base.persistent, override_task.persistent);
        assert_eq!(base.outputs, override_task.outputs);
        assert_eq!(base.inputs, override_task.inputs);
        assert_eq!(base.env, override_task.env);
        assert_eq!(base.output_logs, override_task.output_logs);
        assert_eq!(base.interruptible, override_task.interruptible);

        // Verify values actually changed
        assert_ne!(base.cache, original_cache);
        assert_ne!(base.persistent, original_persistent);
        assert_ne!(base.outputs, original_outputs);
    }

    #[test]
    fn test_partial_merge_preserves_existing() {
        let mut base = create_base_task();
        let partial = create_partial_task();

        // Store original values that should be preserved
        let original_cache = base.cache.clone();
        let original_outputs = base.outputs.clone();
        let original_inputs = base.inputs.clone();
        let original_env = base.env.clone();

        // Perform merge
        base.merge(partial.clone());

        // Fields present in partial should be overridden
        assert_eq!(base.persistent, partial.persistent);
        assert_eq!(base.output_logs, partial.output_logs);

        // Fields not present in partial should be preserved
        assert_eq!(base.cache, original_cache);
        assert_eq!(base.outputs, original_outputs);
        assert_eq!(base.inputs, original_inputs);
        assert_eq!(base.env, original_env);

        // Fields not set in either should remain None
        assert_eq!(base.interruptible, None);
        assert_eq!(base.interactive, None);
    }

    #[test]
    fn test_from_iter_last_takes_priority() {
        let first = create_base_task();
        let second = create_partial_task();
        let third = create_override_task();

        let tasks = vec![first.clone(), second.clone(), third.clone()];
        let result: TaskConfig = tasks.into_iter().collect();

        // Fields present in the last task (third) should take priority
        assert_eq!(result.cache, third.cache);
        assert_eq!(result.persistent, third.persistent);
        assert_eq!(result.outputs, third.outputs);
        assert_eq!(result.inputs, third.inputs);
        assert_eq!(result.env, third.env);
        assert_eq!(result.output_logs, third.output_logs);
        assert_eq!(result.interruptible, third.interruptible);
    }

    #[test]
    fn test_from_iter_combines_across_multiple_tasks() {
        let first = TaskConfig {
            cache: Some(Spanned::new(true)),
            outputs: Some(outputs(&["dist/**"])),
            ..Default::default()
        };

        let second = TaskConfig {
            persistent: Some(Spanned::new(false)),
            inputs: Some(
                ProcessedInputs::new_legacy(
                    vec![Spanned::new(UnescapedString::from("src/**"))],
                    &FutureFlags::default(),
                )
                .unwrap(),
            ),
            ..Default::default()
        };

        let third = TaskConfig {
            env: Some(env(&["NODE_ENV"])),
            output_logs: Some(Spanned::new(OutputLogsMode::Full)),
            // Override cache from first task
            cache: Some(Spanned::new(false)),
            ..Default::default()
        };

        let tasks = vec![first.clone(), second.clone(), third.clone()];
        let result: TaskConfig = tasks.into_iter().collect();

        // Last task's cache should override first task's cache
        assert_eq!(result.cache, third.cache);

        // Fields from second task should be preserved since not overridden
        assert_eq!(result.persistent, second.persistent);
        assert_eq!(result.inputs, second.inputs);

        // Fields from first task should be preserved since not overridden later
        assert_eq!(result.outputs, first.outputs);

        // Fields from third task
        assert_eq!(result.env, third.env);
        assert_eq!(result.output_logs, third.output_logs);
    }

    #[test]
    fn test_from_iter_empty_iterator() {
        let empty_vec: Vec<TaskConfig> = vec![];
        let result: TaskConfig = empty_vec.into_iter().collect();

        // Should be equivalent to default
        assert_eq!(result, TaskConfig::default());
    }

    #[test]
    fn test_from_iter_single_task() {
        let single_task = create_base_task();
        let tasks = vec![single_task.clone()];
        let result: TaskConfig = tasks.into_iter().collect();

        assert_eq!(result, single_task);
    }

    // Reusable fixtures for array fields
    fn env_base() -> Inheritable<Vec<EnvPattern>> {
        env_with(&["BASE_ENV"], false)
    }

    fn env_override() -> Inheritable<Vec<EnvPattern>> {
        env_with(&["OVERRIDE_ENV"], false)
    }

    fn env_extending() -> Inheritable<Vec<EnvPattern>> {
        env_with(&["OVERRIDE_ENV"], true)
    }

    fn deps_base() -> Inheritable<Vec<Spanned<DependsOnEntry>>> {
        Inheritable {
            value: vec![dep("build")],
            extends: false,
        }
    }

    fn deps_test() -> Inheritable<Vec<Spanned<DependsOnEntry>>> {
        Inheritable {
            value: vec![dep("test")],
            extends: false,
        }
    }

    fn deps_extending() -> Inheritable<Vec<Spanned<DependsOnEntry>>> {
        Inheritable {
            value: vec![dep("test")],
            extends: true,
        }
    }

    fn with_task1() -> Inheritable<Vec<Spanned<turborepo_task_id::TaskName<'static>>>> {
        use turborepo_task_id::TaskName;
        Inheritable {
            value: vec![Spanned::new(TaskName::from("task1"))],
            extends: false,
        }
    }

    fn with_task2_extending() -> Inheritable<Vec<Spanned<turborepo_task_id::TaskName<'static>>>> {
        use turborepo_task_id::TaskName;
        Inheritable {
            value: vec![Spanned::new(TaskName::from("task2"))],
            extends: true,
        }
    }

    fn with_task3() -> Inheritable<Vec<Spanned<turborepo_task_id::TaskName<'static>>>> {
        use turborepo_task_id::TaskName;
        Inheritable {
            value: vec![Spanned::new(TaskName::from("task3"))],
            extends: false,
        }
    }

    fn inputs_base() -> Inheritable<ProcessedInputs> {
        Inheritable {
            value: ProcessedInputs::default(),
            extends: false,
        }
    }

    fn inputs_extending_with_default() -> Inheritable<ProcessedInputs> {
        Inheritable {
            value: ProcessedInputs {
                default: true,
                legacy_startup: true,
                ..Default::default()
            },
            extends: true,
        }
    }

    fn outputs_base() -> Inheritable<Vec<Glob>> {
        Inheritable {
            value: vec![],
            extends: false,
        }
    }

    fn outputs_extending() -> Inheritable<Vec<Glob>> {
        Inheritable {
            value: vec![],
            extends: true,
        }
    }

    #[test]
    fn test_merge_experimental_ci_package_overrides_root() {
        use turborepo_types::ExperimentalCIConfig;

        let root = TaskConfig {
            experimental_ci: Some(Spanned::new(ExperimentalCIConfig::Enabled(true))),
            ..Default::default()
        };

        // A package configuration without the key inherits the root value.
        let package_without_key = TaskConfig {
            cache: Some(Spanned::new(false)),
            ..Default::default()
        };
        let result = TaskConfig::from_iter(vec![root.clone(), package_without_key]);
        assert_eq!(result.experimental_ci, root.experimental_ci);

        // A package configuration with the key replaces the root value.
        let mut options = serde_json::Map::new();
        options.insert("provider".to_string(), serde_json::Value::from("github"));
        options.insert("attempts".to_string(), serde_json::Value::from(3));
        let package_with_key = TaskConfig {
            experimental_ci: Some(Spanned::new(ExperimentalCIConfig::Options(options.clone()))),
            ..Default::default()
        };
        let result = TaskConfig::from_iter(vec![root, package_with_key]);
        assert_eq!(
            result.experimental_ci,
            Some(Spanned::new(ExperimentalCIConfig::Options(options)))
        );
    }

    #[test]
    fn test_merge_with_extends_true() {
        let mut base = TaskConfig {
            inputs: Some(inputs_base()),
            outputs: Some(outputs_base()),
            env: Some(env_base()),
            depends_on: Some(deps_base()),
            with: Some(with_task1()),
            ..Default::default()
        };

        let extending = TaskConfig {
            inputs: Some(inputs_extending_with_default()),
            outputs: Some(outputs_extending()),
            env: Some(env_extending()),
            depends_on: Some(deps_extending()),
            with: Some(with_task2_extending()),
            ..Default::default()
        };

        base.merge(extending);

        // Verify extends behavior
        let inputs = base.inputs.as_ref().unwrap();
        assert!(inputs.value.default); // OR'd
        assert!(inputs.extends);
        assert_eq!(
            base.env.as_ref().unwrap().value,
            vec![
                EnvPattern::from("BASE_ENV"),
                EnvPattern::from("OVERRIDE_ENV")
            ]
        );
        assert_eq!(base.depends_on.as_ref().unwrap().value.len(), 2);
        assert_eq!(base.with.as_ref().unwrap().value.len(), 2);
    }

    #[test]
    fn test_extending_env_sorts_and_dedups() {
        let mut base = TaskConfig {
            env: Some(env_with(&["Z_ENV", "SHARED"], false)),
            ..Default::default()
        };
        base.merge(TaskConfig {
            env: Some(env_with(&["A_ENV", "SHARED"], true)),
            ..Default::default()
        });
        assert_eq!(
            base.env.unwrap().value,
            vec![
                EnvPattern::from("A_ENV"),
                EnvPattern::from("SHARED"),
                EnvPattern::from("Z_ENV")
            ]
        );
    }

    fn inputs_extending_with_glob() -> Inheritable<ProcessedInputs> {
        Inheritable {
            value: ProcessedInputs {
                globs: vec![
                    Glob::parse_input(Spanned::new(UnescapedString::from("lib/**"))).unwrap(),
                ],
                legacy_startup: true,
                ..Default::default()
            },
            extends: true,
        }
    }

    #[test]
    fn test_extending_omitted_inputs_keeps_default_files() {
        let mut base = TaskConfig::default();
        base.merge(TaskConfig {
            inputs: Some(inputs_extending_with_glob()),
            ..Default::default()
        });

        let inputs = base.inputs.unwrap();
        assert!(inputs.value.default);
        assert_eq!(inputs.value.globs.len(), 1);
    }

    #[test]
    fn test_extending_empty_inputs_keeps_default_files() {
        let mut inputs = Some(inputs_base());
        MergeField::merge_field(&mut inputs, Some(inputs_extending_with_glob()));
        assert!(inputs.unwrap().value.default);
    }

    #[test]
    fn test_extending_explicit_globs_does_not_add_default_files() {
        let mut inputs = Some(
            ProcessedInputs::new_legacy(
                vec![Spanned::new(UnescapedString::from("src/**"))],
                &FutureFlags::default(),
            )
            .unwrap(),
        );
        MergeField::merge_field(&mut inputs, Some(inputs_extending_with_glob()));
        let inputs = inputs.unwrap();
        assert!(!inputs.value.default);
        assert_eq!(inputs.value.globs.len(), 2);
    }

    #[test]
    fn test_extending_jit_only_inputs_does_not_add_default_files() {
        let mut inputs = Some(Inheritable {
            value: ProcessedInputs {
                jit_globs: vec![
                    Glob::parse_input(Spanned::new(UnescapedString::from("gen/**"))).unwrap(),
                ],
                structured_jit: true,
                ..Default::default()
            },
            extends: false,
        });
        MergeField::merge_field(&mut inputs, Some(inputs_extending_with_glob()));
        assert!(!inputs.unwrap().value.default);
    }

    #[test]
    fn test_merge_with_extends_false() {
        let mut base = TaskConfig {
            env: Some(env_base()),
            depends_on: Some(deps_base()),
            with: Some(with_task1()),
            ..Default::default()
        };

        let replacing = TaskConfig {
            env: Some(env_override()),
            depends_on: Some(deps_test()),
            with: Some(with_task3()),
            ..Default::default()
        };

        base.merge(replacing);

        // Verify replace behavior
        assert_eq!(base.env, Some(env_override()));
        assert_eq!(base.depends_on, Some(deps_test()));
        assert_eq!(base.with, Some(with_task3()));
    }

    #[test]
    fn test_merge_chain_with_extends_then_replace() {
        // Test that when chaining: base -> extending -> replacing
        // The final replacing task overrides everything, not extends

        let base = TaskConfig {
            depends_on: Some(deps_base()), // has "build"
            env: Some(env_base()),         // has "BASE_ENV"
            ..Default::default()
        };

        // Middle task extends the base
        let extending = TaskConfig {
            depends_on: Some(deps_extending()), // has "test" with extends: true
            env: Some(env_extending()),         // has "OVERRIDE_ENV" with extends: true
            ..Default::default()
        };

        // Final task replaces (no extends)
        let replacing = TaskConfig {
            depends_on: Some(Inheritable {
                value: vec![dep("lint")],
                extends: false,
            }),
            env: Some(env_with(&["FINAL_ENV"], false)),
            ..Default::default()
        };

        // Apply the chain of merges
        let result = TaskConfig::from_iter(vec![base, extending, replacing]);

        assert_eq!(result.depends_on.as_ref().unwrap().value, vec![dep("lint")]);

        // Verify the extends flags are now false
        assert!(!result.depends_on.as_ref().unwrap().extends);
    }

    #[test]
    fn test_description_and_env_mode_count_as_config_beyond_extends() {
        let extends_only = TaskConfig {
            extends: Some(Spanned::new(false)),
            ..Default::default()
        };
        assert!(!extends_only.has_config_beyond_extends());

        let described = TaskConfig {
            description: Some(Spanned::new(UnescapedString::from("docs"))),
            ..Default::default()
        };
        assert!(described.has_config_beyond_extends());

        let env_mode = TaskConfig {
            env_mode: Some(Spanned::new(EnvMode::Loose)),
            ..Default::default()
        };
        assert!(env_mode.has_config_beyond_extends());

        let raw_extends_only = RawTaskDefinition {
            extends: Some(Spanned::new(false)),
            ..Default::default()
        };
        assert!(!raw_extends_only.has_config_beyond_extends());

        let raw_described = RawTaskDefinition {
            description: Some(Spanned::new(UnescapedString::from("docs"))),
            ..Default::default()
        };
        assert!(raw_described.has_config_beyond_extends());

        let raw_env_mode = RawTaskDefinition {
            env_mode: Some(Spanned::new(EnvMode::Loose)),
            ..Default::default()
        };
        assert!(raw_env_mode.has_config_beyond_extends());
    }
}
