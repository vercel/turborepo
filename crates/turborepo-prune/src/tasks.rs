use std::{cell::RefCell, collections::HashSet};

use turborepo_repository::package_graph::{PackageGraph, PackageName, PruneDependencyMode};
use turborepo_task_graph::{BuilderError, EngineBuilder, TurboJsonLoader as EngineTurboJsonLoader};
use turborepo_turbo_json::{TurboJson, TurboJsonLoader, TurboJsonReader};

use super::{Error, PruneInput};

struct PruneLoader {
    loader: TurboJsonLoader,
    config_owners: RefCell<HashSet<PackageName>>,
}

impl EngineTurboJsonLoader for PruneLoader {
    fn load(&self, package: &PackageName) -> Result<Option<&TurboJson>, BuilderError> {
        let config = self.loader.load(package).map_err(BuilderError::from)?;
        if config.is_some() {
            self.config_owners.borrow_mut().insert(package.clone());
        }
        Ok(config)
    }
}

pub(super) fn retain_task_dependencies(
    input: &PruneInput,
    package_graph: &PackageGraph,
    mut retained: Vec<PackageName>,
    production: bool,
) -> Result<Vec<PackageName>, Error> {
    let future_flags = input.future_flags;
    let loader = PruneLoader {
        loader: TurboJsonLoader::workspace(
            TurboJsonReader::new(input.repo_root.clone())
                .with_root_config(input.root_config.clone()),
            input.root_turbo_json_path.clone(),
            package_graph.package_scope_directories(),
        ),
        config_owners: RefCell::new(HashSet::new()),
    };
    let mode = if production {
        PruneDependencyMode::ProductionOnly
    } else {
        PruneDependencyMode::IncludeDevDependencies
    };

    loop {
        let workspaces = retained
            .iter()
            .filter(|package| !matches!(package, PackageName::Root))
            .cloned()
            .collect();
        let engine = EngineBuilder::new(&input.repo_root, package_graph, &loader, false)
            .with_future_flags(future_flags)
            .with_workspaces(workspaces)
            .add_all_tasks()
            .build()?;

        let mut seeds: HashSet<_> = retained.iter().cloned().collect();
        seeds.extend(
            engine
                .task_ids()
                .map(|task| PackageName::from(task.package())),
        );
        seeds.extend(loader.config_owners.borrow().iter().cloned());
        let next = package_graph
            .prune_relationships()
            .package_closure(&seeds.into_iter().collect::<Vec<_>>(), mode)?;
        if next.len() == retained.len() {
            return Ok(next);
        }
        retained = next;
    }
}
