#![allow(clippy::disallowed_macros)]

pub mod affected_tasks;
mod boundaries;
mod external_package;
mod file;
mod file_trace;
mod package;
mod package_graph;
mod server;
mod task;

use std::{
    collections::{HashMap, HashSet},
    ops::{Deref, DerefMut},
    sync::Arc,
};

use async_graphql::*;
use axum::{response, response::IntoResponse};
use external_package::ExternalPackage;
use itertools::Itertools;
use package::Package;
use package_graph::{Edge, PackageGraph};
pub use server::run_server;
use tokio::select;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
pub use turborepo_query_api::{
    AffectedPackagesError, AffectedQueryRequest, BoundariesFuture, Error, QueryErrorLocation,
    QueryPackage, QueryPackageDetail, QueryPackageTask, QueryResult, QueryRun, QueryTaskHash,
    QueryTaskId, SCHEMA_QUERY,
};
use turborepo_repository::{
    change_mapper::{AllPackageChangeReason, PackageInclusionReason},
    package_graph::PackageName,
};
use turborepo_signals::SignalHandler;

pub struct RepositoryQuery {
    run: Arc<dyn QueryRun>,
}

impl RepositoryQuery {
    pub fn new(run: Arc<dyn QueryRun>) -> Self {
        Self { run }
    }

    fn convert_change_reason(&self, reason: PackageInclusionReason) -> PackageChangeReason {
        match reason {
            PackageInclusionReason::All(AllPackageChangeReason::GlobalDepsChanged { file }) => {
                PackageChangeReason::GlobalDepsChanged(GlobalDepsChanged {
                    file_path: file.to_string(),
                })
            }
            PackageInclusionReason::All(AllPackageChangeReason::DefaultGlobalFileChanged {
                file,
            }) => PackageChangeReason::DefaultGlobalFileChanged(DefaultGlobalFileChanged {
                file_path: file.to_string(),
            }),
            PackageInclusionReason::All(AllPackageChangeReason::LockfileChangeDetectionFailed) => {
                PackageChangeReason::LockfileChangeDetectionFailed(LockfileChangeDetectionFailed {
                    empty: false,
                })
            }
            PackageInclusionReason::All(AllPackageChangeReason::LockfileChangedWithoutDetails) => {
                PackageChangeReason::LockfileChangedWithoutDetails(LockfileChangedWithoutDetails {
                    empty: false,
                })
            }
            PackageInclusionReason::All(AllPackageChangeReason::RootInternalDepChanged {
                root_internal_dep,
            })
            | PackageInclusionReason::RootInternalDepChanged { root_internal_dep } => {
                PackageChangeReason::RootInternalDepChanged(RootInternalDepChanged {
                    root_internal_dep: root_internal_dep.to_string(),
                })
            }
            PackageInclusionReason::All(AllPackageChangeReason::GitRefNotFound {
                from_ref,
                to_ref,
            }) => PackageChangeReason::GitRefNotFound(GitRefNotFound { from_ref, to_ref }),
            PackageInclusionReason::All(AllPackageChangeReason::ScmError { error }) => {
                PackageChangeReason::ScmError(ScmError { error })
            }
            PackageInclusionReason::All(AllPackageChangeReason::ConservativeFallback) => {
                PackageChangeReason::AllPackagesChanged(AllPackagesChanged { empty: false })
            }
            PackageInclusionReason::RootTask { task } => PackageChangeReason::RootTask(RootTask {
                task_name: task.to_string(),
            }),
            PackageInclusionReason::ConservativeRootLockfileChanged => {
                PackageChangeReason::ConservativeRootLockfileChanged(
                    ConservativeRootLockfileChanged { empty: false },
                )
            }
            PackageInclusionReason::LockfileChanged { removed, added } => {
                let removed = removed
                    .into_iter()
                    .map(|package| ExternalPackage::new(self.run.clone(), package))
                    .collect::<Array<_>>();
                let added = added
                    .into_iter()
                    .map(|package| ExternalPackage::new(self.run.clone(), package))
                    .collect::<Array<_>>();
                PackageChangeReason::LockfileChanged(LockfileChanged {
                    empty: false,
                    removed,
                    added,
                })
            }
            PackageInclusionReason::DependencyChanged { dependency } => {
                PackageChangeReason::DependencyChanged(DependencyChanged {
                    dependency_name: dependency.to_string(),
                })
            }
            PackageInclusionReason::DependentChanged { dependent } => {
                PackageChangeReason::DependentChanged(DependentChanged {
                    dependent_name: dependent.to_string(),
                })
            }
            PackageInclusionReason::FileChanged { file } => {
                PackageChangeReason::FileChanged(FileChanged {
                    file_path: file.to_string(),
                })
            }
            PackageInclusionReason::InFilteredDirectory { directory } => {
                PackageChangeReason::InFilteredDirectory(InFilteredDirectory {
                    directory_path: directory.to_string(),
                })
            }
            PackageInclusionReason::IncludedByFilter { filters } => {
                PackageChangeReason::IncludedByFilter(IncludedByFilter { filters })
            }
        }
    }
}

#[derive(Debug, SimpleObject)]
#[graphql(concrete(name = "RepositoryTasks", params(task::RepositoryTask)))]
#[graphql(concrete(name = "Packages", params(Package)))]
#[graphql(concrete(name = "ChangedPackages", params(ChangedPackage)))]
#[graphql(concrete(name = "Files", params(file::File)))]
#[graphql(concrete(name = "ExternalPackages", params(ExternalPackage)))]
#[graphql(concrete(name = "Diagnostics", params(Diagnostic)))]
#[graphql(concrete(name = "Edges", params(Edge)))]
pub struct Array<T: OutputType> {
    items: Vec<T>,
    length: usize,
}

impl<T: ObjectType> From<Vec<T>> for Array<T> {
    fn from(value: Vec<T>) -> Self {
        Self {
            length: value.len(),
            items: value,
        }
    }
}

impl<T: OutputType> Deref for Array<T> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl<T: OutputType> DerefMut for Array<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.items
    }
}

impl<T: OutputType> FromIterator<T> for Array<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let items: Vec<_> = iter.into_iter().collect();
        let length = items.len();
        Self { items, length }
    }
}

#[derive(Enum, Copy, Clone, Eq, PartialEq, Debug)]
enum PackageFields {
    Name,
    TaskName,
    /// A package label (does not include labels on its tasks).
    Tag,
    DirectDependencyCount,
    DirectDependentCount,
    IndirectDependentCount,
    IndirectDependencyCount,
    AllDependentCount,
    AllDependencyCount,
}

#[derive(InputObject)]
struct FieldValuePair {
    field: PackageFields,
    value: Any,
}

/// Predicates are used to filter packages. If you include multiple predicates,
/// they are combined using AND. To combine predicates using OR, use the `or`
/// field.
///
/// For pairs that do not obey type safety, e.g. `NAME` `greater_than` `10`, we
/// default to `false`.
#[derive(InputObject)]
struct PackagePredicate {
    and: Option<Vec<PackagePredicate>>,
    or: Option<Vec<PackagePredicate>>,
    equal: Option<FieldValuePair>,
    not_equal: Option<FieldValuePair>,
    greater_than: Option<FieldValuePair>,
    less_than: Option<FieldValuePair>,
    not: Option<Box<PackagePredicate>>,
    has: Option<FieldValuePair>,
}

impl PackagePredicate {
    fn check_equals(pkg: &Package, field: &PackageFields, value: &Any) -> bool {
        match (field, &value.0) {
            (PackageFields::Name, Value::String(name)) => pkg.get_name().as_ref() == name,
            (PackageFields::DirectDependencyCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else {
                    return false;
                };
                pkg.direct_dependencies_count() == n as usize
            }
            (PackageFields::DirectDependentCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else {
                    return false;
                };
                pkg.direct_dependents_count() == n as usize
            }
            (PackageFields::IndirectDependentCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else {
                    return false;
                };
                pkg.indirect_dependents_count() == n as usize
            }
            (PackageFields::IndirectDependencyCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else {
                    return false;
                };
                pkg.indirect_dependencies_count() == n as usize
            }
            (PackageFields::AllDependentCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else {
                    return false;
                };
                pkg.all_dependents_count() == n as usize
            }
            (PackageFields::AllDependencyCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else {
                    return false;
                };
                pkg.all_dependencies_count() == n as usize
            }
            _ => false,
        }
    }

    fn check_greater_than(pkg: &Package, field: &PackageFields, value: &Any) -> bool {
        match (field, &value.0) {
            (PackageFields::DirectDependencyCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.direct_dependencies_count() > n as usize
            }
            (PackageFields::DirectDependentCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.direct_dependents_count() > n as usize
            }
            (PackageFields::IndirectDependentCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.indirect_dependents_count() > n as usize
            }
            (PackageFields::IndirectDependencyCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.indirect_dependencies_count() > n as usize
            }
            (PackageFields::AllDependentCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.all_dependents_count() > n as usize
            }
            (PackageFields::AllDependencyCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.all_dependencies_count() > n as usize
            }
            _ => false,
        }
    }

    fn check_less_than(pkg: &Package, field: &PackageFields, value: &Any) -> bool {
        match (field, &value.0) {
            (PackageFields::DirectDependencyCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.direct_dependencies_count() < n as usize
            }
            (PackageFields::DirectDependentCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.direct_dependents_count() < n as usize
            }
            (PackageFields::IndirectDependentCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.indirect_dependents_count() < n as usize
            }
            (PackageFields::IndirectDependencyCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.indirect_dependencies_count() < n as usize
            }
            (PackageFields::AllDependentCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.all_dependents_count() < n as usize
            }
            (PackageFields::AllDependencyCount, Value::Number(n)) => {
                let Some(n) = n.as_u64() else { return false };
                pkg.all_dependencies_count() < n as usize
            }
            _ => false,
        }
    }

    fn check_has(pkg: &Package, field: &PackageFields, value: &Any) -> bool {
        match (field, &value.0) {
            (PackageFields::Name, Value::String(name)) => pkg.get_name().as_str() == name,
            (PackageFields::TaskName, Value::String(name)) => pkg.get_task_names().contains(name),
            (PackageFields::Tag, Value::String(tag)) => pkg.get_tags().contains(tag),
            _ => false,
        }
    }

    fn check(&self, pkg: &Package) -> bool {
        let and = self
            .and
            .as_ref()
            .map(|predicates| predicates.iter().all(|p| p.check(pkg)));
        let or = self
            .or
            .as_ref()
            .map(|predicates| predicates.iter().any(|p| p.check(pkg)));
        let equal = self
            .equal
            .as_ref()
            .map(|pair| Self::check_equals(pkg, &pair.field, &pair.value));
        let not_equal = self
            .not_equal
            .as_ref()
            .map(|pair| !Self::check_equals(pkg, &pair.field, &pair.value));
        let greater_than = self
            .greater_than
            .as_ref()
            .map(|pair| Self::check_greater_than(pkg, &pair.field, &pair.value));
        let less_than = self
            .less_than
            .as_ref()
            .map(|pair| Self::check_less_than(pkg, &pair.field, &pair.value));
        let not = self.not.as_ref().map(|predicate| !predicate.check(pkg));
        let has = self
            .has
            .as_ref()
            .map(|pair| Self::check_has(pkg, &pair.field, &pair.value));

        and.into_iter()
            .chain(or)
            .chain(equal)
            .chain(not_equal)
            .chain(greater_than)
            .chain(less_than)
            .chain(not)
            .chain(has)
            .all(|p| p)
    }

    fn name_equals(value: String) -> Self {
        Self {
            and: None,
            or: None,
            equal: Some(FieldValuePair {
                field: PackageFields::Name,
                value: Any(Value::String(value)),
            }),
            not_equal: None,
            greater_than: None,
            less_than: None,
            not: None,
            has: None,
        }
    }

    fn any_of(predicates: Vec<Self>) -> Self {
        Self {
            and: None,
            or: Some(predicates),
            equal: None,
            not_equal: None,
            greater_than: None,
            less_than: None,
            not: None,
            has: None,
        }
    }
}

#[derive(SimpleObject)]
struct GlobalDepsChanged {
    file_path: String,
}

#[derive(SimpleObject)]
struct DefaultGlobalFileChanged {
    file_path: String,
}

#[derive(SimpleObject)]
struct LockfileChangeDetectionFailed {
    /// This is a nothing field
    empty: bool,
}

#[derive(SimpleObject)]
struct LockfileChangedWithoutDetails {
    /// This is a nothing field
    empty: bool,
}

#[derive(SimpleObject)]
struct RootInternalDepChanged {
    root_internal_dep: String,
}

#[derive(SimpleObject)]
struct NonPackageFileChanged {
    file: String,
}

#[derive(SimpleObject)]
struct GitRefNotFound {
    from_ref: Option<String>,
    to_ref: Option<String>,
}

#[derive(SimpleObject)]
struct ScmError {
    error: String,
}

#[derive(SimpleObject)]
struct AllPackagesChanged {
    /// This is a nothing field
    empty: bool,
}

#[derive(SimpleObject)]
struct IncludedByFilter {
    filters: Vec<String>,
}

#[derive(SimpleObject)]
struct RootTask {
    task_name: String,
}

#[derive(SimpleObject)]
struct ConservativeRootLockfileChanged {
    /// This is a nothing field
    empty: bool,
}

#[derive(SimpleObject)]
struct LockfileChanged {
    /// This is a nothing field
    empty: bool,
    removed: Array<ExternalPackage>,
    added: Array<ExternalPackage>,
}

#[derive(SimpleObject)]
struct DependencyChanged {
    dependency_name: String,
}

#[derive(SimpleObject)]
struct DependentChanged {
    dependent_name: String,
}

#[derive(SimpleObject)]
struct FileChanged {
    file_path: String,
}

#[derive(SimpleObject)]
struct InFilteredDirectory {
    directory_path: String,
}

#[derive(Union)]
enum PackageChangeReason {
    GlobalDepsChanged(GlobalDepsChanged),
    DefaultGlobalFileChanged(DefaultGlobalFileChanged),
    LockfileChangeDetectionFailed(LockfileChangeDetectionFailed),
    LockfileChangedWithoutDetails(LockfileChangedWithoutDetails),
    RootInternalDepChanged(RootInternalDepChanged),
    NonPackageFileChanged(NonPackageFileChanged),
    GitRefNotFound(GitRefNotFound),
    ScmError(ScmError),
    AllPackagesChanged(AllPackagesChanged),
    IncludedByFilter(IncludedByFilter),
    RootTask(RootTask),
    ConservativeRootLockfileChanged(ConservativeRootLockfileChanged),
    LockfileChanged(LockfileChanged),
    DependencyChanged(DependencyChanged),
    DependentChanged(DependentChanged),
    FileChanged(FileChanged),
    InFilteredDirectory(InFilteredDirectory),
}

/// Collapse task owners without changing the ChangedPackage reason union. The
/// lexicographically first affected task in each package supplies its reason,
/// independent of the raw calculator's hash-map iteration order.
fn project_affected_task_packages(
    mut tasks: Vec<affected_tasks::AffectedTask>,
    legacy_packages: &HashMap<PackageName, PackageInclusionReason>,
    convert_reason: impl Fn(PackageInclusionReason) -> PackageChangeReason,
) -> HashMap<PackageName, PackageChangeReason> {
    use affected_tasks::TaskChangeReason;

    let global_reason = legacy_packages
        .values()
        .find(|reason| matches!(reason, PackageInclusionReason::All(_)));
    tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    let mut packages = HashMap::new();
    for task in tasks {
        let package = PackageName::from(task.task_id.package.as_str());
        let root_dependency_reason = legacy_packages.get(&package).filter(|reason| {
            matches!(
                reason,
                PackageInclusionReason::RootInternalDepChanged { .. }
            )
        });
        packages
            .entry(package)
            .or_insert_with(|| match task.reason {
                TaskChangeReason::FileChanged { file_path } => {
                    PackageChangeReason::FileChanged(FileChanged { file_path })
                }
                TaskChangeReason::DependencyTaskChanged { package_name, .. } => {
                    PackageChangeReason::DependencyChanged(DependencyChanged {
                        dependency_name: package_name,
                    })
                }
                TaskChangeReason::PackageDependencyChanged { package_name } => {
                    // This seeds the owner's own tasks from a lockfile change,
                    // not from a dependency on itself. Retain added/removed
                    // external packages (or the conservative lockfile reason).
                    legacy_packages
                        .get(&PackageName::from(package_name))
                        .cloned()
                        .map(&convert_reason)
                        .unwrap_or_else(|| {
                            PackageChangeReason::AllPackagesChanged(AllPackagesChanged {
                                empty: false,
                            })
                        })
                }
                TaskChangeReason::GlobalFileChanged { file_path } => {
                    PackageChangeReason::DefaultGlobalFileChanged(DefaultGlobalFileChanged {
                        file_path,
                    })
                }
                TaskChangeReason::GlobalDepsChanged { file_path } => {
                    PackageChangeReason::GlobalDepsChanged(GlobalDepsChanged { file_path })
                }
                TaskChangeReason::AllTasksChanged { .. } => {
                    // The raw calculator uses a description for global changes.
                    // Keep the original structured reason, even for task owners
                    // absent from the legacy package map. With no global reason,
                    // this is the input matcher's conservative fallback.
                    global_reason
                        .or(root_dependency_reason)
                        .cloned()
                        .map(&convert_reason)
                        .unwrap_or_else(|| {
                            PackageChangeReason::AllPackagesChanged(AllPackagesChanged {
                                empty: false,
                            })
                        })
                }
            });
    }
    packages
}

#[derive(SimpleObject)]
struct ChangedPackage {
    reason: PackageChangeReason,
    #[graphql(flatten)]
    package: Package,
}

#[derive(SimpleObject)]
struct TaskFileChanged {
    file_path: String,
}

#[derive(SimpleObject)]
struct TaskDependencyTaskChanged {
    task_name: String,
    package_name: String,
}

#[derive(SimpleObject)]
struct TaskGlobalFileChanged {
    file_path: String,
}

#[derive(SimpleObject)]
struct TaskGlobalDepsChanged {
    file_path: String,
}

#[derive(SimpleObject)]
struct TaskAllChanged {
    description: String,
}

#[derive(SimpleObject)]
struct TaskPackageDependencyChanged {
    package_name: String,
}

#[derive(Union)]
#[allow(clippy::enum_variant_names)]
enum TaskChangeReason {
    TaskFileChanged(TaskFileChanged),
    TaskDependencyTaskChanged(TaskDependencyTaskChanged),
    TaskPackageDependencyChanged(TaskPackageDependencyChanged),
    TaskGlobalFileChanged(TaskGlobalFileChanged),
    TaskGlobalDepsChanged(TaskGlobalDepsChanged),
    TaskAllChanged(TaskAllChanged),
}

#[derive(SimpleObject)]
struct ChangedTask {
    reason: TaskChangeReason,
    #[graphql(flatten)]
    task: task::RepositoryTask,
}

#[derive(SimpleObject)]
#[graphql(complex)]
struct ChangedTasks {
    items: Vec<ChangedTask>,
    length: usize,
}

#[ComplexObject]
impl ChangedTasks {
    /// The collection and all its transitive dependencies, with each task once.
    /// Includes non-executable task nodes and sorts by package name, then task
    /// name. The optional filter applies after expansion and does not prune
    /// traversal through non-matching tasks.
    async fn with_dependencies(
        &self,
        filter: Option<task::TaskPredicate>,
    ) -> Result<Array<task::RepositoryTask>, Error> {
        expand_tasks(self.items.iter().map(|item| &item.task), filter)
    }
}

fn expand_tasks<'a>(
    mut roots: impl Iterator<Item = &'a task::RepositoryTask>,
    filter: Option<task::TaskPredicate>,
) -> Result<Array<task::RepositoryTask>, Error> {
    let Some(first) = roots.next() else {
        return Ok(Vec::new().into());
    };
    let run = first.package.run();
    let mut ids: HashSet<_> = std::iter::once(first)
        .chain(roots)
        .map(task::RepositoryTask::task_id)
        .collect();
    ids.extend(run.collect_task_dependencies(&ids));
    select_tasks(run, ids.into_iter().collect(), filter)
}

fn select_tasks(
    run: &Arc<dyn QueryRun>,
    mut ids: Vec<QueryTaskId>,
    filter: Option<task::TaskPredicate>,
) -> Result<Array<task::RepositoryTask>, Error> {
    ids.sort_unstable();
    let mut tasks = Vec::new();
    for id in ids {
        let task = task::RepositoryTask::new(&id, run)?;
        if filter
            .as_ref()
            .is_none_or(|predicate| predicate.check(&task))
        {
            tasks.push(task);
        }
    }
    Ok(tasks.into())
}

#[derive(SimpleObject)]
#[graphql(complex)]
struct TaskSelection {
    items: Vec<task::RepositoryTask>,
    length: usize,
}

#[ComplexObject]
impl TaskSelection {
    /// Include all prerequisites once, then apply the optional filter.
    async fn with_dependencies(
        &self,
        filter: Option<task::TaskPredicate>,
    ) -> Result<Array<task::RepositoryTask>, Error> {
        expand_tasks(self.items.iter(), filter)
    }

    /// All dependency paths from the selected tasks to matching targets,
    /// including both endpoints. Direct dependencies stay inside this
    /// subgraph.
    async fn paths_to(
        &self,
        filter: task::TaskPredicate,
    ) -> Result<Array<task::RepositoryTask>, Error> {
        let Some(first) = self.items.first() else {
            return Ok(Vec::new().into());
        };
        let reachable = expand_tasks(self.items.iter(), None)?;
        let mut ids: HashSet<_> = reachable
            .iter()
            .filter(|task| filter.check(task))
            .map(task::RepositoryTask::task_id)
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new().into());
        }
        ids.extend(first.package.run().collect_task_dependents(&ids));
        let mut paths = reachable.items;
        paths.retain(|task| ids.contains(&task.task_id()));
        let path_ids = Arc::new(paths.iter().map(task::RepositoryTask::task_id).collect());
        for task in &mut paths {
            task.path_ids = Some(Arc::clone(&path_ids));
        }
        Ok(paths.into())
    }
}

fn resolve_file_path(
    repo_root: &AbsoluteSystemPath,
    path: String,
) -> Result<AbsoluteSystemPathBuf, Error> {
    let abs_path = AbsoluteSystemPathBuf::from_unknown(repo_root, path);

    confine_file_path(repo_root, abs_path)
}

pub(crate) fn confine_file_path(
    repo_root: &AbsoluteSystemPath,
    abs_path: AbsoluteSystemPathBuf,
) -> Result<AbsoluteSystemPathBuf, Error> {
    if !abs_path.exists() {
        return Err(Error::FileNotFound(abs_path.to_string()));
    }

    let real_repo_root = repo_root.to_realpath()?;
    let real_path = abs_path.to_realpath()?;

    if !real_repo_root.contains(&real_path) {
        return Err(Error::FileOutsideRepository(abs_path.to_string()));
    }

    Ok(real_path)
}

impl RepositoryQuery {
    fn affected_packages_result(
        &self,
        base: Option<String>,
        head: Option<String>,
        filter: Option<PackagePredicate>,
    ) -> Result<Array<ChangedPackage>, Error> {
        let affected_packages = if self
            .run
            .workspace()
            .root_turbo_json()
            .future_flags
            .affected_using_task_inputs
        {
            // Project raw affectedness, not the affectedTasks resolver's scheduled
            // tasks: unchanged prerequisites are not affected packages. Keep the
            // QueryRun method legacy, since the raw calculator calls it itself.
            let legacy_packages = self
                .run
                .calculate_affected_packages(base.clone(), head.clone())?;
            let tasks = affected_tasks::calculate_affected_tasks_with_packages(
                &self.run,
                base,
                head,
                &legacy_packages,
            )?;
            project_affected_task_packages(tasks, &legacy_packages, |reason| {
                self.convert_change_reason(reason)
            })
        } else {
            self.run
                .calculate_affected_packages(base, head)?
                .into_iter()
                .map(|(package, reason)| (package, self.convert_change_reason(reason)))
                .collect()
        };
        let mut packages = affected_packages
            .into_iter()
            .filter(|(package, _)| {
                package != &PackageName::Root
                    || self
                        .run
                        .workspace()
                        .pkg_dep_graph()
                        .package_view(package)
                        .is_some()
            })
            .map(|(package, reason)| {
                Ok(ChangedPackage {
                    package: Package::new(self.run.clone(), package)?,
                    reason,
                })
            })
            .filter(|package: &Result<ChangedPackage, Error>| {
                let Ok(package) = package.as_ref() else {
                    return true;
                };
                filter.as_ref().is_none_or(|f| f.check(&package.package))
            })
            .collect::<Result<Array<_>, _>>()?;

        packages.sort_by(|a, b| a.package.get_name().cmp(b.package.get_name()));
        Ok(packages)
    }

    fn affected_tasks_result(
        &self,
        base: Option<String>,
        head: Option<String>,
        tasks: Option<Vec<String>>,
        filter: Option<PackagePredicate>,
        task_filter: Option<task::TaskPredicate>,
    ) -> Result<ChangedTasks, Error> {
        let task_level_results =
            affected_tasks::calculate_affected_tasks(&self.run, base.clone(), head.clone())?;
        let mut reasons: HashMap<_, _> = task_level_results
            .into_iter()
            .map(|affected| (affected.task_id, affected.reason))
            .collect();
        let task_level_affected = self
            .run
            .workspace()
            .root_turbo_json()
            .future_flags
            .affected_using_task_inputs
            || self
                .run
                .workspace()
                .root_turbo_json()
                .future_flags
                .filter_using_tasks;
        // A native aggregate is an alternative to running its children, not
        // another job. When selecting a group by tag, keep just its affected
        // children. Otherwise package fallback or dependency expansion would
        // schedule every sibling again. Explicit requests and prerequisites
        // of other jobs still expand the full aggregate.
        let mut omit = HashSet::new();
        if tasks.as_ref().is_none_or(Vec::is_empty)
            && let Some(predicate) = &task_filter
        {
            for id in reasons.keys() {
                if !matches!(
                    self.run
                        .task_definition(id)
                        .and_then(|def| def.command.as_ref()),
                    Some(turborepo_types::TaskCommandOverride::Aggregate)
                ) {
                    continue;
                }
                let children = self.run.task_dependencies(id);
                if children.iter().any(|child| reasons.contains_key(child))
                    && children.iter().any(|child| !reasons.contains_key(child))
                    && children.iter().all(|child| {
                        task::RepositoryTask::new(child, &self.run)
                            .is_ok_and(|task| predicate.check(&task))
                    })
                {
                    omit.insert(id.clone());
                    omit.extend(
                        children
                            .into_iter()
                            .filter(|child| !reasons.contains_key(child)),
                    );
                }
            }
        }
        if !task_level_affected {
            let affected_packages: HashSet<_> = self
                .run
                .calculate_affected_packages(base, head)?
                .into_keys()
                .collect();
            for task_id in self.run.task_ids().into_iter().filter(|task_id| {
                affected_packages.contains(&PackageName::from(task_id.package.as_str()))
            }) {
                reasons.entry(task_id).or_insert_with(|| {
                    affected_tasks::TaskChangeReason::AllTasksChanged {
                        description: "package is affected".to_string(),
                    }
                });
            }
        }

        let selected: HashSet<_> = reasons
            .keys()
            .filter(|task_id| !omit.contains(*task_id))
            .filter(|task_id| {
                tasks.as_ref().is_none_or(|names| {
                    names.is_empty()
                        || names
                            .iter()
                            .any(|name| name == &task_id.task || name == &task_id.full_name())
                })
            })
            .filter_map(|task_id| {
                let task = task::RepositoryTask::new(task_id, &self.run).ok()?;
                (filter
                    .as_ref()
                    .is_none_or(|predicate| predicate.check(&task.package))
                    && task_filter
                        .as_ref()
                        .is_none_or(|predicate| predicate.check(&task)))
                .then(|| task_id.clone())
            })
            .collect();

        let mut scheduled = selected.clone();
        scheduled.extend(self.run.collect_task_dependencies(&selected));

        let mut changed_tasks: Vec<ChangedTask> = scheduled
            .into_iter()
            .map(|task_id| {
                let task = task::RepositoryTask::new(&task_id, &self.run).map_err(|error| {
                    tracing::error!(?error, task = %task_id, "failed to represent affected task");
                    Error::AffectedTasks
                });
                let reason = reasons.remove(&task_id).unwrap_or_else(|| {
                    affected_tasks::TaskChangeReason::AllTasksChanged {
                        description: "required by an affected task".to_string(),
                    }
                });
                task.map(|task| ChangedTask {
                    reason: convert_task_change_reason(reason),
                    task,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?
            .into_iter()
            .filter(|changed| changed.task.participates_in_run())
            .collect();

        changed_tasks.sort_by(|a, b| {
            a.task
                .package
                .get_name()
                .cmp(b.task.package.get_name())
                .then_with(|| a.task.name.cmp(&b.task.name))
        });
        Ok(ChangedTasks {
            length: changed_tasks.len(),
            items: changed_tasks,
        })
    }

    fn packages_result(&self, filter: Option<PackagePredicate>) -> Result<Array<Package>, Error> {
        let Some(filter) = filter else {
            let mut packages = self
                .run
                .workspace()
                .pkg_dep_graph()
                .package_scope_directories()
                .map(|(name, _)| Package::new(self.run.clone(), name))
                .collect::<Result<Array<_>, _>>()?;
            packages.sort_by(|a, b| a.get_name().cmp(b.get_name()));
            return Ok(packages);
        };

        let mut packages = self
            .run
            .workspace()
            .pkg_dep_graph()
            .package_scope_directories()
            .map(|(name, _)| Package::new(self.run.clone(), name))
            .filter(|pkg| pkg.as_ref().is_ok_and(|pkg| filter.check(pkg)))
            .collect::<Result<Array<_>, _>>()?;
        packages.sort_by(|a, b| a.get_name().cmp(b.get_name()));

        Ok(packages)
    }
}

#[Object]
impl RepositoryQuery {
    async fn affected_packages(
        &self,
        base: Option<String>,
        head: Option<String>,
        filter: Option<PackagePredicate>,
    ) -> Result<Array<ChangedPackage>, Error> {
        self.affected_packages_result(base, head, filter)
    }

    /// Select resolved task graph nodes across all packages, including
    /// scriptless tasks.
    async fn tasks(&self, filter: Option<task::TaskPredicate>) -> Result<TaskSelection, Error> {
        let tasks = select_tasks(&self.run, self.run.task_ids(), filter)?;
        Ok(TaskSelection {
            items: tasks.items,
            length: tasks.length,
        })
    }

    /// Gets a list of tasks that are affected by changes between two git refs.
    ///
    /// Unlike `affectedPackages` which operates at the package level,
    /// `affectedTasks` checks each task's specific `inputs` configuration
    /// against the changed files and walks the task dependency graph.
    /// A task is only reported as affected if its inputs actually changed,
    /// or if an upstream task dependency is affected.
    ///
    /// Use the `tasks` parameter to filter to specific task names (e.g.
    /// `["test", "typecheck"]`). Use `filter` to filter by package (same
    /// predicates as `affectedPackages`). `taskFilter` applies task predicates,
    /// with TAG matching either task or package labels. All provided filters
    /// intersect when selecting affected tasks, before adding prerequisites;
    /// required prerequisites need not match the filters.
    async fn affected_tasks(
        &self,
        base: Option<String>,
        head: Option<String>,
        #[graphql(desc = "Filter to specific task names (e.g. [\"test\", \"typecheck\"])")]
        tasks: Option<Vec<String>>,
        filter: Option<PackagePredicate>,
        #[graphql(
            desc = "Task predicates applied before prerequisite expansion. TAG matches task or \
                    package labels."
        )]
        task_filter: Option<task::TaskPredicate>,
    ) -> Result<ChangedTasks, Error> {
        self.affected_tasks_result(base, head, tasks, filter, task_filter)
    }

    /// Configured global environment patterns, without expanding names or
    /// values.
    async fn global_environment(&self) -> task::Environment {
        let config = self.run.workspace().root_turbo_json();
        task::Environment {
            env: config.global_env.clone(),
            pass_through_env: config.global_pass_through_env.clone().unwrap_or_default(),
        }
    }

    /// Gets a single package by name
    async fn package(&self, name: String) -> Result<Package, Error> {
        let name = PackageName::from(name);
        Package::new(self.run.clone(), name)
    }

    async fn version(&self) -> &'static str {
        self.run.workspace().version()
    }

    /// Check boundaries for all packages.
    async fn boundaries(&self) -> Result<Array<Diagnostic>, Error> {
        match self.run.check_boundaries(false).await {
            Ok(diagnostics) => Ok(diagnostics
                .into_iter()
                .map(Diagnostic::from)
                .sorted_by(|a, b| {
                    a.message
                        .cmp(&b.message)
                        .then_with(|| a.import.cmp(&b.import))
                })
                .collect()),
            Err(err) => Err(err),
        }
    }

    async fn package_graph(
        &self,
        center: Option<String>,
        filter: Option<PackagePredicate>,
    ) -> PackageGraph {
        PackageGraph::new(self.run.clone(), center, filter)
    }

    async fn file(&self, path: String) -> Result<file::File, Error> {
        let abs_path = resolve_file_path(self.run.workspace().repo_root(), path)?;

        file::File::new(self.run.clone(), abs_path)
    }

    /// Gets a list of packages that match the given filter
    async fn packages(&self, filter: Option<PackagePredicate>) -> Result<Array<Package>, Error> {
        self.packages_result(filter)
    }

    async fn external_dependencies(&self) -> Result<Array<ExternalPackage>, Error> {
        let mut packages = self
            .run
            .workspace()
            .pkg_dep_graph()
            .external_package_identities()
            .iter()
            .cloned()
            .map(|identity| ExternalPackage::from_identity(self.run.clone(), identity))
            .collect::<Array<_>>();
        packages.sort_by_key(|pkg| pkg.human_name());
        Ok(packages)
    }
}

fn convert_task_change_reason(reason: affected_tasks::TaskChangeReason) -> TaskChangeReason {
    match reason {
        affected_tasks::TaskChangeReason::FileChanged { file_path } => {
            TaskChangeReason::TaskFileChanged(TaskFileChanged { file_path })
        }
        affected_tasks::TaskChangeReason::DependencyTaskChanged {
            task_name,
            package_name,
        } => TaskChangeReason::TaskDependencyTaskChanged(TaskDependencyTaskChanged {
            task_name,
            package_name,
        }),
        affected_tasks::TaskChangeReason::PackageDependencyChanged { package_name } => {
            TaskChangeReason::TaskPackageDependencyChanged(TaskPackageDependencyChanged {
                package_name,
            })
        }
        affected_tasks::TaskChangeReason::GlobalFileChanged { file_path } => {
            TaskChangeReason::TaskGlobalFileChanged(TaskGlobalFileChanged { file_path })
        }
        affected_tasks::TaskChangeReason::GlobalDepsChanged { file_path } => {
            TaskChangeReason::TaskGlobalDepsChanged(TaskGlobalDepsChanged { file_path })
        }
        affected_tasks::TaskChangeReason::AllTasksChanged { description } => {
            TaskChangeReason::TaskAllChanged(TaskAllChanged { description })
        }
    }
}

pub async fn graphiql() -> impl IntoResponse {
    // GraphiQLSource always rendered the same HTML for this fixed version and
    // endpoint; embedding that output avoids compiling its template per request.
    response::Html(include_str!("query_ide.html"))
}

pub async fn run_query_server(run: Arc<dyn QueryRun>, signal: SignalHandler) -> Result<(), Error> {
    let subscriber = signal.subscribe().ok_or(Error::NoSignalHandler)?;
    turborepo_stdio::stdoutln!("GraphiQL IDE: http://localhost:8000");
    webbrowser::open("http://localhost:8000").map_err(|source| Error::Server {
        operation: "open_browser",
        source,
    })?;
    select! {
        biased;
        _ = subscriber.listen() => {
            turborepo_stdio::stdoutln!("Shutting down GraphQL server");
            return Ok(());
        }
        result = server::run_server(run) => {
            result.map_err(|source| Error::Server {
                operation: "run_server",
                source,
            })?;
        }
    }

    Ok(())
}

#[derive(SimpleObject, Debug, Default)]
pub struct Diagnostic {
    pub message: String,
    pub reason: Option<String>,
    pub path: Option<String>,
    pub import: Option<String>,
    pub start: Option<usize>,
    pub end: Option<usize>,
}

pub async fn execute_query(
    run: Arc<dyn QueryRun>,
    query: &str,
    variables_json: Option<&str>,
) -> Result<QueryResult, Error> {
    let schema = Schema::new(RepositoryQuery::new(run), EmptyMutation, EmptySubscription);

    let variables: Variables = variables_json
        .map(serde_json::from_str)
        .transpose()
        .map_err(Error::Serde)?
        .unwrap_or_default();

    let request = Request::new(query).variables(variables);
    let result = schema.execute(request).await;

    query_result_from_response(result)
}

fn query_result_from_response(response: Response) -> Result<QueryResult, Error> {
    let result_json = serde_json::to_string_pretty(&response).map_err(Error::Serde)?;

    let errors = response
        .errors
        .into_iter()
        .filter_map(|e| {
            let loc = e.locations.first()?;
            Some(QueryErrorLocation {
                message: e.message,
                line: loc.line,
                column: loc.column,
            })
        })
        .collect();

    Ok(QueryResult {
        result_json,
        errors,
    })
}

fn package_name_filter(packages: &[String]) -> Option<PackagePredicate> {
    match packages {
        [] => None,
        [package] => Some(PackagePredicate::name_equals(package.clone())),
        packages => Some(PackagePredicate::any_of(
            packages
                .iter()
                .cloned()
                .map(PackagePredicate::name_equals)
                .collect(),
        )),
    }
}

fn query_result_from_error(field: &str, error: &Error) -> Result<QueryResult, Error> {
    let server_error = ServerError::new(error.to_string(), Some(Pos { line: 1, column: 3 }))
        .with_path(vec![PathSegment::Field(field.to_string())]);
    query_result_from_response(Response::from_errors(vec![server_error]))
}

fn package_change_reason_typename(reason: &PackageChangeReason) -> String {
    let name = match reason {
        PackageChangeReason::GlobalDepsChanged(_) => <GlobalDepsChanged as OutputType>::type_name(),
        PackageChangeReason::DefaultGlobalFileChanged(_) => {
            <DefaultGlobalFileChanged as OutputType>::type_name()
        }
        PackageChangeReason::LockfileChangeDetectionFailed(_) => {
            <LockfileChangeDetectionFailed as OutputType>::type_name()
        }
        PackageChangeReason::LockfileChangedWithoutDetails(_) => {
            <LockfileChangedWithoutDetails as OutputType>::type_name()
        }
        PackageChangeReason::RootInternalDepChanged(_) => {
            <RootInternalDepChanged as OutputType>::type_name()
        }
        PackageChangeReason::NonPackageFileChanged(_) => {
            <NonPackageFileChanged as OutputType>::type_name()
        }
        PackageChangeReason::GitRefNotFound(_) => <GitRefNotFound as OutputType>::type_name(),
        PackageChangeReason::ScmError(_) => <ScmError as OutputType>::type_name(),
        PackageChangeReason::AllPackagesChanged(_) => {
            <AllPackagesChanged as OutputType>::type_name()
        }
        PackageChangeReason::IncludedByFilter(_) => <IncludedByFilter as OutputType>::type_name(),
        PackageChangeReason::RootTask(_) => <RootTask as OutputType>::type_name(),
        PackageChangeReason::ConservativeRootLockfileChanged(_) => {
            <ConservativeRootLockfileChanged as OutputType>::type_name()
        }
        PackageChangeReason::LockfileChanged(_) => <LockfileChanged as OutputType>::type_name(),
        PackageChangeReason::DependencyChanged(_) => <DependencyChanged as OutputType>::type_name(),
        PackageChangeReason::DependentChanged(_) => <DependentChanged as OutputType>::type_name(),
        PackageChangeReason::FileChanged(_) => <FileChanged as OutputType>::type_name(),
        PackageChangeReason::InFilteredDirectory(_) => {
            <InFilteredDirectory as OutputType>::type_name()
        }
    };
    name.into_owned()
}

fn task_change_reason_typename(reason: &TaskChangeReason) -> String {
    let name = match reason {
        TaskChangeReason::TaskFileChanged(_) => <TaskFileChanged as OutputType>::type_name(),
        TaskChangeReason::TaskDependencyTaskChanged(_) => {
            <TaskDependencyTaskChanged as OutputType>::type_name()
        }
        TaskChangeReason::TaskPackageDependencyChanged(_) => {
            <TaskPackageDependencyChanged as OutputType>::type_name()
        }
        TaskChangeReason::TaskGlobalFileChanged(_) => {
            <TaskGlobalFileChanged as OutputType>::type_name()
        }
        TaskChangeReason::TaskGlobalDepsChanged(_) => {
            <TaskGlobalDepsChanged as OutputType>::type_name()
        }
        TaskChangeReason::TaskAllChanged(_) => <TaskAllChanged as OutputType>::type_name(),
    };
    name.into_owned()
}

fn affected_packages_response(packages: &Array<ChangedPackage>) -> Result<Response, Error> {
    let items = packages
        .iter()
        .map(|changed| {
            let path = changed.package.path_string()?;
            Ok(value!({
                "name": changed.package.get_name().to_string(),
                "path": path,
                "reason": { "__typename": package_change_reason_typename(&changed.reason) }
            }))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(Response::new(value!({
        "affectedPackages": {
            "items": items,
            "length": packages.len()
        }
    })))
}

fn affected_tasks_response(changed_tasks: &ChangedTasks) -> Response {
    let items = changed_tasks
        .items
        .iter()
        .map(|changed| {
            value!({
                "name": changed.task.name.as_str(),
                "fullName": changed.task.full_name_string(),
                "package": { "name": changed.task.package.get_name().to_string() },
                "reason": { "__typename": task_change_reason_typename(&changed.reason) }
            })
        })
        .collect::<Vec<_>>();
    Response::new(value!({
        "affectedTasks": {
            "items": items,
            "length": changed_tasks.length
        }
    }))
}

/// Answers `turbo query affected --packages` from a resolved run without a
/// GraphQL document, returning the response shape the schema produces.
pub fn execute_affected_packages(
    run: Arc<dyn QueryRun>,
    request: AffectedQueryRequest,
) -> Result<QueryResult, Error> {
    let query = RepositoryQuery::new(run);
    let filter = package_name_filter(&request.packages);
    match query.affected_packages_result(request.base, request.head, filter) {
        Ok(packages) => query_result_from_response(affected_packages_response(&packages)?),
        Err(error) => query_result_from_error("affectedPackages", &error),
    }
}

/// Answers `turbo query affected` tasks from a resolved run without a GraphQL
/// document, returning the response shape the schema produces.
pub fn execute_affected_tasks(
    run: Arc<dyn QueryRun>,
    request: AffectedQueryRequest,
) -> Result<QueryResult, Error> {
    let query = RepositoryQuery::new(run);
    let filter = package_name_filter(&request.packages);
    let tasks = (!request.tasks.is_empty()).then_some(request.tasks);
    match query.affected_tasks_result(request.base, request.head, tasks, filter, None) {
        Ok(changed_tasks) => query_result_from_response(affected_tasks_response(&changed_tasks)),
        Err(error) => query_result_from_error("affectedTasks", &error),
    }
}

/// Lists every queryable package for `turbo ls`, sorted by package name.
pub fn list_packages(run: Arc<dyn QueryRun>) -> Result<Vec<QueryPackage>, Error> {
    let query = RepositoryQuery::new(run);
    query
        .packages_result(None)?
        .iter()
        .map(|package| {
            Ok(QueryPackage {
                name: package.get_name().to_string(),
                path: package.path_string()?,
            })
        })
        .collect()
}

/// Returns task and relationship details for each named package, in order.
pub fn package_details(
    run: Arc<dyn QueryRun>,
    packages: Vec<String>,
) -> Result<Vec<QueryPackageDetail>, Error> {
    packages
        .into_iter()
        .map(|package| {
            let package = Package::new(run.clone(), PackageName::from(package.as_str()))?;
            let tasks = package
                .task_nodes(None)
                .iter()
                .map(|task| QueryPackageTask {
                    name: task.name.clone(),
                    command: task.resolved_command(),
                })
                .collect();
            let all_dependencies = package
                .all_dependency_nodes()
                .iter()
                .map(|dependency| dependency.get_name().to_string())
                .collect();
            let all_dependents = package
                .all_dependent_nodes()
                .iter()
                .map(|dependent| dependent.get_name().to_string())
                .collect();
            Ok(QueryPackageDetail {
                name: package.get_name().to_string(),
                path: package.path_string()?,
                tasks,
                all_dependencies,
                all_dependents,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use turbopath::AbsoluteSystemPath;

    use super::{Error, resolve_file_path};

    #[test]
    fn affected_package_projection_chooses_first_task_reason_regardless_of_order() {
        use super::{
            PackageChangeReason, PackageName, QueryTaskId,
            affected_tasks::{AffectedTask, TaskChangeReason},
            project_affected_task_packages,
        };

        for reverse in [false, true] {
            let mut tasks = vec![
                AffectedTask {
                    task_id: QueryTaskId::new("app", "build"),
                    reason: TaskChangeReason::DependencyTaskChanged {
                        package_name: "lib".to_string(),
                        task_name: "build".to_string(),
                    },
                },
                AffectedTask {
                    task_id: QueryTaskId::new("app", "test"),
                    reason: TaskChangeReason::FileChanged {
                        file_path: "app/test.ts".to_string(),
                    },
                },
            ];
            if reverse {
                tasks.reverse();
            }
            let packages = project_affected_task_packages(tasks, &Default::default(), |_| {
                unreachable!("task dependency reasons do not use legacy package reasons")
            });
            assert_eq!(packages.len(), 1);
            assert!(matches!(
                packages.get(&PackageName::from("app")),
                Some(PackageChangeReason::DependencyChanged(reason))
                    if reason.dependency_name == "lib"
            ));
        }
    }

    #[test]
    fn resolve_file_path_allows_repo_relative_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let file = tmp.path().join("package.json");
        fs::write(&file, "{}").unwrap();

        let resolved = resolve_file_path(root, "package.json".to_string()).unwrap();
        let expected = AbsoluteSystemPath::from_std_path(&file)
            .unwrap()
            .to_realpath()
            .unwrap();

        assert_eq!(resolved, expected);
    }

    #[test]
    fn resolve_file_path_rejects_absolute_files_outside_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let outside_file = outside.path().join("secret.txt");
        fs::write(&outside_file, "secret").unwrap();

        let err = resolve_file_path(root, outside_file.to_string_lossy().to_string()).unwrap_err();

        assert!(matches!(err, Error::FileOutsideRepository(_)));
    }

    #[test]
    fn resolve_file_path_rejects_relative_traversal_outside_repo() {
        let parent = tempfile::tempdir().unwrap();
        let repo = parent.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let outside_file = parent.path().join("secret.txt");
        fs::write(&outside_file, "secret").unwrap();
        let root = AbsoluteSystemPath::from_std_path(&repo).unwrap();

        let err = resolve_file_path(root, "../secret.txt".to_string()).unwrap_err();

        assert!(matches!(err, Error::FileOutsideRepository(_)));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_file_path_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let outside_file = outside.path().join("secret.txt");
        let link = tmp.path().join("link.txt");
        fs::write(&outside_file, "secret").unwrap();
        symlink(&outside_file, &link).unwrap();

        let err = resolve_file_path(root, "link.txt".to_string()).unwrap_err();

        assert!(matches!(err, Error::FileOutsideRepository(_)));
    }
}
