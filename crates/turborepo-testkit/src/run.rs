//! In-process runs of a [`TestRepo`].

use std::{ffi::OsString, sync::Mutex};

use anyhow::{Context, Result};
use turborepo_cli::test_support::run_builder_input_for_tests;
use turborepo_run::{RemoteCacheStatus, builder::RunBuilder};
use turborepo_run_summary::{RunReport, TaskSummary};
use turborepo_signals::SignalHandler;
use turborepo_task_id::PackageName;
use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::{
    command::{ambient_turbo_env_keys, test_env_edits},
    repo::TestRepo,
};

/// Serializes in-process runs, whose environment isolation is process-wide.
static IN_PROCESS_RUN: Mutex<()> = Mutex::new(());

/// The typed result of one in-process `turbo run`.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    exit_code: i32,
    report: RunReport,
    remote_cache_status: RemoteCacheStatus,
}

impl RunOutcome {
    /// The exit code the run reports.
    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }

    /// How many tasks the run attempted.
    pub fn attempted(&self) -> usize {
        self.report.attempted()
    }

    /// How many attempted tasks came from the cache.
    pub fn cached(&self) -> usize {
        self.report.cached()
    }

    /// How many tasks succeeded without a cache hit.
    pub fn success(&self) -> usize {
        self.report.success()
    }

    /// How many tasks failed.
    pub fn failed(&self) -> usize {
        self.report.failed()
    }

    /// Whether every attempted task came from the cache.
    pub fn full_turbo(&self) -> bool {
        self.report.full_turbo()
    }

    /// The packages in scope, sorted by name.
    pub fn packages(&self) -> &[PackageName] {
        self.report.packages()
    }

    /// The task summaries, sorted by task id.
    pub fn tasks(&self) -> &[TaskSummary] {
        self.report.tasks()
    }

    /// The summary of the task with this `package#task` identifier, when the
    /// run planned it.
    pub fn task(&self, task_id: &str) -> Option<&TaskSummary> {
        self.report.task(task_id)
    }

    /// The remote cache status the run resolved.
    pub fn remote_cache_status(&self) -> RemoteCacheStatus {
        self.remote_cache_status
    }

    /// The full typed report of the run.
    pub fn report(&self) -> &RunReport {
        &self.report
    }
}

/// Runs `turbo` against `repo` in this process, on the same path as
/// `managed_run_tests.rs`: resolve the invocation into a `RunBuilderInput`,
/// then build and run it. The process environment is isolated for the duration
/// of the run, with the same policy a spawned `turbo` command gets, plus the
/// repository's config directory and `env` overrides. Runs are serialized while
/// that environment is in place.
pub(crate) fn run_in_process(
    repo: &TestRepo,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<RunOutcome> {
    // Hold temp_env's lock while snapshotting ambient variables and applying
    // the edits; nested with_vars is reentrant on this thread.
    temp_env::with_vars(&[] as &[(OsString, Option<OsString>)], || {
        let mut edits = test_env_edits(repo.root(), ambient_turbo_env_keys());
        edits.push((
            OsString::from("TURBO_CONFIG_DIR_PATH"),
            Some(repo.config_dir().as_os_str().to_owned()),
        ));
        for (key, value) in env {
            edits.push((OsString::from(key), Some(OsString::from(value))));
        }

        temp_env::with_vars(&edits, || {
            // Acquire after `temp_env` so parallel callers always take the
            // environment lock before the run lock.
            let _serialized = IN_PROCESS_RUN
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut words = vec![
                OsString::from("turbo"),
                OsString::from("--cwd"),
                repo.root().as_os_str().to_owned(),
            ];
            words.extend(args.iter().map(OsString::from));
            let captured = turborepo_cli::Env::capture();
            let input = run_builder_input_for_tests(&words, repo.root(), false, &captured)
                .map_err(anyhow::Error::msg)
                .context("resolve run invocation")?;

            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("create run runtime")?;
            runtime.block_on(async move {
                let handler = SignalHandler::new(futures::stream::pending());
                let (run, analytics) = RunBuilder::new(input, None)
                    .context("create run builder")?
                    .with_report()
                    .build(
                        &handler,
                        CommandEventBuilder::new("run", turborepo_telemetry::Telemetry::default()),
                    )
                    .await
                    .map_err(anyhow::Error::from)
                    .context("build run")?;
                let remote_cache_status = run.remote_cache_status();
                let result = run.run(None, false).await;
                handler.close().await;
                if let Some(analytics) = analytics {
                    analytics.close_with_timeout().await;
                }
                let exit_code = result.map_err(anyhow::Error::from).context("run tasks")?;
                let report = run.report().context("run finished without a report")?;
                Ok(RunOutcome {
                    exit_code,
                    report,
                    remote_cache_status,
                })
            })
        })
    })
}
