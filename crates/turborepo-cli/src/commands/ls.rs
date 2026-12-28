//! A command for outputting info about packages and tasks in a turborepo.
//!
//! Both `turbo ls` and `turbo query ls` are backed by this module. Data
//! retrieval goes through the query server's typed package functions, which
//! share the resolvers `turbo query` exposes.

use std::{
    io::{self, Write},
    sync::Arc,
};

use miette::Diagnostic;
use serde::Serialize;
use thiserror::Error;
use turborepo_query_api::{QueryPackageDetail, QueryRun, QueryServer};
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
        let repo = query_packages(run, query_server, &filtered_pkgs, &package_manager_name)?;
        print_repo_details(
            &mut turborepo_stdio::stdout().lock(),
            &repo,
            color_config,
            output,
        )?;
    } else {
        match output {
            Some(OutputFormat::Json) => {
                let details_list = query_package_details(run.clone(), query_server, &packages)?;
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
                        query_package_details(run.clone(), query_server, &packages[..valid_count])?;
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

fn query_packages(
    run: Arc<dyn QueryRun>,
    query_server: &dyn QueryServer,
    filtered_pkgs: &std::collections::HashSet<PackageName>,
    package_manager_name: &str,
) -> Result<RepositoryDetailsDisplay, cli::Error> {
    let packages = query_server
        .list_packages(run)
        .map_err(|_| Error::QueryError)?;

    let mut packages: Vec<PackageDetailDisplay> = packages
        .into_iter()
        .filter_map(|package| {
            let package_name = PackageName::from(package.name.as_str());
            if package_name == PackageName::Root {
                return None;
            }
            if !filtered_pkgs.contains(&package_name) {
                return None;
            }
            Some(PackageDetailDisplay {
                name: package.name,
                path: package.path,
            })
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

fn query_package_details(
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

    let details = query_server
        .package_details(run, packages.to_vec())
        .map_err(|_| Error::QueryError)?;

    packages
        .iter()
        .enumerate()
        .map(|(index, package)| {
            let detail = details.get(index).ok_or_else(|| Error::PackageNotFound {
                package: package.clone(),
            })?;
            Ok(parse_package_detail(detail))
        })
        .collect()
}

fn parse_package_detail(detail: &QueryPackageDetail) -> PackageDetailsDisplay {
    let name = detail.name.clone();
    let path = detail.path.clone();

    let tasks: Vec<PackageTask> = detail
        .tasks
        .iter()
        .map(|task| PackageTask {
            name: task.name.clone(),
            command: task.command.clone().unwrap_or_default(),
        })
        .collect();

    let mut dependencies: Vec<String> = detail
        .all_dependencies
        .iter()
        .filter(|dep_name| dep_name.as_str() != "//" && dep_name.as_str() != name)
        .cloned()
        .collect();
    dependencies.sort();

    let mut dependents: Vec<String> = detail
        .all_dependents
        .iter()
        .filter(|dep_name| dep_name.as_str() != "//" && dep_name.as_str() != name)
        .cloned()
        .collect();
    dependents.sort();

    PackageDetailsDisplay {
        name,
        path,
        tasks: ItemsWithCount {
            count: tasks.len(),
            items: tasks,
        },
        dependencies,
        dependents,
    }
}

/// Visibly escapes terminal control, line-separator, and bidi override
/// characters in untrusted repository text so crafted names, paths, and task
/// text cannot inject escape sequences into human-readable output.
fn escape_terminal_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_unsafe_terminal_char(c) {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

fn is_unsafe_terminal_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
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
            cwriteln!(
                out,
                color_config,
                GREY,
                "({})\n",
                escape_terminal_controls(&repo.package_manager)
            )
            .map_err(|source| crate::cli::Error::QueryOutput {
                operation: "print_repo_details",
                source,
            })?;

            for pkg in &repo.packages.items {
                writeln!(
                    out,
                    "  {} {}",
                    escape_terminal_controls(&pkg.name),
                    color!(
                        color_config,
                        GREY,
                        "{}",
                        escape_terminal_controls(&pkg.path)
                    )
                )
                .map_err(|source| crate::cli::Error::QueryOutput {
                    operation: "print_repo_details",
                    source,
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
    let name = color!(
        color_config,
        BOLD_GREEN,
        "{}",
        escape_terminal_controls(&detail.name)
    );
    let depends_on = color!(color_config, BOLD, "depends on");
    let dependencies = if detail.dependencies.is_empty() {
        "<no packages>".to_string()
    } else {
        detail
            .dependencies
            .iter()
            .map(|dependency| escape_terminal_controls(dependency))
            .collect::<Vec<_>>()
            .join(", ")
    };

    cwriteln!(
        out,
        color_config,
        GREY,
        "{} ",
        escape_terminal_controls(&detail.path)
    )?;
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
            escape_terminal_controls(&task.name),
            color!(
                color_config,
                GREY,
                "{}",
                escape_terminal_controls(&task.command)
            )
        )?;
    }
    writeln!(out)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use turborepo_style::ColorConfig;

    use super::{
        ItemsWithCount, PackageDetailDisplay, PackageDetailsDisplay, PackageTask,
        RepositoryDetailsDisplay, is_unsafe_terminal_char, print_package_details,
        print_repo_details,
    };
    use crate::cli::OutputFormat;

    fn evil() -> &'static str {
        "web\u{1b}[2K\r\n\u{009b}31m\u{202e}safe\u{1b}]0;spoof\u{7}"
    }

    #[test]
    fn repo_listing_escapes_terminal_controls() {
        let repo = RepositoryDetailsDisplay {
            package_manager: "npm\u{1b}[2J".to_string(),
            packages: ItemsWithCount {
                count: 1,
                items: vec![PackageDetailDisplay {
                    name: evil().to_string(),
                    path: "packages/\u{1b}[31mevil\u{7}".to_string(),
                }],
            },
        };
        let mut out = Vec::new();
        print_repo_details(&mut out, &repo, ColorConfig::new(true), None).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text
                .chars()
                .any(|c| c != '\n' && is_unsafe_terminal_char(c)),
            "escaped listing still contained unsafe chars: {text:?}"
        );
        assert!(text.contains("web\\u{1b}[2K\\r\\n\\u{9b}31m\\u{202e}safe"));
        assert!(text.contains("packages/\\u{1b}[31mevil\\u{7}"));
        assert!(text.contains("(npm\\u{1b}[2J)"));
    }

    #[test]
    fn package_details_escape_terminal_controls() {
        let detail = PackageDetailsDisplay {
            name: evil().to_string(),
            path: "packages/\u{1b}[31mevil\u{7}".to_string(),
            tasks: ItemsWithCount {
                count: 1,
                items: vec![PackageTask {
                    name: "build\u{1b}[2K".to_string(),
                    command: "echo \u{1b}[31mevil\u{7}".to_string(),
                }],
            },
            dependencies: vec!["dep\u{1b}[2J".to_string()],
            dependents: vec![],
        };
        let mut out = Vec::new();
        print_package_details(&mut out, &[detail], ColorConfig::new(true)).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text
                .chars()
                .any(|c| c != '\n' && is_unsafe_terminal_char(c)),
            "escaped details still contained unsafe chars: {text:?}"
        );
        assert!(text.contains("web\\u{1b}[2K\\r\\n\\u{9b}31m"));
        assert!(text.contains("dep\\u{1b}[2J"));
        assert!(text.contains("build\\u{1b}[2K: echo \\u{1b}[31mevil\\u{7}"));
    }

    #[test]
    fn json_keeps_original_names_and_paths() {
        let repo = RepositoryDetailsDisplay {
            package_manager: "npm".to_string(),
            packages: ItemsWithCount {
                count: 1,
                items: vec![PackageDetailDisplay {
                    name: "web\u{1b}[2K".to_string(),
                    path: "packages/\u{1b}[31mevil".to_string(),
                }],
            },
        };
        let mut out = Vec::new();
        print_repo_details(
            &mut out,
            &repo,
            ColorConfig::new(true),
            Some(OutputFormat::Json),
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["packages"]["items"][0]["name"], "web\u{1b}[2K");
        assert_eq!(
            value["packages"]["items"][0]["path"],
            "packages/\u{1b}[31mevil"
        );
    }
}
