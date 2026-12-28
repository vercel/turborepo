use std::{collections::HashSet, sync::Arc};

use turborepo_types::TaskCommandOverride;

use crate::{Array, Error, QueryRun, QueryTaskHash, QueryTaskId, package::Package};

/// Configured environment patterns, without expanding names or reading values.
#[derive(Clone, Default)]
pub(crate) struct Environment {
    pub(crate) env: Vec<String>,
    pub(crate) pass_through_env: Vec<String>,
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(crate) enum TaskFields {
    Name,
    FullName,
    /// The resolved command, or null for a task without one.
    Command,
    /// Matches a label on either the resolved task or its package.
    Tag,
    /// Compares resolved experimentalCI JSON: a boolean, an object, or null
    /// when unset.
    ExperimentalCi,
}

pub(crate) struct TaskFieldValuePair {
    pub(crate) field: TaskFields,
    pub(crate) value: Option<serde_json::Value>,
}

const JSON_NULL: serde_json::Value = serde_json::Value::Null;

impl TaskFieldValuePair {
    fn value(&self) -> &serde_json::Value {
        self.value.as_ref().unwrap_or(&JSON_NULL)
    }
}

/// Predicates on tasks. Multiple predicates are combined using AND; use `or`
/// for alternatives. `has: {field: TAG, value: "label"}` matches an exact,
/// case-sensitive label in the union of task and package labels, like the CLI
/// `tag:<label>` filter. Name equality only accepts string values.
pub(crate) struct TaskPredicate {
    pub(crate) and: Option<Vec<TaskPredicate>>,
    pub(crate) or: Option<Vec<TaskPredicate>>,
    pub(crate) equal: Option<TaskFieldValuePair>,
    pub(crate) not_equal: Option<TaskFieldValuePair>,
    pub(crate) not: Option<Box<TaskPredicate>>,
    pub(crate) has: Option<TaskFieldValuePair>,
}

impl TaskPredicate {
    fn check_equals(task: &RepositoryTask, pair: &TaskFieldValuePair) -> bool {
        match (&pair.field, pair.value()) {
            (TaskFields::Name, serde_json::Value::String(name)) => &task.name == name,
            (TaskFields::FullName, serde_json::Value::String(name)) => {
                task.task_id().full_name() == *name
            }
            (TaskFields::Command, serde_json::Value::Null) => task.resolved_command().is_none(),
            (TaskFields::Command, serde_json::Value::String(command)) => {
                task.resolved_command().as_ref() == Some(command)
            }
            (TaskFields::ExperimentalCi, value) => task
                .get_experimental_ci()
                .is_ok_and(|config| config.unwrap_or(serde_json::Value::Null) == *value),
            _ => false,
        }
    }

    fn check_has(task: &RepositoryTask, pair: &TaskFieldValuePair) -> bool {
        match (&pair.field, pair.value()) {
            (TaskFields::Tag, serde_json::Value::String(tag)) => {
                task.get_tags().contains(tag) || task.package.get_tags().contains(tag)
            }
            _ => Self::check_equals(task, pair),
        }
    }

    pub(crate) fn check(&self, task: &RepositoryTask) -> bool {
        self.and
            .as_ref()
            .is_none_or(|predicates| predicates.iter().all(|p| p.check(task)))
            && self
                .or
                .as_ref()
                .is_none_or(|predicates| predicates.iter().any(|p| p.check(task)))
            && self
                .equal
                .as_ref()
                .is_none_or(|pair| Self::check_equals(task, pair))
            && self
                .not_equal
                .as_ref()
                .is_none_or(|pair| !Self::check_equals(task, pair))
            && self
                .not
                .as_ref()
                .is_none_or(|predicate| !predicate.check(task))
            && self
                .has
                .as_ref()
                .is_none_or(|pair| Self::check_has(task, pair))
    }
}

#[derive(Clone)]
pub(crate) struct RepositoryTask {
    pub name: String,
    pub package: Package,
    pub(crate) path_ids: Option<Arc<HashSet<QueryTaskId>>>,
}

impl RepositoryTask {
    pub(crate) fn new(task_id: &QueryTaskId, run: &Arc<dyn QueryRun>) -> Result<Self, Error> {
        let package = Package::for_task(run.clone(), task_id.package.clone().into())?;

        Ok(RepositoryTask {
            name: task_id.task.clone(),
            package,
            path_ids: None,
        })
    }

    pub(crate) fn full_name_string(&self) -> String {
        format!("{}#{}", self.package.get_name(), self.name)
    }

    pub(crate) fn get_tags(&self) -> Vec<String> {
        self.package
            .run()
            .task_definition(&self.task_id())
            .map(|definition| definition.tags.clone())
            .unwrap_or_default()
    }

    fn get_experimental_ci(&self) -> Result<Option<serde_json::Value>, Error> {
        self.package
            .run()
            .task_definition(&self.task_id())
            .and_then(|definition| definition.experimental_ci.as_ref())
            .map(|config| serde_json::to_value(config).map_err(Error::from))
            .transpose()
    }

    pub(crate) fn task_id(&self) -> QueryTaskId {
        QueryTaskId::new(self.package.get_name().to_string(), self.name.clone())
    }

    /// The hash a dry-run summary reports for this task.
    async fn task_hash(&self) -> Result<QueryTaskHash, Error> {
        let task_hashes = self.package.run().task_hashes().await?;
        Ok(task_hashes
            .get(&self.task_id())
            .cloned()
            .unwrap_or_default())
    }

    pub(crate) fn executes(&self) -> bool {
        match self
            .package
            .run()
            .task_definition(&self.task_id())
            .and_then(|definition| definition.command.as_ref())
        {
            Some(TaskCommandOverride::Argv(_)) => true,
            Some(TaskCommandOverride::OptOut | TaskCommandOverride::Aggregate) => false,
            None => self
                .package
                .run()
                .workspace()
                .pkg_dep_graph()
                .package_task_context(self.package.get_name())
                .is_some_and(|context| context.native_tasks().defines(&self.name)),
        }
    }

    pub(crate) fn resolved_command(&self) -> Option<String> {
        match self
            .package
            .run()
            .task_definition(&self.task_id())
            .and_then(|definition| definition.command.as_ref())
        {
            Some(TaskCommandOverride::Argv(argv)) => Some(argv.join(" ")),
            Some(TaskCommandOverride::OptOut | TaskCommandOverride::Aggregate) => None,
            None => self
                .package
                .run()
                .workspace()
                .pkg_dep_graph()
                .package_task_context(self.package.get_name())
                .and_then(|context| context.native_tasks().get(&self.name))
                .and_then(|task| task.display())
                .map(str::to_string),
        }
    }

    pub(crate) fn participates_in_run(&self) -> bool {
        self.executes()
            || !self
                .package
                .run()
                .task_dependencies(&self.task_id())
                .is_empty()
    }

    fn collect_and_sort(
        &self,
        task_id: &QueryTaskId,
        tasks: impl IntoIterator<Item = QueryTaskId>,
        filter: Option<TaskPredicate>,
    ) -> Result<Array<RepositoryTask>, Error> {
        let mut tasks = tasks
            .into_iter()
            .filter(|task| task != task_id)
            .map(|task| RepositoryTask::new(&task, self.package.run()))
            .filter(|task| {
                task.as_ref().map_or(true, |task| {
                    filter
                        .as_ref()
                        .is_none_or(|predicate| predicate.check(task))
                })
            })
            .collect::<Result<Array<_>, _>>()?;
        tasks.sort_by(|a, b| {
            a.package
                .get_name()
                .cmp(b.package.get_name())
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(tasks)
    }
}

impl RepositoryTask {
    pub(crate) async fn script(&self) -> Option<String> {
        self.package
            .get_script(&self.name)
            .map(|script| script.value.to_string())
    }

    /// The command Turbo will execute for this task, including implicit native
    /// tasks and command overrides.
    pub(crate) async fn command(&self) -> Option<String> {
        self.resolved_command()
    }

    /// The log file this task writes, relative to the repository root. Null
    /// when the task does not cache, since it writes no log file.
    pub(crate) async fn log_file(&self) -> Option<String> {
        let run = self.package.run();
        let definition = run.task_definition(&self.task_id())?;
        if !definition.cache {
            return None;
        }

        let package_context = run
            .workspace()
            .pkg_dep_graph()
            .package_task_context(self.package.get_name())?;
        Some(package_context.task_log(&self.name).disk_path().to_string())
    }

    /// The hash this task contributes to cache lookups, matching the hash
    /// `turbo run --dry=json` reports. Null when the hash waits until
    /// execution, where `hashReason` says why.
    pub(crate) async fn hash(&self) -> Result<Option<String>, Error> {
        Ok(self.task_hash().await?.hash)
    }

    /// Why this task's hash cannot be known until it executes, such as inputs
    /// produced by its dependencies. Null when the hash is known up front.
    pub(crate) async fn hash_reason(&self) -> Result<Option<String>, Error> {
        Ok(self.task_hash().await?.hash_reason)
    }

    /// Environment patterns after resolving task configuration inheritance.
    /// Global patterns are exposed separately by `globalEnvironment`.
    pub(crate) async fn environment(&self) -> Environment {
        self.package
            .run()
            .task_definition(&self.task_id())
            .map(|definition| Environment {
                env: definition.env.clone(),
                pass_through_env: definition.pass_through_env.clone().unwrap_or_default(),
            })
            .unwrap_or_default()
    }

    /// The fully resolved `experimentalCI` configuration for this task from
    /// turbo.json, including Package Configuration overrides. Either a
    /// boolean or an object with arbitrary keys. Null if the key is not set.
    pub(crate) async fn experimental_ci(&self) -> Result<Option<serde_json::Value>, Error> {
        self.get_experimental_ci()
    }

    pub(crate) async fn direct_dependents(
        &self,
        filter: Option<TaskPredicate>,
    ) -> Result<Array<RepositoryTask>, Error> {
        let task_id = self.task_id();
        self.collect_and_sort(
            &task_id,
            self.package.run().task_dependents(&task_id),
            filter,
        )
    }

    pub(crate) async fn direct_dependencies(
        &self,
        filter: Option<TaskPredicate>,
    ) -> Result<Array<RepositoryTask>, Error> {
        let task_id = self.task_id();
        let dependencies = self.package.run().task_dependencies(&task_id);
        let Some(ids) = &self.path_ids else {
            return self.collect_and_sort(&task_id, dependencies, filter);
        };
        let mut tasks = self.collect_and_sort(
            &task_id,
            dependencies.into_iter().filter(|id| ids.contains(id)),
            filter,
        )?;
        for task in tasks.iter_mut() {
            task.path_ids = Some(Arc::clone(ids));
        }
        Ok(tasks)
    }

    pub(crate) async fn indirect_dependents(
        &self,
        filter: Option<TaskPredicate>,
    ) -> Result<Array<RepositoryTask>, Error> {
        let task_id = self.task_id();
        // Preserve the existing query semantics: this exclusion set is the
        // task's direct dependencies rather than its direct dependents.
        let direct_dependents: HashSet<_> = self
            .package
            .run()
            .task_dependencies(&task_id)
            .into_iter()
            .collect();

        self.collect_and_sort(
            &task_id,
            self.package
                .run()
                .transitive_task_dependents(&task_id)
                .into_iter()
                .filter(|task| !direct_dependents.contains(task)),
            filter,
        )
    }

    pub(crate) async fn indirect_dependencies(
        &self,
        filter: Option<TaskPredicate>,
    ) -> Result<Array<RepositoryTask>, Error> {
        let task_id = self.task_id();
        let direct_dependencies: HashSet<_> = self
            .package
            .run()
            .task_dependencies(&task_id)
            .into_iter()
            .collect();

        self.collect_and_sort(
            &task_id,
            self.package
                .run()
                .transitive_task_dependencies(&task_id)
                .into_iter()
                .filter(|task| !direct_dependencies.contains(task)),
            filter,
        )
    }

    pub(crate) async fn all_dependents(
        &self,
        filter: Option<TaskPredicate>,
    ) -> Result<Array<RepositoryTask>, Error> {
        let task_id = self.task_id();
        self.collect_and_sort(
            &task_id,
            self.package.run().transitive_task_dependents(&task_id),
            filter,
        )
    }

    pub(crate) async fn all_dependencies(
        &self,
        filter: Option<TaskPredicate>,
    ) -> Result<Array<RepositoryTask>, Error> {
        let task_id = self.task_id();
        self.collect_and_sort(
            &task_id,
            self.package.run().transitive_task_dependencies(&task_id),
            filter,
        )
    }
}
