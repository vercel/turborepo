use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    io,
    io::Write,
};

use chrono::{DateTime, Local};
use itertools::Itertools;
use serde::Serialize;
use svix_ksuid::{Ksuid, KsuidLike};
use thiserror::Error;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath};
use turborepo_env::EnvironmentVariableMap;
use turborepo_log::{CompletedTask, RunCompleted, RunEvent, RunEventSender};
use turborepo_repository::package_graph::{PackageGraph, PackageName};
use turborepo_scm::SCM;
use turborepo_style::{BOLD, BOLD_CYAN, ColorConfig, GREY, color, cwriteln};
use turborepo_task_id::TaskId;
use turborepo_types::{DryRunMode, EngineInfo, EnvMode, HashTrackerInfo};
use unicode_width::UnicodeWidthChar;

use crate::{
    GlobalHashSummary, SCMState, SummaryConfig, TaskTracker,
    execution::{ExecutionSummary, SummaryState, TaskState},
    observability::Handle as ObservabilityHandle,
    task::{SinglePackageTaskSummary, TaskSummary},
    task_factory::TaskSummaryFactory,
};

/// Aligns tab-separated columns within the text written before each flush,
/// matching tabwriter's config of `minwidth(0)`, `padding(1)`.
struct ColumnWriter<W> {
    out: W,
    buf: Vec<u8>,
}

struct ColumnCell {
    start: usize,
    end: usize,
    width: usize,
}

impl<W: io::Write> ColumnWriter<W> {
    fn new(out: W) -> Self {
        Self {
            out,
            buf: Vec::new(),
        }
    }

    fn column_width(bytes: &[u8]) -> usize {
        match std::str::from_utf8(bytes) {
            Err(_) => bytes.len(),
            Ok(s) => s.chars().map(|c| c.width().unwrap_or(0)).sum(),
        }
    }

    fn write_row(&mut self, lines: &[Vec<ColumnCell>], widths: &[Vec<usize>]) -> io::Result<()> {
        const SPACES: &[u8] = b"                                                                ";
        for (line_idx, line) in lines.iter().enumerate() {
            if line_idx > 0 {
                self.out.write_all(b"\n")?;
            }
            let line_widths = &widths[line_idx];
            for (i, cell) in line.iter().enumerate() {
                self.out.write_all(&self.buf[cell.start..cell.end])?;
                if i < line_widths.len() {
                    let mut pad = line_widths[i] - cell.width + 1;
                    while pad > 0 {
                        let n = pad.min(SPACES.len());
                        self.out.write_all(&SPACES[..n])?;
                        pad -= n;
                    }
                }
            }
        }
        Ok(())
    }
}

impl<W: io::Write> io::Write for ColumnWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let mut lines: Vec<Vec<ColumnCell>> = vec![vec![]];
        let mut cell_start = 0usize;
        for (i, &byte) in self.buf.iter().enumerate() {
            if byte == b'\t' || byte == b'\n' {
                let width = Self::column_width(&self.buf[cell_start..i]);
                if let Some(line) = lines.last_mut() {
                    line.push(ColumnCell {
                        start: cell_start,
                        end: i,
                        width,
                    });
                }
                cell_start = i + 1;
                if byte == b'\n' {
                    lines.push(vec![]);
                }
            }
        }
        if cell_start < self.buf.len() {
            let width = Self::column_width(&self.buf[cell_start..]);
            if let Some(line) = lines.last_mut() {
                line.push(ColumnCell {
                    start: cell_start,
                    end: self.buf.len(),
                    width,
                });
            }
        }

        let mut widths: Vec<Vec<usize>> = lines.iter().map(|_| vec![]).collect();
        for (i, line) in lines.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            for col in widths[i].len()..(line.len() - 1) {
                let mut width = 0usize;
                let mut contiguous = 0usize;
                for next in &lines[i..] {
                    if col + 1 >= next.len() {
                        break;
                    }
                    contiguous += 1;
                    width = width.max(next[col].width);
                }
                for row in &mut widths[i..i + contiguous] {
                    row.push(width);
                }
            }
        }

        self.write_row(&lines, &widths)?;
        self.out.flush()?;
        self.buf.clear();
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to write run summary. Reason: {source}")]
    IO {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("Failed to serialize run summary to JSON.")]
    Serde(#[from] serde_json::Error),
    #[error("Missing workspace: {0}")]
    MissingWorkspace(PackageName),
    #[error("Failed to close state thread.")]
    StateThread(#[from] tokio::task::JoinError),
    #[error("Request took too long to resolve: {0}")]
    Timeout(#[from] tokio::time::error::Elapsed),
    #[error("Failed to parse environment variables.")]
    Env(#[source] turborepo_env::Error),
    #[error("Failed to construct task summary: {0}")]
    TaskSummary(#[from] crate::task_factory::Error),
}

// NOTE: When changing this, please ensure that the server side is updated to
// handle the new version on vercel.com this is required to ensure safe handling
// of env vars (unknown run summary versions will be ignored on the server)
const RUN_SUMMARY_SCHEMA_VERSION: &str = "1";

#[derive(Debug)]
enum RunType {
    Real,
    DryText,
    DryJson,
}

#[derive(Debug)]
pub struct RunSummary<'a> {
    id: Ksuid,
    version: String,
    turbo_version: &'static str,
    monorepo: bool,
    global_hash_summary: GlobalHashSummary<'a>,
    execution: Option<ExecutionSummary<'a>>,
    packages: Vec<&'a PackageName>,
    env_mode: EnvMode,
    framework_inference: bool,
    tasks: Vec<TaskSummary>,
    user: String,
    scm: SCMState,
    repo_root: &'a AbsoluteSystemPath,
    should_save: bool,
    run_type: RunType,
    observability_handle: Option<ObservabilityHandle>,
    run_events: Option<RunEventSender>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RunSummaryJson<'a, T> {
    id: &'a Ksuid,
    version: &'a str,
    turbo_version: &'a str,
    monorepo: bool,
    #[serde(rename = "globalCacheInputs")]
    global_hash_summary: &'a GlobalHashSummary<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution: Option<&'a ExecutionSummary<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    packages: Option<Vec<&'a PackageName>>,
    env_mode: EnvMode,
    framework_inference: bool,
    tasks: Vec<T>,
    user: &'a str,
    scm: &'a SCMState,
}

impl<'a> RunSummary<'a> {
    fn json<'b, T>(
        &'b self,
        tasks: Vec<T>,
        packages: Option<Vec<&'b PackageName>>,
    ) -> RunSummaryJson<'b, T> {
        RunSummaryJson {
            id: &self.id,
            version: &self.version,
            turbo_version: self.turbo_version,
            monorepo: self.monorepo,
            global_hash_summary: &self.global_hash_summary,
            execution: self.execution.as_ref(),
            packages,
            env_mode: self.env_mode,
            framework_inference: self.framework_inference,
            tasks,
            user: &self.user,
            scm: &self.scm,
        }
    }
}

impl<'a> Serialize for RunSummary<'a> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.json(self.tasks.iter().collect(), Some(self.packages.clone()))
            .serialize(serializer)
    }
}

/// Owned, typed facts about one finished run.
///
/// [`RunSummary`] borrows the run's inputs while it prints or saves; this is
/// the same data with no borrows, and nothing is printed or saved for it.
#[derive(Debug, Clone)]
pub struct RunReport {
    exit_code: i32,
    attempted: usize,
    cached: usize,
    success: usize,
    failed: usize,
    full_turbo: bool,
    packages: Vec<PackageName>,
    tasks: Vec<TaskSummary>,
}

impl RunReport {
    fn from_summary(summary: &RunSummary<'_>) -> Self {
        let execution = summary.execution.as_ref();
        let mut tasks = summary.tasks.clone();
        tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        Self {
            exit_code: execution.map_or(0, |execution| execution.exit_code),
            attempted: execution.map_or(0, |execution| execution.attempted()),
            cached: execution.map_or(0, |execution| execution.cached()),
            success: execution.map_or(0, |execution| execution.success()),
            failed: execution.map_or(0, |execution| execution.failed()),
            full_turbo: execution.is_some_and(|execution| execution.is_full_turbo()),
            packages: summary.packages.iter().map(|pkg| (*pkg).clone()).collect(),
            tasks,
        }
    }

    /// The exit code the run reports.
    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }

    /// How many tasks the run attempted.
    pub fn attempted(&self) -> usize {
        self.attempted
    }

    /// How many attempted tasks came from the cache.
    pub fn cached(&self) -> usize {
        self.cached
    }

    /// How many tasks succeeded without a cache hit.
    pub fn success(&self) -> usize {
        self.success
    }

    /// How many tasks failed.
    pub fn failed(&self) -> usize {
        self.failed
    }

    /// Whether every attempted task came from the cache.
    pub fn full_turbo(&self) -> bool {
        self.full_turbo
    }

    /// The packages in scope, sorted by name.
    pub fn packages(&self) -> &[PackageName] {
        &self.packages
    }

    /// The task summaries, sorted by task id.
    pub fn tasks(&self) -> &[TaskSummary] {
        &self.tasks
    }

    /// The summary of the task with this `package#task` identifier, when the
    /// run planned it.
    pub fn task(&self, task_id: &str) -> Option<&TaskSummary> {
        self.tasks
            .iter()
            .find(|task| task.task_id.to_string() == task_id)
    }
}

/// We use this to track the run, so it's constructed before the run.
#[derive(Debug)]
pub struct RunTracker {
    version: &'static str,
    started_at: DateTime<Local>,
    summary_state: Option<SummaryState>,
    run_events: Option<RunEventSender>,
    user: Option<String>,
    synthesized_command: String,
    observability_handle: Option<ObservabilityHandle>,
    scm_state: Option<ScmStatePrefetch>,
    want_report: bool,
}

/// The run summary's SCM state, resolved in the background. See
/// [`RunTracker::with_scm_state_prefetch`].
#[derive(Debug)]
pub struct ScmStatePrefetch(tokio::task::JoinHandle<SCMState>);

impl ScmStatePrefetch {
    /// Starts resolving [`SCMState`] (a git subprocess outside CI) on a
    /// blocking thread. Only use this when nothing can move `HEAD` before the
    /// summary is built, i.e. dry runs: a real run's summary reflects the
    /// repository state after its tasks finished.
    pub fn spawn(env_vars: &EnvironmentVariableMap, scm: &SCM, dir: &AbsoluteSystemPath) -> Self {
        let env_vars = env_vars.clone();
        let scm = scm.clone();
        let dir = dir.to_owned();
        Self(tokio::task::spawn_blocking(move || {
            SCMState::get(&env_vars, &scm, &dir)
        }))
    }
}

impl RunTracker {
    pub fn new(
        started_at: DateTime<Local>,
        synthesized_command: String,
        version: &'static str,
        user: Option<String>,
        observability_handle: Option<ObservabilityHandle>,
    ) -> Self {
        RunTracker {
            version,
            started_at,
            summary_state: None,
            run_events: None,
            user,
            synthesized_command,
            observability_handle,
            scm_state: None,
            want_report: false,
        }
    }

    /// Also return the run's [`RunReport`] when the run finishes.
    pub fn with_report(mut self, want_report: bool) -> Self {
        self.want_report = want_report;
        self
    }

    /// Use an SCM state resolved ahead of time instead of resolving it when
    /// the summary is built.
    pub fn with_scm_state_prefetch(mut self, prefetch: Option<ScmStatePrefetch>) -> Self {
        self.scm_state = prefetch;
        self
    }

    /// Announce the finished run on the run's event stream.
    pub fn with_run_events(mut self, events: &RunEventSender) -> Self {
        self.run_events = Some(events.clone());
        self
    }

    /// Use the task outcomes collected by the run to build this run's summary.
    pub fn with_summary_state(mut self, state: SummaryState) -> Self {
        self.summary_state = Some(state);
        self
    }

    #[expect(clippy::too_many_arguments)]
    #[tracing::instrument(
        skip_all,
        fields(exit_code = exit_code, global_env_mode = ?global_env_mode)
    )]
    pub async fn to_summary<'a, E, H>(
        self,
        repo_root: &'a AbsoluteSystemPath,
        package_inference_root: Option<&'a AnchoredSystemPath>,
        exit_code: i32,
        end_time: DateTime<Local>,
        summary: &SummaryConfig,
        packages: &'a HashSet<PackageName>,
        global_hash_summary: GlobalHashSummary<'a>,
        global_env_mode: EnvMode,
        task_factory: TaskSummaryFactory<'a, E, H>,
        env_at_execution_start: &EnvironmentVariableMap,
        scm: &SCM,
    ) -> Result<RunSummary<'a>, Error>
    where
        E: EngineInfo + Sync,
        H: HashTrackerInfo + Sync,
    {
        let single_package = summary.single_package;
        let should_save = summary.should_save;

        let run_type = match summary.dry_run {
            None => RunType::Real,
            Some(DryRunMode::Json) => RunType::DryJson,
            Some(DryRunMode::Text) => RunType::DryText,
        };

        let scm_state = match self.scm_state {
            Some(ScmStatePrefetch(handle)) => match handle.await {
                Ok(state) => state,
                Err(_) => SCMState::get(env_at_execution_start, scm, repo_root),
            },
            None => SCMState::get(env_at_execution_start, scm, repo_root),
        };

        let summary_state = self.summary_state.unwrap_or_default();
        let run_events = self.run_events.clone();

        let tasks = turborepo_blocking::block_in_place(|| {
            use rayon::prelude::*;
            let results: Vec<Result<TaskSummary, crate::task_factory::Error>> = summary_state
                .tasks
                .par_iter()
                .map(|task_state| {
                    task_factory
                        .task_summary(task_state.task_id.clone(), task_state.execution.clone())
                })
                .collect();
            results
                .into_iter()
                .collect::<Result<Vec<_>, crate::task_factory::Error>>()
        })?;
        let execution_summary = ExecutionSummary::new(
            self.synthesized_command.clone(),
            summary_state,
            package_inference_root,
            exit_code,
            self.started_at,
            end_time,
        );

        Ok(RunSummary {
            id: Ksuid::new(None, None),
            version: RUN_SUMMARY_SCHEMA_VERSION.to_string(),
            turbo_version: self.version,
            packages: packages.iter().sorted().collect(),
            execution: Some(execution_summary),
            env_mode: global_env_mode,
            framework_inference: summary.framework_inference,
            tasks,
            global_hash_summary,
            scm: scm_state,
            user: self.user.unwrap_or_default(),
            monorepo: !single_package,
            repo_root,
            should_save,
            run_type,
            observability_handle: self.observability_handle.clone(),
            run_events,
        })
    }

    #[tracing::instrument(skip(
        pkg_dep_graph,
        ui,
        summary,
        packages,
        global_hash_summary,
        engine,
        hash_tracker,
        env_at_execution_start,
        scm,
    ))]
    #[expect(clippy::too_many_arguments)]
    pub async fn finish<'a, E, H>(
        self,
        exit_code: i32,
        pkg_dep_graph: &PackageGraph,
        ui: ColorConfig,
        repo_root: &'a AbsoluteSystemPath,
        package_inference_root: Option<&AnchoredSystemPath>,
        summary: &SummaryConfig,
        packages: &'a HashSet<PackageName>,
        global_hash_summary: GlobalHashSummary<'a>,
        global_env_mode: EnvMode,
        engine: &'a E,
        hash_tracker: &'a H,
        env_at_execution_start: &'a EnvironmentVariableMap,
        scm: &SCM,
        is_watch: bool,
        external_deps_hashes: Option<&HashMap<String, String>>,
    ) -> Result<Option<RunReport>, Error>
    where
        E: EngineInfo + Sync,
        H: HashTrackerInfo + Sync,
    {
        let end_time = Local::now();

        if !self.want_report
            && summary.dry_run.is_none()
            && !summary.should_save
            && self.observability_handle.is_none()
        {
            let summary_state = self.summary_state.clone().unwrap_or_default();

            if !is_watch {
                let failed_tasks: Vec<TaskState> = summary_state
                    .tasks
                    .iter()
                    .filter(|t| t.execution.as_ref().is_some_and(|e| e.is_failure()))
                    .cloned()
                    .collect();

                let execution = ExecutionSummary::new(
                    self.synthesized_command.clone(),
                    summary_state,
                    package_inference_root,
                    exit_code,
                    self.started_at,
                    end_time,
                );

                let path = repo_root.join_components(&[".turbo", "runs", "dummy.json"]);
                execution.print(ui, path, failed_tasks.iter().collect());
            }

            return Ok(None);
        }

        let want_report = self.want_report;
        let task_factory = TaskSummaryFactory::new(
            pkg_dep_graph,
            engine,
            hash_tracker,
            env_at_execution_start,
            summary,
            global_env_mode,
            external_deps_hashes,
        );

        let run_summary: RunSummary = self
            .to_summary(
                repo_root,
                package_inference_root,
                exit_code,
                end_time,
                summary,
                packages,
                global_hash_summary,
                global_env_mode,
                task_factory,
                env_at_execution_start,
                scm,
            )
            .await?;

        let report = want_report.then(|| RunReport::from_summary(&run_summary));
        run_summary
            .finish(end_time, exit_code, pkg_dep_graph, ui, is_watch)
            .await?;
        Ok(report)
    }

    pub fn track_task(&self, task_id: TaskId<'static>) -> TaskTracker<()> {
        TaskTracker::new(self.run_events.clone(), task_id)
    }
}

/// A single package's run summary, rendered as a view of [`RunSummary`].
///
/// It exists solely for serializing to JSON: a single-workspace repo has no
/// concept of packages, and a task is named without its package, so this view
/// leaves the package list out and shortens each task id. Every other value
/// comes from the run summary itself.
pub struct SinglePackageRunSummary<'a> {
    summary: &'a RunSummary<'a>,
    tasks: Vec<SinglePackageTaskSummary>,
}

impl<'a> SinglePackageRunSummary<'a> {
    /// The single-package view of a run summary.
    ///
    /// The caller renders a summary after [`RunSummary::normalize`], which
    /// sorts the tasks, so the view keeps the order it is given.
    pub fn new(summary: &'a RunSummary<'a>) -> Self {
        let tasks = summary
            .tasks
            .iter()
            .cloned()
            .map(SinglePackageTaskSummary::from)
            .collect();
        Self { summary, tasks }
    }
}

impl Serialize for SinglePackageRunSummary<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.summary
            .json(self.tasks.iter().collect(), None)
            .serialize(serializer)
    }
}

impl<'a> RunSummary<'a> {
    fn emit_completed(&self) {
        let Some(execution) = self.execution.as_ref() else {
            return;
        };
        let Some(run_events) = &self.run_events else {
            return;
        };
        let event = RunCompleted {
            run_id: self.id.to_string(),
            turbo_version: self.turbo_version.to_string(),
            duration_ms: execution.end_time - execution.start_time,
            attempted_tasks: execution.attempted() as u64,
            failed_tasks: execution.failed() as u64,
            cached_tasks: execution.cached() as u64,
            exit_code: execution.exit_code,
            scm_branch: self.scm.branch().map(str::to_owned),
            scm_revision: self.scm.sha().map(str::to_owned),
            tasks: self.tasks.iter().map(completed_task).collect(),
        };
        run_events.emit(RunEvent::RunCompleted(event));
    }

    #[tracing::instrument(skip(self, pkg_dep_graph, ui))]
    async fn finish(
        mut self,
        end_time: DateTime<Local>,
        exit_code: i32,
        pkg_dep_graph: &PackageGraph,
        ui: ColorConfig,
        is_watch: bool,
    ) -> Result<(), Error> {
        if let Some(handle) = self.observability_handle.take() {
            if !matches!(self.run_type, RunType::DryJson | RunType::DryText) {
                self.emit_completed();
            }
            handle.shutdown();
        }

        if matches!(self.run_type, RunType::DryJson | RunType::DryText) {
            return self.close_dry_run(pkg_dep_graph, ui);
        }

        if self.should_save
            && let Err(err) = self.save().await
        {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Summary),
                format!("Error writing run summary: {err}"),
            )
            .emit()
        }

        if !is_watch && let Some(execution) = &self.execution {
            let path = self.get_path();
            let failed_tasks = self.get_failed_tasks();
            execution.print(ui, path, failed_tasks);
        }

        Ok(())
    }

    #[tracing::instrument(skip_all)]
    fn close_dry_run(
        &mut self,
        pkg_dep_graph: &PackageGraph,
        ui: ColorConfig,
    ) -> Result<(), Error> {
        if matches!(self.run_type, RunType::DryJson) {
            self.normalize();

            let stdout = turborepo_stdio::stdout();
            let mut writer = io::BufWriter::new(stdout.lock());
            if self.monorepo {
                write_pretty_json(&mut writer, &*self)?;
            } else {
                let summary = SinglePackageRunSummary::new(&*self);
                write_pretty_json(&mut writer, &summary)?;
            }
            writer.flush().map_err(|source| crate::tracker::Error::IO {
                operation: "close_dry_run",
                source,
            })?;
            return Ok(());
        }

        self.format_and_print_text(pkg_dep_graph, ui)
    }

    #[tracing::instrument(skip_all)]
    fn format_and_print_text(
        &mut self,
        pkg_dep_graph: &PackageGraph,
        ui: ColorConfig,
    ) -> Result<(), Error> {
        let stdout = turborepo_stdio::stdout();
        let mut out = io::BufWriter::with_capacity(TEXT_OUTPUT_BUFFER_BYTES, stdout.lock());
        self.format_text(&mut out, pkg_dep_graph, ui)
    }

    fn format_text(
        &mut self,
        mut out: impl Write,
        pkg_dep_graph: &PackageGraph,
        ui: ColorConfig,
    ) -> Result<(), Error> {
        self.normalize();

        if self.monorepo {
            writeln!(out, "\n{}", color!(ui, BOLD_CYAN, "Packages in Scope")).map_err(
                |source| crate::tracker::Error::IO {
                    operation: "format_and_print_text",
                    source,
                },
            )?;
            let mut tab_writer = ColumnWriter::new(&mut out);
            writeln!(tab_writer, "Name\tPath\t").map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
            for pkg in &self.packages {
                if matches!(pkg, PackageName::Root) {
                    continue;
                }
                let dir = pkg_dep_graph
                    .package_task_context(pkg)
                    .ok_or_else(|| Error::MissingWorkspace((*pkg).to_owned()))?
                    .directory();

                writeln!(
                    tab_writer,
                    "{}\t{}",
                    escape_dry_run_text(pkg.as_str()),
                    escape_dry_run_text(dir.as_str())
                )
                .map_err(|source| crate::tracker::Error::IO {
                    operation: "format_and_print_text",
                    source,
                })?;
            }
            tab_writer
                .flush()
                .map_err(|source| crate::tracker::Error::IO {
                    operation: "format_and_print_text",
                    source,
                })?;
        }

        let file_count = self.global_hash_summary.files.len();

        cwriteln!(out, ui, BOLD_CYAN, "\nGlobal Hash Inputs").map_err(|source| {
            crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            }
        })?;
        let mut tab_writer = ColumnWriter::new(&mut out);
        cwriteln!(tab_writer, ui, GREY, "  Global Files\t=\t{}", file_count).map_err(|source| {
            crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            }
        })?;
        cwriteln!(
            tab_writer,
            ui,
            GREY,
            "  External Dependencies Hash\t=\t{}",
            escape_dry_run_text(self.global_hash_summary.hash_of_external_dependencies)
        )
        .map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;
        cwriteln!(
            tab_writer,
            ui,
            GREY,
            "  Global Cache Key\t=\t{}",
            escape_dry_run_text(self.global_hash_summary.root_key)
        )
        .map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;
        cwriteln!(
            tab_writer,
            ui,
            GREY,
            "  Global Env Vars\t=\t{}",
            escape_dry_run_text(
                &self
                    .global_hash_summary
                    .environment_variables
                    .specified
                    .env
                    .join(", ")
            )
        )
        .map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;
        cwriteln!(
            tab_writer,
            ui,
            GREY,
            "  Global Env Vars Values\t=\t{}",
            escape_dry_run_text(
                &self
                    .global_hash_summary
                    .environment_variables
                    .configured
                    .as_deref()
                    .unwrap_or_default()
                    .join(", ")
            )
        )
        .map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;
        cwriteln!(
            tab_writer,
            ui,
            GREY,
            "  Inferred Global Env Vars Values\t=\t{}",
            escape_dry_run_text(
                &self
                    .global_hash_summary
                    .environment_variables
                    .inferred
                    .as_deref()
                    .unwrap_or_default()
                    .join(", ")
            )
        )
        .map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;
        cwriteln!(
            tab_writer,
            ui,
            GREY,
            "  Global Passed Through Env Vars\t=\t{}",
            escape_dry_run_text(
                &self
                    .global_hash_summary
                    .environment_variables
                    .specified
                    .pass_through_env
                    .unwrap_or_default()
                    .join(", ")
            )
        )
        .map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;
        cwriteln!(
            tab_writer,
            ui,
            GREY,
            "  Global Passed Through Env Vars Values\t=\t{}",
            escape_dry_run_text(
                &self
                    .global_hash_summary
                    .environment_variables
                    .pass_through
                    .as_deref()
                    .unwrap_or_default()
                    .join(", ")
            )
        )
        .map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;
        cwriteln!(
            tab_writer,
            ui,
            GREY,
            "  Engines Values\t=\t{}",
            escape_dry_run_text(
                &self
                    .global_hash_summary
                    .engines
                    .as_ref()
                    .map(|engines| engines
                        .iter()
                        .map(|(key, value)| format!("{key}={value}"))
                        .join(", "))
                    .unwrap_or_default()
            )
        )
        .map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;

        tab_writer
            .flush()
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
        writeln!(out).map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;
        cwriteln!(out, ui, BOLD_CYAN, "Tasks to Run").map_err(|source| {
            crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            }
        })?;

        for task in &self.tasks {
            if self.monorepo {
                cwriteln!(
                    out,
                    ui,
                    BOLD,
                    "{}",
                    escape_dry_run_text(&task.task_id.to_string())
                )
                .map_err(|source| crate::tracker::Error::IO {
                    operation: "format_and_print_text",
                    source,
                })?;
            } else {
                cwriteln!(
                    out,
                    ui,
                    BOLD,
                    "{}",
                    escape_dry_run_text(task.task_id.task())
                )
                .map_err(|source| crate::tracker::Error::IO {
                    operation: "format_and_print_text",
                    source,
                })?;
            };

            let mut tab_writer = ColumnWriter::new(&mut out);
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Task\t=\t{}",
                escape_dry_run_text(&task.task)
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
            if self.monorepo {
                cwriteln!(
                    tab_writer,
                    ui,
                    GREY,
                    "  Package\t=\t{}",
                    escape_dry_run_text(&task.package)
                )
                .map_err(|source| crate::tracker::Error::IO {
                    operation: "format_and_print_text",
                    source,
                })?;
            }
            let hash = task
                .shared
                .hash
                .as_deref()
                .or(task.shared.hash_reason.as_deref())
                .unwrap_or("<unknown>");
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Hash\t=\t{}",
                escape_dry_run_text(hash)
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Cached (Local)\t=\t{}",
                &task.shared.cache.local
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Cached (Remote)\t=\t{}",
                &task.shared.cache.remote
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;

            if self.monorepo
                && let Some(directory) = &task.shared.directory
            {
                cwriteln!(
                    tab_writer,
                    ui,
                    GREY,
                    "  Directory\t=\t{}",
                    escape_dry_run_text(directory)
                )
                .map_err(|source| crate::tracker::Error::IO {
                    operation: "format_and_print_text",
                    source,
                })?;
            }
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Command\t=\t{}",
                escape_dry_run_text(&task.shared.command)
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Outputs\t=\t{}",
                escape_dry_run_text(
                    &task
                        .shared
                        .outputs
                        .as_ref()
                        .map_or_else(String::new, |outputs| outputs.join(", "))
                )
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Log File\t=\t{}",
                escape_dry_run_text(task.shared.log_file.as_deref().unwrap_or_default())
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;

            let dependencies = if !self.monorepo {
                task.shared
                    .dependencies
                    .iter()
                    .map(|dep| dep.task())
                    .join(", ")
            } else {
                task.shared.dependencies.iter().join(", ")
            };

            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Dependencies\t=\t{}",
                escape_dry_run_text(&dependencies)
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;

            let dependents = if !self.monorepo {
                task.shared
                    .dependents
                    .iter()
                    .map(|dep| dep.task())
                    .join(", ")
            } else {
                task.shared.dependents.iter().join(", ")
            };

            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Dependents\t=\t{}",
                escape_dry_run_text(&dependents)
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;

            let with = task.shared.with.iter().join(", ");
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  With\t=\t{}",
                escape_dry_run_text(&with)
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;

            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Inputs Files Considered\t=\t{}",
                task.shared.inputs.len()
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;

            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Env Vars\t=\t{}",
                escape_dry_run_text(&task.shared.environment_variables.specified.env.join(", "))
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Env Vars Values\t=\t{}",
                escape_dry_run_text(&task.shared.environment_variables.configured.join(", "))
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Inferred Env Vars Values\t=\t{}",
                escape_dry_run_text(&task.shared.environment_variables.inferred.join(", "))
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;

            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Passed Through Env Vars\t=\t{}",
                escape_dry_run_text(
                    &task
                        .shared
                        .environment_variables
                        .specified
                        .pass_through_env
                        .as_ref()
                        .map_or_else(String::new, |pass_through_env| {
                            pass_through_env.join(", ")
                        })
                )
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;
            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Passed Through Env Vars Values\t=\t{}",
                escape_dry_run_text(
                    &task
                        .shared
                        .environment_variables
                        .pass_through
                        .as_ref()
                        .map_or_else(String::new, |vars| vars.join(", "))
                )
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;

            if let Ok(task_definition_json) =
                serde_json::to_string(&task.shared.resolved_task_definition)
            {
                cwriteln!(
                    tab_writer,
                    ui,
                    GREY,
                    "  Resolved Task Definition\t=\t{}",
                    escape_dry_run_text(&task_definition_json)
                )
                .map_err(|source| crate::tracker::Error::IO {
                    operation: "format_and_print_text",
                    source,
                })?;
            }

            cwriteln!(
                tab_writer,
                ui,
                GREY,
                "  Framework\t=\t{}",
                escape_dry_run_text(&task.shared.framework)
            )
            .map_err(|source| crate::tracker::Error::IO {
                operation: "format_and_print_text",
                source,
            })?;

            tab_writer
                .flush()
                .map_err(|source| crate::tracker::Error::IO {
                    operation: "format_and_print_text",
                    source,
                })?;
        }

        out.flush().map_err(|source| crate::tracker::Error::IO {
            operation: "format_and_print_text",
            source,
        })?;
        Ok(())
    }

    fn format_json(&mut self) -> Result<String, Error> {
        self.normalize();

        let mut rendered_json = if self.monorepo {
            serde_json::to_string_pretty(&self)
        } else {
            let monorepo_rsm = SinglePackageRunSummary::new(&*self);
            serde_json::to_string_pretty(&monorepo_rsm)
        }?;
        rendered_json.push('\n');
        Ok(rendered_json)
    }

    fn normalize(&mut self) {
        if matches!(self.run_type, RunType::DryJson) {
            self.execution = None;
        }

        if !self.monorepo {
            self.packages.clear();
        }

        self.tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));

        for task in &mut self.tasks {
            task.shared.dependencies.sort();
            task.shared.dependents.sort();
        }
    }

    fn get_path(&self) -> AbsoluteSystemPathBuf {
        let filename = format!("{}.json", self.id);

        self.repo_root
            .join_components(&[".turbo", "runs", &filename])
    }

    fn get_failed_tasks(&self) -> Vec<&TaskSummary> {
        self.tasks
            .iter()
            .filter(|task| {
                task.shared
                    .execution
                    .as_ref()
                    .is_some_and(|e| e.is_failure())
            })
            .collect()
    }

    async fn save(&mut self) -> Result<(), Error> {
        let json = self.format_json()?;
        let summary_path = self.get_path();

        tokio::task::spawn_blocking(move || -> Result<(), Error> {
            summary_path
                .ensure_dir()
                .map_err(|source| crate::tracker::Error::IO {
                    operation: "save",
                    source,
                })?;
            summary_path.create_with_contents(json).map_err(|source| {
                crate::tracker::Error::IO {
                    operation: "save",
                    source,
                }
            })?;
            Ok(())
        })
        .await
        .map_err(Error::StateThread)??;

        Ok(())
    }
}

fn completed_task(task: &TaskSummary) -> CompletedTask {
    let execution = task.shared.execution.as_ref();
    CompletedTask {
        task_id: task.task_id.to_string(),
        task: task.task.clone(),
        package: task.package.clone(),
        hash: task
            .shared
            .hash
            .as_ref()
            .map_or_else(String::new, ToString::to_string),
        external_inputs_hash: task.shared.hash_of_external_dependencies.clone(),
        command: task.shared.command.clone(),
        duration_ms: execution.map(|exec| exec.end_time - exec.start_time),
        cache_status: task.shared.cache.status(),
        cache_source: task.shared.cache.source(),
        exit_code: execution.and_then(|exec| exec.exit_code),
    }
}

const TEXT_OUTPUT_BUFFER_BYTES: usize = 64 * 1024;

fn escape_dry_run_text(text: &str) -> Cow<'_, str> {
    let needs_escape =
        text.chars().any(is_unsafe_dry_run_char) || text.contains("::") || text.contains("##[");
    if !needs_escape {
        return Cow::Borrowed(text);
    }

    let mut escaped = String::with_capacity(text.len() + 8);
    let mut previous = None;
    let mut hashes = 0usize;
    for c in text.chars() {
        if is_unsafe_dry_run_char(c) {
            escaped.extend(c.escape_default());
            previous = None;
            hashes = 0;
        } else if c == ':' {
            if previous == Some(':') {
                escaped.push('\\');
            }
            escaped.push(':');
            previous = Some(':');
            hashes = 0;
        } else if c == '#' {
            escaped.push('#');
            previous = Some('#');
            hashes += 1;
        } else if c == '[' && hashes >= 2 {
            escaped.push('\\');
            escaped.push('[');
            previous = Some('[');
            hashes = 0;
        } else {
            escaped.push(c);
            previous = Some(c);
            hashes = 0;
        }
    }
    Cow::Owned(escaped)
}

fn is_unsafe_dry_run_char(c: char) -> bool {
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

struct JsonDelimiterWriter<'a, W: Write> {
    writer: &'a mut W,
    previous_was_colon: bool,
    hashes: usize,
}

impl<'a, W: Write> JsonDelimiterWriter<'a, W> {
    fn new(writer: &'a mut W) -> Self {
        Self {
            writer,
            previous_was_colon: false,
            hashes: 0,
        }
    }
}

impl<W: Write> Write for JsonDelimiterWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut start = 0;
        for (index, &byte) in buf.iter().enumerate() {
            match byte {
                b':' if self.previous_was_colon => {
                    self.writer.write_all(&buf[start..index])?;
                    self.writer.write_all(b"\\u003a")?;
                    start = index + 1;
                }
                b'[' if self.hashes >= 2 => {
                    self.writer.write_all(&buf[start..index])?;
                    self.writer.write_all(b"\\u005b")?;
                    start = index + 1;
                }
                _ => {}
            }
            match byte {
                b':' => {
                    self.previous_was_colon = true;
                    self.hashes = 0;
                }
                b'#' => {
                    self.previous_was_colon = false;
                    self.hashes += 1;
                }
                _ => {
                    self.previous_was_colon = false;
                    self.hashes = 0;
                }
            }
        }
        self.writer.write_all(&buf[start..])?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

fn write_pretty_json(writer: &mut impl Write, value: &impl Serialize) -> Result<(), Error> {
    serde_json::to_writer_pretty(&mut JsonDelimiterWriter::new(writer), value)?;
    writer
        .write_all(b"\n\n")
        .map_err(|source| crate::tracker::Error::IO {
            operation: "write_pretty_json",
            source,
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use serde_json::json;
    use turborepo_task_id::TaskId;
    use turborepo_types::{HashTrackerCacheHitMetadata, TaskDefinition};

    use super::*;
    use crate::{
        GlobalEnvConfiguration, GlobalEnvVarSummary, TaskCacheSummary, TaskEnvConfiguration,
        TaskEnvVarSummary, TaskSummaryTaskDefinition,
        task::{SharedTaskSummary, TaskSummary},
    };

    fn task_summary() -> TaskSummary {
        TaskSummary {
            task_id: TaskId::new("pkg", "build"),
            task: "build".to_string(),
            package: "pkg".to_string(),
            shared: SharedTaskSummary {
                hash: Some(Arc::from("hash")),
                hash_reason: None,
                inputs: BTreeMap::new(),
                hash_of_external_dependencies: String::new(),
                cache: TaskCacheSummary::from(None::<HashTrackerCacheHitMetadata>),
                command: "echo build".to_string(),
                cli_arguments: Vec::new(),
                outputs: None,
                excluded_outputs: None,
                log_file: None,
                directory: Some("pkg".to_string()),
                dependencies: Vec::new(),
                dependents: Vec::new(),
                with: Vec::new(),
                resolved_task_definition: TaskSummaryTaskDefinition::from(TaskDefinition::default()),
                expanded_outputs: Vec::new(),
                framework: String::new(),
                env_mode: EnvMode::Strict,
                environment_variables: TaskEnvVarSummary {
                    specified: TaskEnvConfiguration {
                        env: Vec::new(),
                        pass_through_env: None,
                    },
                    configured: Vec::new(),
                    inferred: Vec::new(),
                    pass_through: None,
                },
                execution: None,
            },
        }
    }

    fn single_package_summary(package: &PackageName) -> RunSummary<'_> {
        RunSummary {
            id: Ksuid::new(None, None),
            version: RUN_SUMMARY_SCHEMA_VERSION.to_string(),
            turbo_version: "2.0.0",
            monorepo: false,
            global_hash_summary: GlobalHashSummary {
                root_key: "root-key",
                files: BTreeMap::new(),
                hash_of_external_dependencies: "",
                hash_of_internal_dependencies: "",
                environment_variables: GlobalEnvVarSummary {
                    specified: GlobalEnvConfiguration {
                        env: &[],
                        pass_through_env: None,
                    },
                    configured: None,
                    inferred: None,
                    pass_through: None,
                },
                engines: None,
            },
            execution: None,
            packages: vec![package],
            env_mode: EnvMode::Strict,
            framework_inference: true,
            tasks: vec![task_summary()],
            user: "user".to_string(),
            scm: serde_json::from_value(json!({ "type": "git", "sha": null, "branch": null }))
                .expect("scm state deserializes"),
            repo_root: AbsoluteSystemPath::new(if cfg!(windows) { r"C:\repo" } else { "/repo" })
                .expect("absolute path"),
            should_save: false,
            run_type: RunType::Real,
            observability_handle: None,
            run_events: None,
        }
    }

    #[test]
    fn single_package_json_is_the_run_summary_viewed_without_packages() {
        let package = PackageName::from("pkg");
        let summary = single_package_summary(&package);

        let monorepo = serde_json::to_value(&summary).expect("summary serializes");
        let single = serde_json::to_value(SinglePackageRunSummary::new(&summary))
            .expect("single package view serializes");
        let (monorepo, single) = (
            monorepo.as_object().expect("summary is an object"),
            single.as_object().expect("view is an object"),
        );

        assert!(
            !single.contains_key("packages"),
            "a single package lists none"
        );
        assert!(monorepo.contains_key("packages"));
        for (key, value) in single {
            if key == "tasks" {
                continue;
            }
            assert_eq!(
                monorepo.get(key),
                Some(value),
                "`{key}` must come from the run summary"
            );
        }
        let mut keys: Vec<&String> = monorepo.keys().filter(|key| *key != "packages").collect();
        keys.sort();
        let mut view_keys: Vec<&String> = single.keys().collect();
        view_keys.sort();
        assert_eq!(view_keys, keys);

        assert_eq!(single["tasks"][0]["taskId"], json!("build"));
        assert_eq!(monorepo["tasks"][0]["taskId"], json!("pkg#build"));
        assert_eq!(single["tasks"][0]["task"], monorepo["tasks"][0]["task"]);
        assert_eq!(single["frameworkInference"], json!(true));
    }

    #[test]
    fn pretty_json_preserves_terminator_bytes() {
        let mut output = Vec::new();
        write_pretty_json(&mut output, &serde_json::json!({ "key": "value" })).unwrap();

        assert_eq!(output, b"{\n  \"key\": \"value\"\n}\n\n");
    }

    #[test]
    fn pretty_json_neutralizes_workflow_delimiters_without_changing_values() {
        let value = json!({
            "command": "echo ::error::forged && echo ##[stop-commands]token"
        });
        let mut output = Vec::new();
        write_pretty_json(&mut output, &value).unwrap();
        let text = String::from_utf8(output).unwrap();

        assert!(!text.contains("::"), "raw `::` remained in JSON: {text}");
        assert!(
            !text.contains("##["),
            "raw legacy delimiter remained in JSON: {text}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, value);
    }

    #[test]
    fn pretty_json_propagates_write_errors() {
        struct BrokenWriter;

        impl Write for BrokenWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed stdout"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let error = write_pretty_json(&mut BrokenWriter, &serde_json::json!({})).unwrap_err();
        assert!(matches!(error, Error::Serde(_)));
    }

    #[test]
    fn completed_task_carries_task_summary_facts() {
        use turborepo_log::CacheOutcome;

        let task = TaskSummary {
            task_id: TaskId::from_static("example.com/api".to_string(), "build".to_string()),
            task: "build".to_string(),
            package: "example.com/api".to_string(),
            shared: SharedTaskSummary {
                hash: Some(Arc::from("task-hash")),
                hash_reason: None,
                inputs: BTreeMap::new(),
                hash_of_external_dependencies: "go-resolution-hash".to_string(),
                cache: TaskCacheSummary::cache_miss(),
                command: "go build -o dist/api .".to_string(),
                cli_arguments: Vec::new(),
                outputs: Some(vec!["dist/api".to_string()]),
                excluded_outputs: None,
                log_file: None,
                directory: Some("apps/api".to_string()),
                dependencies: Vec::new(),
                dependents: Vec::new(),
                with: Vec::new(),
                resolved_task_definition: TaskSummaryTaskDefinition::default(),
                expanded_outputs: Vec::new(),
                framework: String::new(),
                env_mode: EnvMode::Strict,
                environment_variables: TaskEnvVarSummary {
                    specified: TaskEnvConfiguration {
                        env: Vec::new(),
                        pass_through_env: None,
                    },
                    configured: Vec::new(),
                    inferred: Vec::new(),
                    pass_through: None,
                },
                execution: Some(crate::task::TaskExecutionSummary {
                    start_time: 10,
                    end_time: 20,
                    error: None,
                    exit_code: Some(0),
                }),
            },
        };

        let facts = completed_task(&task);
        assert_eq!(facts.task_id, "example.com/api#build");
        assert_eq!(facts.task, "build");
        assert_eq!(facts.package, "example.com/api");
        assert_eq!(facts.command, "go build -o dist/api .");
        assert_eq!(facts.hash, "task-hash");
        assert_eq!(facts.external_inputs_hash, "go-resolution-hash");
        assert_eq!(facts.duration_ms, Some(10));
        assert_eq!(facts.exit_code, Some(0));
        assert_eq!(facts.cache_status, CacheOutcome::Miss);
        assert_eq!(facts.cache_source, None);

        let hit = TaskSummary {
            shared: SharedTaskSummary {
                cache: TaskCacheSummary::from(Some(HashTrackerCacheHitMetadata {
                    local: true,
                    remote: false,
                    time_saved: 5,
                    sha: None,
                    dirty_hash: None,
                })),
                execution: None,
                ..task.shared
            },
            ..task
        };
        let facts = completed_task(&hit);
        assert_eq!(facts.cache_status, CacheOutcome::Hit);
        assert_eq!(facts.cache_source, Some(turborepo_log::CacheSource::Local));
        assert_eq!(facts.duration_ms, None);
        assert_eq!(facts.exit_code, None);
    }

    #[test]
    fn run_summary_announces_completed_run_to_event_sinks() {
        struct CaptureRunEvents(std::sync::Mutex<Vec<RunEvent>>);

        impl turborepo_log::LogSink for CaptureRunEvents {
            fn emit(&self, _event: &turborepo_log::LogEvent) {}

            fn run_event(&self, event: &RunEvent) {
                self.0.lock().unwrap().push(event.clone());
            }
        }

        let capture = Arc::new(CaptureRunEvents(std::sync::Mutex::new(Vec::new())));
        let events = RunEventSender::new(Arc::new(turborepo_log::Logger::new(vec![Box::new(
            capture.clone(),
        )])));
        let package = PackageName::from("pkg");
        let mut summary = single_package_summary(&package);
        summary.id = Ksuid::new(None, None);
        let start = Local::now();
        let end = start + chrono::Duration::milliseconds(1500);
        summary.execution = Some(ExecutionSummary::new(
            "turbo run build".to_string(),
            crate::execution::SummaryState {
                attempted: 3,
                failed: 1,
                cached: 1,
                success: 1,
                tasks: Vec::new(),
            },
            None,
            1,
            start,
            end,
        ));
        summary.scm = serde_json::from_value(json!({
            "type": "git",
            "sha": "abc123",
            "branch": "main"
        }))
        .expect("scm state deserializes");
        summary.run_events = Some(events.clone());
        let expected_id = summary.id.to_string();
        summary.emit_completed();

        let announced = capture.0.lock().unwrap().clone();
        let [RunEvent::RunCompleted(run)] = announced.as_slice() else {
            panic!("expected one completed run event, got {announced:?}");
        };
        assert_eq!(run.run_id, expected_id);
        assert_eq!(run.turbo_version, "2.0.0");
        assert_eq!(run.duration_ms, 1500);
        assert_eq!(run.attempted_tasks, 3);
        assert_eq!(run.failed_tasks, 1);
        assert_eq!(run.cached_tasks, 1);
        assert_eq!(run.exit_code, 1);
        assert_eq!(run.scm_branch.as_deref(), Some("main"));
        assert_eq!(run.scm_revision.as_deref(), Some("abc123"));
        assert_eq!(run.tasks.len(), 1);
        assert_eq!(run.tasks[0].task_id, "pkg#build");
        assert_eq!(run.tasks[0].task, "build");
        assert_eq!(run.tasks[0].package, "pkg");
        assert_eq!(run.tasks[0].hash, "hash");
        assert_eq!(run.tasks[0].command, "echo build");
        assert_eq!(run.tasks[0].duration_ms, None);
        assert_eq!(run.tasks[0].cache_status, turborepo_log::CacheOutcome::Miss);

        let mut no_execution = single_package_summary(&package);
        no_execution.run_events = Some(events);
        no_execution.emit_completed();
        assert_eq!(
            capture.0.lock().unwrap().len(),
            1,
            "a summary without execution announces nothing"
        );
    }

    #[test]
    fn column_writer_aligns_special_characters_like_tabwriter() {
        let mut writer = ColumnWriter::new(Vec::new());
        writeln!(writer, "Name\tPath\t").unwrap();
        writeln!(writer, "alpha\t界e\u{301}").unwrap();
        writeln!(writer, "beta\t::error::").unwrap();
        writer.flush().unwrap();

        assert_eq!(
            String::from_utf8(writer.out).unwrap(),
            "Name  Path \nalpha 界e\u{301}\nbeta  ::error::\n"
        );
    }

    #[test]
    fn column_writer_aligns_escaped_special_characters_in_separate_flushes() {
        let mut writer = ColumnWriter::new(Vec::new());
        writeln!(
            writer,
            "  Command\t=\t{}",
            escape_dry_run_text("echo ::error::forged")
        )
        .unwrap();
        writeln!(
            writer,
            "  Package\t=\t{}",
            escape_dry_run_text("界e\u{301}\n::stop-commands::")
        )
        .unwrap();
        writer.flush().unwrap();
        writeln!(writer, "  Task\t=\t{}", escape_dry_run_text("short")).unwrap();
        writeln!(
            writer,
            "  Package\t=\t{}",
            escape_dry_run_text("a-longer-package")
        )
        .unwrap();
        writer.flush().unwrap();

        assert_eq!(
            String::from_utf8(writer.out).unwrap(),
            "  Command = echo :\\:error:\\:forged\n  Package = \
             界e\u{301}\\n:\\:stop-commands:\\:\n  Task    = short\n  Package = a-longer-package\n"
        );
    }

    #[test]
    fn dry_run_text_escapes_workflow_delimiters_and_control_characters() {
        assert_eq!(escape_dry_run_text("echo build"), "echo build");
        assert_eq!(
            escape_dry_run_text("echo ::error::forged"),
            "echo :\\:error:\\:forged"
        );
        assert_eq!(
            escape_dry_run_text("echo ###[stop-commands]token"),
            "echo ###\\[stop-commands]token"
        );
        assert_eq!(
            escape_dry_run_text("echo ok\n\t\x1b[31m::stop-commands::token"),
            "echo ok\\n\\t\\u{1b}[31m:\\:stop-commands:\\:token"
        );
    }

    fn task_with(
        package: &'static str,
        task: &'static str,
        cache: TaskCacheSummary,
        dependencies: Vec<TaskId<'static>>,
        dependents: Vec<TaskId<'static>>,
        execution: Option<crate::task::TaskExecutionSummary>,
    ) -> TaskSummary {
        let mut summary = task_summary();
        summary.task_id = TaskId::new(package, task);
        summary.task = task.to_string();
        summary.package = package.to_string();
        summary.shared.cache = cache;
        summary.shared.dependencies = dependencies;
        summary.shared.dependents = dependents;
        summary.shared.execution = execution;
        summary.shared.directory = Some(format!("packages/{package}"));
        summary
    }

    #[test]
    fn run_summary_json_distinguishes_absent_null_and_empty_fields() {
        let app = PackageName::from("app");
        let lib = PackageName::from("lib");
        let start = Local::now();
        let end = start + chrono::Duration::milliseconds(25);
        let env_list = vec!["SOME_ENV_VAR".to_string()];
        let empty_env: Vec<String> = Vec::new();
        let engines = BTreeMap::from([("node", ">=18")]);

        for monorepo in [true, false] {
            for dry_json in [true, false] {
                for empty_scope in [true, false] {
                    let mut summary = single_package_summary(&app);
                    summary.monorepo = monorepo;
                    summary.run_type = if dry_json {
                        RunType::DryJson
                    } else {
                        RunType::Real
                    };
                    summary.packages = if empty_scope {
                        Vec::new()
                    } else {
                        vec![&app, &lib]
                    };
                    summary.tasks = if empty_scope {
                        Vec::new()
                    } else {
                        vec![
                            task_with(
                                "app",
                                "test",
                                TaskCacheSummary::cache_miss(),
                                vec![TaskId::new("app", "build")],
                                Vec::new(),
                                None,
                            ),
                            task_with(
                                "app",
                                "build",
                                TaskCacheSummary::cache_miss(),
                                Vec::new(),
                                vec![TaskId::new("app", "test")],
                                None,
                            ),
                        ]
                    };
                    summary.execution = Some(ExecutionSummary::new(
                        "turbo run build".to_string(),
                        SummaryState {
                            attempted: usize::from(!empty_scope) * 2,
                            success: usize::from(!empty_scope) * 2,
                            cached: 0,
                            failed: 0,
                            tasks: Vec::new(),
                        },
                        None,
                        0,
                        start,
                        end,
                    ));
                    summary.global_hash_summary = GlobalHashSummary {
                        root_key: "root-key",
                        files: BTreeMap::new(),
                        hash_of_external_dependencies: "",
                        hash_of_internal_dependencies: "",
                        environment_variables: GlobalEnvVarSummary {
                            specified: GlobalEnvConfiguration {
                                env: if empty_scope { &empty_env } else { &env_list },
                                pass_through_env: if empty_scope { None } else { Some(&empty_env) },
                            },
                            configured: if empty_scope { None } else { Some(Vec::new()) },
                            inferred: if empty_scope { None } else { Some(Vec::new()) },
                            pass_through: if empty_scope { None } else { Some(Vec::new()) },
                        },
                        engines: (!empty_scope).then(|| engines.clone()),
                    };

                    let rendered = summary.format_json().unwrap();
                    let json: serde_json::Value = serde_json::from_str(&rendered).unwrap();
                    let obj = json.as_object().unwrap();

                    assert_eq!(obj.get("monorepo"), Some(&json!(monorepo)));
                    assert_eq!(obj.contains_key("execution"), !dry_json);
                    assert_eq!(obj.contains_key("packages"), monorepo);
                    if monorepo {
                        let expected_pkgs = if empty_scope {
                            json!([])
                        } else {
                            json!(["app", "lib"])
                        };
                        assert_eq!(obj.get("packages"), Some(&expected_pkgs));
                    }

                    let tasks = obj["tasks"].as_array().unwrap();
                    if empty_scope {
                        assert!(tasks.is_empty());
                    } else if monorepo {
                        let ids: Vec<_> = tasks
                            .iter()
                            .map(|t| t["taskId"].as_str().unwrap())
                            .collect();
                        assert_eq!(ids, vec!["app#build", "app#test"]);
                        assert!(tasks[0].get("package").is_some());
                        assert!(tasks[0].get("directory").is_some());
                    } else {
                        let ids: Vec<_> = tasks
                            .iter()
                            .map(|t| t["taskId"].as_str().unwrap())
                            .collect();
                        assert_eq!(ids, vec!["build", "test"]);
                        assert!(tasks[0].get("package").is_none());
                        assert!(tasks[0].get("directory").is_none());
                        assert_eq!(tasks[0]["dependents"], json!(["test"]));
                        assert_eq!(tasks[1]["dependencies"], json!(["build"]));
                    }

                    let global = obj["globalCacheInputs"].as_object().unwrap();
                    assert_eq!(global.get("files"), Some(&json!({})));
                    assert_eq!(global.get("hashOfExternalDependencies"), Some(&json!("")));
                    assert_eq!(global.get("hashOfInternalDependencies"), Some(&json!("")));
                    assert_eq!(
                        global.get("engines"),
                        Some(&if empty_scope {
                            json!(null)
                        } else {
                            json!({ "node": ">=18" })
                        })
                    );
                    let global_env = global["environmentVariables"].as_object().unwrap();
                    let specified = global_env["specified"].as_object().unwrap();
                    if empty_scope {
                        assert_eq!(specified.get("env"), Some(&json!([])));
                        assert_eq!(specified.get("passThroughEnv"), Some(&json!(null)));
                        assert_eq!(global_env.get("configured"), Some(&json!(null)));
                        assert_eq!(global_env.get("inferred"), Some(&json!(null)));
                        assert_eq!(global_env.get("passthrough"), Some(&json!(null)));
                    } else {
                        assert_eq!(specified.get("env"), Some(&json!(["SOME_ENV_VAR"])));
                        assert_eq!(specified.get("passThroughEnv"), Some(&json!([])));
                        assert_eq!(global_env.get("configured"), Some(&json!([])));
                        assert_eq!(global_env.get("inferred"), Some(&json!([])));
                        assert_eq!(global_env.get("passthrough"), Some(&json!([])));
                    }

                    assert_eq!(
                        obj["scm"],
                        json!({ "type": "git", "sha": null, "branch": null })
                    );
                }
            }
        }
    }

    #[test]
    fn run_report_and_summary_keep_stable_task_ids_across_permutations() {
        let app = PackageName::from("app");
        let lib = PackageName::from("lib");
        let root = PackageName::Root;
        let canonical = [
            task_with(
                "//",
                "build",
                TaskCacheSummary::cache_miss(),
                vec![TaskId::new("lib", "build"), TaskId::new("app", "build")],
                Vec::new(),
                None,
            ),
            task_with(
                "app",
                "build",
                TaskCacheSummary::cache_miss(),
                vec![TaskId::new("lib", "build")],
                vec![TaskId::new("app", "test"), TaskId::new("//", "build")],
                None,
            ),
            task_with(
                "app",
                "test",
                TaskCacheSummary::cache_miss(),
                vec![TaskId::new("app", "build")],
                Vec::new(),
                None,
            ),
            task_with(
                "lib",
                "build",
                TaskCacheSummary::cache_miss(),
                Vec::new(),
                vec![TaskId::new("app", "build"), TaskId::new("//", "build")],
                None,
            ),
        ];

        let expected_ids = ["//#build", "app#build", "app#test", "lib#build"];
        let mut baseline_json = None;

        for perm in (0..canonical.len()).permutations(canonical.len()) {
            let mut summary = single_package_summary(&app);
            summary.monorepo = true;
            summary.run_type = RunType::DryJson;
            summary.packages = vec![&root, &app, &lib];
            summary.tasks = perm.into_iter().map(|i| canonical[i].clone()).collect();

            let report = RunReport::from_summary(&summary);
            let report_ids: Vec<String> = report
                .tasks()
                .iter()
                .map(|t| t.task_id.to_string())
                .collect();
            assert_eq!(report_ids, expected_ids);
            for id in expected_ids {
                assert!(report.task(id).is_some(), "expected report task `{id}`");
            }
            assert!(report.task("build").is_none());
            assert!(report.task("missing#build").is_none());

            let rendered: serde_json::Value =
                serde_json::from_str(&summary.format_json().unwrap()).unwrap();
            let tasks = rendered["tasks"].as_array().unwrap();
            let json_ids: Vec<_> = tasks
                .iter()
                .map(|t| t["taskId"].as_str().unwrap())
                .collect();
            assert_eq!(json_ids, expected_ids);
            assert_eq!(tasks[0]["dependencies"], json!(["app#build", "lib#build"]));
            assert_eq!(tasks[1]["dependents"], json!(["//#build", "app#test"]));
            assert_eq!(tasks[3]["dependents"], json!(["//#build", "app#build"]));

            if let Some(expected) = &baseline_json {
                assert_eq!(&rendered["tasks"], expected);
            } else {
                baseline_json = Some(rendered["tasks"].clone());
            }
        }
    }

    #[test]
    fn run_report_projects_execution_counts_and_cache_statuses() {
        use turborepo_log::{CacheOutcome, CacheSource};

        let app = PackageName::from("app");
        let lib = PackageName::from("lib");
        let start = Local::now();
        let end = start + chrono::Duration::milliseconds(40);
        let local_hit = || {
            TaskCacheSummary::from(Some(HashTrackerCacheHitMetadata {
                local: true,
                remote: false,
                time_saved: 12,
                sha: None,
                dirty_hash: None,
            }))
        };
        let remote_hit = || {
            TaskCacheSummary::from(Some(HashTrackerCacheHitMetadata {
                local: false,
                remote: true,
                time_saved: 34,
                sha: Some("deadbeef".into()),
                dirty_hash: None,
            }))
        };

        let mut dry = single_package_summary(&app);
        dry.monorepo = true;
        dry.run_type = RunType::DryJson;
        dry.packages = vec![&app, &lib];
        dry.execution = Some(ExecutionSummary::new(
            "turbo run build --dry=json".to_string(),
            SummaryState::default(),
            None,
            0,
            start,
            end,
        ));
        dry.tasks = vec![
            task_with("lib", "build", remote_hit(), Vec::new(), Vec::new(), None),
            task_with(
                "app",
                "test",
                TaskCacheSummary::cache_miss(),
                Vec::new(),
                Vec::new(),
                None,
            ),
            task_with("app", "build", local_hit(), Vec::new(), Vec::new(), None),
        ];

        let dry_report = RunReport::from_summary(&dry);
        assert_eq!(dry_report.exit_code(), 0);
        assert_eq!(dry_report.attempted(), 0);
        assert_eq!(dry_report.cached(), 0);
        assert_eq!(dry_report.success(), 0);
        assert_eq!(dry_report.failed(), 0);
        assert!(!dry_report.full_turbo());
        assert_eq!(dry_report.packages(), &[app.clone(), lib.clone()]);
        assert_eq!(dry_report.tasks().len(), 3);
        for task in dry_report.tasks() {
            assert!(task.shared.execution.is_none());
        }
        let app_build = dry_report.task("app#build").unwrap();
        assert_eq!(app_build.shared.cache.status(), CacheOutcome::Hit);
        assert_eq!(app_build.shared.cache.source(), Some(CacheSource::Local));
        assert!(app_build.shared.cache.local && !app_build.shared.cache.remote);
        let lib_build = dry_report.task("lib#build").unwrap();
        assert_eq!(lib_build.shared.cache.status(), CacheOutcome::Hit);
        assert_eq!(lib_build.shared.cache.source(), Some(CacheSource::Remote));
        assert!(!lib_build.shared.cache.local && lib_build.shared.cache.remote);
        let app_test = dry_report.task("app#test").unwrap();
        assert_eq!(app_test.shared.cache.status(), CacheOutcome::Miss);
        assert_eq!(app_test.shared.cache.source(), None);
        assert!(!app_test.shared.cache.local && !app_test.shared.cache.remote);

        let mut mixed = single_package_summary(&app);
        mixed.monorepo = true;
        mixed.run_type = RunType::Real;
        mixed.packages = vec![&app, &lib];
        mixed.execution = Some(ExecutionSummary::new(
            "turbo run build".to_string(),
            SummaryState {
                attempted: 6,
                success: 1,
                cached: 2,
                failed: 2,
                tasks: Vec::new(),
            },
            None,
            1,
            start,
            end,
        ));
        mixed.tasks = vec![
            task_with(
                "app",
                "build",
                TaskCacheSummary::cache_miss(),
                Vec::new(),
                Vec::new(),
                Some(crate::task::TaskExecutionSummary {
                    start_time: 10,
                    end_time: 20,
                    error: None,
                    exit_code: Some(0),
                }),
            ),
            task_with(
                "app",
                "lint",
                local_hit(),
                Vec::new(),
                Vec::new(),
                Some(crate::task::TaskExecutionSummary {
                    start_time: 10,
                    end_time: 12,
                    error: None,
                    exit_code: Some(0),
                }),
            ),
            task_with(
                "lib",
                "build",
                remote_hit(),
                Vec::new(),
                Vec::new(),
                Some(crate::task::TaskExecutionSummary {
                    start_time: 10,
                    end_time: 15,
                    error: None,
                    exit_code: Some(0),
                }),
            ),
            task_with(
                "app",
                "test",
                TaskCacheSummary::cache_miss(),
                Vec::new(),
                Vec::new(),
                Some(crate::task::TaskExecutionSummary {
                    start_time: 20,
                    end_time: 30,
                    error: Some("command exited with 1".into()),
                    exit_code: Some(1),
                }),
            ),
            task_with(
                "lib",
                "test",
                TaskCacheSummary::cache_miss(),
                Vec::new(),
                Vec::new(),
                Some(crate::task::TaskExecutionSummary {
                    start_time: 20,
                    end_time: 21,
                    error: Some("spawn failed".into()),
                    exit_code: None,
                }),
            ),
        ];

        let mixed_report = RunReport::from_summary(&mixed);
        assert_eq!(mixed_report.exit_code(), 1);
        assert_eq!(mixed_report.attempted(), 6);
        assert_eq!(mixed_report.success(), 1);
        assert_eq!(mixed_report.cached(), 2);
        assert_eq!(mixed_report.failed(), 2);
        assert!(!mixed_report.full_turbo());
        assert!(
            !mixed_report
                .task("app#build")
                .unwrap()
                .shared
                .execution
                .as_ref()
                .unwrap()
                .is_failure()
        );
        assert!(
            mixed_report
                .task("app#test")
                .unwrap()
                .shared
                .execution
                .as_ref()
                .unwrap()
                .is_failure()
        );
        assert!(
            mixed_report
                .task("lib#test")
                .unwrap()
                .shared
                .execution
                .as_ref()
                .unwrap()
                .is_failure()
        );
        let mixed_json: serde_json::Value =
            serde_json::from_str(&mixed.format_json().unwrap()).unwrap();
        assert_eq!(mixed_json["execution"]["attempted"], 6);
        assert_eq!(mixed_json["execution"]["success"], 1);
        assert_eq!(mixed_json["execution"]["cached"], 2);
        assert_eq!(mixed_json["execution"]["failed"], 2);
        assert_eq!(mixed_json["execution"]["exitCode"], 1);

        let mut full_turbo = single_package_summary(&app);
        full_turbo.execution = Some(ExecutionSummary::new(
            "turbo run build".to_string(),
            SummaryState {
                attempted: 2,
                success: 0,
                cached: 2,
                failed: 0,
                tasks: Vec::new(),
            },
            None,
            0,
            start,
            end,
        ));
        let full_turbo_report = RunReport::from_summary(&full_turbo);
        assert!(full_turbo_report.full_turbo());
        assert_eq!(full_turbo_report.attempted(), 2);
        assert_eq!(full_turbo_report.cached(), 2);

        let mut empty = single_package_summary(&app);
        empty.packages.clear();
        empty.tasks.clear();
        empty.execution = None;
        let empty_report = RunReport::from_summary(&empty);
        assert_eq!(empty_report.exit_code(), 0);
        assert_eq!(empty_report.attempted(), 0);
        assert_eq!(empty_report.cached(), 0);
        assert_eq!(empty_report.success(), 0);
        assert_eq!(empty_report.failed(), 0);
        assert!(!empty_report.full_turbo());
        assert!(empty_report.packages().is_empty());
        assert!(empty_report.tasks().is_empty());
    }

    async fn two_package_graph(root: &AbsoluteSystemPath) -> PackageGraph {
        use turborepo_repository::{
            discovery::{DiscoveryResponse, WorkspaceData},
            package_json::PackageJson,
            package_manager::JsPackageManager,
        };

        let app_manifest = root.join_components(&["apps", "my-app", "package.json"]);
        let util_manifest = root.join_components(&["packages", "util", "package.json"]);
        let response = DiscoveryResponse {
            package_manager: JsPackageManager::npm(),
            workspaces: [app_manifest.clone(), util_manifest.clone()]
                .into_iter()
                .map(|path| WorkspaceData::new(path, None).unwrap())
                .collect(),
        };
        let manifests = HashMap::from([
            (
                app_manifest,
                PackageJson::from_value(json!({
                    "name": "my-app", "scripts": { "build": "echo app" }
                }))
                .unwrap(),
            ),
            (
                util_manifest,
                PackageJson::from_value(json!({
                    "name": "util", "scripts": { "build": "echo util" }
                }))
                .unwrap(),
            ),
        ]);
        turborepo_javascript::graph_builder(root, PackageJson::default())
            .with_package_discovery(move || {
                let response = response.clone();
                async move { Ok(response) }
            })
            .with_package_json_loader(move |path: &AbsoluteSystemPath| {
                manifests.get(path).cloned().ok_or_else(|| {
                    turborepo_repository::package_json::Error::Io {
                        operation: "manifest_loader",
                        source: io::Error::new(io::ErrorKind::NotFound, "missing"),
                    }
                })
            })
            .without_external_dependencies()
            .build()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn dry_run_text_renders_monorepo_and_single_package_sections() {
        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let graph = two_package_graph(&root).await;

        let root_pkg = PackageName::Root;
        let my_app = PackageName::from("my-app");
        let util = PackageName::from("util");
        let global_env = vec!["SOME_ENV_VAR".to_string()];

        let mut deferred_task = task_with(
            "my-app",
            "build",
            TaskCacheSummary::cache_miss(),
            vec![TaskId::new("util", "build")],
            Vec::new(),
            None,
        );
        deferred_task.shared.hash = None;
        deferred_task.shared.hash_reason =
            Some("Deferred because JIT hashing mode was used.".into());
        deferred_task.shared.command = "echo ::error::forged && echo ##[stop-commands]token".into();
        deferred_task.shared.directory = Some("apps/my-app".into());

        let mut util_task = task_with(
            "util",
            "build",
            TaskCacheSummary::from(Some(HashTrackerCacheHitMetadata {
                local: true,
                remote: false,
                time_saved: 5,
                sha: None,
                dirty_hash: None,
            })),
            Vec::new(),
            vec![TaskId::new("my-app", "build")],
            None,
        );
        util_task.shared.directory = Some("packages/util".into());
        util_task.shared.environment_variables.specified.env = vec!["NODE_ENV".into()];

        let mut monorepo = single_package_summary(&my_app);
        monorepo.monorepo = true;
        monorepo.run_type = RunType::DryText;
        monorepo.packages = vec![&root_pkg, &my_app, &util];
        monorepo.tasks = vec![util_task.clone(), deferred_task.clone()];
        monorepo
            .global_hash_summary
            .environment_variables
            .specified
            .env = &global_env;

        let mut mono_buf = Vec::new();
        monorepo
            .format_text(&mut mono_buf, &graph, ColorConfig::new(true))
            .unwrap();
        let mono_text = String::from_utf8(mono_buf).unwrap();

        assert!(mono_text.contains("Packages in Scope"));
        assert!(mono_text.contains("my-app"));
        assert!(mono_text.contains("util"));
        assert!(!mono_text.contains("//"));
        assert!(mono_text.contains("Global Hash Inputs"));
        assert!(mono_text.contains("Global Env Vars"));
        assert!(mono_text.contains("SOME_ENV_VAR"));
        assert!(mono_text.contains("Tasks to Run"));
        assert!(mono_text.contains("my-app#build"));
        assert!(mono_text.contains("Deferred because JIT hashing mode was used."));
        assert!(mono_text.contains(":\\:error:\\:forged"));
        assert!(mono_text.contains("##\\[stop-commands]token"));
        assert!(!mono_text.contains("::error::forged"));
        assert!(!mono_text.contains("##["));
        assert!(mono_text.contains("util#build"));
        assert!(mono_text.contains("Cached (Local)"));
        assert!(mono_text.contains("Env Vars"));
        assert!(mono_text.contains("NODE_ENV"));
        assert!(!mono_text.contains("Environment Variables"));

        let mut single = single_package_summary(&my_app);
        single.monorepo = false;
        single.run_type = RunType::DryText;
        single.tasks = vec![task_with(
            "//",
            "test",
            TaskCacheSummary::cache_miss(),
            vec![TaskId::new("//", "build")],
            Vec::new(),
            None,
        )];

        let mut single_buf = Vec::new();
        single
            .format_text(&mut single_buf, &graph, ColorConfig::new(true))
            .unwrap();
        let single_text = String::from_utf8(single_buf).unwrap();

        assert!(!single_text.contains("Packages in Scope"));
        assert!(!single_text.contains("  Package"));
        assert!(!single_text.contains("  Directory"));
        assert!(single_text.contains("Global Hash Inputs"));
        assert!(single_text.contains("Tasks to Run"));
        assert!(single_text.contains("  Task"));
        assert!(single_text.contains("  Dependencies"));
        assert!(single_text.contains("build"));
        assert!(!single_text.contains("//#build"));
        assert!(!single_text.contains("Environment Variables"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_tracker_to_summary_builds_typed_report_and_wire_json() {
        use turborepo_log::{CacheOutcome, CacheSource};
        use turborepo_types::HashTrackerDetailedMap;

        struct StaticEngine(HashMap<TaskId<'static>, TaskDefinition>);

        impl EngineInfo for StaticEngine {
            type TaskIter<'a> = std::iter::Empty<&'a TaskId<'static>>;

            fn task_definition(&self, task_id: &TaskId<'static>) -> Option<&TaskDefinition> {
                self.0.get(task_id)
            }

            fn dependencies(&self, _task_id: &TaskId<'static>) -> Option<Self::TaskIter<'_>> {
                Some(std::iter::empty())
            }

            fn dependents(&self, _task_id: &TaskId<'static>) -> Option<Self::TaskIter<'_>> {
                Some(std::iter::empty())
            }
        }

        struct StaticHashes(HashMap<String, Option<HashTrackerCacheHitMetadata>>);

        impl HashTrackerInfo for StaticHashes {
            fn hash(&self, task_id: &TaskId) -> Option<Arc<str>> {
                Some(Arc::from(format!("hash-{}", task_id.package())))
            }

            fn env_vars(&self, _task_id: &TaskId) -> Option<HashTrackerDetailedMap> {
                Some(HashTrackerDetailedMap::default())
            }

            fn cache_status(&self, task_id: &TaskId) -> Option<HashTrackerCacheHitMetadata> {
                self.0.get(&task_id.to_string()).cloned().flatten()
            }

            fn expanded_outputs(
                &self,
                _task_id: &TaskId,
            ) -> Option<Vec<turbopath::AnchoredSystemPathBuf>> {
                None
            }

            fn framework(&self, _task_id: &TaskId) -> Option<String> {
                None
            }

            fn expanded_inputs(
                &self,
                _task_id: &TaskId,
            ) -> Option<Vec<(turbopath::RelativeUnixPathBuf, String)>> {
                Some(Vec::new())
            }
        }

        let tempdir = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tempdir.path()).unwrap();
        let graph = two_package_graph(&root).await;

        let app_build = TaskId::new("my-app", "build").into_owned();
        let util_build = TaskId::new("util", "build").into_owned();
        let engine = StaticEngine(HashMap::from([
            (app_build.clone(), TaskDefinition::default()),
            (
                util_build.clone(),
                TaskDefinition {
                    cache: false,
                    ..Default::default()
                },
            ),
        ]));
        let hashes = StaticHashes(HashMap::from([
            (
                app_build.to_string(),
                Some(HashTrackerCacheHitMetadata {
                    local: true,
                    remote: false,
                    time_saved: 15,
                    sha: None,
                    dirty_hash: None,
                }),
            ),
            (util_build.to_string(), None),
        ]));
        let env = EnvironmentVariableMap::default();
        let scm = SCM::Manual(turborepo_scm::FileHashMode::ContentOnly);
        let packages = HashSet::from([PackageName::from("util"), PackageName::from("my-app")]);
        let external = HashMap::from([
            ("my-app".to_string(), "app-ext".to_string()),
            ("util".to_string(), "util-ext".to_string()),
        ]);
        let dry_config = SummaryConfig {
            dry_run: Some(DryRunMode::Json),
            should_save: false,
            single_package: false,
            framework_inference: true,
            pass_through_args: Vec::new(),
        };
        let state = SummaryState {
            attempted: 0,
            failed: 0,
            cached: 0,
            success: 0,
            tasks: vec![
                TaskState {
                    task_id: util_build.clone(),
                    execution: None,
                },
                TaskState {
                    task_id: app_build.clone(),
                    execution: None,
                },
            ],
        };
        let start = Local::now();
        let end = start + chrono::Duration::milliseconds(10);
        let mut run_summary = RunTracker::new(
            start,
            "turbo run build --dry=json".to_string(),
            "2.0.0",
            Some("tester".to_string()),
            None,
        )
        .with_summary_state(state)
        .to_summary(
            &root,
            None,
            0,
            end,
            &dry_config,
            &packages,
            GlobalHashSummary {
                root_key: "root-key",
                files: BTreeMap::new(),
                hash_of_external_dependencies: "",
                hash_of_internal_dependencies: "",
                environment_variables: GlobalEnvVarSummary {
                    specified: GlobalEnvConfiguration {
                        env: &[],
                        pass_through_env: None,
                    },
                    configured: None,
                    inferred: None,
                    pass_through: None,
                },
                engines: None,
            },
            EnvMode::Strict,
            TaskSummaryFactory::new(
                &graph,
                &engine,
                &hashes,
                &env,
                &dry_config,
                EnvMode::Strict,
                Some(&external),
            ),
            &env,
            &scm,
        )
        .await
        .unwrap();

        let report = RunReport::from_summary(&run_summary);
        assert_eq!(report.exit_code(), 0);
        assert_eq!(report.attempted(), 0);
        assert_eq!(report.cached(), 0);
        assert_eq!(report.success(), 0);
        assert_eq!(report.failed(), 0);
        assert!(!report.full_turbo());
        assert_eq!(
            report.packages(),
            &[PackageName::from("my-app"), PackageName::from("util")]
        );
        let ids: Vec<_> = report
            .tasks()
            .iter()
            .map(|t| t.task_id.to_string())
            .collect();
        assert_eq!(ids, vec!["my-app#build", "util#build"]);
        assert_eq!(
            report.task("my-app#build").unwrap().shared.cache.status(),
            CacheOutcome::Hit
        );
        assert_eq!(
            report.task("my-app#build").unwrap().shared.cache.source(),
            Some(CacheSource::Local)
        );
        assert_eq!(
            report.task("util#build").unwrap().shared.cache.status(),
            CacheOutcome::Miss
        );
        assert_eq!(
            report.task("util#build").unwrap().shared.cache.source(),
            None
        );

        let json: serde_json::Value =
            serde_json::from_str(&run_summary.format_json().unwrap()).unwrap();
        assert!(json.get("execution").is_none());
        assert_eq!(json["packages"], json!(["my-app", "util"]));
        assert_eq!(json["tasks"][0]["taskId"], "my-app#build");
        assert!(json["tasks"][0].get("logFile").is_some());
        assert_eq!(json["tasks"][0]["cache"]["status"], "HIT");
        assert_eq!(json["tasks"][0]["cache"]["source"], "LOCAL");
        assert_eq!(json["tasks"][1]["taskId"], "util#build");
        assert!(json["tasks"][1].get("logFile").is_none());
        assert_eq!(json["tasks"][1]["cache"]["status"], "MISS");
        assert!(json["tasks"][1]["cache"].get("source").is_none());
    }
}
