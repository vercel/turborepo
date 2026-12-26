//! A command for outputting info about packages and tasks in a turborepo.
//!
//! Both `turbo ls` and `turbo query ls` are backed by this module. Data
//! retrieval is done through the query server (GraphQL execution), keeping
//! the ls command in sync with `turbo query` semantics.

use std::{
    fmt::Write as _,
    io::{self, Write},
    sync::Arc,
};

use miette::Diagnostic;
use serde::Serialize;
use thiserror::Error;
use turborepo_query::affected_query::escape_graphql_string;
use turborepo_query_api::{QueryRun, QueryServer};
use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_run::builder::RunBuilder;
use turborepo_style::{BOLD, BOLD_GREEN, ColorConfig, GREY, color, cwrite, cwriteln};
use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::{
    cli::{self, CliCommand, OutputFormat},
    commands::RunCtx,
};

#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error("Package `{package}` not found.")]
    PackageNotFound { package: String },
    #[error("Query returned errors")]
    QueryError,
}

// GraphQL query: list all packages with name and path
const PACKAGES_QUERY: &str = "{ packages { items { name path } length } }";

const PACKAGE_DETAIL_FIELDS: &str = "name path tasks { items { name command } length } \
                                     allDependencies { items { name } length } allDependents { \
                                     items { name } length }";

fn package_details_query(packages: &[String]) -> String {
    let mut query = String::from("{");
    for (index, package) in packages.iter().enumerate() {
        let escaped = escape_graphql_string(package);
        let _ = write!(
            query,
            r#" package{index}: package(name: "{escaped}") {{ {PACKAGE_DETAIL_FIELDS} }}"#
        );
    }
    query.push_str(" }");
    query
}

/// Map a user argument to graph identities. A bare name expands to every
/// toolchain's package of that name, JavaScript not preferred; a qualified
/// label selects one. Unknown arguments pass through unchanged so the
/// existing not-found diagnostic reports them.
fn resolve_package_arg(graph: &PackageGraph, arg: &str) -> Vec<String> {
    let matches = graph.resolve_package_selector(arg);
    if matches.is_empty() {
        return vec![arg.to_string()];
    }
    matches
        .iter()
        .map(|package| package.as_str().to_string())
        .collect()
}

#[derive(Serialize)]
struct ItemsWithCount<T> {
    count: usize,
    items: Vec<T>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryDetailsDisplay {
    package_manager: String,
    packages: ItemsWithCount<PackageDetailDisplay>,
}

#[derive(Serialize)]
struct PackageDetailDisplay {
    name: String,
    path: String,
}

#[derive(Clone, Serialize)]
struct PackageTask {
    name: String,
    command: String,
}

#[derive(Serialize)]
struct PackageDetailsDisplay {
    name: String,
    path: String,
    tasks: ItemsWithCount<PackageTask>,
    dependencies: Vec<String>,
    dependents: Vec<String>,
}

#[derive(Serialize)]
struct PackageDetailsList {
    packages: Vec<PackageDetailsDisplay>,
}

/// Lists packages in the repository.
pub(crate) struct Ls {
    pub packages: Vec<String>,
    pub output: Option<OutputFormat>,
}

/// The run context and query server the `ls` command reads.
pub(crate) struct LsContext {
    pub base: RunCtx,
    pub query_server: Arc<dyn QueryServer>,
}

impl CliCommand for Ls {
    type Context = LsContext;
    const NAME: &'static str = "ls";

    async fn run(self, context: LsContext, event: CommandEventBuilder) -> Result<i32, cli::Error> {
        event.track_ui_mode(context.base.ui_mode());
        run(
            context.base,
            self.packages,
            event,
            self.output,
            context.query_server.as_ref(),
        )
        .await?;
        Ok(0)
    }
}

pub(crate) async fn run(
    base: RunCtx,
    packages: Vec<String>,
    telemetry: CommandEventBuilder,
    output: Option<OutputFormat>,
    query_server: &dyn QueryServer,
) -> Result<(), cli::Error> {
    let color_config = base.color_config;

    // Git-aware filters use lockfile changes while resolving package scope.
    // Plain listings and package details only query workspace relationships.
    let needs_external_dependencies = base.opts.scope_opts.affected_range.is_some()
        || !base.opts.scope_opts.filter_patterns.is_empty();
    let run_builder =
        RunBuilder::new(base.discovery_builder_input()?, None)?.skip_repo_index_and_scm_state();
    // Package details and task-based scope selection need the complete graph.
    // Listing has no requested tasks, so include all tasks before filtering.
    let needs_task_graph = !packages.is_empty() || run_builder.needs_task_graph_for_scope();
    let run_builder = if needs_task_graph {
        run_builder.add_all_tasks().do_not_validate_engine()
    } else {
        run_builder
    };
    let run_builder = if needs_external_dependencies {
        run_builder
    } else {
        run_builder.skip_external_dependencies()
    };
    let run = run_builder.plan(telemetry).await?;

    // A pure Cargo workspace has no JavaScript package manager to display.
    let package_manager_name = run
        .pkg_dep_graph()
        .javascript()
        .package_manager()
        .map(|pm| pm.name().to_string())
        .unwrap_or_default();
    let packages: Vec<String> = packages
        .iter()
        .flat_map(|package| resolve_package_arg(run.pkg_dep_graph(), package))
        .collect();
    let filtered_pkgs = run.filtered_pkgs().clone();
    let run: Arc<dyn QueryRun> = Arc::new(run);

    if packages.is_empty() {
        let repo = query_packages(run, query_server, &filtered_pkgs, &package_manager_name).await?;
        print_repo_details(
            &mut turborepo_stdio::stdout().lock(),
            &repo,
            color_config,
            output,
        )?;
    } else {
        match output {
            Some(OutputFormat::Json) => {
                let details_list =
                    query_package_details(run.clone(), query_server, &packages).await?;
                let list = PackageDetailsList {
                    packages: details_list,
                };
                let json = serde_json::to_string_pretty(&list)?;
                writeln!(turborepo_stdio::stdout().lock(), "{json}").map_err(|source| {
                    crate::cli::Error::QueryOutput {
                        operation: "run",
                        source,
                    }
                })?;
            }
            Some(OutputFormat::Pretty) | None => {
                // Preserve the existing partial-output behavior when an argument is missing:
                // print every valid package before reporting the first missing package.
                let valid_count = packages
                    .iter()
                    .position(|package| {
                        run.workspace()
                            .pkg_dep_graph()
                            .package_view(&PackageName::from(package.as_str()))
                            .is_none()
                    })
                    .unwrap_or(packages.len());
                if valid_count > 0 {
                    let details =
                        query_package_details(run.clone(), query_server, &packages[..valid_count])
                            .await?;
                    print_package_details(
                        &mut turborepo_stdio::stdout().lock(),
                        &details,
                        color_config,
                    )?;
                }
                if let Some(package) = packages.get(valid_count) {
                    return Err(Error::PackageNotFound {
                        package: package.clone(),
                    }
                    .into());
                }
            }
        }
    }

    Ok(())
}

async fn query_packages(
    run: Arc<dyn QueryRun>,
    query_server: &dyn QueryServer,
    filtered_pkgs: &std::collections::HashSet<PackageName>,
    package_manager_name: &str,
) -> Result<RepositoryDetailsDisplay, cli::Error> {
    let result = query_server
        .execute_query(run, PACKAGES_QUERY, None)
        .await?;

    if !result.errors.is_empty() {
        return Err(Error::QueryError.into());
    }

    let value: serde_json::Value = serde_json::from_str(&result.result_json)?;
    let items = value
        .pointer("/data/packages/items")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();

    let mut packages: Vec<PackageDetailDisplay> = items
        .iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?.to_string();
            let path = item.get("path")?.as_str()?.to_string();
            let package_name = PackageName::from(name.as_str());
            if package_name == PackageName::Root {
                return None;
            }
            if !filtered_pkgs.contains(&package_name) {
                return None;
            }
            Some(PackageDetailDisplay { name, path })
        })
        .collect();
    packages.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(RepositoryDetailsDisplay {
        package_manager: package_manager_name.to_string(),
        packages: ItemsWithCount {
            count: packages.len(),
            items: packages,
        },
    })
}

async fn query_package_details(
    run: Arc<dyn QueryRun>,
    query_server: &dyn QueryServer,
    packages: &[String],
) -> Result<Vec<PackageDetailsDisplay>, cli::Error> {
    for package in packages {
        if run
            .workspace()
            .pkg_dep_graph()
            .package_view(&PackageName::from(package.as_str()))
            .is_none()
        {
            return Err(Error::PackageNotFound {
                package: package.clone(),
            }
            .into());
        }
    }

    let query = package_details_query(packages);
    let result = query_server.execute_query(run, &query, None).await?;
    if !result.errors.is_empty() {
        return Err(Error::QueryError.into());
    }

    let value: serde_json::Value = serde_json::from_str(&result.result_json)?;
    packages
        .iter()
        .enumerate()
        .map(|(index, package)| {
            let pointer = format!("/data/package{index}");
            let pkg = value
                .pointer(&pointer)
                .ok_or_else(|| Error::PackageNotFound {
                    package: package.clone(),
                })?;
            parse_package_detail(pkg, package)
        })
        .collect()
}

fn parse_package_detail(
    pkg: &serde_json::Value,
    package: &str,
) -> Result<PackageDetailsDisplay, cli::Error> {
    let name = pkg
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(package)
        .to_string();
    let path = pkg
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    let tasks: Vec<PackageTask> = pkg
        .pointer("/tasks/items")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let name = t.get("name")?.as_str()?.to_string();
                    let command = t
                        .get("command")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    Some(PackageTask { name, command })
                })
                .collect()
        })
        .unwrap_or_default();

    let dependencies: Vec<String> = pkg
        .pointer("/allDependencies/items")
        .and_then(|v| v.as_array())
        .map(|arr| {
            let mut deps: Vec<String> = arr
                .iter()
                .filter_map(|d| {
                    let dep_name = d.get("name")?.as_str()?;
                    if dep_name == "//" || dep_name == name {
                        return None;
                    }
                    Some(dep_name.to_string())
                })
                .collect();
            deps.sort();
            deps
        })
        .unwrap_or_default();

    let dependents: Vec<String> = pkg
        .pointer("/allDependents/items")
        .and_then(|v| v.as_array())
        .map(|arr| {
            let mut deps: Vec<String> = arr
                .iter()
                .filter_map(|d| {
                    let dep_name = d.get("name")?.as_str()?;
                    if dep_name == "//" || dep_name == name {
                        return None;
                    }
                    Some(dep_name.to_string())
                })
                .collect();
            deps.sort();
            deps
        })
        .unwrap_or_default();

    Ok(PackageDetailsDisplay {
        name,
        path,
        tasks: ItemsWithCount {
            count: tasks.len(),
            items: tasks,
        },
        dependencies,
        dependents,
    })
}

fn print_repo_details(
    out: &mut impl Write,
    repo: &RepositoryDetailsDisplay,
    color_config: ColorConfig,
    output: Option<OutputFormat>,
) -> Result<(), cli::Error> {
    match output {
        Some(OutputFormat::Json) => {
            writeln!(out, "{}", serde_json::to_string_pretty(repo)?).map_err(|source| {
                crate::cli::Error::QueryOutput {
                    operation: "print_repo_details",
                    source,
                }
            })?;
        }
        Some(OutputFormat::Pretty) | None => {
            let package_copy = match repo.packages.count {
                0 => "no packages",
                1 => "package",
                _ => "packages",
            };
            cwrite!(
                out,
                color_config,
                BOLD,
                "{} {} ",
                repo.packages.count,
                package_copy
            )
            .map_err(|source| crate::cli::Error::QueryOutput {
                operation: "print_repo_details",
                source,
            })?;
            cwriteln!(out, color_config, GREY, "({})\n", repo.package_manager).map_err(
                |source| crate::cli::Error::QueryOutput {
                    operation: "print_repo_details",
                    source,
                },
            )?;

            for pkg in &repo.packages.items {
                writeln!(out, "  {} {}", pkg.name, GREY.apply_to(&pkg.path)).map_err(|source| {
                    crate::cli::Error::QueryOutput {
                        operation: "print_repo_details",
                        source,
                    }
                })?;
            }
        }
    }
    Ok(())
}

fn print_package_details(
    out: &mut impl Write,
    details: &[PackageDetailsDisplay],
    color_config: ColorConfig,
) -> Result<(), cli::Error> {
    for detail in details {
        print_package_detail(out, detail, color_config).map_err(|source| {
            crate::cli::Error::QueryOutput {
                operation: "print_package_details",
                source,
            }
        })?;
    }
    Ok(())
}

fn print_package_detail(
    out: &mut impl Write,
    detail: &PackageDetailsDisplay,
    color_config: ColorConfig,
) -> io::Result<()> {
    let name = color!(color_config, BOLD_GREEN, "{}", detail.name);
    let depends_on = color!(color_config, BOLD, "depends on");
    let dependencies = if detail.dependencies.is_empty() {
        "<no packages>".to_string()
    } else {
        detail.dependencies.join(", ")
    };

    cwriteln!(out, color_config, GREY, "{} ", detail.path)?;
    writeln!(
        out,
        "{} {}: {}",
        name,
        depends_on,
        color!(color_config, GREY, "{}", dependencies)
    )?;
    writeln!(out)?;

    cwrite!(out, color_config, BOLD, "tasks:")?;
    if detail.tasks.items.is_empty() {
        writeln!(out, " <no tasks>")?;
    } else {
        writeln!(out)?;
    }
    for task in &detail.tasks.items {
        writeln!(
            out,
            "  {}: {}",
            task.name,
            color!(color_config, GREY, "{}", task.command)
        )?;
    }
    writeln!(out)
}
