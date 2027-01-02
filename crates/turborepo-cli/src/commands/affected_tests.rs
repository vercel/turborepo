//! Narrow only the inferred `cargo test --workspace --locked` task. Cargo's
//! nightly unit graph supplies targets and compilation dependencies. Trace
//! supplies file inputs. Without either, keep the original command.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    pin::Pin,
};

use turborepo_cargo::CargoTaskContract;
use turborepo_repository::package_graph::PackageName;
use turborepo_run::affected_tests::{
    AffectedTests, AffectedTestsContext, InferredCommand, Narrowed,
};
use turborepo_task_id::TaskId;
use turborepo_trace::{
    CargoBuildPlan, CargoSelection, CargoTests, Changes, Packages, Repo, Session,
};
use turborepo_types::{CargoTestExecutionFilter, CargoTestPackageSelection};

pub(crate) struct CargoAffectedTests;

impl AffectedTests for CargoAffectedTests {
    fn narrow<'a>(
        &'a self,
        cx: &'a AffectedTestsContext<'a>,
        tasks: &'a [InferredCommand<'a>],
    ) -> Pin<Box<dyn Future<Output = HashMap<TaskId<'static>, Narrowed>> + Send + 'a>> {
        Box::pin(async move {
            let cargo: Vec<&InferredCommand<'_>> = tasks
                .iter()
                .filter(|task| task.id.task() == "test" && is_cargo_workspace_test(&task.argv))
                .collect();
            if cargo.is_empty() {
                return HashMap::new();
            }

            let packages = Packages::new(cx.package_graph);
            let repo = Repo {
                root: cx.repo_root,
                cwd: cx.repo_root,
                packages: &packages,
                scm: cx.scm,
                root_turbo_json: cx.root_turbo_json,
                cache_dir: cx.cache_dir,
            };
            let session = match cx.cache {
                Some(cache) => Session::new(repo).with_cache(cache, cx.cache_opts),
                None => Session::new(repo),
            };
            let changes = Changes::Scm {
                base: cx.scm_base.map(str::to_owned),
                head: cx.scm_head.map(str::to_owned),
            };
            session
                .select_if(
                    Some(&changes),
                    |session| -> Result<_, turborepo_trace::Error> {
                        let mut narrowed = HashMap::new();
                        let mut selected_any = false;
                        for task in cargo {
                            let Some(context) = cx
                                .package_graph
                                .package_task_context(&PackageName::from(task.id.package()))
                            else {
                                continue;
                            };
                            let Some(contract) =
                                context.task_contract().contract::<CargoTaskContract>()
                            else {
                                continue;
                            };
                            let Some(members) = contract.workspace_members() else {
                                continue;
                            };
                            let selection = session.affected_cargo_packages(
                                members,
                                contract.excluded_tests(),
                                cx.scm_base.map(str::to_owned),
                                cx.scm_head.map(str::to_owned),
                                cx.probe_env,
                            );
                            let mut selected = match selection {
                                Ok(Some(selected)) => {
                                    selected_any = true;
                                    selected
                                }
                                Ok(None) => continue,
                                Err(error) => {
                                    note(format!("affected tests: {error}; every test runs"));
                                    continue;
                                }
                            };
                            let crates: BTreeSet<String> = members
                                .values()
                                .filter(|name| contract.includes_tests(name))
                                .cloned()
                                .collect();
                            selected
                                .packages
                                .retain(|name, _| contract.includes_tests(name));
                            selected.features.retain(|feature| {
                                feature
                                    .split_once('/')
                                    .is_some_and(|(name, _)| contract.includes_tests(name))
                            });
                            let use_execution_filter = needs_execution_filter(&crates, &selected);
                            if cx.has_pass_through_args
                                || (!use_execution_filter
                                    && !expand_skips(&task.argv, &mut selected))
                            {
                                selected.skip_exact.clear();
                            }
                            let result = narrow_cargo_test(&crates, &selected);
                            if matches!(&result, Narrowed::Args(args) if args.is_empty()) {
                                continue;
                            }
                            match &result {
                                Narrowed::Args(_) => note(format!(
                                    "affected tests: {} runs the tests of {} of {} crates",
                                    task.id,
                                    selected.packages.len(),
                                    crates.len()
                                )),
                                Narrowed::Cargo { filter, args, .. } => {
                                    if filter.is_some() && args.is_empty() {
                                        note(format!(
                                            "affected tests: {} runs the tests of {} of {} crates \
                                             (full workspace build preserved)",
                                            task.id,
                                            selected.packages.len(),
                                            crates.len()
                                        ));
                                    } else {
                                        note(format!(
                                            "affected tests: {} runs the tests of {} of {} crates",
                                            task.id,
                                            selected.packages.len(),
                                            crates.len()
                                        ));
                                    }
                                }
                                Narrowed::Skip => note(format!(
                                    "affected tests: no test of {} is selected; it does not run",
                                    task.id
                                )),
                            }
                            narrowed.insert(task.id.clone(), result);
                        }
                        Ok((narrowed, selected_any))
                    },
                )
                .await
                .unwrap_or_else(|error| {
                    note(format!("affected tests: {error}; every test runs"));
                    HashMap::new()
                })
        })
    }
}

/// Says what was narrowed. On stderr: stdout is the run's (`--dry=json`).
fn note(message: String) {
    turborepo_stdio::stderrln!("{message}");
}

/// Whether `argv` is the inferred command that runs the tests of a whole
/// Cargo workspace.
fn is_cargo_workspace_test(argv: &[String]) -> bool {
    matches!(argv, [cargo, test, scope, locked, ..] if cargo == "cargo" && test == "test" && scope == "--workspace" && locked == "--locked")
}

/// `--exact` affects every `--skip`. Expand the configured substrings
/// across all harnesses sharing this command, or leave the command alone.
fn expand_skips(argv: &[String], selection: &mut CargoSelection) -> bool {
    let Some(separator) = argv.iter().position(|a| a == "--") else {
        return true;
    };
    let Some(names) = &selection.harness_names else {
        return false;
    };
    let mut filters = &argv[separator + 1..];
    while let [flag, pattern, rest @ ..] = filters {
        if flag != "--skip" {
            return false;
        }
        selection
            .skip_exact
            .extend(names.iter().filter(|name| name.contains(pattern)).cloned());
        filters = rest;
    }
    filters.is_empty()
        && " -- --exact".len()
            + selection
                .skip_exact
                .iter()
                .map(|s| s.len() + " --skip=".len())
                .sum::<usize>()
            <= 8192
}

/// Whether this selection requires separated `--no-run` build + filtered test
/// execution rather than a single Cargo CLI invocation.
fn needs_execution_filter(crates: &BTreeSet<String>, selection: &CargoSelection) -> bool {
    let selected = &selection.packages;
    if selected.is_empty() {
        return false;
    }
    let has_target_narrowing = selected
        .values()
        .any(|tests| !matches!(tests, CargoTests::Package));
    let selects_fewer_crates = selected.len() < crates.len();

    if selection.build_plan == CargoBuildPlan::FullWorkspace {
        return selects_fewer_crates || has_target_narrowing || !selection.skip_exact.is_empty();
    }

    // Even when `--exclude` parity succeeded, a single `cargo test` invocation
    // cannot represent mixed per-package target kinds (`--lib` + `--test`),
    // library+doctests without integration tests, or per-package distinct
    // integration target sets.
    if selected
        .values()
        .all(|tests| matches!(tests, CargoTests::Package))
    {
        return false;
    }
    if selected
        .values()
        .all(|tests| matches!(tests, CargoTests::Library { doctests: false }))
    {
        return false;
    }
    if selected
        .values()
        .all(|tests| matches!(tests, CargoTests::Integration(_)))
    {
        let mut integration_sets = selected.values().map(|tests| match tests {
            CargoTests::Integration(names) => names,
            _ => unreachable!(),
        });
        let first = integration_sets.next();
        return !integration_sets.all(|names| Some(names) == first);
    }
    true
}

/// Cargo applies `--test` to every package in one invocation. Keep the
/// per-package names for CI even when the workspace needs a full crate, and
/// attach a runtime execution filter whenever the Cargo build cannot be safely
/// or faithfully narrowed through CLI flags alone.
fn narrow_cargo_test(crates: &BTreeSet<String>, selection: &CargoSelection) -> Narrowed {
    let selected = &selection.packages;
    if selected.is_empty() {
        return Narrowed::Skip;
    }
    let mut args = selection.cargo_args(crates);
    let mut binaries = BTreeMap::new();
    let mut libraries = BTreeMap::new();
    for (package, tests) in selected {
        match tests {
            CargoTests::Integration(names) => {
                binaries.insert(package.clone(), names.iter().cloned().collect::<Vec<_>>());
            }
            CargoTests::Library { doctests } => {
                libraries.insert(
                    package.clone(),
                    turborepo_types::CargoLibraryTests {
                        doctests: *doctests,
                    },
                );
            }
            CargoTests::Package => {}
        }
    }
    if needs_execution_filter(crates, selection) {
        let filter = CargoTestExecutionFilter {
            packages: selected
                .iter()
                .map(|(package, tests)| {
                    let pkg_selection = match tests {
                        CargoTests::Package => CargoTestPackageSelection::All,
                        CargoTests::Library { doctests } => CargoTestPackageSelection::Library {
                            doctests: *doctests,
                        },
                        CargoTests::Integration(names) => {
                            CargoTestPackageSelection::Integration(names.clone())
                        }
                    };
                    (package.clone(), pkg_selection)
                })
                .collect(),
            skip_exact: selection.skip_exact.clone(),
        };
        return Narrowed::Cargo {
            args,
            binaries,
            libraries,
            filter: Some(filter),
        };
    }
    if !selection.skip_exact.is_empty() {
        args.extend(["--".to_owned(), "--exact".to_owned()]);
        args.extend(
            selection
                .skip_exact
                .iter()
                .map(|name| format!("--skip={name}")),
        );
    }
    if binaries.is_empty() && libraries.is_empty() {
        return Narrowed::Args(args);
    }
    Narrowed::Cargo {
        args,
        binaries,
        libraries,
        filter: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(command: &str) -> Vec<String> {
        command.split(' ').map(str::to_owned).collect()
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn the_inferred_command_that_runs_the_tests_of_a_workspace() {
        assert!(is_cargo_workspace_test(&argv(
            "cargo test --workspace --locked"
        )));
        for no in [
            "cargo test --package=a --locked",
            "cargo clippy --workspace --locked",
            "cargo fmt --all",
            "go test ./...",
            "cargo",
        ] {
            assert!(!is_cargo_workspace_test(&argv(no)), "{no}");
        }
    }

    fn packages(names: &[&str]) -> CargoSelection {
        CargoSelection {
            source_only: false,
            skip_exact: BTreeSet::new(),
            harness_names: None,
            packages: names
                .iter()
                .map(|name| ((*name).to_owned(), CargoTests::Package))
                .collect(),
            features: BTreeSet::new(),
            build_plan: CargoBuildPlan::Narrowed,
        }
    }

    #[test]
    fn only_integration_targets_can_share_test_filters() {
        let crates = set(&["a", "b"]);
        let mut selected = packages(&["b"]);
        selected
            .packages
            .insert("a".into(), CargoTests::Integration(set(&["smoke"])));
        assert_eq!(
            narrow_cargo_test(&crates, &selected),
            Narrowed::Cargo {
                libraries: BTreeMap::new(),
                args: vec![],
                binaries: BTreeMap::from([("a".into(), argv("smoke"))]),
                filter: Some(CargoTestExecutionFilter {
                    packages: BTreeMap::from([
                        (
                            "a".into(),
                            CargoTestPackageSelection::Integration(set(&["smoke"])),
                        ),
                        ("b".into(), CargoTestPackageSelection::All),
                    ]),
                    skip_exact: BTreeSet::new(),
                }),
            }
        );
        selected.packages.insert(
            "b".into(),
            CargoTests::Integration(set(&["smoke", "other"])),
        );
        assert_eq!(
            narrow_cargo_test(&crates, &selected),
            Narrowed::Cargo {
                libraries: BTreeMap::new(),
                args: argv("--test other --test smoke"),
                binaries: BTreeMap::from([
                    ("a".into(), argv("smoke")),
                    ("b".into(), argv("other smoke"))
                ]),
                filter: Some(CargoTestExecutionFilter {
                    packages: BTreeMap::from([
                        (
                            "a".into(),
                            CargoTestPackageSelection::Integration(set(&["smoke"])),
                        ),
                        (
                            "b".into(),
                            CargoTestPackageSelection::Integration(set(&["other", "smoke"])),
                        ),
                    ]),
                    skip_exact: BTreeSet::new(),
                }),
            }
        );
    }

    #[test]
    fn full_workspace_build_plan_uses_execution_filter_without_exclude_args() {
        let crates = set(&["client", "mid", "provider"]);
        let mut selected = packages(&["client"]);
        selected.build_plan = CargoBuildPlan::FullWorkspace;
        selected.skip_exact.insert("unit_unrelated".into());
        assert_eq!(
            narrow_cargo_test(&crates, &selected),
            Narrowed::Cargo {
                args: vec![],
                binaries: BTreeMap::new(),
                libraries: BTreeMap::new(),
                filter: Some(CargoTestExecutionFilter {
                    packages: BTreeMap::from([("client".into(), CargoTestPackageSelection::All)]),
                    skip_exact: set(&["unit_unrelated"]),
                }),
            }
        );

        let mut all_selected = packages(&["client", "mid", "provider"]);
        all_selected.build_plan = CargoBuildPlan::FullWorkspace;
        assert_eq!(
            narrow_cargo_test(&crates, &all_selected),
            Narrowed::Args(Vec::new())
        );
    }

    #[test]
    fn the_crates_without_a_selected_test_are_excluded() {
        let crates = set(&["a", "b", "c", "d"]);
        assert_eq!(
            narrow_cargo_test(&crates, &packages(&["b"])),
            Narrowed::Args(argv("--exclude a --exclude c --exclude d"))
        );
        assert_eq!(
            narrow_cargo_test(&crates, &packages(&["a", "b", "c", "d"])),
            Narrowed::Args(Vec::new())
        );
    }

    #[test]
    fn a_task_without_a_selected_crate_does_not_run() {
        let crates = set(&["a", "b"]);
        assert_eq!(
            narrow_cargo_test(&crates, &CargoSelection::default()),
            Narrowed::Skip
        );
    }
}
