use std::{
    collections::{BTreeSet, HashSet},
    fmt,
    sync::Arc,
};

use async_graphql::Object;
use itertools::Itertools;
use turborepo_repository::package_graph::PackageName;
use turborepo_spanned::Spanned;

use crate::{
    Array, Error, QueryRun,
    task::{RepositoryTask, TaskPredicate},
};

#[derive(Clone)]
pub struct Package {
    run: Arc<dyn QueryRun>,
    name: PackageName,
}

impl fmt::Debug for Package {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Package").field("name", &self.name).finish()
    }
}

impl Package {
    pub fn new(run: Arc<dyn QueryRun>, name: PackageName) -> Result<Self, Error> {
        run.workspace()
            .pkg_dep_graph()
            .package_view(&name)
            .ok_or_else(|| Error::PackageNotFound(name.clone()))?;

        Ok(Self { run, name })
    }

    pub fn for_task(run: Arc<dyn QueryRun>, name: PackageName) -> Result<Self, Error> {
        run.workspace()
            .pkg_dep_graph()
            .package_task_context(&name)
            .ok_or_else(|| Error::PackageNotFound(name.clone()))?;

        Ok(Self { run, name })
    }

    pub fn run(&self) -> &Arc<dyn QueryRun> {
        &self.run
    }

    pub fn get_name(&self) -> &PackageName {
        &self.name
    }

    pub fn get_tags(&self) -> Vec<String> {
        self.run.package_tags(&self.name)
    }

    fn is_queryable_name(&self, name: &PackageName) -> bool {
        self.run
            .workspace()
            .pkg_dep_graph()
            .package_view(name)
            .is_some()
    }

    fn collect_nodes(&self, nodes: impl IntoIterator<Item = PackageName>) -> Array<Self> {
        nodes
            .into_iter()
            .filter_map(|name| Self::new(self.run.clone(), name).ok())
            .sorted_by(|a, b| a.name.cmp(&b.name))
            .collect()
    }

    fn count_nodes(&self, nodes: impl IntoIterator<Item = PackageName>) -> usize {
        nodes
            .into_iter()
            .filter(|name| self.is_queryable_name(name))
            .count()
    }

    /// The script of a single task. Clones that one script rather than the
    /// workspace's whole script table, so representing many tasks stays cheap.
    pub fn get_script(&self, task: &str) -> Option<Spanned<String>> {
        self.run
            .workspace()
            .pkg_dep_graph()
            .package_task_context(&self.name)?
            .native_tasks()
            .get(task)?
            .script()
            .cloned()
    }

    pub fn get_task_names(&self) -> BTreeSet<String> {
        // Resolved graph entries include scriptless configured tasks. Keep
        // native scripts too, even when they are not configured in the graph.
        self.run
            .workspace()
            .pkg_dep_graph()
            .package_task_context(&self.name)
            .map(|context| context.native_tasks().script_names())
            .unwrap_or_default()
            .into_iter()
            .chain(
                self.run
                    .task_ids_for_package(self.name.as_str())
                    .into_iter()
                    .map(|task| task.task),
            )
            .collect()
    }

    pub fn direct_dependents_count(&self) -> usize {
        let graph = self.run.workspace().pkg_dep_graph();
        let Ok(dependents) = graph
            .relationships()
            .ordering()
            .direct_dependents(&self.name)
        else {
            return 0;
        };
        self.count_nodes(dependents.cloned())
    }

    pub fn direct_dependencies_count(&self) -> usize {
        let graph = self.run.workspace().pkg_dep_graph();
        let Ok(dependencies) = graph
            .relationships()
            .ordering()
            .direct_dependencies(&self.name)
        else {
            return 0;
        };
        self.count_nodes(dependencies.cloned())
    }

    pub fn indirect_dependents_count(&self) -> usize {
        let graph = self.run.workspace().pkg_dep_graph();
        let Ok(all) = graph
            .relationships()
            .filtering()
            .transitive_dependents(&self.name)
        else {
            return 0;
        };
        let direct: HashSet<_> = graph
            .relationships()
            .ordering()
            .direct_dependents(&self.name)
            .map(|dependents| dependents.cloned().collect())
            .unwrap_or_default();
        self.count_nodes(all.into_iter().filter(|name| !direct.contains(name)))
    }

    pub fn indirect_dependencies_count(&self) -> usize {
        let graph = self.run.workspace().pkg_dep_graph();
        let Ok(all) = graph
            .relationships()
            .filtering()
            .transitive_dependencies(&self.name)
        else {
            return 0;
        };
        let direct: HashSet<_> = graph
            .relationships()
            .ordering()
            .direct_dependencies(&self.name)
            .map(|dependencies| dependencies.cloned().collect())
            .unwrap_or_default();
        self.count_nodes(all.into_iter().filter(|name| !direct.contains(name)))
    }

    pub fn all_dependents_count(&self) -> usize {
        let graph = self.run.workspace().pkg_dep_graph();
        self.count_nodes(
            graph
                .relationships()
                .filtering()
                .transitive_dependents(&self.name)
                .unwrap_or_default(),
        )
    }

    pub fn all_dependencies_count(&self) -> usize {
        let graph = self.run.workspace().pkg_dep_graph();
        self.count_nodes(
            graph
                .relationships()
                .filtering()
                .transitive_dependencies(&self.name)
                .unwrap_or_default(),
        )
    }

    pub(crate) fn path_string(&self) -> Result<String, Error> {
        Ok(self
            .run
            .workspace()
            .pkg_dep_graph()
            .package_task_context(&self.name)
            .ok_or_else(|| Error::PackageNotFound(self.name.clone()))?
            .directory()
            .to_unix()
            .to_string())
    }

    pub(crate) fn task_nodes(&self, filter: Option<TaskPredicate>) -> Array<RepositoryTask> {
        self.get_task_names()
            .into_iter()
            .map(|name| RepositoryTask {
                name,
                package: self.clone(),
                path_ids: None,
            })
            .filter(|task| {
                filter
                    .as_ref()
                    .is_none_or(|predicate| predicate.check(task))
            })
            .collect()
    }

    pub(crate) fn all_dependency_nodes(&self) -> Array<Package> {
        let graph = self.run.workspace().pkg_dep_graph();
        self.collect_nodes(
            graph
                .relationships()
                .filtering()
                .transitive_dependencies(&self.name)
                .unwrap_or_default(),
        )
    }

    pub(crate) fn all_dependent_nodes(&self) -> Array<Package> {
        let graph = self.run.workspace().pkg_dep_graph();
        self.collect_nodes(
            graph
                .relationships()
                .filtering()
                .transitive_dependents(&self.name)
                .unwrap_or_default(),
        )
    }
}

#[Object]
impl Package {
    /// The name of the package
    async fn name(&self) -> String {
        self.name.to_string()
    }

    /// Package labels from the loaded turbo.json, excluding task labels.
    async fn tags(&self) -> Vec<String> {
        self.get_tags()
    }

    /// The path to the package, relative to the repository root
    async fn path(&self) -> Result<String, Error> {
        self.path_string()
    }

    /// The upstream packages that have this package as a direct dependency
    async fn direct_dependents(&self) -> Result<Array<Package>, Error> {
        let graph = self.run.workspace().pkg_dep_graph();
        let dependents = match graph
            .relationships()
            .ordering()
            .direct_dependents(&self.name)
        {
            Ok(dependents) => self.collect_nodes(dependents.cloned()),
            Err(_) => Array::from(Vec::new()),
        };
        Ok(dependents)
    }

    /// The downstream packages that directly depend on this package
    async fn direct_dependencies(&self) -> Result<Array<Package>, Error> {
        let graph = self.run.workspace().pkg_dep_graph();
        let dependencies = match graph
            .relationships()
            .ordering()
            .direct_dependencies(&self.name)
        {
            Ok(dependencies) => self.collect_nodes(dependencies.cloned()),
            Err(_) => Array::from(Vec::new()),
        };
        Ok(dependencies)
    }

    async fn all_dependents(&self) -> Result<Array<Package>, Error> {
        Ok(self.all_dependent_nodes())
    }

    async fn all_dependencies(&self) -> Result<Array<Package>, Error> {
        Ok(self.all_dependency_nodes())
    }

    /// The downstream packages that depend on this package, indirectly
    async fn indirect_dependents(&self) -> Result<Array<Package>, Error> {
        let graph = self.run.workspace().pkg_dep_graph();
        let immediate_dependents: HashSet<_> = graph
            .relationships()
            .ordering()
            .direct_dependents(&self.name)
            .map_err(|_| Error::PackageNotFound(self.name.clone()))?
            .cloned()
            .collect();
        let dependents = graph
            .relationships()
            .filtering()
            .transitive_dependents(&self.name)
            .map_err(|_| Error::PackageNotFound(self.name.clone()))?;

        Ok(self.collect_nodes(
            dependents
                .into_iter()
                .filter(|package| !immediate_dependents.contains(package)),
        ))
    }

    /// The upstream packages that this package depends on, indirectly
    async fn indirect_dependencies(&self) -> Result<Array<Package>, Error> {
        let graph = self.run.workspace().pkg_dep_graph();
        let immediate_dependencies: HashSet<_> = graph
            .relationships()
            .ordering()
            .direct_dependencies(&self.name)
            .map_err(|_| Error::PackageNotFound(self.name.clone()))?
            .cloned()
            .collect();
        let dependencies = graph
            .relationships()
            .filtering()
            .transitive_dependencies(&self.name)
            .map_err(|_| Error::PackageNotFound(self.name.clone()))?;

        Ok(self.collect_nodes(
            dependencies
                .into_iter()
                .filter(|package| !immediate_dependencies.contains(package)),
        ))
    }

    async fn tasks(&self, filter: Option<TaskPredicate>) -> Array<RepositoryTask> {
        self.task_nodes(filter)
    }
}
