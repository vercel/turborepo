//! Task-aware caching for Turborepo runs
//!
//! This crate provides the `RunCache` and `TaskCache` types that wrap the
//! lower-level `AsyncCache` from turborepo-cache with task-specific semantics,
//! including:
//! - Log file handling and output mode management
//! - Integration with output watchers for output tracking
//! - Task definition-aware output glob handling
#![allow(clippy::disallowed_macros)]

mod build_state;
pub use build_state::CompilerCache;
mod logs;

use std::{
    collections::HashSet,
    io::Write,
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use globwalk::PatternSet;
use itertools::Itertools;
use tokio::sync::oneshot;
use tracing::{debug, info, log::warn};
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
};
use turborepo_cache::{
    ArchivePathRemap, AsyncCache, CacheError, CacheHitMetadata, CacheOpts, CacheSource, UploadMap,
};
use turborepo_hash::{FileHashes, TurboHash};
use turborepo_log::{
    CacheOutcome, OutputChannel, OutputLogs, RunErrorScope, RunEvent, RunEventSender,
    TrackedErrors, grouping::TaskHandle,
};
use turborepo_repository::package_graph::PackageTaskContext;
use turborepo_scm::{LazyGitState, SCM};
use turborepo_style::{ColorConfig, ColorStripWriter, GREY, color};
use turborepo_task_id::TaskId;
use turborepo_types::{
    OutputLogsMode, RunCacheOpts, TaskDefinition, TaskDefinitionExt, TaskLogSpec, TaskOutputs,
    TaskOutputsExt,
};

pub use crate::logs::LogWriter;

/// Errors that can occur during cache operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Cannot read logs: {0}")]
    CannotReadLogs(#[source] std::io::Error),
    #[error("Cannot write logs: {0}")]
    CannotWriteLogs(#[source] std::io::Error),
    #[error("Failed to access cache: {0}")]
    Cache(#[from] turborepo_cache::CacheError),
    #[error("Failed to find outputs to save: {0}")]
    Globwalk(#[from] globwalk::WalkError),
    #[error("Invalid globwalk pattern: {0}")]
    Glob(#[from] globwalk::GlobError),
    #[error("Error with output watcher: {0}")]
    OutputWatcher(#[from] OutputWatcherError),
    #[error("Task output resolves outside of repository root: {0}")]
    OutputOutsideRepo(String),
    #[error(
        "Package context repository root {context_root} does not match run-cache repository root \
         {repo_root}"
    )]
    ContextRepositoryRootMismatch {
        context_root: AbsoluteSystemPathBuf,
        repo_root: AbsoluteSystemPathBuf,
    },
    #[error("Task {task_id} does not belong to package context {package}")]
    TaskPackageMismatch {
        task_id: TaskId<'static>,
        package: turborepo_repository::package_graph::PackageName,
    },
    #[error(transparent)]
    Scm(#[from] turborepo_scm::Error),
    #[error(transparent)]
    Path(#[from] turbopath::PathError),
}

/// Abstraction over output change tracking.
///
/// In watch mode, turbo needs to know which task outputs have changed since
/// they were last written. This prevents infinite rebuild loops: when a cache
/// restore writes output files to disk, those writes would otherwise trigger
/// the file watcher, causing the same tasks to re-run endlessly.
///
/// Implementors track registered output globs per task hash and report which
/// globs have been invalidated by subsequent file changes.
pub trait OutputWatcher: Send + Sync {
    /// Check which output globs have changed since they were last registered
    /// via [`notify_outputs_written`](Self::notify_outputs_written).
    ///
    /// Returns the subset of `output_globs` whose files have been modified.
    /// An empty result means all outputs are still on disk and unchanged.
    fn get_changed_outputs(
        &self,
        hash: String,
        output_globs: PatternSet,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<HashSet<String>, OutputWatcherError>> + Send>,
    >;

    /// Register output globs for a task hash so that future changes to
    /// matching files can be detected.
    fn notify_outputs_written(
        &self,
        hash: String,
        output_globs: PatternSet,
        time_saved: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), OutputWatcherError>> + Send>>;
}

#[derive(Debug, thiserror::Error)]
#[error("output watcher error: {0}")]
pub struct OutputWatcherError(#[from] pub Box<dyn std::error::Error + Send + Sync>);

/// The run cache wraps an AsyncCache with task-aware semantics.
///
/// It manages:
/// - Output log mode overrides
/// - Cache read/write enable states
/// - Warning collection for missing outputs
pub struct RunCache {
    task_output_logs: Option<OutputLogsMode>,
    cache: AsyncCache,
    warnings: Arc<Mutex<Vec<String>>>,
    reads_disabled: bool,
    writes_disabled: bool,
    is_dry_run: bool,
    repo_root: AbsoluteSystemPathBuf,
    output_watcher: Option<Arc<dyn OutputWatcher>>,
    ui: ColorConfig,
    /// The Git state each written entry records, captured in the background at
    /// run start.
    scm_state: LazyGitState,
    /// When using `outputLogs: "errors-only"`, show task hashes when tasks
    /// complete successfully. Controlled by the `errorsOnlyShowHash` future
    /// flag.
    errors_only_show_hash: bool,
    /// The run's event stream; cache failures are reported on it.
    run_events: RunEventSender,
}

/// Task-specific context used to create cache operations.
pub struct TaskCacheContext<'task, 'package> {
    /// Fully resolved task configuration.
    pub task_definition: &'task TaskDefinition,
    /// Package identity and directory used to validate and locate outputs.
    pub package_context: &'task PackageTaskContext<'package>,
    /// Identity of the task being cached.
    pub task_id: TaskId<'static>,
    /// Hash produced for this task execution.
    pub hash: &'task str,
}

/// Trait used to output cache information to user
impl RunCache {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        cache: AsyncCache,
        repo_root: &AbsoluteSystemPath,
        run_cache_opts: RunCacheOpts,
        cache_opts: &CacheOpts,
        output_watcher: Option<Arc<dyn OutputWatcher>>,
        ui: ColorConfig,
        is_dry_run: bool,
        scm_state: LazyGitState,
        run_events: RunEventSender,
    ) -> Self {
        let task_output_logs = if is_dry_run {
            Some(OutputLogsMode::None)
        } else {
            run_cache_opts.task_output_logs_override
        };
        RunCache {
            task_output_logs,
            cache,
            warnings: Default::default(),
            reads_disabled: !cache_opts.cache.remote.read && !cache_opts.cache.local.read,
            writes_disabled: !cache_opts.cache.remote.write && !cache_opts.cache.local.write,
            is_dry_run,
            repo_root: repo_root.to_owned(),
            output_watcher,
            ui,
            errors_only_show_hash: run_cache_opts.errors_only_show_hash,
            scm_state,
            run_events,
        }
    }

    pub fn task_cache(
        self: &Arc<Self>,
        context: TaskCacheContext<'_, '_>,
    ) -> Result<TaskCache, Error> {
        let TaskCacheContext {
            task_definition,
            package_context,
            task_id,
            hash,
        } = context;
        if package_context.repository_root() != self.repo_root.as_ref() {
            return Err(Error::ContextRepositoryRootMismatch {
                context_root: package_context.repository_root().to_owned(),
                repo_root: self.repo_root.clone(),
            });
        }
        if task_id.to_workspace_name() != *package_context.package() {
            return Err(Error::TaskPackageMismatch {
                task_id,
                package: package_context.package().clone(),
            });
        }
        let package_directory = package_context.directory();
        let log_spec = package_context.task_log(task_id.task());
        let log_file_path = self.repo_root.resolve(log_spec.disk_path());
        let log_remap = ArchivePathRemap::single(
            log_spec.disk_path().to_owned(),
            log_spec.archive_path().to_owned(),
        )?;
        let user_output_globs = task_definition.repo_relative_user_outputs(package_directory);

        let mut task_output_logs = task_definition.output_logs;
        if let Some(task_output_logs_override) = self.task_output_logs {
            task_output_logs = task_output_logs_override;
        }

        let caching_disabled = !task_definition.cache;

        Ok(TaskCache {
            build_contract: if !caching_disabled
                && !self.is_dry_run
                && task_definition.command.is_none()
                && package_context.native_tasks().defines(task_id.task())
            {
                package_context.task_contract().execution_contract()
            } else {
                None
            },
            pending_state: None,
            expanded_outputs: Vec::new(),
            run_cache: self.clone(),
            user_output_globs,
            hash: hash.to_owned(),
            task_id,
            task_output_logs,
            caching_disabled,
            log_file_path,
            log_spec,
            log_remap,
            shared_physical_directories: package_context.shared_physical_directories(),
            output_watcher: self.output_watcher.clone(),
            ui: self.ui,
            warnings: self.warnings.clone(),
            errors_only_show_hash: self.errors_only_show_hash,
            run_events: self.run_events.clone(),
        })
    }

    /// Starts downloading remote artifacts for the task hashes from `hashes`
    /// (in the order tasks are expected to run), so their round trips overlap
    /// earlier tasks. Each task still restores its own artifact when it runs.
    /// `hashes` is only called when a prefetch can happen.
    pub fn prefetch_remote(&self, hashes: impl FnOnce() -> Vec<String>, concurrency: usize) {
        // Never fetch where `restore_outputs` wouldn't: with reads disabled,
        // in dry runs, or with an output watcher, which can skip the fetch
        // when outputs are unchanged.
        if self.reads_disabled || self.is_dry_run || self.output_watcher.is_some() {
            return;
        }
        self.cache.prefetch_remote(hashes, concurrency);
    }

    /// The cache underneath, for artifacts that are not task outputs (`turbo
    /// trace` keeps its graph there).
    pub fn async_cache(&self) -> &AsyncCache {
        &self.cache
    }

    pub async fn shutdown_cache(
        &self,
    ) -> Result<(Arc<Mutex<UploadMap>>, oneshot::Receiver<()>), CacheError> {
        if let Ok(warnings) = self.warnings.lock() {
            for warning in warnings.iter().sorted() {
                warn!("{}", warning);
            }
        }
        // Ignore errors coming from cache already shutting down
        self.cache.start_shutdown().await
    }
}

/// Recognize managed, identity-suffixed log files inside .turbo.
/// Ordinary user artifacts (including other .log files) are not filtered out.
fn is_scoped_task_log(path: &AbsoluteSystemPath) -> bool {
    let Some(parent) = path.as_std_path().parent() else {
        return false;
    };
    let in_log_directory =
        parent.file_name() == Some(std::ffi::OsStr::new(turborepo_types::LOG_DIR));
    in_log_directory && has_scoped_task_log_name(path)
}

fn has_scoped_task_log_name(path: &AbsoluteSystemPath) -> bool {
    path.as_std_path()
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(turborepo_types::is_scoped_task_log_filename)
}

fn has_centralized_task_log_name(path: &AbsoluteSystemPath) -> bool {
    path.as_std_path()
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(turborepo_types::is_centralized_task_log_filename)
}

fn resolve_centralized_log_dir(
    repo_root: &AbsoluteSystemPath,
) -> (AbsoluteSystemPathBuf, AbsoluteSystemPathBuf) {
    let centralized_dir_rel = turborepo_types::centralized_task_log_dir();
    let logical = repo_root.resolve(&centralized_dir_rel);
    let real_repo_root = repo_root
        .to_realpath()
        .unwrap_or_else(|_| repo_root.to_owned());
    let physical = logical
        .to_realpath()
        .ok()
        .or_else(|| {
            logical
                .parent()
                .and_then(|parent| parent.to_realpath().ok())
                .map(|parent| parent.join_component(turborepo_types::TASK_LOG_SUBDIR))
        })
        .unwrap_or_else(|| real_repo_root.resolve(&centralized_dir_rel));
    (logical, physical)
}

fn expand_symlinked_output_roots(
    repo_root: &AbsoluteSystemPath,
    inclusions: &[globwalk::ValidatedGlob],
    exclusions: &[globwalk::ValidatedGlob],
) -> Result<HashSet<AbsoluteSystemPathBuf>, Error> {
    let mut followed_outputs = HashSet::new();
    let real_repo_root = repo_root.to_realpath()?;
    let exclusion_matcher = PatternSet::new(inclusions, exclusions).matcher()?;

    for inclusion in inclusions {
        let Some((prefix, suffix)) =
            split_at_deepest_symlinked_prefix(repo_root, inclusion.as_str())?
        else {
            continue;
        };

        let prefix_path = AnchoredSystemPath::new(&prefix)?;
        let absolute_prefix = repo_root.resolve(prefix_path);

        let Ok(real_prefix) = absolute_prefix.to_realpath() else {
            continue;
        };
        if !real_repo_root.contains(&real_prefix) || !real_prefix.as_std_path().is_dir() {
            continue;
        }

        let include = [globwalk::ValidatedGlob::from_str(&suffix)?];
        let exclude = exclusions_for_symlinked_prefix(&prefix, exclusions)?;
        for real_output in
            globwalk::globwalk(&real_prefix, &include, &exclude, globwalk::WalkType::All)?
        {
            let relative_output =
                AnchoredSystemPathBuf::relative_path_between(&real_prefix, &real_output);
            let lexical_output = absolute_prefix.resolve(&relative_output);
            let repo_relative_output =
                AnchoredSystemPathBuf::relative_path_between(repo_root, &lexical_output);
            if exclusion_matcher.is_excluded(&repo_relative_output) {
                continue;
            }
            followed_outputs.insert(lexical_output);
        }
    }

    Ok(followed_outputs)
}

/// Finds the deepest literal segment of `pattern` that is itself a symlink and
/// splits the pattern there.
///
/// The portion up to and including that symlinked segment becomes the `prefix`
/// (which is later resolved to its real path), and the remainder — including
/// any further literal segments and the glob — becomes the `suffix`.
///
/// We must inspect *every* literal segment rather than only the deepest literal
/// prefix: a `symlink_metadata` (lstat) on the full literal prefix follows any
/// symlinks among the intermediate segments, so a symlink that is not the final
/// literal segment would otherwise be reported as a plain directory and missed.
/// This happens in practice for workspace packages located behind symlinked
/// directories (e.g. `packages/nested` -> `../external/nested`), where an
/// output glob like `packages/nested/deep-pkg/dist/**` has its symlink at an
/// intermediate segment.
fn split_at_deepest_symlinked_prefix(
    repo_root: &AbsoluteSystemPath,
    pattern: &str,
) -> Result<Option<(String, String)>, Error> {
    let segments = pattern.split('/').collect::<Vec<_>>();
    let Some(first_glob) = segments
        .iter()
        .position(|segment| globwalk::is_glob_pattern(segment))
    else {
        return Ok(None);
    };
    if first_glob == 0 {
        return Ok(None);
    }

    // Walk the literal segments from shallowest to deepest, recording the deepest
    // one that is a symlink. Intermediate symlinks are followed when lstat'ing
    // deeper segments, which is exactly why we need to check each segment.
    let mut deepest_symlink_split = None;
    for split in 1..=first_glob {
        let prefix = segments[..split].join("/");
        let prefix_path = AnchoredSystemPath::new(&prefix)?;
        let absolute_prefix = repo_root.resolve(prefix_path);
        let Ok(metadata) = absolute_prefix.symlink_metadata() else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            deepest_symlink_split = Some(split);
        }
    }

    let Some(split) = deepest_symlink_split else {
        return Ok(None);
    };

    Ok(Some((
        segments[..split].join("/"),
        segments[split..].join("/"),
    )))
}

fn exclusions_for_symlinked_prefix(
    prefix: &str,
    exclusions: &[globwalk::ValidatedGlob],
) -> Result<Vec<globwalk::ValidatedGlob>, Error> {
    let prefix_with_separator = format!("{prefix}/");

    exclusions
        .iter()
        .filter_map(|exclusion| {
            exclusion
                .as_str()
                .strip_prefix(&prefix_with_separator)
                .map(globwalk::ValidatedGlob::from_str)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Cache state for a specific task execution.
///
/// Created by `RunCache::task_cache()`, this handles:
/// - Checking and restoring cached outputs
/// - Saving outputs after task execution
pub struct TaskCache {
    build_contract: Option<Arc<dyn turborepo_repository::task_contracts::TaskContract>>,
    pending_state: Option<build_state::Seed>,
    expanded_outputs: Vec<AnchoredSystemPathBuf>,
    run_cache: Arc<RunCache>,
    user_output_globs: TaskOutputs,
    hash: String,
    task_output_logs: OutputLogsMode,
    caching_disabled: bool,
    log_file_path: AbsoluteSystemPathBuf,
    log_spec: TaskLogSpec,
    log_remap: ArchivePathRemap,
    shared_physical_directories: Arc<HashSet<std::path::PathBuf>>,
    output_watcher: Option<Arc<dyn OutputWatcher>>,
    ui: ColorConfig,
    task_id: TaskId<'static>,
    warnings: Arc<Mutex<Vec<String>>>,
    /// When using `outputLogs: "errors-only"`, show task hashes when tasks
    /// complete successfully. Controlled by the `errorsOnlyShowHash` future
    /// flag.
    errors_only_show_hash: bool,
    /// The run's event stream; cache failures are reported on it.
    run_events: RunEventSender,
}

impl TaskCache {
    pub fn output_logs(&self) -> OutputLogs {
        log_output_logs(self.task_output_logs)
    }

    pub fn is_caching_disabled(&self) -> bool {
        self.caching_disabled
    }

    /// Will read log file and write to output a line at a time
    fn replay_log_file(&self, task_handle: &mut TaskHandle) -> Result<(), Error> {
        if self.log_file_path.exists() {
            let writer = self.display_writer(task_handle.writer(OutputChannel::Stdout));
            logs::replay_logs(writer, &self.log_file_path)?;
        }

        Ok(())
    }

    pub fn on_error(&self, task_handle: &mut TaskHandle) -> Result<(), Error> {
        if self.task_output_logs == OutputLogsMode::ErrorsOnly {
            if !self.errors_only_show_hash {
                self.write_status(
                    task_handle,
                    &format!(
                        "cache miss, executing {}",
                        color!(self.ui, GREY, "{}", self.hash)
                    ),
                    CacheOutcome::Miss,
                );
            }
            self.replay_log_file(task_handle)?;
        }

        Ok(())
    }

    /// Report a cache status to the run's sinks through the task's handle,
    /// and write its line to the task output stream.
    ///
    /// The line renders as plain text with the task's prefix — matching the
    /// old `PrefixedUI::output()` behavior. An empty message still reports
    /// the cache result, which log persistence needs, but writes no line.
    fn write_status(&self, task_handle: &mut TaskHandle, message: &str, result: CacheOutcome) {
        task_handle.cache_status(message, result, log_output_logs(self.task_output_logs));
        if !message.is_empty() {
            let line = format!("{message}\n");
            task_handle.task_output(OutputChannel::Stdout, line.as_bytes());
        }
    }

    /// Wrap a writer that displays task output, live or replayed, so both
    /// honor a user's request for no color. The log file keeps the raw bytes.
    fn display_writer<W: Write>(&self, writer: W) -> ColorStripWriter<W> {
        ColorStripWriter::new(writer, self.ui.color_disabled_by_user())
    }

    pub fn output_writer<W: Write>(
        &self,
        writer: W,
    ) -> Result<LogWriter<ColorStripWriter<W>>, Error> {
        let mut log_writer = LogWriter::default();

        let cache_enabled = !self.caching_disabled && !self.run_cache.writes_disabled;
        // We need the log file when caching is enabled (normal case), but also
        // when the output mode is errors-only so that on_error can replay the
        // log file to show the output of a failed task.
        let needs_log_file = cache_enabled || self.task_output_logs == OutputLogsMode::ErrorsOnly;

        if needs_log_file {
            log_writer.with_log_file(&self.log_file_path)?;
        }

        match self.task_output_logs {
            OutputLogsMode::None | OutputLogsMode::HashOnly | OutputLogsMode::ErrorsOnly => {}
            OutputLogsMode::Full | OutputLogsMode::NewOnly => {
                log_writer.with_writer(self.display_writer(writer));
            }
        }

        Ok(log_writer)
    }

    fn is_managed_scoped_log(&self, path: &AbsoluteSystemPath) -> bool {
        is_scoped_task_log(path)
            && path
                .as_std_path()
                .parent()
                .and_then(std::path::Path::parent)
                .is_some_and(|directory| self.shared_physical_directories.contains(directory))
    }

    fn task_log_watcher_key(&self) -> String {
        format!("{}-task-log", self.hash)
    }

    async fn notify_outputs_written(
        &self,
        watcher: &dyn OutputWatcher,
        output_patterns: PatternSet,
        time_saved: u64,
    ) -> Result<(), OutputWatcherError> {
        if !output_patterns.inclusions().is_empty() {
            watcher
                .notify_outputs_written(self.hash.clone(), output_patterns, time_saved)
                .await?;
        }
        let log_glob = self.log_spec.disk_unix_path().to_string();
        watcher
            .notify_outputs_written(
                self.task_log_watcher_key(),
                PatternSet::new(&[log_glob], &[] as &[String]),
                time_saved,
            )
            .await?;
        Ok(())
    }

    /// Check if a cache entry exists for this task.
    ///
    /// Used by dry runs to report cache status without restoring outputs.
    /// Mirrors the guard checks in `restore_outputs()` so that dry runs
    /// and real runs agree on cache status.
    pub async fn exists(&self) -> Result<Option<CacheHitMetadata>, CacheError> {
        if self.caching_disabled || self.run_cache.reads_disabled {
            return Ok(None);
        }
        if self.run_cache.is_dry_run {
            self.run_cache.cache.dry_run_exists(&self.hash).await
        } else {
            self.run_cache.cache.exists(&self.hash).await
        }
    }

    pub async fn restore_outputs(
        &mut self,
        task_handle: &mut TaskHandle,
    ) -> Result<Option<CacheHitMetadata>, Error> {
        if self.caching_disabled || self.run_cache.reads_disabled {
            let message = if self.task_output_logs == OutputLogsMode::ErrorsOnly
                && self.errors_only_show_hash
            {
                format!(
                    "cache bypass, force executing {} {}",
                    color!(self.ui, GREY, "{}", self.hash),
                    color!(self.ui, GREY, "(only logging errors)")
                )
            } else if matches!(
                self.task_output_logs,
                OutputLogsMode::None | OutputLogsMode::ErrorsOnly
            ) {
                String::new()
            } else {
                format!(
                    "cache bypass, force executing {}",
                    color!(self.ui, GREY, "{}", self.hash)
                )
            };
            self.write_status(task_handle, &message, CacheOutcome::Miss);

            return Ok(None);
        }

        let validated_inclusions = self.user_output_globs.validated_inclusions()?;
        let validated_exclusions = self.user_output_globs.validated_exclusions()?;

        // If an output watcher is connected, check whether outputs have changed
        // since they were last written. When outputs are already on disk and
        // unchanged, we can skip the cache restore entirely — avoiding file writes
        // that would otherwise trigger the file watcher and cause an infinite
        // rebuild loop in `turbo watch`.
        let output_patterns = PatternSet::new(&validated_inclusions, &validated_exclusions);

        let has_changed_outputs = if let Some(output_watcher) = &self.output_watcher {
            let user_outputs_changed = if output_patterns.inclusions().is_empty() {
                false
            } else {
                match output_watcher
                    .get_changed_outputs(self.hash.to_string(), output_patterns.clone())
                    .await
                {
                    Ok(changed_output_globs) => !changed_output_globs.is_empty(),
                    Err(err) => {
                        self.record_error(TrackedErrors::WatcherSkipOutputRestoreCheckFailed);
                        debug!(
                            "Failed to check if we can skip restoring outputs for {}: {}. \
                             Proceeding to check cache",
                            self.task_id, err
                        );
                        true
                    }
                }
            };
            let log_glob = self.log_spec.disk_unix_path().to_string();
            let task_log_changed = match output_watcher
                .get_changed_outputs(
                    self.task_log_watcher_key(),
                    PatternSet::new(&[log_glob], &[] as &[String]),
                )
                .await
            {
                Ok(changed) => !changed.is_empty(),
                Err(error) => {
                    self.record_error(TrackedErrors::WatcherSkipOutputRestoreCheckFailed);
                    debug!(%error, "Failed to check task log; restoring from cache");
                    true
                }
            };
            user_outputs_changed || task_log_changed
        } else {
            true
        };

        let cache_status = if has_changed_outputs {
            // Note that we currently don't use the output globs when restoring, but we
            // could in the future to avoid doing unnecessary file I/O. We also
            // need to pass along the exclusion globs as well.
            let cache_status = self
                .run_cache
                .cache
                .fetch_with_remap(&self.run_cache.repo_root, &self.hash, &self.log_remap)
                .await?;

            let Some((cache_hit_metadata, mut restored_files)) = cache_status else {
                let message = if self.task_output_logs == OutputLogsMode::ErrorsOnly
                    && self.errors_only_show_hash
                {
                    format!(
                        "cache miss, executing {} {}",
                        color!(self.ui, GREY, "{}", self.hash),
                        color!(self.ui, GREY, "(only logging errors)")
                    )
                } else if matches!(
                    self.task_output_logs,
                    OutputLogsMode::None | OutputLogsMode::ErrorsOnly
                ) {
                    String::new()
                } else {
                    format!(
                        "cache miss, executing {}",
                        color!(self.ui, GREY, "{}", self.hash)
                    )
                };
                self.write_status(task_handle, &message, CacheOutcome::Miss);

                return Ok(None);
            };

            restored_files.sort();
            self.expanded_outputs = restored_files;

            if let Some(output_watcher) = &self.output_watcher
                && let Err(err) = self
                    .notify_outputs_written(
                        output_watcher.as_ref(),
                        output_patterns,
                        cache_hit_metadata.time_saved,
                    )
                    .await
            {
                self.record_error(TrackedErrors::WatcherFailedToMarkOutputsAsCached);
                let task_id = &self.task_id;
                debug!("Failed to mark outputs as cached for {task_id}: {err}");
            }

            Some(cache_hit_metadata)
        } else {
            Some(CacheHitMetadata {
                source: CacheSource::Local,
                time_saved: 0,
                sha: None,
                dirty_hash: None,
            })
        };

        let more_context = if has_changed_outputs {
            ""
        } else {
            " (outputs already on disk)"
        };

        if let Some(sha_context) = format_sha_context(cache_status.as_ref()) {
            info!("{}: {sha_context}", self.hash);
        }

        match self.task_output_logs {
            OutputLogsMode::HashOnly | OutputLogsMode::NewOnly => {
                self.write_status(
                    task_handle,
                    &format!(
                        "cache hit{}, suppressing logs {}",
                        more_context,
                        color!(self.ui, GREY, "{}", self.hash)
                    ),
                    CacheOutcome::Hit,
                );
            }
            OutputLogsMode::Full => {
                debug!("log file path: {}", self.log_file_path);
                self.write_status(
                    task_handle,
                    &format!(
                        "cache hit{}, replaying logs {}",
                        more_context,
                        color!(self.ui, GREY, "{}", self.hash)
                    ),
                    CacheOutcome::Hit,
                );
                self.replay_log_file(task_handle)?;
            }
            OutputLogsMode::ErrorsOnly if self.errors_only_show_hash => {
                debug!("log file path: {}", self.log_file_path);
                self.write_status(
                    task_handle,
                    &format!(
                        "cache hit{}, replaying logs (no errors) {}",
                        more_context,
                        color!(self.ui, GREY, "{}", self.hash)
                    ),
                    CacheOutcome::Hit,
                );
            }
            OutputLogsMode::ErrorsOnly | OutputLogsMode::None => {
                self.write_status(task_handle, "", CacheOutcome::Hit);
            }
        }

        Ok(cache_status)
    }

    pub async fn save_outputs(&mut self, duration: Duration) -> Result<(), Error> {
        if self.caching_disabled || self.run_cache.writes_disabled {
            return Ok(());
        }

        debug!("caching outputs: outputs: {:?}", &self.user_output_globs);

        let validated_inclusions = self.user_output_globs.validated_inclusions()?;
        let validated_exclusions = self.user_output_globs.validated_exclusions()?;

        let (mut user_files, followed_outputs) = if validated_inclusions.is_empty() {
            (HashSet::new(), HashSet::new())
        } else {
            turborepo_blocking::block_in_place(|| {
                let files_to_be_cached = globwalk::globwalk(
                    &self.run_cache.repo_root,
                    &validated_inclusions,
                    &validated_exclusions,
                    globwalk::WalkType::All,
                )?;
                let followed_outputs = expand_symlinked_output_roots(
                    &self.run_cache.repo_root,
                    &validated_inclusions,
                    &validated_exclusions,
                )?;
                let merged = files_to_be_cached
                    .into_iter()
                    .chain(followed_outputs.iter().cloned())
                    .collect::<HashSet<_>>();
                Ok::<_, Error>((merged, followed_outputs))
            })?
        };

        if !user_files.is_empty() {
            let (logical_centralized_dir, real_centralized_dir) =
                resolve_centralized_log_dir(&self.run_cache.repo_root);
            let logical_legacy_log = self
                .run_cache
                .repo_root
                .resolve(self.log_spec.archive_path());
            let real_legacy_log = logical_legacy_log.to_realpath().ok();
            let legacy_log_file_name = self.log_spec.archive_path().as_path().file_name();

            user_files.retain(|path| {
                if path == &logical_centralized_dir || logical_centralized_dir.contains(path) {
                    return false;
                }
                if path == &logical_legacy_log {
                    return false;
                }
                if !self.shared_physical_directories.is_empty() && self.is_managed_scoped_log(path)
                {
                    return false;
                }
                let needs_physical_check = followed_outputs.contains(path)
                    || has_centralized_task_log_name(path)
                    || has_scoped_task_log_name(path)
                    || path.as_std_path().file_name() == legacy_log_file_name;
                if needs_physical_check
                    && let Ok(physical) = path.to_realpath()
                    && (physical == real_centralized_dir
                        || real_centralized_dir.contains(&physical)
                        || real_legacy_log
                            .as_ref()
                            .is_some_and(|real_legacy| &physical == real_legacy)
                        || (!self.shared_physical_directories.is_empty()
                            && self.is_managed_scoped_log(&physical)))
                {
                    return false;
                }
                true
            });
        }

        for path in &user_files {
            if !self.run_cache.repo_root.contains(path) {
                return Err(Error::OutputOutsideRepo(path.to_string()));
            }
        }

        if !self.user_output_globs.inclusions.is_empty() && user_files.is_empty() {
            let _ = self.warnings.lock().map(|mut warnings| {
                warnings.push(format!(
                    "no output files found for task {}. Please check your `outputs` key in \
                     `turbo.json`",
                    self.task_id
                ))
            });
        }

        let mut files_to_be_cached = user_files;
        if self.log_file_path.exists() {
            files_to_be_cached.insert(self.log_file_path.clone());
        }

        let mut relative_paths = files_to_be_cached
            .into_iter()
            .map(|path| {
                AnchoredSystemPathBuf::relative_path_between(&self.run_cache.repo_root, &path)
            })
            .collect::<Vec<_>>();
        relative_paths.sort();
        let (sha, dirty_hash) = recorded_git_state(&self.run_cache.scm_state).await;
        self.run_cache
            .cache
            .put_with_remap(
                self.run_cache.repo_root.clone(),
                self.hash.clone(),
                relative_paths.clone(),
                self.log_remap.clone(),
                duration.as_millis() as u64,
                sha,
                dirty_hash,
            )
            .await?;

        if let Some(output_watcher) = &self.output_watcher {
            let output_patterns = PatternSet::new(&validated_inclusions, &validated_exclusions);
            if let Err(err) = self
                .notify_outputs_written(
                    output_watcher.as_ref(),
                    output_patterns,
                    duration.as_millis() as u64,
                )
                .await
            {
                self.record_error(TrackedErrors::WatcherFailedToMarkOutputsAsCached);
                let task_id = &self.task_id;
                debug!("failed to mark outputs as cached for {task_id}: {err}");
            }
        }

        self.expanded_outputs = relative_paths;

        Ok(())
    }

    pub fn expanded_outputs(&self) -> &[AnchoredSystemPathBuf] {
        &self.expanded_outputs
    }

    fn record_error(&self, error: TrackedErrors) {
        self.run_events.emit(RunEvent::Error {
            scope: RunErrorScope::TaskExecution {
                task: self.task_id.to_string(),
            },
            error,
        });
    }
}

/// Why the config hash that keys [`ConfigCache`] could not be computed. The
/// hash is derived here, so its failures live here too.
#[derive(Debug, thiserror::Error)]
pub enum ConfigHashError {
    #[error("Unable to determine config cache base")]
    InvalidBase,
    #[error("Unable to hash config cache inputs")]
    HashFailed,
}

/// Cache for configuration files (like task access tracing config).
#[derive(Clone)]
pub struct ConfigCache {
    hash: String,
    repo_root: AbsoluteSystemPathBuf,
    config_file: AbsoluteSystemPathBuf,
    anchored_path: AnchoredSystemPathBuf,
    cache: AsyncCache,
    scm_state: LazyGitState,
}

impl ConfigCache {
    pub fn new(
        hash: String,
        repo_root: AbsoluteSystemPathBuf,
        config_path: &[&str],
        cache: AsyncCache,
        scm_state: LazyGitState,
    ) -> Self {
        let config_file = repo_root.join_components(config_path);
        ConfigCache {
            hash,
            repo_root: repo_root.clone(),
            config_file: config_file.clone(),
            anchored_path: AnchoredSystemPathBuf::relative_path_between(&repo_root, &config_file),
            cache,
            scm_state,
        }
    }

    pub fn hash(&self) -> &str {
        &self.hash
    }

    pub fn exists(&self) -> bool {
        self.config_file.try_exists().unwrap_or(false)
    }

    pub async fn restore(
        &self,
    ) -> Result<Option<(CacheHitMetadata, Vec<AnchoredSystemPathBuf>)>, CacheError> {
        self.cache.fetch(&self.repo_root, &self.hash).await
    }

    pub async fn save(&self) -> Result<(), CacheError> {
        match self.exists() {
            true => {
                debug!("config file exists, caching");
                let (sha, dirty_hash) = recorded_git_state(&self.scm_state).await;
                self.cache
                    .put(
                        self.repo_root.clone(),
                        self.hash.clone(),
                        vec![self.anchored_path.clone()],
                        0,
                        sha,
                        dirty_hash,
                    )
                    .await
            }
            false => {
                debug!("config file does not exist, skipping cache save");
                Ok(())
            }
        }
    }

    // The config hash is used for task access tracing, and is keyed off of all
    // files in the repository
    pub fn calculate_config_hash(
        scm: &SCM,
        repo_root: &AbsoluteSystemPathBuf,
    ) -> Result<String, ConfigHashError> {
        // empty path to get all files
        let anchored_root =
            AnchoredSystemPath::new("").map_err(|_| ConfigHashError::InvalidBase)?;

        // empty inputs to get all files
        let inputs: Vec<String> = vec![];
        let hash_object = scm
            .get_package_file_hashes(repo_root, anchored_root, &inputs, false, None)
            .map_err(|_| ConfigHashError::HashFailed)?;

        let mut file_hashes: Vec<_> = hash_object.into_iter().collect();
        file_hashes.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        FileHashes(file_hashes)
            .try_hash()
            .map_err(|_| ConfigHashError::HashFailed)
    }
}

/// The Git state a written entry records. Every write that knows the run's Git
/// state asks here first, so one entry's provenance is decided in one place:
/// a write that runs while the background capture is still going waits for it
/// rather than recording nothing.
async fn recorded_git_state(scm_state: &LazyGitState) -> (Option<String>, Option<String>) {
    let state = scm_state.get_resolved().await;
    (
        state.and_then(|state| state.sha.clone()),
        state.and_then(|state| state.dirty_hash.clone()),
    )
}

/// Build a "cache hit produced by sha: <sha>" or "cache hit produced by sha:
/// <sha> (dirty)" message for verbose logging. Returns `None` when no SHA is
/// available.
fn format_sha_context(meta: Option<&CacheHitMetadata>) -> Option<String> {
    meta.and_then(|m| m.sha.as_deref()).map(|sha| {
        let dirty = meta.and_then(|m| m.dirty_hash.as_deref()).is_some();
        if dirty {
            format!("cache hit produced by sha: {sha} (dirty)")
        } else {
            format!("cache hit produced by sha: {sha}")
        }
    })
}

/// Translate a task's configured output verbosity into the value sinks
/// receive with its cache status.
///
/// A cache hit ends without ever reporting a started task, so the cache status
/// is what carries the verbosity that log persistence needs.
fn log_output_logs(mode: OutputLogsMode) -> OutputLogs {
    match mode {
        OutputLogsMode::Full => OutputLogs::Full,
        OutputLogsMode::None => OutputLogs::None,
        OutputLogsMode::HashOnly => OutputLogs::HashOnly,
        OutputLogsMode::NewOnly => OutputLogs::NewOnly,
        OutputLogsMode::ErrorsOnly => OutputLogs::ErrorsOnly,
    }
}

#[cfg(test)]
mod test {
    mod scoped_logs;

    use std::{
        collections::HashSet,
        io::Write,
        path::MAIN_SEPARATOR,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use globwalk::PatternSet;
    use serde_json::json;
    use tempfile::tempdir;
    use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf};
    use turborepo_cache::{ArchivePathRemap, AsyncCache, CacheActions, CacheConfig, CacheOpts};
    use turborepo_log::{
        CacheOutcome, LogSink, Logger, OutputChannel, OutputLogs, RunEvent, RunEventSender,
        TaskEvent, TaskResult, grouping::GroupingLayer,
    };
    use turborepo_repository::{
        package_graph::{PackageGraph, PackageName},
        package_json::PackageJson,
        toolchain::ToolchainId,
    };
    use turborepo_scm::{GitState, LazyGitState};
    use turborepo_style::ColorConfig;
    use turborepo_task_id::TaskId;
    use turborepo_types::{OutputLogsMode, RunCacheOpts, TaskDefinition, TaskLogSpec, TaskOutputs};

    use super::{
        OutputWatcher, OutputWatcherError, RunCache, TaskCache, TaskCacheContext, log_output_logs,
    };

    fn resolved_git_state() -> LazyGitState {
        let state = LazyGitState::new();
        state.resolve(None);
        state
    }

    fn local_cache_opts(repo_root: &AbsoluteSystemPathBuf) -> CacheOpts {
        CacheOpts {
            cache_dir: repo_root.as_path().join(".turbo/cache"),
            cache: CacheConfig {
                local: CacheActions::enabled(),
                remote: CacheActions::disabled(),
            },
            workers: 1,
            remote_cache_opts: None,
            cache_max_age: None,
            cache_max_size: None,
        }
    }

    async fn javascript_graph(
        repo_root: &AbsoluteSystemPathBuf,
        packages_dir: &str,
    ) -> PackageGraph {
        let root_json = json!({
            "name": "root",
            "packageManager": "npm@10.0.0",
            "workspaces": [format!("{packages_dir}/*")]
        });
        repo_root
            .join_component("package.json")
            .create_with_contents(serde_json::to_string(&root_json).unwrap())
            .unwrap();
        let app_json = repo_root.join_components(&[packages_dir, "app", "package.json"]);
        app_json.ensure_dir().unwrap();
        app_json
            .create_with_contents(serde_json::to_string(&json!({ "name": "app" })).unwrap())
            .unwrap();
        turborepo_javascript::graph_builder(repo_root, PackageJson::from_value(root_json).unwrap())
            .build()
            .await
            .unwrap()
    }

    async fn cargo_graph(repo_root: &AbsoluteSystemPathBuf) -> PackageGraph {
        repo_root
            .join_component("Cargo.toml")
            .create_with_contents(
                "[workspace]\nmembers = [\"crates/app\"]\nresolver = \
                 \"2\"\n\n[workspace.metadata]\nname = \"cargo-workspace\"\n",
            )
            .unwrap();
        let manifest = repo_root.join_components(&["crates", "app", "Cargo.toml"]);
        manifest.ensure_dir().unwrap();
        manifest
            .create_with_contents(
                "[package]\nname = \"cargo-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
        repo_root
            .join_components(&["crates", "app", "src", "lib.rs"])
            .ensure_dir()
            .unwrap();
        repo_root
            .join_components(&["crates", "app", "src", "lib.rs"])
            .create_with_contents("")
            .unwrap();
        repo_root
            .join_component("Cargo.lock")
            .create_with_contents(
                "version = 4\n\n[[package]]\nname = \"cargo-app\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
        turborepo_javascript::graph_builder_optional(repo_root, None)
            .with_bootstrap_registry(&turborepo_ecosystems::registry([ToolchainId::RUST]))
            .build()
            .await
            .unwrap()
    }

    fn run_cache(repo_root: &AbsoluteSystemPathBuf) -> Arc<RunCache> {
        let cache_opts = local_cache_opts(repo_root);
        let cache = AsyncCache::new(&cache_opts, repo_root, None, None).unwrap();
        Arc::new(RunCache::new(
            cache,
            repo_root,
            RunCacheOpts::default(),
            &cache_opts,
            None,
            ColorConfig::new(false),
            false,
            resolved_git_state(),
            RunEventSender::new(Arc::new(Logger::new(vec![]))),
        ))
    }

    #[tokio::test]
    async fn task_cache_uses_authoritative_context() {
        let tmp = tempdir().unwrap();
        let repo_root =
            AbsoluteSystemPathBuf::new(tmp.path().to_string_lossy().to_string()).unwrap();
        let graph = javascript_graph(&repo_root, "packages").await;
        let cache = run_cache(&repo_root);
        let definition = TaskDefinition::default();

        let root_ctx = graph.package_task_context(&PackageName::Root).unwrap();
        let root = cache
            .task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &root_ctx,
                task_id: TaskId::new("//", "build"),
                hash: "root-hash",
            })
            .unwrap();
        assert_eq!(
            root.log_file_path,
            repo_root.resolve(root_ctx.task_log("build").disk_path())
        );
        let app_task = TaskId::from_static("app".to_string(), "build#variant".to_string());
        let app_ctx = graph
            .package_task_context(&PackageName::from("app"))
            .unwrap();
        let app_definition = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec!["dist/**".to_string()],
                exclusions: Vec::new(),
            },
            ..Default::default()
        };
        let app = cache
            .task_cache(TaskCacheContext {
                task_definition: &app_definition,
                package_context: &app_ctx,
                task_id: app_task.clone(),
                hash: "app-hash",
            })
            .unwrap();
        assert_eq!(
            app.log_file_path,
            repo_root.resolve(app_ctx.task_log("build#variant").disk_path())
        );
        assert!(
            app.user_output_globs
                .inclusions
                .iter()
                .all(|glob| glob
                    .starts_with(&format!("packages{MAIN_SEPARATOR}app{MAIN_SEPARATOR}")))
        );
        assert_eq!(app.task_id, app_task);
        assert!(matches!(
            cache.task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &graph.package_task_context(&PackageName::Root).unwrap(),
                task_id: TaskId::new("app", "build"),
                hash: "hash",
            }),
            Err(super::Error::TaskPackageMismatch { .. })
        ));

        assert!(
            cache
                .task_cache(TaskCacheContext {
                    task_definition: &definition,
                    package_context: &graph
                        .package_task_context(&PackageName::from("app"))
                        .unwrap(),
                    task_id: TaskId::new("app", "build"),
                    hash: "hash",
                })
                .is_ok()
        );
    }

    #[tokio::test]
    async fn unshared_task_name_resembling_scoped_log_keeps_ordinary_artifacts() {
        let tmp = tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let graph = javascript_graph(&root, "packages").await;
        let cache = run_cache(&root);
        let name = "build-app-444eee26cd60b933";
        let definition = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: Vec::new(),
                exclusions: vec![".turbo/**".to_string()],
            },
            ..Default::default()
        };
        let mut task = cache
            .task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &graph
                    .package_task_context(&PackageName::from("app"))
                    .unwrap(),
                task_id: TaskId::new("app", name),
                hash: "ordinary-task",
            })
            .unwrap();
        let mut writer = task.output_writer(std::io::sink()).unwrap();
        writeln!(writer, "ordinary log").unwrap();
        writer.flush().unwrap();
        drop(writer);
        task.save_outputs(Duration::from_millis(1)).await.unwrap();
        assert_eq!(
            task.expanded_outputs,
            vec![task.log_spec.disk_path().to_owned()]
        );

        let artifact = root.join_components(&[
            "packages",
            "app",
            ".turbo",
            "turbo-build-other-1234567890abcdef.log",
        ]);
        artifact.ensure_dir().unwrap();
        artifact.create_with_contents("ordinary artifact").unwrap();
        let definition = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec![".turbo/**".to_string()],
                exclusions: Vec::new(),
            },
            ..Default::default()
        };
        let mut broad_task = cache
            .task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &graph
                    .package_task_context(&PackageName::from("app"))
                    .unwrap(),
                task_id: TaskId::new("app", name),
                hash: "ordinary-broad-task",
            })
            .unwrap();
        broad_task
            .save_outputs(Duration::from_millis(1))
            .await
            .unwrap();
        assert!(
            broad_task
                .expanded_outputs
                .contains(&root.anchor(&artifact).unwrap())
        );
        cache.cache.wait().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pure_native_root_and_cargo_aggregate_use_repository_directory() {
        let tmp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let graph = cargo_graph(&repo_root).await;
        let cache = run_cache(&repo_root);
        let definition = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec!["dist/**".to_string()],
                exclusions: Vec::new(),
            },
            ..Default::default()
        };

        let mut log_paths = HashSet::new();
        for package in [PackageName::Root, PackageName::from("cargo-workspace")] {
            let ctx = graph.package_task_context(&package).unwrap();
            let task_cache = cache
                .task_cache(TaskCacheContext {
                    task_definition: &definition,
                    package_context: &ctx,
                    task_id: TaskId::new(package.as_str(), "build").into_owned(),
                    hash: "hash",
                })
                .unwrap();
            let expected_spec = ctx.task_log("build");
            assert_eq!(
                task_cache.log_file_path,
                repo_root.resolve(expected_spec.disk_path())
            );
            assert!(log_paths.insert(task_cache.log_file_path.clone()));
            assert_eq!(
                task_cache.user_output_globs,
                TaskOutputs {
                    inclusions: vec!["dist/**".to_string()],
                    exclusions: Vec::new(),
                }
            );
        }
    }

    #[tokio::test]
    async fn task_cache_rejects_same_name_context_from_another_repository() {
        let first_tmp = tempdir().unwrap();
        let first_root =
            AbsoluteSystemPathBuf::new(first_tmp.path().to_string_lossy().to_string()).unwrap();
        let first_graph = javascript_graph(&first_root, "packages").await;
        let second_tmp = tempdir().unwrap();
        let second_root =
            AbsoluteSystemPathBuf::new(second_tmp.path().to_string_lossy().to_string()).unwrap();
        let second_graph = javascript_graph(&second_root, "apps").await;
        let package = PackageName::from("app");
        assert_ne!(
            first_graph
                .package_task_context(&package)
                .unwrap()
                .directory(),
            second_graph
                .package_task_context(&package)
                .unwrap()
                .directory()
        );
        let result = run_cache(&second_root).task_cache(TaskCacheContext {
            task_definition: &TaskDefinition::default(),
            package_context: &first_graph.package_task_context(&package).unwrap(),
            task_id: TaskId::new("app", "build"),
            hash: "hash",
        });
        assert!(matches!(
            result,
            Err(super::Error::ContextRepositoryRootMismatch { .. })
        ));
    }

    pub(super) fn task_cache_for_outputs(
        repo_root: &AbsoluteSystemPathBuf,
        outputs: Vec<String>,
    ) -> TaskCache {
        task_cache_for_outputs_with_mode(repo_root, outputs, OutputLogsMode::None, false)
    }

    fn task_cache_for_outputs_with_exclusions(
        repo_root: &AbsoluteSystemPathBuf,
        outputs: Vec<String>,
        exclusions: Vec<String>,
    ) -> TaskCache {
        let mut task_cache = task_cache_for_outputs(repo_root, outputs);
        task_cache.user_output_globs.exclusions = exclusions;
        task_cache
    }

    fn task_cache_for_outputs_with_mode(
        repo_root: &AbsoluteSystemPathBuf,
        outputs: Vec<String>,
        task_output_logs: OutputLogsMode,
        errors_only_show_hash: bool,
    ) -> TaskCache {
        task_cache_for_outputs_with_scm_state(
            repo_root,
            outputs,
            task_output_logs,
            errors_only_show_hash,
            resolved_git_state(),
        )
    }

    fn task_cache_for_outputs_with_scm_state(
        repo_root: &AbsoluteSystemPathBuf,
        outputs: Vec<String>,
        task_output_logs: OutputLogsMode,
        errors_only_show_hash: bool,
        scm_state: LazyGitState,
    ) -> TaskCache {
        let cache_opts = local_cache_opts(repo_root);
        let cache = AsyncCache::new(&cache_opts, repo_root, None, None).unwrap();
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let ui = ColorConfig::new(true);
        let run_events = RunEventSender::new(Arc::new(Logger::new(vec![])));
        let run_cache = Arc::new(RunCache {
            task_output_logs: None,
            cache,
            warnings: warnings.clone(),
            reads_disabled: false,
            writes_disabled: false,
            is_dry_run: false,
            repo_root: repo_root.to_owned(),
            output_watcher: None,
            ui,
            errors_only_show_hash,
            scm_state,
            run_events: run_events.clone(),
        });

        let log_spec = TaskLogSpec::new(
            "pkg",
            AnchoredSystemPath::new("pkg").unwrap(),
            "build",
            None,
        );
        let log_file_path = repo_root.resolve(log_spec.disk_path());
        let log_remap = ArchivePathRemap::single(
            log_spec.disk_path().to_owned(),
            log_spec.archive_path().to_owned(),
        )
        .unwrap();

        TaskCache {
            build_contract: None,
            pending_state: None,
            expanded_outputs: Vec::new(),
            run_cache,
            user_output_globs: TaskOutputs {
                inclusions: outputs,
                exclusions: Vec::new(),
            },
            hash: "test-hash".to_string(),
            task_id: TaskId::new("pkg", "build"),
            task_output_logs,
            caching_disabled: false,
            log_file_path,
            log_spec,
            log_remap,
            shared_physical_directories: Arc::default(),
            output_watcher: None,
            ui,
            warnings,
            errors_only_show_hash,
            run_events,
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        output: Mutex<Vec<u8>>,
        task_events: Mutex<Vec<TaskEvent>>,
    }

    impl RecordingSink {
        fn output_string(&self) -> String {
            String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
        }

        fn cache_statuses(&self) -> Vec<(String, String, CacheOutcome, OutputLogs)> {
            self.task_events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|event| match event {
                    TaskEvent::CacheStatus {
                        task,
                        status,
                        result,
                        output_logs,
                    } => Some((task.clone(), status.clone(), *result, *output_logs)),
                    _ => None,
                })
                .collect()
        }
    }

    impl LogSink for RecordingSink {
        fn emit(&self, _event: &turborepo_log::LogEvent) {}

        fn task_output(&self, _task: &str, _channel: OutputChannel, bytes: &[u8]) {
            self.output.lock().unwrap().extend_from_slice(bytes);
        }

        fn task_event(&self, event: &TaskEvent) {
            self.task_events.lock().unwrap().push(event.clone());
        }
    }

    fn recording_task_handle() -> (Arc<RecordingSink>, turborepo_log::grouping::TaskHandle) {
        recording_task_handle_in(turborepo_log::grouping::GroupingMode::Passthrough)
    }

    fn recording_task_handle_in(
        mode: turborepo_log::grouping::GroupingMode,
    ) -> (Arc<RecordingSink>, turborepo_log::grouping::TaskHandle) {
        let sink = Arc::new(RecordingSink::default());
        let logger = Arc::new(Logger::new(vec![Box::new(sink.clone())]));
        let layer = GroupingLayer::new(logger, mode);
        let handle = layer.task("pkg#build");
        (sink, handle)
    }

    /// Mock OutputWatcher that records calls and returns configurable results.
    struct MockOutputWatcher {
        changed_outputs: Result<HashSet<String>, &'static str>,
        notify_result: Result<(), &'static str>,
        get_changed_call_count: AtomicUsize,
        notify_call_count: AtomicUsize,
        was_called: AtomicBool,
    }

    impl MockOutputWatcher {
        fn returning_no_changes() -> Self {
            Self {
                changed_outputs: Ok(HashSet::new()),
                notify_result: Ok(()),
                get_changed_call_count: AtomicUsize::new(0),
                notify_call_count: AtomicUsize::new(0),
                was_called: AtomicBool::new(false),
            }
        }

        fn returning_all_changed(globs: Vec<String>) -> Self {
            Self {
                changed_outputs: Ok(globs.into_iter().collect()),
                notify_result: Ok(()),
                get_changed_call_count: AtomicUsize::new(0),
                notify_call_count: AtomicUsize::new(0),
                was_called: AtomicBool::new(false),
            }
        }

        fn returning_get_error() -> Self {
            Self {
                changed_outputs: Err("watcher unavailable"),
                notify_result: Ok(()),
                get_changed_call_count: AtomicUsize::new(0),
                notify_call_count: AtomicUsize::new(0),
                was_called: AtomicBool::new(false),
            }
        }

        fn returning_notify_error() -> Self {
            Self {
                changed_outputs: Ok(HashSet::new()),
                notify_result: Err("notify failed"),
                get_changed_call_count: AtomicUsize::new(0),
                notify_call_count: AtomicUsize::new(0),
                was_called: AtomicBool::new(false),
            }
        }

        fn get_changed_calls(&self) -> usize {
            self.get_changed_call_count.load(Ordering::SeqCst)
        }

        fn notify_calls(&self) -> usize {
            self.notify_call_count.load(Ordering::SeqCst)
        }
    }

    impl OutputWatcher for MockOutputWatcher {
        fn get_changed_outputs(
            &self,
            _hash: String,
            _output_globs: PatternSet,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<HashSet<String>, OutputWatcherError>>
                    + Send,
            >,
        > {
            self.get_changed_call_count.fetch_add(1, Ordering::SeqCst);
            self.was_called.store(true, Ordering::SeqCst);
            let result = match &self.changed_outputs {
                Ok(set) => Ok(set.clone()),
                Err(msg) => Err(OutputWatcherError(Box::new(std::io::Error::other(*msg)))),
            };
            Box::pin(async move { result })
        }

        fn notify_outputs_written(
            &self,
            _hash: String,
            _output_globs: PatternSet,
            _time_saved: u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), OutputWatcherError>> + Send>,
        > {
            self.notify_call_count.fetch_add(1, Ordering::SeqCst);
            self.was_called.store(true, Ordering::SeqCst);
            let result = match &self.notify_result {
                Ok(()) => Ok(()),
                Err(msg) => Err(OutputWatcherError(Box::new(std::io::Error::other(*msg)))),
            };
            Box::pin(async move { result })
        }
    }

    fn patterns(include: &[&str], exclude: &[&str]) -> PatternSet {
        PatternSet::new(include, exclude)
    }

    // The OutputWatcher trait defines the contract that both the DaemonClient
    // (current) and the in-process GlobWatcher (future) must satisfy. These
    // tests characterize the exact behaviors that TaskCache relies on.

    #[tokio::test]
    async fn output_watcher_no_changes_returns_empty_set() {
        let watcher = MockOutputWatcher::returning_no_changes();
        let result = watcher
            .get_changed_outputs("abc123".into(), patterns(&["dist/**"], &[]))
            .await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[tokio::test]
    async fn output_watcher_some_changes_returns_changed_globs() {
        let watcher =
            MockOutputWatcher::returning_all_changed(vec!["dist/**".into(), ".next/**".into()]);
        let result = watcher
            .get_changed_outputs(
                "abc123".into(),
                patterns(&["dist/**", ".next/**", "build/**"], &[]),
            )
            .await;
        let changed = result.unwrap();
        assert!(changed.contains("dist/**"));
        assert!(changed.contains(".next/**"));
        assert!(!changed.contains("build/**"));
    }

    #[tokio::test]
    async fn output_watcher_get_error_is_recoverable() {
        // When get_changed_outputs fails, the caller should fall back to
        // treating all outputs as changed (normal cache restore path).
        let watcher = MockOutputWatcher::returning_get_error();
        let result = watcher
            .get_changed_outputs("abc123".into(), patterns(&["dist/**"], &[]))
            .await;
        assert!(result.is_err());
        // The error should be displayable for logging
        let err = result.unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("watcher unavailable"));
    }

    #[tokio::test]
    async fn output_watcher_notify_success() {
        let watcher = MockOutputWatcher::returning_no_changes();
        let result = watcher
            .notify_outputs_written(
                "abc123".into(),
                patterns(&["dist/**"], &["dist/cache/**"]),
                1500,
            )
            .await;
        assert!(result.is_ok());
        assert_eq!(watcher.notify_calls(), 1);
    }

    #[tokio::test]
    async fn output_watcher_notify_error_is_recoverable() {
        // When notify_outputs_written fails, the caller should log and
        // continue — it's not a fatal error.
        let watcher = MockOutputWatcher::returning_notify_error();
        let result = watcher
            .notify_outputs_written("abc123".into(), patterns(&["dist/**"], &[]), 0)
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn output_watcher_unchanged_then_notify_then_check_again() {
        // Simulates the lifecycle: outputs are on disk and unchanged, then
        // a cache restore writes new files and notifies, then a subsequent
        // check should reflect the new state.
        let watcher = MockOutputWatcher::returning_no_changes();

        // First check: nothing changed
        let result = watcher
            .get_changed_outputs("hash1".into(), patterns(&["dist/**"], &[]))
            .await
            .unwrap();
        assert!(result.is_empty());
        assert_eq!(watcher.get_changed_calls(), 1);

        // Notify after restore
        watcher
            .notify_outputs_written("hash1".into(), patterns(&["dist/**"], &[]), 500)
            .await
            .unwrap();
        assert_eq!(watcher.notify_calls(), 1);

        // Second check: still unchanged in this mock (real GlobWatcher would
        // track actual file changes between calls)
        let result = watcher
            .get_changed_outputs("hash1".into(), patterns(&["dist/**"], &[]))
            .await
            .unwrap();
        assert!(result.is_empty());
        assert_eq!(watcher.get_changed_calls(), 2);
    }

    #[tokio::test]
    async fn output_watcher_different_hashes_are_independent() {
        // Each task hash should be tracked independently. Getting changed
        // outputs for one hash should not affect another.
        let watcher = MockOutputWatcher::returning_all_changed(vec!["dist/**".into()]);

        let result1 = watcher
            .get_changed_outputs("hash-a".into(), patterns(&["dist/**"], &[]))
            .await
            .unwrap();
        let result2 = watcher
            .get_changed_outputs("hash-b".into(), patterns(&["dist/**"], &[]))
            .await
            .unwrap();

        assert_eq!(result1, result2);
        assert_eq!(watcher.get_changed_calls(), 2);
    }

    #[tokio::test]
    async fn output_watcher_error_type_is_send_sync() {
        // OutputWatcherError must be Send + Sync for use across async boundaries
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<OutputWatcherError>();
    }

    #[derive(Default)]
    struct ErrorSink {
        errors: Mutex<Vec<(String, String)>>,
    }

    impl LogSink for ErrorSink {
        fn emit(&self, _event: &turborepo_log::LogEvent) {}

        fn run_event(&self, event: &RunEvent) {
            if let RunEvent::Error { scope, error } = event {
                let task = match scope {
                    turborepo_log::RunErrorScope::TaskExecution { task }
                    | turborepo_log::RunErrorScope::TaskDefinition { task } => task.clone(),
                    turborepo_log::RunErrorScope::Run => String::new(),
                };
                self.errors.lock().unwrap().push((task, error.to_string()));
            }
        }
    }

    #[tokio::test]
    async fn watcher_failures_report_one_run_event_error_each() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let error_sink = Arc::new(ErrorSink::default());
        let run_events =
            RunEventSender::new(Arc::new(Logger::new(vec![Box::new(error_sink.clone())])));
        let mut task = task_cache_for_outputs_with_mode(
            &repo_root,
            vec!["dist/**".to_string()],
            OutputLogsMode::Full,
            false,
        );
        task.output_watcher = Some(Arc::new(MockOutputWatcher::returning_get_error()));
        task.run_events = run_events;

        let (_sink, mut handle) = recording_task_handle();
        let result = task.restore_outputs(&mut handle).await.unwrap();
        assert!(result.is_none(), "a watcher error falls through to a miss");

        let errors = error_sink.errors.lock().unwrap().clone();
        assert_eq!(
            errors,
            vec![
                (
                    "pkg#build".to_string(),
                    "watcher:skip_output_restore_check_failed".to_string()
                ),
                (
                    "pkg#build".to_string(),
                    "watcher:skip_output_restore_check_failed".to_string()
                ),
            ],
            "each failed watcher check reports once"
        );
    }

    #[tokio::test]
    async fn output_writer_respects_output_log_modes() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();

        for (mode, forwards_to_terminal, writes_log_file) in [
            (OutputLogsMode::Full, true, true),
            (OutputLogsMode::NewOnly, true, true),
            (OutputLogsMode::HashOnly, false, true),
            (OutputLogsMode::None, false, true),
            (OutputLogsMode::ErrorsOnly, false, true),
        ] {
            let task_cache = task_cache_for_outputs_with_mode(&repo_root, Vec::new(), mode, false);
            let _ = task_cache.log_file_path.remove_file();

            let mut terminal = Vec::new();
            {
                let mut writer = task_cache.output_writer(&mut terminal).unwrap();
                writer.write_all(b"task-output\n").unwrap();
            }

            assert_eq!(
                String::from_utf8_lossy(&terminal).contains("task-output"),
                forwards_to_terminal,
                "{mode:?} terminal forwarding"
            );
            assert_eq!(
                task_cache.log_file_path.exists(),
                writes_log_file,
                "{mode:?} log file creation"
            );
        }
    }

    #[tokio::test]
    async fn cache_miss_status_respects_output_log_modes() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();

        for (mode, errors_only_show_hash, expected, unexpected) in [
            (
                OutputLogsMode::Full,
                false,
                Some("cache miss, executing test-hash"),
                None,
            ),
            (
                OutputLogsMode::NewOnly,
                false,
                Some("cache miss, executing test-hash"),
                None,
            ),
            (
                OutputLogsMode::HashOnly,
                false,
                Some("cache miss, executing test-hash"),
                None,
            ),
            (OutputLogsMode::None, false, None, Some("cache miss")),
            (OutputLogsMode::ErrorsOnly, false, None, Some("cache miss")),
            (
                OutputLogsMode::ErrorsOnly,
                true,
                Some("cache miss, executing test-hash (only logging errors)"),
                None,
            ),
        ] {
            let mut task_cache = task_cache_for_outputs_with_mode(
                &repo_root,
                Vec::new(),
                mode,
                errors_only_show_hash,
            );
            let (sink, mut handle) = recording_task_handle();

            let result = task_cache.restore_outputs(&mut handle).await.unwrap();
            assert!(result.is_none());

            let output = sink.output_string();
            if let Some(expected) = expected {
                assert!(output.contains(expected), "{mode:?}: {output}");
            }
            if let Some(unexpected) = unexpected {
                assert!(!output.contains(unexpected), "{mode:?}: {output}");
            }
        }
    }

    #[tokio::test]
    async fn save_outputs_records_the_git_state_it_waits_for() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();

        let scm_state = LazyGitState::new();
        let mut task = task_cache_for_outputs_with_scm_state(
            &repo_root,
            Vec::new(),
            OutputLogsMode::None,
            false,
            scm_state.clone(),
        );
        task.log_file_path.ensure_dir().unwrap();
        task.log_file_path
            .create_with_contents("cached-output\n")
            .unwrap();

        // The save runs while the Git state is still being captured, so it
        // waits for the capture rather than storing an entry without
        // provenance.
        let resolver = scm_state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            resolver.resolve(Some(GitState {
                sha: Some("late-sha".to_string()),
                dirty_hash: Some("late-dirty".to_string()),
            }));
        });
        task.save_outputs(Duration::from_millis(10)).await.unwrap();
        task.run_cache.cache.wait().await.unwrap();

        let meta_path = repo_root.join_components(&[".turbo", "cache", "test-hash-meta.json"]);
        let meta: serde_json::Value =
            serde_json::from_str(&meta_path.read_to_string().unwrap()).unwrap();
        assert_eq!(meta["sha"], "late-sha");
        assert_eq!(meta["dirty_hash"], "late-dirty");
    }

    #[tokio::test]
    async fn cache_hit_status_respects_output_log_modes() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();

        let mut warmer =
            task_cache_for_outputs_with_mode(&repo_root, Vec::new(), OutputLogsMode::Full, false);
        warmer.log_file_path.ensure_dir().unwrap();
        warmer
            .log_file_path
            .create_with_contents("cached-output\n")
            .unwrap();
        warmer
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();
        warmer.run_cache.cache.wait().await.unwrap();
        warmer.log_file_path.remove_file().unwrap();

        for (mode, errors_only_show_hash, expected, replays_cached_output) in [
            (
                OutputLogsMode::Full,
                false,
                Some("cache hit, replaying logs test-hash"),
                true,
            ),
            (
                OutputLogsMode::NewOnly,
                false,
                Some("cache hit, suppressing logs test-hash"),
                false,
            ),
            (
                OutputLogsMode::HashOnly,
                false,
                Some("cache hit, suppressing logs test-hash"),
                false,
            ),
            (OutputLogsMode::None, false, None, false),
            (OutputLogsMode::ErrorsOnly, false, None, false),
            (
                OutputLogsMode::ErrorsOnly,
                true,
                Some("cache hit, replaying logs (no errors) test-hash"),
                false,
            ),
        ] {
            let mut task_cache = task_cache_for_outputs_with_mode(
                &repo_root,
                Vec::new(),
                mode,
                errors_only_show_hash,
            );
            let (sink, mut handle) = recording_task_handle();

            let result = task_cache.restore_outputs(&mut handle).await.unwrap();
            assert!(result.is_some());

            let output = sink.output_string();
            if let Some(expected) = expected {
                assert!(output.contains(expected), "{mode:?}: {output}");
            } else {
                assert!(output.is_empty(), "{mode:?}: {output}");
            }
            assert_eq!(
                output.contains("cached-output"),
                replays_cached_output,
                "{mode:?}: {output}"
            );

            let statuses = sink.cache_statuses();
            assert_eq!(
                statuses.len(),
                1,
                "{mode:?}: every cache hit reports one status: {statuses:?}"
            );
            let (task, status, result, reported_logs) = &statuses[0];
            assert_eq!(task, &task_cache.task_id.to_string());
            assert_eq!(*result, CacheOutcome::Hit);
            assert_eq!(*reported_logs, log_output_logs(mode));
            match expected {
                Some(expected) => assert!(
                    status.contains(expected),
                    "{mode:?}: reported status {status:?} should contain {expected:?}"
                ),
                None => assert!(status.is_empty(), "{mode:?}: {status:?}"),
            }
        }
    }

    #[tokio::test]
    async fn errors_only_replays_log_file_on_error() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();

        let task_cache = task_cache_for_outputs_with_mode(
            &repo_root,
            Vec::new(),
            OutputLogsMode::ErrorsOnly,
            false,
        );
        task_cache.log_file_path.ensure_dir().unwrap();
        task_cache
            .log_file_path
            .create_with_contents("error-output\n")
            .unwrap();
        let (sink, mut handle) = recording_task_handle();

        task_cache.on_error(&mut handle).unwrap();

        let output = sink.output_string();
        assert!(output.contains("cache miss, executing test-hash"));
        assert!(output.contains("error-output"));
    }

    /// A cache status travels on the task's handle, so a sink sees the same
    /// status the user sees as text, and sees it once.
    #[tokio::test]
    async fn cache_status_is_reported_through_the_task_handle() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let mut task_cache =
            task_cache_for_outputs_with_mode(&repo_root, Vec::new(), OutputLogsMode::Full, false);
        let (sink, mut handle) = recording_task_handle();

        assert!(
            task_cache
                .restore_outputs(&mut handle)
                .await
                .unwrap()
                .is_none(),
            "the fixture has no cache entry"
        );

        let statuses = sink.cache_statuses();
        assert_eq!(statuses.len(), 1, "one status, reported once: {statuses:?}");
        let (task, status, result, output_logs) = &statuses[0];
        assert_eq!(task, &task_cache.task_id.to_string());
        assert_eq!(status, "cache miss, executing test-hash");
        assert_eq!(*result, CacheOutcome::Miss);
        assert_eq!(*output_logs, OutputLogs::Full);
        assert_eq!(sink.output_string(), format!("{status}\n"));
    }

    /// Grouped log order holds a task's output until it ends. The cache status
    /// must not wait with it, or a grouped run reports a hit only once the task
    /// it describes is over.
    #[tokio::test]
    async fn grouped_log_order_does_not_delay_the_cache_status() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let mut task_cache =
            task_cache_for_outputs_with_mode(&repo_root, Vec::new(), OutputLogsMode::Full, false);
        let (sink, mut handle) =
            recording_task_handle_in(turborepo_log::grouping::GroupingMode::Grouped);

        task_cache.restore_outputs(&mut handle).await.unwrap();

        assert_eq!(sink.cache_statuses().len(), 1);
        assert!(
            sink.output_string().is_empty(),
            "grouped mode still holds the status line"
        );

        handle.finish(TaskResult::Success);
        assert_eq!(sink.output_string(), "cache miss, executing test-hash\n");
    }

    #[tokio::test]
    async fn user_disabled_color_strips_displayed_task_output() {
        const COLORED: &[u8] = b"color=\x1b[31mred\x1b[39m\n";
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();

        for (ui, expected) in [
            (ColorConfig::disabled_by_user(), "color=red\n"),
            (ColorConfig::new(true), "color=\x1b[31mred\x1b[39m\n"),
        ] {
            let mut task_cache = task_cache_for_outputs_with_mode(
                &repo_root,
                Vec::new(),
                OutputLogsMode::Full,
                false,
            );
            task_cache.ui = ui;

            let mut live = Vec::new();
            {
                let mut writer = task_cache.output_writer(&mut live).unwrap();
                // Split inside the escape code, as chunked child output can.
                writer.write_all(&COLORED[..9]).unwrap();
                writer.write_all(&COLORED[9..]).unwrap();
                writer.flush().unwrap();
            }
            assert_eq!(String::from_utf8_lossy(&live), expected, "{ui:?} live");
            assert_eq!(
                task_cache.log_file_path.read().unwrap(),
                COLORED,
                "{ui:?} log file keeps raw output"
            );

            task_cache.task_output_logs = OutputLogsMode::ErrorsOnly;
            task_cache.errors_only_show_hash = true;
            let (sink, mut handle) = recording_task_handle();
            task_cache.on_error(&mut handle).unwrap();
            assert_eq!(sink.output_string(), expected, "{ui:?} replay");
        }
    }

    #[tokio::test]
    async fn compiler_archive_keeps_preprocessor_entries_but_not_cache_tags() {
        let temp = tempdir().unwrap();
        let repo = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let mut task = task_cache_for_outputs(&repo, vec![]);
        let key = "mixed-compiler-cache".to_owned();
        let first = task.load_seed(key.clone()).await.unwrap().unwrap();
        let root = first.directory.path();
        let object = std::path::Path::new("a/a").join("a".repeat(64));
        let preprocessed = std::path::Path::new("preprocessor/b/b/b").join("b".repeat(64));
        for path in [&object, &preprocessed] {
            std::fs::create_dir_all(root.join(path.parent().unwrap())).unwrap();
            std::fs::write(root.join(path), b"entry").unwrap();
        }
        std::fs::write(root.join("preprocessor/CACHEDIR.TAG"), b"marker").unwrap();
        task.pending_state = Some(first);
        task.save_build_state().await;
        task.run_cache.cache.wait().await.unwrap();

        let restored = task.load_seed(key).await.unwrap().unwrap();
        let root = restored.directory.path();
        assert!(root.join(object).is_file());
        assert!(root.join(preprocessed).is_file());
        assert!(!root.join("preprocessor/CACHEDIR.TAG").exists());
    }

    #[tokio::test]
    async fn compiler_refresh_keeps_the_base_and_reuses_previous_additions() {
        let temp = tempdir().unwrap();
        let repo = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let mut task = task_cache_for_outputs(&repo, vec![]);
        let key = "large-compiler-cache".to_owned();
        let first = task.load_seed(key.clone()).await.unwrap().unwrap();
        for index in 0..128 {
            std::fs::write(
                first.directory.path().join(format!("{index:064x}")),
                b"base",
            )
            .unwrap();
        }
        task.pending_state = Some(first);
        task.save_build_state().await;
        task.run_cache.cache.wait().await.unwrap();

        for index in 128..130 {
            let seed = task.load_seed(key.clone()).await.unwrap().unwrap();
            let root = seed.directory.path();
            assert_eq!(std::fs::read_dir(root).unwrap().count(), index);
            std::fs::write(root.join(format!("{index:064x}")), b"new").unwrap();
            task.pending_state = Some(seed);
            task.save_build_state().await;
            task.run_cache.cache.wait().await.unwrap();
        }

        // Fetch the base alone, as an older client or a store missing the additions
        // would.
        let base = tempdir().unwrap();
        let anchor = AbsoluteSystemPathBuf::try_from(base.path()).unwrap();
        let (_, files) = task
            .run_cache
            .cache
            .fetch(&anchor, &key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(files.len(), 128);
        let seed = task.load_seed(key.clone()).await.unwrap().unwrap();
        for index in 128..130 {
            assert_eq!(
                std::fs::read(seed.directory.path().join(format!("{index:064x}"))).unwrap(),
                b"new"
            );
        }
        // An eviction must not bring the old base back on the next restore.
        std::fs::remove_file(seed.directory.path().join(format!("{:064x}", 0))).unwrap();
        std::fs::write(
            seed.directory.path().join(format!("{:064x}", 130)),
            b"replacement",
        )
        .unwrap();
        task.pending_state = Some(seed);
        task.save_build_state().await;
        task.run_cache.cache.wait().await.unwrap();
        let latest = task.load_seed(key).await.unwrap().unwrap();
        assert!(!latest.directory.path().join(format!("{:064x}", 0)).exists());
        assert!(
            latest
                .directory
                .path()
                .join(format!("{:064x}", 130))
                .is_file()
        );
    }

    #[tokio::test]
    async fn compiler_seed_refreshes_only_when_new_entries_appear() {
        let temp = tempdir().unwrap();
        let repo = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let mut task = task_cache_for_outputs(&repo, vec![]);
        let file = "a".repeat(64);
        let key = "compiler-key".to_owned();
        let first = task.load_seed(key.clone()).await.unwrap().unwrap();
        std::fs::write(first.directory.path().join("CACHEDIR.TAG"), b"marker").unwrap();
        std::fs::write(first.directory.path().join(&file), b"original").unwrap();
        task.pending_state = Some(first);
        task.save_build_state().await;
        task.run_cache.cache.wait().await.unwrap();
        let next = task.load_seed(key.clone()).await.unwrap().unwrap();
        assert!(!next.directory.path().join("CACHEDIR.TAG").exists());
        let path = next.directory.path().join(&file);
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        std::fs::write(&path, b"changed").unwrap();
        task.pending_state = Some(next);
        task.save_build_state().await;
        task.run_cache.cache.wait().await.unwrap();
        let again = task.load_seed(key.clone()).await.unwrap().unwrap();
        assert!(!path.exists());
        assert_eq!(
            std::fs::read(again.directory.path().join(&file)).unwrap(),
            b"original"
        );

        let added = "b".repeat(64);
        std::fs::write(again.directory.path().join(&added), b"new").unwrap();
        task.pending_state = Some(again);
        task.save_build_state().await;
        task.run_cache.cache.wait().await.unwrap();
        let updated = task.load_seed(key.clone()).await.unwrap().unwrap();
        assert_eq!(
            std::fs::read(updated.directory.path().join(&file)).unwrap(),
            b"original"
        );
        assert_eq!(
            std::fs::read(updated.directory.path().join(&added)).unwrap(),
            b"new"
        );

        // A new entry can replace an evicted entry without growing the cache.
        let replacement = "c".repeat(64);
        std::fs::remove_file(updated.directory.path().join(&file)).unwrap();
        std::fs::write(updated.directory.path().join(&replacement), b"replacement").unwrap();
        task.pending_state = Some(updated);
        task.save_build_state().await;
        task.run_cache.cache.wait().await.unwrap();
        let latest = task.load_seed(key).await.unwrap().unwrap();
        assert!(!latest.directory.path().join(file).exists());
        assert_eq!(
            std::fs::read(latest.directory.path().join(replacement)).unwrap(),
            b"replacement"
        );
    }

    #[tokio::test]
    async fn save_outputs_allows_files_inside_repo_root() {
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(repo_dir.join("dist")).unwrap();
        std::fs::write(repo_dir.join("dist/output.txt"), b"output").unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache = task_cache_for_outputs(&repo_root, vec!["dist/**".to_string()]);

        task_cache
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();

        let expected = AnchoredSystemPathBuf::try_from(format!(
            "dist{}output.txt",
            std::path::MAIN_SEPARATOR_STR
        ))
        .unwrap();

        assert!(task_cache.expanded_outputs().contains(&expected));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_outputs_walks_outputs_on_a_multi_thread_runtime() {
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(repo_dir.join("dist")).unwrap();
        std::fs::write(repo_dir.join("dist/output.txt"), b"output").unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache = task_cache_for_outputs(&repo_root, vec!["dist/**".to_string()]);

        task_cache
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();

        let expected = AnchoredSystemPathBuf::try_from(format!(
            "dist{}output.txt",
            std::path::MAIN_SEPARATOR_STR
        ))
        .unwrap();
        assert!(task_cache.expanded_outputs().contains(&expected));
    }

    #[tokio::test]
    async fn save_outputs_allows_glob_that_escapes_package_root() {
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(repo_dir.join("packages/pkg")).unwrap();
        std::fs::create_dir_all(repo_dir.join("packages/shared")).unwrap();
        std::fs::write(repo_dir.join("packages/shared/output.txt"), b"output").unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache =
            task_cache_for_outputs(&repo_root, vec!["packages/pkg/../shared/**".to_string()]);

        task_cache
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();

        let expected = AnchoredSystemPathBuf::try_from(format!(
            "packages{}shared{}output.txt",
            std::path::MAIN_SEPARATOR_STR,
            std::path::MAIN_SEPARATOR_STR
        ))
        .unwrap();

        assert!(task_cache.expanded_outputs().contains(&expected));
    }

    #[tokio::test]
    async fn save_outputs_rejects_glob_that_escapes_repo_root() {
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        let outside_dir = temp.path().join("outside");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("output.txt"), b"outside").unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache = task_cache_for_outputs(&repo_root, vec!["../outside/**".to_string()]);

        let result = task_cache.save_outputs(Duration::from_millis(10)).await;

        assert!(
            result.is_err(),
            "outputs outside repo root should be rejected before cache upload"
        );
        assert!(task_cache.expanded_outputs().is_empty());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn save_outputs_does_not_follow_symlink_that_escapes_repo_root() {
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        let outside_dir = temp.path().join("outside");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("output.txt"), b"outside").unwrap();
        std::os::unix::fs::symlink("../outside", repo_dir.join("dist")).unwrap();

        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache = task_cache_for_outputs(&repo_root, vec!["dist/**".to_string()]);

        task_cache
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();

        task_cache.run_cache.cache.wait().await.unwrap();
        let cached = task_cache
            .run_cache
            .cache
            .fetch(&repo_root, "test-hash")
            .await
            .unwrap();

        assert!(
            cached.is_none(),
            "symlinked output outside repo root should not write a cache artifact"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn save_outputs_follows_internal_symlinked_output_root() {
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        let package_dir = repo_dir.join("pkg");
        std::fs::create_dir_all(package_dir.join("actual-dist")).unwrap();
        std::fs::write(package_dir.join("actual-dist/output.txt"), b"output").unwrap();
        std::os::unix::fs::symlink("actual-dist", package_dir.join("dist")).unwrap();

        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache = task_cache_for_outputs(&repo_root, vec!["pkg/dist/**".to_string()]);

        task_cache
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();

        task_cache.run_cache.cache.wait().await.unwrap();
        let (_metadata, cached_files) = task_cache
            .run_cache
            .cache
            .fetch(&repo_root, "test-hash")
            .await
            .unwrap()
            .expect("symlinked output root should be cached");

        assert!(
            cached_files.contains(
                &AnchoredSystemPathBuf::try_from(format!(
                    "pkg{}dist{}output.txt",
                    std::path::MAIN_SEPARATOR,
                    std::path::MAIN_SEPARATOR
                ))
                .unwrap()
            )
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn save_outputs_follows_intermediate_symlinked_dir() {
        // A workspace package located behind a symlinked directory: `packages/nested`
        // is a symlink to `external/nested`, while `deep-pkg/dist` underneath it are
        // real directories. The symlink is an *intermediate* literal segment of the
        // output glob, so it must still be followed when caching outputs.
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(repo_dir.join("external/nested/deep-pkg/dist")).unwrap();
        std::fs::write(
            repo_dir.join("external/nested/deep-pkg/dist/output.txt"),
            b"output",
        )
        .unwrap();
        std::fs::create_dir_all(repo_dir.join("packages")).unwrap();
        std::os::unix::fs::symlink("../external/nested", repo_dir.join("packages/nested")).unwrap();

        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache = task_cache_for_outputs(
            &repo_root,
            vec!["packages/nested/deep-pkg/dist/**".to_string()],
        );

        task_cache
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();

        task_cache.run_cache.cache.wait().await.unwrap();
        let (_metadata, cached_files) = task_cache
            .run_cache
            .cache
            .fetch(&repo_root, "test-hash")
            .await
            .unwrap()
            .expect("output behind intermediate symlinked dir should be cached");

        assert!(
            cached_files.contains(
                &AnchoredSystemPathBuf::try_from(format!(
                    "packages{0}nested{0}deep-pkg{0}dist{0}output.txt",
                    std::path::MAIN_SEPARATOR,
                ))
                .unwrap()
            ),
            "expected output behind intermediate symlink to be cached, got: {cached_files:?}"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn save_outputs_follows_symlinked_output_root_with_wildcard_exclusion() {
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        let package_dir = repo_dir.join("pkg");
        std::fs::create_dir_all(package_dir.join("actual-dist")).unwrap();
        std::fs::write(package_dir.join("actual-dist/output.txt"), b"output").unwrap();
        std::fs::write(package_dir.join("actual-dist/secrets.json"), b"secret").unwrap();
        std::os::unix::fs::symlink("actual-dist", package_dir.join("dist")).unwrap();

        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache = task_cache_for_outputs_with_exclusions(
            &repo_root,
            vec!["pkg/dist/**".to_string()],
            vec!["**/secrets.json".to_string()],
        );

        task_cache
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();

        let included = AnchoredSystemPathBuf::try_from(format!(
            "pkg{}dist{}output.txt",
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        ))
        .unwrap();
        let excluded = AnchoredSystemPathBuf::try_from(format!(
            "pkg{}dist{}secrets.json",
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        ))
        .unwrap();
        assert!(task_cache.expanded_outputs().contains(&included));
        assert!(
            !task_cache.expanded_outputs().contains(&excluded),
            "wildcard exclusion must filter symlinked output, got: {:?}",
            task_cache.expanded_outputs()
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn save_outputs_follows_symlinked_output_root_with_parent_directory_exclusion() {
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        let package_dir = repo_dir.join("pkg");
        std::fs::create_dir_all(package_dir.join("actual-dist")).unwrap();
        std::fs::write(package_dir.join("actual-dist/output.txt"), b"output").unwrap();
        std::os::unix::fs::symlink("actual-dist", package_dir.join("dist")).unwrap();

        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache = task_cache_for_outputs_with_exclusions(
            &repo_root,
            vec!["pkg/dist/**".to_string()],
            vec!["pkg/dist".to_string()],
        );

        task_cache
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();

        assert!(
            task_cache.expanded_outputs().is_empty(),
            "parent directory exclusion must filter symlinked output, got: {:?}",
            task_cache.expanded_outputs()
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn save_outputs_ignores_symlink_cycles() {
        let temp = tempdir().unwrap();
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(repo_dir.join("apps/app/node_modules/@vercel")).unwrap();
        std::fs::create_dir_all(repo_dir.join("apps/app/node_modules/.cache")).unwrap();
        std::fs::create_dir_all(
            repo_dir.join("packages/navigation-metrics/examples/basic/node_modules/@vercel"),
        )
        .unwrap();
        std::fs::write(
            repo_dir.join("apps/app/node_modules/.cache/tsbuildinfo.json"),
            b"{}",
        )
        .unwrap();

        std::os::unix::fs::symlink(
            "../../../../packages/navigation-metrics",
            repo_dir.join("apps/app/node_modules/@vercel/navigation-metrics"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../../..",
            repo_dir
                .join("packages/navigation-metrics")
                .join("examples/basic/node_modules/@vercel/navigation-metrics"),
        )
        .unwrap();

        let repo_root = AbsoluteSystemPathBuf::try_from(repo_dir.as_path()).unwrap();
        let mut task_cache = task_cache_for_outputs(
            &repo_root,
            vec!["**/node_modules/.cache/tsbuildinfo.json".to_string()],
        );

        task_cache
            .save_outputs(Duration::from_millis(10))
            .await
            .unwrap();

        let expected = AnchoredSystemPathBuf::try_from(format!(
            "apps{}app{}node_modules{}.cache{}tsbuildinfo.json",
            std::path::MAIN_SEPARATOR_STR,
            std::path::MAIN_SEPARATOR_STR,
            std::path::MAIN_SEPARATOR_STR,
            std::path::MAIN_SEPARATOR_STR,
        ))
        .unwrap();

        assert!(task_cache.expanded_outputs().contains(&expected));
    }

    #[tokio::test]
    async fn centralized_logs_never_create_package_turbo_dir_on_miss_or_legacy_hit() {
        let tmp = tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let graph = javascript_graph(&root, "packages").await;
        let cache = run_cache(&root);
        let definition = TaskDefinition {
            output_logs: OutputLogsMode::Full,
            ..Default::default()
        };
        let app_ctx = graph
            .package_task_context(&PackageName::from("app"))
            .unwrap();
        let mut task = cache
            .task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &app_ctx,
                task_id: TaskId::new("app", "build"),
                hash: "centralized-miss-hit",
            })
            .unwrap();
        let pkg_turbo = root.join_components(&["packages", "app", ".turbo"]);

        let (_, mut handle) = recording_task_handle();
        assert!(task.restore_outputs(&mut handle).await.unwrap().is_none());
        {
            let mut writer = task.output_writer(std::io::sink()).unwrap();
            writeln!(writer, "fresh centralized output").unwrap();
            writer.flush().unwrap();
        }
        task.save_outputs(Duration::from_millis(5)).await.unwrap();
        cache.cache.wait().await.unwrap();
        assert!(!pkg_turbo.exists());
        assert!(task.log_file_path.exists());

        task.log_file_path.remove_file().unwrap();
        let (sink, mut handle) = recording_task_handle();
        assert!(task.restore_outputs(&mut handle).await.unwrap().is_some());
        assert!(!pkg_turbo.exists());
        assert_eq!(
            task.log_file_path.read_to_string().unwrap(),
            "fresh centralized output\n"
        );
        assert!(sink.output_string().contains("fresh centralized output\n"));

        let legacy_log = pkg_turbo.join_component("turbo-build.log");
        legacy_log.ensure_dir().unwrap();
        legacy_log.create_with_contents("from old turbo\n").unwrap();
        cache
            .cache
            .put(
                root.clone(),
                "legacy-tarball-hash".to_string(),
                vec![
                    AnchoredSystemPathBuf::try_from("packages/app/.turbo/turbo-build.log").unwrap(),
                ],
                10,
                None,
                None,
            )
            .await
            .unwrap();
        cache.cache.wait().await.unwrap();
        pkg_turbo.remove_dir_all().unwrap();
        task.log_file_path.remove_file().unwrap();

        let mut legacy_task = cache
            .task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &app_ctx,
                task_id: TaskId::new("app", "build"),
                hash: "legacy-tarball-hash",
            })
            .unwrap();
        let (sink, mut handle) = recording_task_handle();
        assert!(
            legacy_task
                .restore_outputs(&mut handle)
                .await
                .unwrap()
                .is_some()
        );
        assert!(!pkg_turbo.exists());
        assert_eq!(
            legacy_task.log_file_path.read_to_string().unwrap(),
            "from old turbo\n"
        );
        assert!(sink.output_string().contains("from old turbo\n"));
    }

    #[tokio::test]
    async fn save_outputs_excludes_stale_legacy_log_but_keeps_user_files_in_package_turbo_dir() {
        let tmp = tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let graph = javascript_graph(&root, "packages").await;
        let cache = run_cache(&root);
        let definition = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec![".turbo/**".to_string()],
                exclusions: Vec::new(),
            },
            ..Default::default()
        };
        let app_ctx = graph
            .package_task_context(&PackageName::from("app"))
            .unwrap();
        let mut task = cache
            .task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &app_ctx,
                task_id: TaskId::new("app", "build"),
                hash: "stale-legacy-filter",
            })
            .unwrap();

        let stale_legacy = root.join_components(&["packages", "app", ".turbo", "turbo-build.log"]);
        stale_legacy.ensure_dir().unwrap();
        stale_legacy.create_with_contents("stale log").unwrap();
        let user_notes = root.join_components(&["packages", "app", ".turbo", "notes.log"]);
        user_notes.create_with_contents("user notes").unwrap();
        {
            let mut writer = task.output_writer(std::io::sink()).unwrap();
            writeln!(writer, "real centralized log").unwrap();
            writer.flush().unwrap();
        }

        task.save_outputs(Duration::from_millis(5)).await.unwrap();
        cache.cache.wait().await.unwrap();

        assert!(
            task.expanded_outputs()
                .contains(&root.anchor(&user_notes).unwrap())
        );
        assert!(
            task.expanded_outputs()
                .contains(&task.log_spec.disk_path().to_owned())
        );
        assert!(
            !task
                .expanded_outputs()
                .contains(&root.anchor(&stale_legacy).unwrap())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn broad_root_globs_never_capture_peer_centralized_logs_even_through_symlinked_turbo() {
        let tmp = tempdir().unwrap();
        let base = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let root = base.join_component("repo");
        root.create_dir_all().unwrap();
        let real_turbo = root.join_component("real-turbo");
        real_turbo.create_dir_all().unwrap();
        std::os::unix::fs::symlink("real-turbo", root.join_component(".turbo")).unwrap();

        let graph = javascript_graph(&root, "packages").await;
        let cache = run_cache(&root);
        let peer_ctx = graph
            .package_task_context(&PackageName::from("app"))
            .unwrap();
        let peer_task = cache
            .task_cache(TaskCacheContext {
                task_definition: &TaskDefinition::default(),
                package_context: &peer_ctx,
                task_id: TaskId::new("app", "build"),
                hash: "peer-build",
            })
            .unwrap();
        {
            let mut writer = peer_task.output_writer(std::io::sink()).unwrap();
            writeln!(writer, "peer secret log").unwrap();
            writer.flush().unwrap();
        }

        let root_definition = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec![
                    "**".to_string(),
                    ".turbo/**".to_string(),
                    "real-turbo/**".to_string(),
                ],
                exclusions: vec![
                    ".turbo/cache/**".to_string(),
                    "real-turbo/cache/**".to_string(),
                ],
            },
            ..Default::default()
        };
        let mut root_task = cache
            .task_cache(TaskCacheContext {
                task_definition: &root_definition,
                package_context: &graph.package_task_context(&PackageName::Root).unwrap(),
                task_id: TaskId::new("//", "build"),
                hash: "root-broad",
            })
            .unwrap();
        {
            let mut writer = root_task.output_writer(std::io::sink()).unwrap();
            writeln!(writer, "root log").unwrap();
            writer.flush().unwrap();
        }

        root_task
            .save_outputs(Duration::from_millis(5))
            .await
            .unwrap();
        cache.cache.wait().await.unwrap();

        assert!(
            root_task
                .expanded_outputs()
                .contains(&root_task.log_spec.disk_path().to_owned())
        );
        assert!(
            !root_task
                .expanded_outputs()
                .iter()
                .any(|p| p.as_str().contains("turbo-app-build-")),
            "root broad glob must not capture peer centralized log: {:?}",
            root_task.expanded_outputs()
        );
    }
}
