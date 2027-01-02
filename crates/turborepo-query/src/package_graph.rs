use std::{collections::HashSet, sync::Arc};

use itertools::Itertools;
use turborepo_repository::package_graph::{DependencyKind, PackageName};

use crate::{Array, Error, PackagePredicate, QueryRun, package::Package};

#[derive(Clone)]
pub(crate) struct PackageGraph {
    run: Arc<dyn QueryRun>,
    center: Option<PackageName>,
    filter: Option<PackagePredicate>,
}

impl PackageGraph {
    pub(crate) fn new(
        run: Arc<dyn QueryRun>,
        center: Option<String>,
        filter: Option<PackagePredicate>,
    ) -> Self {
        let center = center.map(PackageName::from);

        Self {
            run,
            center,
            filter,
        }
    }
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub(crate) struct Edge {
    pub(crate) source: String,
    pub(crate) target: String,
    pub(crate) kind: DependencyKindGraphQL,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub(crate) struct DependencyKindGraphQL {
    pub(crate) kind: String,
}

impl From<DependencyKind> for DependencyKindGraphQL {
    fn from(kind: DependencyKind) -> Self {
        Self {
            kind: match kind {
                DependencyKind::Production | DependencyKind::Optional => "production".to_string(),
                DependencyKind::Development => "development".to_string(),
                DependencyKind::Peer { optional } => {
                    if optional {
                        "optionalPeer".to_string()
                    } else {
                        "peer".to_string()
                    }
                }
            },
        }
    }
}

impl PackageGraph {
    pub(crate) async fn nodes(&self) -> Result<Array<Package>, Error> {
        let graph = self.run.workspace().pkg_dep_graph();
        let direct_dependencies = self.center.as_ref().and_then(|center| {
            graph
                .relationships()
                .ordering()
                .direct_dependencies(center)
                .ok()
                .map(|dependencies| dependencies.cloned().collect::<HashSet<_>>())
        });

        let mut names: Vec<_> = graph
            .scopes()
            .package_scope_directories()
            .map(|(name, _)| name)
            .filter(|name| {
                name != &PackageName::Root || self.center.as_ref() == Some(&PackageName::Root)
            })
            .collect();
        if self.center.as_ref() == Some(&PackageName::Root) && !names.contains(&PackageName::Root) {
            names.push(PackageName::Root);
        }

        let mut nodes = names
            .into_iter()
            .filter_map(|name| {
                if self.center.as_ref() == Some(&name) {
                    return Some(Package::new(self.run.clone(), name));
                }
                if let Some(dependencies) = direct_dependencies.as_ref()
                    && !dependencies.contains(&name)
                {
                    return None;
                }

                let package = match Package::new(self.run.clone(), name) {
                    Ok(package) => package,
                    Err(err) => {
                        return Some(Err(err));
                    }
                };

                if let Some(filter) = &self.filter
                    && !filter.check(&package)
                {
                    return None;
                }

                Some(Ok(package))
            })
            .collect::<Result<Array<_>, _>>()?;

        nodes.sort_by(|a, b| a.get_name().cmp(b.get_name()));

        Ok(nodes)
    }

    pub(crate) async fn edges(&self) -> Array<Edge> {
        let graph = self.run.workspace().pkg_dep_graph();
        let direct_dependencies = self.center.as_ref().and_then(|center| {
            graph
                .relationships()
                .ordering()
                .direct_dependencies(center)
                .ok()
                .map(|dependencies| dependencies.cloned().collect::<HashSet<_>>())
        });
        graph
            .relationships()
            .ordering()
            .dependency_edges()
            .filter_map(|(source, target, kind)| {
                if source == target {
                    return None;
                }
                if source == &PackageName::Root || target == &PackageName::Root {
                    return None;
                }
                if let Some(center) = &self.center
                    && (center == source || center == target)
                {
                    return Some(Edge {
                        source: source.to_string(),
                        target: target.to_string(),
                        kind: kind.into(),
                    });
                }
                if let Some(dependencies) = direct_dependencies.as_ref()
                    && (!dependencies.contains(source) || !dependencies.contains(target))
                {
                    return None;
                }

                Some(Edge {
                    source: source.to_string(),
                    target: target.to_string(),
                    kind: kind.into(),
                })
            })
            .dedup()
            .collect()
    }
}
