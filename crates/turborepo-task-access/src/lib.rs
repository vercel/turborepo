#![allow(clippy::disallowed_macros)]

use std::{
    collections::HashMap,
    fs::File,
    future::Future,
    io::Write,
    pin::Pin,
    sync::{Arc, Mutex},
};

use serde::Deserialize;
use tracing::{debug, warn};
use turbopath::{AbsoluteSystemPathBuf, PathRelation};
use turborepo_cache::AsyncCache;
use turborepo_gitignore::ensure_turbo_is_gitignored;
use turborepo_repository::native_tasks::ScopeNativeTasks;
use turborepo_run_cache::ConfigCache;
use turborepo_scm::{LazyGitState, SCM};
use turborepo_spanned::Spanned;
use turborepo_task_executor::TaskHook;
use turborepo_task_id::TaskName;
use turborepo_turbo_json::{Pipeline, RawTaskDefinition, RawTurboJson, TASK_ACCESS_CONFIG_PATH};
use turborepo_unescape::UnescapedString;

const TASK_ACCESS_ENV_KEY: &str = "TURBOREPO_TRACE_FILE";
const TASK_ACCESS_TRACE_NAME: &str = "trace.json";
const TURBO_CONFIG_FILE: &str = "turbo.json";

#[derive(Debug, thiserror::Error)]
pub enum ToFileError {
    #[error("Unable to serialize traced config: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("Unable to write traced config: {source}")]
    IO {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("Unable to cache traced config: {0}")]
    Cache(#[from] turborepo_cache::CacheError),
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TaskAccessTraceAccess {
    pub network: bool,
    pub file_paths: Vec<UnescapedString>,
    pub env_var_keys: Vec<UnescapedString>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TaskAccessTraceFile {
    pub accessed: TaskAccessTraceAccess,
    pub outputs: Vec<UnescapedString>,
}

/// Extension trait for creating a `turbo.json` from task access traces.
pub trait RawTurboJsonExt {
    fn from_task_access_trace(trace: &HashMap<String, TaskAccessTraceFile>)
    -> Option<RawTurboJson>;
}

impl RawTurboJsonExt for RawTurboJson {
    fn from_task_access_trace(
        trace: &HashMap<String, TaskAccessTraceFile>,
    ) -> Option<RawTurboJson> {
        if trace.is_empty() {
            return None;
        }

        let mut pipeline = Pipeline::default();

        for (task_name, trace_file) in trace {
            let outputs = trace_file
                .outputs
                .iter()
                .cloned()
                .map(Spanned::new)
                .collect();
            let env = trace_file
                .accessed
                .env_var_keys
                .iter()
                .cloned()
                .map(Spanned::new)
                .collect();
            let task_definition = RawTaskDefinition {
                outputs: Some(outputs),
                env: Some(env),
                ..Default::default()
            };

            let root_task = TaskName::from(task_name.as_str()).into_root_task();
            pipeline.insert(root_task, Spanned::new(task_definition));
        }

        Some(RawTurboJson {
            tasks: Some(pipeline),
            ..RawTurboJson::default()
        })
    }
}

pub fn trace_file_path(
    repo_root: &AbsoluteSystemPathBuf,
    task_hash: &str,
) -> AbsoluteSystemPathBuf {
    repo_root.join_components(&[".turbo", task_hash, TASK_ACCESS_TRACE_NAME])
}

fn task_access_trace_enabled(
    repo_root: &AbsoluteSystemPathBuf,
    root_tasks: &ScopeNativeTasks,
) -> bool {
    let root_turbo_json_path = &repo_root.join_component(TURBO_CONFIG_FILE);
    if root_turbo_json_path.exists() {
        return false;
    }

    root_tasks.tasks().iter().any(|task| {
        task.name() == "build"
            && task
                .script()
                .is_some_and(|script| script.as_inner() == "next build")
    })
}

impl TaskAccessTraceFile {
    pub fn read(repo_root: &AbsoluteSystemPathBuf, task_hash: &str) -> Option<TaskAccessTraceFile> {
        let trace_file = trace_file_path(repo_root, task_hash);

        let Ok(f) = trace_file.open() else {
            return None;
        };

        match serde_json::from_reader(f) {
            Ok(trace) => Some(trace),
            Err(e) => {
                warn!("failed to parse trace file {trace_file}: {e}");
                None
            }
        }
    }

    pub fn can_cache(&self, repo_root: &AbsoluteSystemPathBuf) -> bool {
        if self.accessed.network {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::TaskAccess),
                "skipping automatic task caching - detected network access",
            )
            .emit();
            return false;
        }

        for unescaped_str in &self.accessed.file_paths {
            match AbsoluteSystemPathBuf::new(unescaped_str.to_string()) {
                Ok(path) => {
                    let relation = path.relation_to_path(repo_root);
                    if relation == PathRelation::Parent || relation == PathRelation::Divergent {
                        turborepo_log::warn(
                            turborepo_log::Source::turbo(turborepo_log::Subsystem::TaskAccess),
                            format!(
                                "skipping automatic task caching - file accessed outside of repo \
                                 root ({unescaped_str})"
                            ),
                        )
                        .emit();
                        return false;
                    }
                }
                Err(e) => {
                    debug!("failed to parse path {unescaped_str}: {e}");
                }
            }
        }

        for output in &self.outputs {
            let output = output.strip_prefix('!').unwrap_or(output.as_str());
            if is_windows_absolute_path(output) {
                turborepo_log::warn(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::TaskAccess),
                    format!(
                        "skipping automatic task caching - output generated outside of repo root \
                         ({output})"
                    ),
                )
                .emit();
                return false;
            }

            let path = AbsoluteSystemPathBuf::new(output.to_string())
                .unwrap_or_else(|_| AbsoluteSystemPathBuf::from_unknown(repo_root, output));
            let relation = path.relation_to_path(repo_root);
            if relation == PathRelation::Parent || relation == PathRelation::Divergent {
                turborepo_log::warn(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::TaskAccess),
                    format!(
                        "skipping automatic task caching - output generated outside of repo root \
                         ({output})"
                    ),
                )
                .emit();
                return false;
            }
        }

        true
    }
}

fn is_windows_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.first() == Some(&b'\\')
        || matches!(bytes, [drive, b':', ..] if drive.is_ascii_alphabetic())
}

#[derive(Clone)]
pub struct TaskAccess {
    repo_root: AbsoluteSystemPathBuf,
    trace_by_task: Arc<Mutex<HashMap<String, TaskAccessTraceFile>>>,
    config_cache: Option<ConfigCache>,
    enabled: bool,
}

impl TaskAccess {
    pub fn new(
        repo_root: AbsoluteSystemPathBuf,
        cache: AsyncCache,
        scm: &SCM,
        enabled: bool,
        scm_state: LazyGitState,
    ) -> Self {
        let root = repo_root.clone();
        let trace_by_task = Arc::new(Mutex::new(HashMap::<String, TaskAccessTraceFile>::new()));
        let mut config_cache = Option::<ConfigCache>::None;

        if enabled {
            match ensure_turbo_is_gitignored(&repo_root) {
                Ok(_) => debug!("Automatically added .turbo to .gitignore"),
                Err(e) => {
                    turborepo_log::error(
                        turborepo_log::Source::turbo(turborepo_log::Subsystem::TaskAccess),
                        format!(
                            "Failed to add .turbo to .gitignore. Caching will be disabled - {e}"
                        ),
                    )
                    .emit();
                }
            }

            let config_hash_result = ConfigCache::calculate_config_hash(scm, &root);
            if let Ok(c_hash) = config_hash_result {
                let c_cache = ConfigCache::new(
                    c_hash.to_string(),
                    root.clone(),
                    &TASK_ACCESS_CONFIG_PATH,
                    cache.clone(),
                    scm_state.clone(),
                );

                config_cache = Some(c_cache);
            }
        }

        Self {
            repo_root,
            trace_by_task,
            enabled,
            config_cache,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Check if task access tracing is enabled without constructing the
    /// full TaskAccess (which requires a cache). Used early in the build
    /// pipeline before the HTTP client is available.
    pub fn check_enabled(repo_root: &AbsoluteSystemPathBuf, root_tasks: &ScopeNativeTasks) -> bool {
        task_access_trace_enabled(repo_root, root_tasks)
    }

    pub async fn restore_config(&self) {
        match (self.enabled, &self.config_cache) {
            (true, Some(config_cache)) => match config_cache.restore().await {
                Ok(_) => debug!(
                    "TASK ACCESS TRACE: config restored for {}",
                    config_cache.hash()
                ),
                Err(_) => debug!(
                    "TASK ACCESS TRACE: no config found for {}",
                    config_cache.hash()
                ),
            },
            _ => {
                debug!("TASK ACCESS TRACE: unable to restore config from cache");
            }
        }
    }

    pub fn save_trace(&self, task_id: String, trace: TaskAccessTraceFile) {
        let trace_by_task = self.trace_by_task.lock();
        match trace_by_task {
            Ok(mut trace_by_task) => {
                trace_by_task.insert(task_id, trace);
            }
            Err(e) => {
                turborepo_log::error(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::TaskAccess),
                    format!("Failed to save trace result - {e}"),
                )
                .emit();
            }
        }
    }

    pub fn get_env_var(&self, task_hash: &str) -> (String, AbsoluteSystemPathBuf) {
        let trace_file_path = trace_file_path(&self.repo_root, task_hash);
        (TASK_ACCESS_ENV_KEY.to_string(), trace_file_path)
    }

    pub async fn save(&self) {
        match self.to_file().await {
            Ok(_) => (),
            Err(e) => {
                turborepo_log::error(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::TaskAccess),
                    format!("Failed to write task access trace file - {e}"),
                )
                .emit();
            }
        }
    }

    pub fn can_cache(&self, task_hash: &str, task_id: &str) -> Option<bool> {
        if !self.is_enabled() {
            return None;
        }
        let trace = TaskAccessTraceFile::read(&self.repo_root, task_hash)?;
        if trace.can_cache(&self.repo_root) {
            self.save_trace(task_id.to_string(), trace);
            Some(true)
        } else {
            Some(false)
        }
    }

    async fn to_file(&self) -> Result<(), ToFileError> {
        if !self.is_enabled() {
            return Ok(());
        }

        if let Some(config_cache) = &self.config_cache {
            let traced_config = {
                let trace_by_task = self
                    .trace_by_task
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                RawTurboJson::from_task_access_trace(&trace_by_task)
            };
            if traced_config.is_some() {
                let traced_config_json = serde_json::to_string_pretty(&traced_config)?;
                let file_path = self.repo_root.join_components(&TASK_ACCESS_CONFIG_PATH);
                let mut file = File::create(file_path).map_err(|source| ToFileError::IO {
                    operation: "to_file",
                    source,
                })?;
                write!(file, "{traced_config_json}").map_err(|source| ToFileError::IO {
                    operation: "to_file",
                    source,
                })?;
                file.flush().map_err(|source| ToFileError::IO {
                    operation: "to_file",
                    source,
                })?;
                config_cache.save().await?;
            }
        }

        Ok(())
    }
}

impl TaskHook for TaskAccess {
    fn is_enabled(&self) -> bool {
        TaskAccess::is_enabled(self)
    }

    fn get_env_var(&self, task_hash: &str) -> (String, AbsoluteSystemPathBuf) {
        TaskAccess::get_env_var(self, task_hash)
    }

    fn can_cache(&self, task_hash: &str, task_id: &str) -> Option<bool> {
        TaskAccess::can_cache(self, task_hash, task_id)
    }

    fn save(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(TaskAccess::save(self))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::tempdir;
    use turborepo_repository::native_tasks::{ScopeNativeTasks, observation_from_scripts};
    use turborepo_spanned::Spanned;

    use super::*;

    fn root_tasks(build_script: &str) -> ScopeNativeTasks {
        let observation = observation_from_scripts(
            "//",
            &BTreeMap::from([("build".into(), Spanned::new(build_script.into()))]),
        );
        ScopeNativeTasks::Available(observation.tasks.into_boxed_slice())
    }

    fn task_access_for_tests(repo_root: AbsoluteSystemPathBuf, enabled: bool) -> TaskAccess {
        TaskAccess {
            repo_root,
            trace_by_task: Arc::new(Mutex::new(HashMap::new())),
            config_cache: None,
            enabled,
        }
    }

    fn write_trace_json(path: &AbsoluteSystemPathBuf, contents: &str) {
        path.ensure_dir().unwrap();
        path.create_with_contents(contents).unwrap();
    }

    #[test]
    fn task_access_eligibility_uses_native_task_knowledge() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        assert!(task_access_trace_enabled(
            &repo_root,
            &root_tasks("next build")
        ));
        assert!(!task_access_trace_enabled(
            &repo_root,
            &root_tasks("next build --turbo")
        ));

        repo_root
            .join_component(TURBO_CONFIG_FILE)
            .create_with_contents("{}")
            .unwrap();
        assert!(!task_access_trace_enabled(
            &repo_root,
            &root_tasks("next build")
        ));
    }

    #[test]
    fn disabled_task_access_never_overrides_caching() {
        let temp = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp.path()).unwrap();
        let access = task_access_for_tests(repo_root.clone(), false);
        let hook: &dyn TaskHook = &access;

        assert!(!hook.is_enabled());

        for (hash, network) in [("cacheable-hash", false), ("network-hash", true)] {
            let (env_key, trace_path) = hook.get_env_var(hash);
            assert_eq!(env_key, TASK_ACCESS_ENV_KEY);
            assert_eq!(trace_path, trace_file_path(&repo_root, hash));
            write_trace_json(
                &trace_path,
                &serde_json::json!({
                    "accessed": {
                        "network": network,
                        "filePaths": [],
                        "envVarKeys": ["NODE_ENV"]
                    },
                    "outputs": ["dist/**"]
                })
                .to_string(),
            );
            assert_eq!(hook.can_cache(hash, "build"), None);
        }

        assert!(access.trace_by_task.lock().unwrap().is_empty());
        assert!(
            RawTurboJson::from_task_access_trace(&access.trace_by_task.lock().unwrap()).is_none()
        );
    }

    #[test]
    fn enabled_task_access_evaluates_trace_files_for_cache_overrides() {
        let repo = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(repo.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        let outside_root = AbsoluteSystemPathBuf::try_from(outside.path())
            .unwrap()
            .to_realpath()
            .unwrap();

        let inside_file = repo_root.join_components(&["src", "index.ts"]);
        inside_file.ensure_dir().unwrap();
        inside_file.create_with_contents("export {}\n").unwrap();
        let outside_file = outside_root.join_component("secret.txt");
        outside_file.create_with_contents("secret").unwrap();
        let outside_output = outside_root.join_component("dist");

        let access = task_access_for_tests(repo_root.clone(), true);
        let hook: &dyn TaskHook = &access;

        assert!(hook.is_enabled());
        assert_eq!(hook.can_cache("missing-hash", "missing"), None);

        let (_, malformed_path) = hook.get_env_var("malformed-hash");
        write_trace_json(&malformed_path, "{ not valid json");
        assert_eq!(hook.can_cache("malformed-hash", "malformed"), None);

        let (env_key, ok_trace_path) = hook.get_env_var("cacheable-hash");
        assert_eq!(env_key, TASK_ACCESS_ENV_KEY);
        assert_eq!(ok_trace_path, trace_file_path(&repo_root, "cacheable-hash"));
        write_trace_json(
            &ok_trace_path,
            &serde_json::json!({
                "accessed": {
                    "network": false,
                    "filePaths": [inside_file.as_str(), "relative/ignored.txt"],
                    "envVarKeys": ["NODE_ENV"]
                },
                "outputs": ["dist/**", "apps/web/.next/**", "!dist/ignored/**"]
            })
            .to_string(),
        );
        assert_eq!(hook.can_cache("cacheable-hash", "build"), Some(true));

        let disallowed_cases = [
            (
                "network-hash",
                "net-task",
                serde_json::json!({
                    "accessed": { "network": true, "filePaths": [], "envVarKeys": [] },
                    "outputs": ["dist/**"]
                }),
            ),
            (
                "outside-file-hash",
                "outside-file-task",
                serde_json::json!({
                    "accessed": {
                        "network": false,
                        "filePaths": [outside_file.as_str()],
                        "envVarKeys": []
                    },
                    "outputs": []
                }),
            ),
            (
                "outside-abs-output-hash",
                "outside-abs-task",
                serde_json::json!({
                    "accessed": { "network": false, "filePaths": [], "envVarKeys": [] },
                    "outputs": [outside_output.as_str()]
                }),
            ),
            (
                "outside-rel-output-hash",
                "outside-rel-task",
                serde_json::json!({
                    "accessed": { "network": false, "filePaths": [], "envVarKeys": [] },
                    "outputs": ["../outside/**"]
                }),
            ),
            (
                "outside-negated-output-hash",
                "outside-neg-task",
                serde_json::json!({
                    "accessed": { "network": false, "filePaths": [], "envVarKeys": [] },
                    "outputs": ["!../outside/**"]
                }),
            ),
            (
                "windows-drive-output-hash",
                "win-drive-task",
                serde_json::json!({
                    "accessed": { "network": false, "filePaths": [], "envVarKeys": [] },
                    "outputs": ["C:\\outside\\dist"]
                }),
            ),
            (
                "windows-root-output-hash",
                "win-root-task",
                serde_json::json!({
                    "accessed": { "network": false, "filePaths": [], "envVarKeys": [] },
                    "outputs": ["\\outside\\dist"]
                }),
            ),
        ];

        for (hash, task_id, body) in disallowed_cases {
            let (_, path) = hook.get_env_var(hash);
            write_trace_json(&path, &body.to_string());
            assert_eq!(
                hook.can_cache(hash, task_id),
                Some(false),
                "{task_id} must override caching to false"
            );
        }

        let recorded = access.trace_by_task.lock().unwrap();
        let config = RawTurboJson::from_task_access_trace(&recorded).unwrap();
        let tasks = config.tasks.unwrap();
        assert_eq!(tasks.len(), 1, "only the cacheable task is recorded");
        let build = tasks
            .get(&TaskName::from("build").into_root_task())
            .unwrap();
        let outputs: Vec<&str> = build
            .outputs
            .as_ref()
            .unwrap()
            .iter()
            .map(|o| o.as_inner().as_str())
            .collect();
        let env: Vec<&str> = build
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| e.as_inner().as_str())
            .collect();
        assert_eq!(
            outputs,
            vec!["dist/**", "apps/web/.next/**", "!dist/ignored/**"]
        );
        assert_eq!(env, vec!["NODE_ENV"]);
    }
}
