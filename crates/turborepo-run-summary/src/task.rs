use std::{collections::BTreeMap, sync::Arc};

use serde::Serialize;
use turbopath::{AnchoredSystemPathBuf, RelativeUnixPathBuf};
use turborepo_cache::CacheHitMetadata;
use turborepo_env::EnvironmentVariableMap;
use turborepo_log::{CacheOutcome, CacheSource};
use turborepo_task_id::TaskId;
use turborepo_types::{
    EnvMode, HashTrackerCacheHitMetadata, HashTrackerDetailedMap, OutputLogsMode, TaskDefinition,
    TaskOutputs,
};

use crate::execution::TaskSummaryInfo;

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TaskExecutionSummary {
    pub start_time: i64,
    pub end_time: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub exit_code: Option<i32>,
}

impl TaskExecutionSummary {
    pub fn is_failure(&self) -> bool {
        !matches!(self.exit_code, Some(0))
    }
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TaskCacheSummary {
    pub local: bool,
    pub remote: bool,
    status: CacheOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<CacheSource>,
    time_saved: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dirty_hash: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TaskSummary {
    pub task_id: TaskId<'static>,
    pub task: String,
    pub package: String,
    pub shared: SharedTaskSummary<TaskId<'static>>,
}

impl Serialize for TaskSummary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("TaskSummary", 23)?;
        state.serialize_field("taskId", &self.task_id)?;
        state.serialize_field("task", &self.task)?;
        state.serialize_field("package", &self.package)?;
        self.shared.serialize_fields(&mut state)?;
        state.end()
    }
}

impl TaskSummaryInfo for TaskSummary {
    fn task_id(&self) -> &TaskId<'static> {
        &self.task_id
    }
}

#[derive(Debug, Clone)]
pub struct SinglePackageTaskSummary {
    pub task_id: String,
    pub task: String,
    pub shared: SharedTaskSummary<String>,
}

impl Serialize for SinglePackageTaskSummary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("SinglePackageTaskSummary", 22)?;
        state.serialize_field("taskId", &self.task_id)?;
        state.serialize_field("task", &self.task)?;
        self.shared.serialize_fields(&mut state)?;
        state.end()
    }
}

#[derive(Debug, Clone)]
pub struct SharedTaskSummary<T> {
    /// The computed task hash. This is `null` in dry-run output when hashing
    /// is deferred until execution; `hashReason` explains why.
    pub hash: Option<Arc<str>>,
    pub hash_reason: Option<String>,
    pub inputs: BTreeMap<RelativeUnixPathBuf, String>,
    pub hash_of_external_dependencies: String,
    pub cache: TaskCacheSummary,
    pub command: String,
    pub cli_arguments: Vec<String>,
    pub outputs: Option<Vec<String>>,
    pub excluded_outputs: Option<Vec<String>>,
    pub log_file: Option<String>,
    pub directory: Option<String>,
    pub dependencies: Vec<T>,
    pub dependents: Vec<T>,
    pub with: Vec<String>,
    pub resolved_task_definition: TaskSummaryTaskDefinition,
    pub expanded_outputs: Vec<AnchoredSystemPathBuf>,
    pub framework: String,
    pub env_mode: EnvMode,
    pub environment_variables: TaskEnvVarSummary,
    pub execution: Option<TaskExecutionSummary>,
}

impl<T: Serialize> SharedTaskSummary<T> {
    fn serialize_fields<S: serde::ser::SerializeStruct>(
        &self,
        state: &mut S,
    ) -> Result<(), S::Error> {
        state.serialize_field("hash", &self.hash)?;
        if let Some(hash_reason) = &self.hash_reason {
            state.serialize_field("hashReason", hash_reason)?;
        }
        state.serialize_field("inputs", &self.inputs)?;
        state.serialize_field(
            "hashOfExternalDependencies",
            &self.hash_of_external_dependencies,
        )?;
        state.serialize_field("cache", &self.cache)?;
        state.serialize_field("command", &self.command)?;
        state.serialize_field("cliArguments", &self.cli_arguments)?;
        state.serialize_field("outputs", &self.outputs)?;
        state.serialize_field("excludedOutputs", &self.excluded_outputs)?;
        if let Some(log_file) = &self.log_file {
            state.serialize_field("logFile", log_file)?;
        }
        if let Some(directory) = &self.directory {
            state.serialize_field("directory", directory)?;
        }
        state.serialize_field("dependencies", &self.dependencies)?;
        state.serialize_field("dependents", &self.dependents)?;
        state.serialize_field("with", &self.with)?;
        state.serialize_field("resolvedTaskDefinition", &self.resolved_task_definition)?;
        state.serialize_field("expandedOutputs", &self.expanded_outputs)?;
        state.serialize_field("framework", &self.framework)?;
        state.serialize_field("envMode", &self.env_mode)?;
        state.serialize_field("environmentVariables", &self.environment_variables)?;
        if let Some(execution) = &self.execution {
            state.serialize_field("execution", execution)?;
        }
        Ok(())
    }
}

impl<T: Serialize> Serialize for SharedTaskSummary<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("SharedTaskSummary", 20)?;
        self.serialize_fields(&mut state)?;
        state.end()
    }
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TaskEnvConfiguration {
    pub env: Vec<String>,
    pub pass_through_env: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct TaskSummaryTaskDefinition {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    cargo_test_binaries: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    cargo_test_libraries: BTreeMap<String, turborepo_types::CargoLibraryTests>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cargo_test_skip_exact: Vec<String>,
    outputs: Vec<String>,
    cache: bool,
    depends_on: Vec<String>,
    inputs: Vec<String>,
    output_logs: OutputLogsMode,
    persistent: bool,
    interruptible: bool,
    env: Vec<String>,
    pass_through_env: Option<Vec<String>>,
    interactive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    env_mode: Option<EnvMode>,
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TaskEnvVarSummary {
    pub specified: TaskEnvConfiguration,
    pub configured: Vec<String>,
    pub inferred: Vec<String>,
    #[serde(rename = "passthrough")]
    pub pass_through: Option<Vec<String>>,
}

impl TaskCacheSummary {
    /// Whether the task's result came from a cache.
    pub fn status(&self) -> CacheOutcome {
        self.status
    }

    /// Which cache held the task's result, when it was a cache hit.
    pub fn source(&self) -> Option<CacheSource> {
        self.source
    }

    pub fn cache_miss() -> Self {
        Self {
            local: false,
            remote: false,
            status: CacheOutcome::Miss,
            time_saved: 0,
            source: None,
            sha: None,
            dirty_hash: None,
        }
    }
}

impl From<Option<CacheHitMetadata>> for TaskCacheSummary {
    fn from(response: Option<CacheHitMetadata>) -> Self {
        match response {
            Some(cache_hit) => {
                let source = cache_hit.source;
                let (local, remote) = match source {
                    CacheSource::Local => (true, false),
                    CacheSource::Remote => (false, true),
                };
                Self {
                    local,
                    remote,
                    status: CacheOutcome::Hit,
                    source: Some(source),
                    time_saved: cache_hit.time_saved,
                    sha: cache_hit.sha,
                    dirty_hash: cache_hit.dirty_hash,
                }
            }
            None => Self::cache_miss(),
        }
    }
}

impl From<Option<HashTrackerCacheHitMetadata>> for TaskCacheSummary {
    fn from(response: Option<HashTrackerCacheHitMetadata>) -> Self {
        match response {
            Some(metadata) => {
                let source = if metadata.local {
                    CacheSource::Local
                } else {
                    CacheSource::Remote
                };
                Self {
                    local: metadata.local,
                    remote: metadata.remote,
                    status: CacheOutcome::Hit,
                    source: Some(source),
                    time_saved: metadata.time_saved,
                    sha: metadata.sha,
                    dirty_hash: metadata.dirty_hash,
                }
            }
            None => Self::cache_miss(),
        }
    }
}

impl TaskEnvVarSummary {
    /// Create a TaskEnvVarSummary from HashTrackerDetailedMap.
    ///
    /// This method is used when the env vars come from the HashTrackerInfo
    /// trait (defined in turborepo-types) rather than directly from
    /// turborepo-env.
    pub fn from_hash_tracker(
        task_definition: &TaskDefinition,
        env_vars: HashTrackerDetailedMap,
        env_at_execution_start: &EnvironmentVariableMap,
    ) -> Result<Self, turborepo_env::Error> {
        let pass_through = task_definition
            .pass_through_env
            .as_deref()
            .map(|pass_through_env| -> Result<_, turborepo_env::Error> {
                Ok(env_at_execution_start
                    .from_wildcards(pass_through_env)?
                    .to_secret_hashable())
            })
            .transpose()?;

        Ok(Self {
            specified: TaskEnvConfiguration {
                env: task_definition.env.clone(),
                pass_through_env: task_definition.pass_through_env.clone(),
            },
            configured: env_vars.explicit,
            inferred: env_vars.matching,
            pass_through,
        })
    }
}

impl From<TaskSummary> for SinglePackageTaskSummary {
    fn from(value: TaskSummary) -> Self {
        let TaskSummary {
            task_id, shared, ..
        } = value;
        Self {
            task_id: task_id.task().to_string(),
            task: task_id.task().to_string(),
            shared: shared.into(),
        }
    }
}

impl From<SharedTaskSummary<TaskId<'static>>> for SharedTaskSummary<String> {
    fn from(value: SharedTaskSummary<TaskId<'static>>) -> Self {
        let SharedTaskSummary {
            hash,
            hash_reason,
            inputs,
            hash_of_external_dependencies,
            cache,
            command,
            cli_arguments,
            outputs,
            excluded_outputs,
            log_file,
            expanded_outputs,
            dependencies,
            dependents,
            resolved_task_definition,
            framework,
            execution,
            env_mode,
            environment_variables,
            with,
            ..
        } = value;
        Self {
            hash,
            hash_reason,
            inputs,
            hash_of_external_dependencies,
            cache,
            command,
            cli_arguments,
            outputs,
            excluded_outputs,
            log_file,
            directory: None,
            expanded_outputs,
            dependencies: dependencies
                .into_iter()
                .map(|task_id| task_id.task().to_string())
                .collect(),
            dependents: dependents
                .into_iter()
                .map(|task_id| task_id.task().to_string())
                .collect(),
            with,
            resolved_task_definition,
            framework,
            execution,
            env_mode,
            environment_variables,
        }
    }
}

impl From<TaskDefinition> for TaskSummaryTaskDefinition {
    fn from(value: TaskDefinition) -> Self {
        let TaskDefinition {
            tags: _,
            outputs:
                TaskOutputs {
                    inclusions,
                    exclusions,
                },
            cache,
            mut env,
            pass_through_env,
            topological_dependencies,
            task_dependencies,
            inputs,
            output_logs,
            persistent,
            interruptible,
            interactive,
            env_mode,
            with: _,
            experimental_ci: _,
            command: _,
            added_args,
            cargo_test_binaries,
            cargo_test_libraries,
            cargo_test_execution_filter: _,
        } = value;

        let mut outputs = inclusions;
        for exclusion in exclusions {
            outputs.push(format!("!{exclusion}"));
        }

        let mut depends_on =
            Vec::with_capacity(task_dependencies.len() + topological_dependencies.len());
        for task_dependency in task_dependencies {
            depends_on.push(task_dependency.to_string());
        }
        for topological_dependency in topological_dependencies {
            depends_on.push(format!("^{}", topological_dependency.as_inner()));
        }

        depends_on.sort();
        outputs.sort();
        env.sort();
        let mut input_globs: Vec<_> = inputs.all_globs().map(str::to_owned).collect();
        input_globs.sort();

        // Only the generated argv is authoritative. Never parse a displayed
        // command or copy filters supplied by the user into a CI shard.
        let cargo_test_skip_exact = added_args
            .iter()
            .position(|arg| arg == "--")
            .and_then(|i| added_args[i + 1..].split_first())
            .filter(|(flag, _)| flag.as_str() == "--exact")
            .and_then(|(_, skips)| {
                skips
                    .iter()
                    .map(|arg| arg.strip_prefix("--skip=").map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .unwrap_or_default();
        Self {
            cargo_test_skip_exact,
            cargo_test_binaries,
            cargo_test_libraries,
            outputs,
            cache,
            depends_on,
            inputs: input_globs,
            output_logs,
            persistent,
            interruptible,
            interactive,
            env,
            pass_through_env,
            env_mode,
        }
    }
}

#[cfg(test)]
mod test {
    use std::collections::{BTreeMap, HashMap};

    use serde_json::json;
    use test_case::test_case;
    use turbopath::{AnchoredSystemPathBuf, RelativeUnixPathBuf};
    use turborepo_cache::CacheHitMetadata;
    use turborepo_env::EnvironmentVariableMap;
    use turborepo_types::{EnvMode, HashTrackerDetailedMap, OutputLogsMode};

    use super::*;

    #[test]
    fn task_summary_flattens_authored_and_derived_inputs() {
        let definition = TaskDefinition {
            inputs: turborepo_types::TaskInputs {
                globs: vec!["src/**".into()],
                derived_globs: vec!["../lib/**".into(), "!../lib/node_modules/**".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let summary = TaskSummaryTaskDefinition::from(definition);
        assert_eq!(
            summary.inputs,
            ["!../lib/node_modules/**", "../lib/**", "src/**"]
        );
    }

    #[test_case(CacheOutcome::Hit, json!("HIT") ; "hit")]
    #[test_case(CacheOutcome::Miss, json!("MISS") ; "miss")]
    #[test_case(CacheSource::Local, json!("LOCAL") ; "local")]
    #[test_case(CacheSource::Remote, json!("REMOTE") ; "remote")]
    #[test_case(
        TaskSummaryTaskDefinition {
            outputs: vec!["foo".into()],
            cache: true,
            ..Default::default()
        },
        json!({
            "outputs": ["foo"],
            "cache": true,
            "dependsOn": [],
            "inputs": [],
            "outputLogs": "full",
            "persistent": false,
            "interruptible": false,
            "interactive": false,
            "env": [],
            "passThroughEnv": null,
        })
        ; "resolved task definition"
    )]
    fn test_serialization(
        value: impl serde::Serialize,
        expected: serde_json::Value,
    ) -> Result<(), serde_json::Error> {
        assert_eq!(serde_json::to_value(value)?, expected);
        Ok(())
    }

    #[test]
    fn task_env_var_summary_preserves_passthrough_states() {
        let env_at_start = EnvironmentVariableMap::from(HashMap::from([
            ("GLOBAL_VAR_PT".to_string(), "higlobalpt".to_string()),
            ("LOCAL_VAR_PT".to_string(), "hilocalpt".to_string()),
        ]));
        let env_vars = HashTrackerDetailedMap {
            explicit: vec!["LOCAL_VAR_DEP=hash".to_string()],
            matching: vec!["NEXT_PUBLIC_MATCHED=hash".to_string()],
        };

        let no_passthrough = TaskEnvVarSummary::from_hash_tracker(
            &TaskDefinition::default(),
            env_vars.clone(),
            &env_at_start,
        )
        .unwrap();
        assert!(no_passthrough.pass_through.is_none());

        let empty_passthrough = TaskEnvVarSummary::from_hash_tracker(
            &TaskDefinition {
                pass_through_env: Some(vec![]),
                ..Default::default()
            },
            env_vars.clone(),
            &env_at_start,
        )
        .unwrap();
        assert_eq!(empty_passthrough.pass_through, Some(vec![]));

        let value_passthrough = TaskEnvVarSummary::from_hash_tracker(
            &TaskDefinition {
                pass_through_env: Some(vec!["LOCAL_VAR_PT".to_string()]),
                ..Default::default()
            },
            env_vars,
            &env_at_start,
        )
        .unwrap();
        let pass_through = value_passthrough.pass_through.unwrap();
        assert_eq!(pass_through.len(), 1);
        assert!(pass_through[0].starts_with("LOCAL_VAR_PT="));
        assert_ne!(pass_through[0], "LOCAL_VAR_PT=hilocalpt");
    }

    #[test]
    fn resolved_task_definition_sorts_hash_relevant_fields() {
        let definition = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec!["z-output".into(), "a-output".into()],
                exclusions: vec!["z-exclude".into(), "a-exclude".into()],
            },
            env: vec!["Z_VAR".into(), "A_VAR".into()],
            inputs: turborepo_types::TaskInputs::new(vec!["z-input".into(), "a-input".into()]),
            output_logs: OutputLogsMode::HashOnly,
            ..Default::default()
        };

        let summary = TaskSummaryTaskDefinition::from(definition);

        assert_eq!(
            serde_json::to_value(summary).unwrap(),
            json!({
                "outputs": ["!a-exclude", "!z-exclude", "a-output", "z-output"],
                "cache": true,
                "dependsOn": [],
                "inputs": ["a-input", "z-input"],
                "outputLogs": "hash-only",
                "persistent": false,
                "interruptible": false,
                "interactive": false,
                "env": ["A_VAR", "Z_VAR"],
                "passThroughEnv": null,
            })
        );
    }

    #[test]
    fn single_package_task_summary_projects_task_ids_to_task_names() {
        let task_summary = TaskSummary {
            task_id: TaskId::new("pkg", "test"),
            task: "test".to_string(),
            package: "pkg".to_string(),
            shared: SharedTaskSummary {
                hash: Some(Arc::from("hash")),
                hash_reason: None,
                inputs: BTreeMap::from([(
                    RelativeUnixPathBuf::new("src/input.ts").unwrap(),
                    "abc".into(),
                )]),
                hash_of_external_dependencies: "external".to_string(),
                cache: TaskCacheSummary::from(Some(CacheHitMetadata {
                    source: CacheSource::Local,
                    time_saved: 10,
                    sha: None,
                    dirty_hash: None,
                })),
                command: "npm test".to_string(),
                cli_arguments: vec!["--watch=false".to_string()],
                outputs: Some(vec!["dist/**".to_string()]),
                excluded_outputs: None,
                log_file: Some("pkg/.turbo/turbo-test.log".to_string()),
                directory: Some("pkg".to_string()),
                dependencies: vec![TaskId::new("pkg", "build")],
                dependents: vec![TaskId::new("pkg", "lint")],
                with: vec!["dev".to_string()],
                resolved_task_definition: TaskSummaryTaskDefinition::default(),
                expanded_outputs: vec![AnchoredSystemPathBuf::try_from("dist/output.js").unwrap()],
                framework: "next".to_string(),
                env_mode: EnvMode::Strict,
                environment_variables: TaskEnvVarSummary {
                    specified: TaskEnvConfiguration {
                        env: vec![],
                        pass_through_env: None,
                    },
                    configured: vec![],
                    inferred: vec![],
                    pass_through: None,
                },
                execution: Some(TaskExecutionSummary {
                    start_time: 1,
                    end_time: 2,
                    error: None,
                    exit_code: Some(0),
                }),
            },
        };

        let single = SinglePackageTaskSummary::from(task_summary);

        assert_eq!(single.task_id, "test");
        assert_eq!(single.task, "test");
        assert_eq!(single.shared.dependencies, vec!["build"]);
        assert_eq!(single.shared.dependents, vec!["lint"]);
        assert!(single.shared.directory.is_none());
    }

    #[test]
    fn task_summary_serialization_preserves_special_characters() {
        let special = "echo ::error::forged ##[stop-commands] \n\t\u{1b}[31m界e\u{301}";
        let summary = TaskSummary {
            task_id: TaskId::new("pkg", "build"),
            task: special.to_string(),
            package: special.to_string(),
            shared: SharedTaskSummary {
                hash: Some(Arc::from("hash")),
                hash_reason: Some(special.to_string()),
                inputs: BTreeMap::from([(
                    RelativeUnixPathBuf::new("src/input.ts").unwrap(),
                    special.to_string(),
                )]),
                hash_of_external_dependencies: special.to_string(),
                cache: TaskCacheSummary::from(Some(CacheHitMetadata {
                    source: CacheSource::Local,
                    time_saved: 1,
                    sha: Some(special.to_string()),
                    dirty_hash: Some(special.to_string()),
                })),
                command: special.to_string(),
                cli_arguments: vec![special.to_string()],
                outputs: Some(vec![special.to_string()]),
                excluded_outputs: Some(vec![special.to_string()]),
                log_file: Some(special.to_string()),
                directory: Some(special.to_string()),
                dependencies: vec![TaskId::new("pkg", "dep")],
                dependents: vec![TaskId::new("pkg", "dependent")],
                with: vec![special.to_string()],
                resolved_task_definition: TaskSummaryTaskDefinition::default(),
                expanded_outputs: vec![AnchoredSystemPathBuf::try_from("dist/out.js").unwrap()],
                framework: special.to_string(),
                env_mode: EnvMode::Strict,
                environment_variables: TaskEnvVarSummary {
                    specified: TaskEnvConfiguration {
                        env: vec![special.to_string()],
                        pass_through_env: Some(vec![special.to_string()]),
                    },
                    configured: vec![special.to_string()],
                    inferred: vec![special.to_string()],
                    pass_through: Some(vec![special.to_string()]),
                },
                execution: Some(TaskExecutionSummary {
                    start_time: 1,
                    end_time: 2,
                    error: Some(special.to_string()),
                    exit_code: Some(0),
                }),
            },
        };

        let value = serde_json::to_value(&summary).unwrap();
        assert_eq!(value["taskId"], json!("pkg#build"));
        assert_eq!(value["task"], json!(special));
        assert_eq!(value["package"], json!(special));
        assert_eq!(value["hashReason"], json!(special));
        assert_eq!(value["command"], json!(special));
        assert_eq!(value["logFile"], json!(special));
        assert_eq!(value["directory"], json!(special));
        assert_eq!(value["framework"], json!(special));
        assert_eq!(value["cache"]["sha"], json!(special));
        assert_eq!(value["cache"]["dirtyHash"], json!(special));
        assert_eq!(
            value["environmentVariables"]["specified"]["env"][0],
            json!(special)
        );
        assert_eq!(value["execution"]["error"], json!(special));
        assert_eq!(value["inputs"]["src/input.ts"], json!(special));

        let single = serde_json::to_value(SinglePackageTaskSummary::from(summary)).unwrap();
        assert_eq!(single["taskId"], json!("build"));
        assert_eq!(single["task"], json!("build"));
        assert_eq!(single["command"], json!(special));
        assert!(single.get("shared").is_none());
    }

    #[test]
    fn task_cache_summary_conversions_and_wire_shape() {
        let cases = [
            (
                TaskCacheSummary::from(None::<CacheHitMetadata>),
                TaskCacheSummary::from(None::<HashTrackerCacheHitMetadata>),
                CacheOutcome::Miss,
                None,
                false,
                false,
                json!({
                    "local": false,
                    "remote": false,
                    "status": "MISS",
                    "timeSaved": 0,
                }),
            ),
            (
                TaskCacheSummary::from(Some(CacheHitMetadata {
                    source: CacheSource::Local,
                    time_saved: 42,
                    sha: None,
                    dirty_hash: None,
                })),
                TaskCacheSummary::from(Some(HashTrackerCacheHitMetadata {
                    local: true,
                    remote: false,
                    time_saved: 42,
                    sha: None,
                    dirty_hash: None,
                })),
                CacheOutcome::Hit,
                Some(CacheSource::Local),
                true,
                false,
                json!({
                    "local": true,
                    "remote": false,
                    "status": "HIT",
                    "source": "LOCAL",
                    "timeSaved": 42,
                }),
            ),
            (
                TaskCacheSummary::from(Some(CacheHitMetadata {
                    source: CacheSource::Local,
                    time_saved: 6,
                    sha: Some("abc123".into()),
                    dirty_hash: Some("def456".into()),
                })),
                TaskCacheSummary::from(Some(HashTrackerCacheHitMetadata {
                    local: true,
                    remote: false,
                    time_saved: 6,
                    sha: Some("abc123".into()),
                    dirty_hash: Some("def456".into()),
                })),
                CacheOutcome::Hit,
                Some(CacheSource::Local),
                true,
                false,
                json!({
                    "local": true,
                    "remote": false,
                    "status": "HIT",
                    "source": "LOCAL",
                    "timeSaved": 6,
                    "sha": "abc123",
                    "dirtyHash": "def456",
                }),
            ),
            (
                TaskCacheSummary::from(Some(CacheHitMetadata {
                    source: CacheSource::Remote,
                    time_saved: 99,
                    sha: Some("abc123".into()),
                    dirty_hash: Some("def456".into()),
                })),
                TaskCacheSummary::from(Some(HashTrackerCacheHitMetadata {
                    local: false,
                    remote: true,
                    time_saved: 99,
                    sha: Some("abc123".into()),
                    dirty_hash: Some("def456".into()),
                })),
                CacheOutcome::Hit,
                Some(CacheSource::Remote),
                false,
                true,
                json!({
                    "local": false,
                    "remote": true,
                    "status": "HIT",
                    "source": "REMOTE",
                    "timeSaved": 99,
                    "sha": "abc123",
                    "dirtyHash": "def456",
                }),
            ),
        ];

        for (from_cache, from_tracker, status, source, local, remote, expected) in cases {
            for summary in [from_cache, from_tracker] {
                assert_eq!(summary.status(), status);
                assert_eq!(summary.source(), source);
                assert_eq!(summary.local, local);
                assert_eq!(summary.remote, remote);
                let value = serde_json::to_value(&summary).unwrap();
                assert_eq!(value, expected);
                let obj = value.as_object().unwrap();
                assert_eq!(obj.contains_key("source"), source.is_some());
                assert_eq!(obj.contains_key("sha"), expected.get("sha").is_some());
                assert_eq!(
                    obj.contains_key("dirtyHash"),
                    expected.get("dirtyHash").is_some()
                );
            }
        }
    }

    #[test]
    fn task_summary_distinguishes_absent_null_and_empty_fields() {
        let base_summary =
            |deferred: bool,
             with_optional: bool,
             pass_through: Option<Vec<String>>,
             execution: Option<TaskExecutionSummary>| TaskSummary {
                task_id: TaskId::new("pkg", "build"),
                task: "build".to_string(),
                package: "pkg".to_string(),
                shared: SharedTaskSummary {
                    hash: (!deferred).then(|| Arc::from("hash")),
                    hash_reason: deferred
                        .then(|| "Deferred because JIT hashing mode was used.".into()),
                    inputs: BTreeMap::new(),
                    hash_of_external_dependencies: String::new(),
                    cache: TaskCacheSummary::cache_miss(),
                    command: "echo build".to_string(),
                    cli_arguments: Vec::new(),
                    outputs: with_optional.then(|| vec!["dist/**".into()]),
                    excluded_outputs: with_optional.then(|| vec!["dist/tmp/**".into()]),
                    log_file: with_optional.then(|| ".turbo/task-logs/pkg-build.log".into()),
                    directory: with_optional.then(|| "packages/pkg".into()),
                    dependencies: vec![TaskId::new("lib", "build")],
                    dependents: vec![TaskId::new("pkg", "test")],
                    with: Vec::new(),
                    resolved_task_definition: TaskSummaryTaskDefinition {
                        pass_through_env: pass_through.clone(),
                        ..TaskSummaryTaskDefinition::default()
                    },
                    expanded_outputs: Vec::new(),
                    framework: String::new(),
                    env_mode: EnvMode::Strict,
                    environment_variables: TaskEnvVarSummary {
                        specified: TaskEnvConfiguration {
                            env: Vec::new(),
                            pass_through_env: pass_through.clone(),
                        },
                        configured: Vec::new(),
                        inferred: Vec::new(),
                        pass_through: pass_through.map(|vars| {
                            vars.into_iter()
                                .map(|var| format!("{var}=hashed"))
                                .collect()
                        }),
                    },
                    execution,
                },
            };

        let executions = [
            None,
            Some(TaskExecutionSummary {
                start_time: 10,
                end_time: 20,
                error: None,
                exit_code: Some(0),
            }),
            Some(TaskExecutionSummary {
                start_time: 10,
                end_time: 20,
                error: Some("spawn failed".into()),
                exit_code: None,
            }),
        ];
        let pass_through_states = [None, Some(Vec::new()), Some(vec!["API_KEY".to_string()])];

        for deferred in [false, true] {
            for with_optional in [false, true] {
                for pass_through in &pass_through_states {
                    for execution in &executions {
                        let summary = base_summary(
                            deferred,
                            with_optional,
                            pass_through.clone(),
                            execution.clone(),
                        );
                        let monorepo = serde_json::to_value(&summary).unwrap();
                        let mono_obj = monorepo.as_object().unwrap();

                        assert_eq!(mono_obj.get("taskId"), Some(&json!("pkg#build")));
                        assert_eq!(mono_obj.get("package"), Some(&json!("pkg")));
                        assert_eq!(mono_obj.contains_key("hashReason"), deferred);
                        assert_eq!(
                            mono_obj.get("hash"),
                            Some(&if deferred { json!(null) } else { json!("hash") })
                        );
                        assert_eq!(mono_obj.contains_key("logFile"), with_optional);
                        assert_eq!(mono_obj.contains_key("directory"), with_optional);
                        assert_eq!(mono_obj.contains_key("execution"), execution.is_some());

                        assert_eq!(
                            mono_obj.get("outputs"),
                            Some(&if with_optional {
                                json!(["dist/**"])
                            } else {
                                json!(null)
                            })
                        );
                        assert_eq!(
                            mono_obj.get("excludedOutputs"),
                            Some(&if with_optional {
                                json!(["dist/tmp/**"])
                            } else {
                                json!(null)
                            })
                        );
                        assert_eq!(mono_obj.get("inputs"), Some(&json!({})));
                        assert_eq!(mono_obj.get("hashOfExternalDependencies"), Some(&json!("")));
                        assert_eq!(mono_obj.get("cliArguments"), Some(&json!([])));
                        assert_eq!(mono_obj.get("with"), Some(&json!([])));
                        assert_eq!(mono_obj.get("expandedOutputs"), Some(&json!([])));
                        assert_eq!(mono_obj.get("framework"), Some(&json!("")));

                        let env_vars = mono_obj["environmentVariables"].as_object().unwrap();
                        let specified = env_vars["specified"].as_object().unwrap();
                        assert_eq!(specified.get("env"), Some(&json!([])));
                        assert_eq!(env_vars.get("configured"), Some(&json!([])));
                        assert_eq!(env_vars.get("inferred"), Some(&json!([])));
                        match pass_through {
                            None => {
                                assert_eq!(specified.get("passThroughEnv"), Some(&json!(null)));
                                assert_eq!(env_vars.get("passthrough"), Some(&json!(null)));
                                assert_eq!(
                                    mono_obj["resolvedTaskDefinition"].get("passThroughEnv"),
                                    Some(&json!(null))
                                );
                            }
                            Some(vars) if vars.is_empty() => {
                                assert_eq!(specified.get("passThroughEnv"), Some(&json!([])));
                                assert_eq!(env_vars.get("passthrough"), Some(&json!([])));
                                assert_eq!(
                                    mono_obj["resolvedTaskDefinition"].get("passThroughEnv"),
                                    Some(&json!([]))
                                );
                            }
                            Some(vars) => {
                                assert_eq!(specified.get("passThroughEnv"), Some(&json!(vars)));
                                assert_eq!(
                                    env_vars.get("passthrough"),
                                    Some(&json!(["API_KEY=hashed"]))
                                );
                            }
                        }

                        let resolved = mono_obj["resolvedTaskDefinition"].as_object().unwrap();
                        for omitted in [
                            "cargoTestBinaries",
                            "cargoTestLibraries",
                            "cargoTestSkipExact",
                            "envMode",
                        ] {
                            assert!(
                                !resolved.contains_key(omitted),
                                "`resolvedTaskDefinition.{omitted}` should be absent"
                            );
                        }
                        for empty_array in ["outputs", "dependsOn", "inputs", "env"] {
                            assert_eq!(resolved.get(empty_array), Some(&json!([])));
                        }

                        if let Some(exec) = execution {
                            let exec_obj = mono_obj["execution"].as_object().unwrap();
                            assert_eq!(exec_obj.contains_key("error"), exec.error.is_some());
                            assert_eq!(exec_obj.get("exitCode"), Some(&json!(exec.exit_code)));
                        }

                        let single =
                            serde_json::to_value(SinglePackageTaskSummary::from(summary)).unwrap();
                        let single_obj = single.as_object().unwrap();
                        assert!(!single_obj.contains_key("package"));
                        assert!(!single_obj.contains_key("directory"));
                        assert_eq!(single_obj.get("taskId"), Some(&json!("build")));
                        assert_eq!(single_obj.get("task"), Some(&json!("build")));
                        assert_eq!(single_obj.get("dependencies"), Some(&json!(["build"])));
                        assert_eq!(single_obj.get("dependents"), Some(&json!(["test"])));
                        assert_eq!(single_obj.contains_key("hashReason"), deferred);
                        assert_eq!(single_obj.contains_key("logFile"), with_optional);
                        assert_eq!(single_obj.contains_key("execution"), execution.is_some());
                    }
                }
            }
        }
    }

    #[test]
    fn runtime_cargo_test_execution_filter_does_not_publish_cargo_test_skip_exact() {
        use std::collections::BTreeSet;

        use turborepo_types::{CargoTestExecutionFilter, CargoTestPackageSelection};

        let filter = CargoTestExecutionFilter {
            packages: BTreeMap::from([("client".to_owned(), CargoTestPackageSelection::All)]),
            skip_exact: BTreeSet::from(["tests::untouched".to_owned()]),
            total_crates: 3,
            full_workspace_build: true,
        };

        let runtime_only = TaskSummaryTaskDefinition::from(TaskDefinition {
            cargo_test_execution_filter: Some(filter.clone()),
            ..Default::default()
        });
        assert!(
            runtime_only.cargo_test_skip_exact.is_empty(),
            "runtime execution filter skips must not be serialized into cargoTestSkipExact"
        );

        let with_argv = TaskSummaryTaskDefinition::from(TaskDefinition {
            added_args: vec![
                "--".to_owned(),
                "--exact".to_owned(),
                "--skip=tests::from_argv".to_owned(),
            ],
            cargo_test_execution_filter: Some(filter),
            ..Default::default()
        });
        assert_eq!(
            with_argv.cargo_test_skip_exact,
            vec!["tests::from_argv".to_owned()]
        );
    }
}
