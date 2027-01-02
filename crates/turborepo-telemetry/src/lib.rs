//! Turborepo's telemetry library. Handles sending anonymous telemetry events to
//! the Vercel API in the background.
//!
//! More detail is available at https://turborepo.dev/docs/telemetry.

// miette's derive macro causes false positives for this lint
#![allow(unused_assignments)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
pub mod config;
pub mod events;
pub mod sink;

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use config::{ConfigError, TelemetryConfig};
use events::TelemetryEvent;
use thiserror::Error;
use tokio::{
    sync::{mpsc, oneshot},
    task::{JoinError, JoinHandle},
};
use tracing::{debug, trace};
use turborepo_api_client::{
    batching::{BatchPolicy, BatchSender, BatchWorker, CloseDrain},
    telemetry,
};
use turborepo_style::{BOLD, ColorConfig, GREY, color};
use uuid::Uuid;

const BUFFER_THRESHOLD: usize = 10;

const EVENT_TIMEOUT: Duration = Duration::from_millis(1000);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to initialize telemetry.")]
    InitError(#[from] ConfigError),
    #[error("Failed to send telemetry event.")]
    SendError(#[from] Box<mpsc::error::SendError<TelemetryEvent>>),
    #[error("Failed to record telemetry.")]
    Join(#[from] JoinError),
    #[error("Telemetry already initialized.")]
    AlreadyInitialized(),
}

pub type TelemetrySender = mpsc::UnboundedSender<TelemetryEvent>;

/// The telemetry channel a builder reports through.
///
/// Builders carry this value rather than reading process-global state. A
/// builder with no installed channel keeps constructing events, and drops
/// them with the same development diagnostic an uninitialized process used.
#[derive(Clone, Debug, Default)]
pub enum Telemetry {
    #[default]
    Uninitialized,
    Disabled,
    Enabled(TelemetrySender),
}

impl Telemetry {
    /// A channel the user opted out of. Builders are inert and never read or
    /// write the telemetry config.
    pub fn disabled() -> Self {
        Self::Disabled
    }

    /// Whether builders using this channel are inert.
    pub fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Send one event through this channel.
    pub fn send(&self, event: TelemetryEvent) {
        match self {
            Self::Disabled => {}
            Self::Enabled(sender) => {
                if let Err(err) = sender.send(event) {
                    debug!("failed to send telemetry event. error: {}", err)
                }
            }
            Self::Uninitialized => {
                if cfg!(debug_assertions) && !cfg!(test) {
                    turborepo_stdio::stdoutln!(
                        "\n[DEVELOPMENT ERROR] telemetry sender not initialized\n"
                    );
                }
                debug!("telemetry sender not initialized");
            }
        }
    }
}

/// Guards the one process-wide telemetry initialization.
///
/// The channel itself is a value on each builder, not process state; only
/// calling [`init_telemetry`] twice is still an error.
static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// The handle on the `Worker` tokio thread, along with a channel
/// to indicate to the thread that it should shut down. Inert when disabled.
pub struct TelemetryHandle {
    state: HandleState,
}

enum HandleState {
    Disabled,
    Open {
        worker: WorkerHandle,
        sender: TelemetrySender,
    },
}

struct WorkerHandle {
    exit_ch: oneshot::Receiver<()>,
    handle: JoinHandle<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseOutcome {
    Disabled,
    Closed,
    TimedOut,
    WorkerFailed,
}

impl TelemetryHandle {
    /// The telemetry channel this handle owns.
    pub fn telemetry(&self) -> Telemetry {
        match &self.state {
            HandleState::Disabled => Telemetry::Disabled,
            HandleState::Open { sender, .. } => Telemetry::Enabled(sender.clone()),
        }
    }
}

fn init(
    config: TelemetryConfig,
    client: impl telemetry::TelemetryClient + Clone + Send + Sync + 'static,
    color_config: ColorConfig,
) -> Result<(TelemetryHandle, TelemetrySender, bool), Box<dyn std::error::Error>> {
    let (tx, rx) = mpsc::unbounded_channel();
    if !config.is_enabled() {
        return Ok((
            TelemetryHandle {
                state: HandleState::Disabled,
            },
            tx,
            false,
        ));
    }
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let enabled = true;

    let session_id = Uuid::new_v4();
    let sender = TelemetryBatchSender {
        client,
        session_id: session_id.to_string(),
        telemetry_id: config.get_id().to_string(),
        color_config,
    };
    let handle = BatchWorker::start(rx, cancel_tx, sender, BATCH_POLICY);

    let telemetry_handle = TelemetryHandle {
        state: HandleState::Open {
            worker: WorkerHandle {
                exit_ch: cancel_rx,
                handle,
            },
            sender: tx.clone(),
        },
    };

    Ok((telemetry_handle, tx, enabled))
}

/// Starts the `Worker` on a separate tokio thread. Returns an
/// `TelemetryHandle`.
///
/// The sender should be shared across threads (i.e. Clone + Send), while the
/// TelemetryHandle cannot be shared since it contains the structs necessary to
/// shut down the worker.
pub fn init_telemetry(
    client: impl telemetry::TelemetryClient + Clone + Send + Sync + 'static,
    color_config: ColorConfig,
) -> Result<(TelemetryHandle, bool), Box<dyn std::error::Error>> {
    if INITIALIZED.swap(true, Ordering::SeqCst) {
        debug!("telemetry already initialized");
        return Err(Box::new(Error::AlreadyInitialized()));
    }
    match init_with_loader(
        client,
        color_config,
        TelemetryConfig::with_default_config_path,
    ) {
        Ok(result) => Ok(result),
        Err(err) => {
            INITIALIZED.store(false, Ordering::SeqCst);
            Err(err)
        }
    }
}

fn init_with_loader(
    client: impl telemetry::TelemetryClient + Clone + Send + Sync + 'static,
    color_config: ColorConfig,
    load_config: impl FnOnce() -> Result<TelemetryConfig, ConfigError>,
) -> Result<(TelemetryHandle, bool), Box<dyn std::error::Error>> {
    if config::is_disabled_by_env() {
        return Ok((
            TelemetryHandle {
                state: HandleState::Disabled,
            },
            false,
        ));
    }
    let (handle, _sender, enabled) = init(load_config()?, client, color_config)?;
    Ok((handle, enabled))
}

impl TelemetryHandle {
    #[cfg(test)]
    async fn close(self) -> Result<(), Error> {
        if let HandleState::Open { worker, .. } = self.state {
            drop(worker.exit_ch);
            worker.handle.await?;
        }

        Ok(())
    }

    async fn close_within(self, timeout: Duration) -> CloseOutcome {
        match self.state {
            HandleState::Disabled => CloseOutcome::Disabled,
            HandleState::Open { worker, .. } => {
                drop(worker.exit_ch);
                match tokio::time::timeout(timeout, worker.handle).await {
                    Ok(Ok(())) => CloseOutcome::Closed,
                    Ok(Err(_)) => CloseOutcome::WorkerFailed,
                    Err(_) => CloseOutcome::TimedOut,
                }
            }
        }
    }

    /// Closes the handle with an explicit timeout. If the handle fails to close
    /// within that timeout, it will log an error and drop the handle.
    pub async fn close_with_timeout(self) {
        match self.close_within(EVENT_TIMEOUT).await {
            CloseOutcome::Disabled => {}
            CloseOutcome::Closed => debug!("telemetry handle closed"),
            CloseOutcome::TimedOut => {
                debug!("failed to close telemetry handle. error: timed out")
            }
            CloseOutcome::WorkerFailed => {
                debug!("failed to close telemetry handle. error: worker join failed")
            }
        }
    }
}

#[derive(Clone)]
struct TelemetryBatchSender<C> {
    client: C,
    telemetry_id: String,
    session_id: String,
    color_config: ColorConfig,
}

const BATCH_POLICY: BatchPolicy = BatchPolicy {
    threshold: BUFFER_THRESHOLD,
    idle_timeout: Some(EVENT_TIMEOUT),
    close_drain: CloseDrain::TryRecv,
    await_in_flight: false,
};

impl<C: telemetry::TelemetryClient + Clone + Send + Sync + 'static> BatchSender<TelemetryEvent>
    for TelemetryBatchSender<C>
{
    fn send_batch(&self, events: Vec<TelemetryEvent>) {
        trace!(
            "Flushed telemetry event queue (num_events={:?})",
            events.len()
        );
        if config::is_debug() {
            for event in &events {
                let pretty_event = serde_json::to_string_pretty(&event)
                    .unwrap_or("Error serializing event".to_string());
                turborepo_stdio::stdoutln!(
                    "\n{}\n{}\n",
                    color!(self.color_config, BOLD, "{}", "[telemetry event]"),
                    color!(self.color_config, GREY, "{}", pretty_event)
                );
            }
        }

        let client = self.client.clone();
        let session_id = self.session_id.clone();
        let telemetry_id = self.telemetry_id.clone();
        tokio::spawn(async move {
            if let Ok(Err(err)) = tokio::time::timeout(
                REQUEST_TIMEOUT,
                client.record_telemetry(events, telemetry_id.as_str(), session_id.as_str()),
            )
            .await
            {
                debug!("failed to record cache usage telemetry. error: {}", err)
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::BTreeMap,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        select,
        sync::{mpsc, mpsc::UnboundedReceiver, oneshot},
    };
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_api_client::{
        SharedHttpClient,
        telemetry::{DeferredTelemetryClient, TelemetryClient},
    };
    use turborepo_style::ColorConfig;
    use turborepo_vercel_api::telemetry::{TelemetryEvent, TelemetryGenericEvent};

    use crate::{
        CloseOutcome, HandleState, Telemetry, TelemetryHandle, WorkerHandle,
        config::TelemetryConfig,
        events::{
            EventBuilder, EventType, Identifiable, command::CommandEventBuilder,
            generic::GenericEventBuilder, repo::RepoEventBuilder, task::PackageTaskEventBuilder,
        },
        init, init_telemetry,
    };

    const OPT_OUT_FIXTURE: &str = include_str!("../tests/fixtures/opt-out/cases.json");

    #[derive(serde::Deserialize)]
    struct OptOutFixture {
        cases: Vec<OptOutCase>,
    }

    #[derive(serde::Deserialize)]
    struct OptOutCase {
        name: String,
        env: BTreeMap<String, String>,
        disabled: bool,
        #[serde(default)]
        config: Option<OptOutConfig>,
    }

    #[derive(Clone, Copy, serde::Deserialize)]
    struct OptOutConfig {
        telemetry_enabled: bool,
    }

    #[derive(Clone)]
    struct DummyClient {
        events: Arc<Mutex<RefCell<Vec<Vec<TelemetryEvent>>>>>,
        tx: mpsc::UnboundedSender<()>,
    }

    impl DummyClient {
        pub(crate) fn events(&self) -> Vec<Vec<TelemetryEvent>> {
            self.events.lock().unwrap().borrow().clone()
        }
    }

    impl TelemetryClient for DummyClient {
        async fn record_telemetry(
            &self,
            events: Vec<TelemetryEvent>,
            _telemetry_id: &str,
            _session_id: &str,
        ) -> Result<(), turborepo_api_client::Error> {
            self.events.lock().unwrap().borrow_mut().push(events);
            self.tx.send(()).unwrap();

            Ok(())
        }
    }

    async fn expect_timeout_then_message(rx: &mut UnboundedReceiver<()>) {
        let timeout = tokio::time::sleep(std::time::Duration::from_millis(150));

        select! {
            _ = rx.recv() => {
                panic!("Expected to wait out the flush timeout")
            }
            _ = timeout => {
            }
        }

        rx.recv().await;
    }

    async fn expected_immediate_message(rx: &mut UnboundedReceiver<()>) {
        let timeout = tokio::time::sleep(std::time::Duration::from_millis(150));

        select! {
            _ = rx.recv() => {
            }
            _ = timeout => {
                panic!("expected to not wait out the flush timeout")
            }
        }
    }

    fn temp_dir() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = AbsoluteSystemPathBuf::try_from(temp_dir.path()).unwrap();
        (temp_dir, path)
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn test_telemetry_state() {
        use std::{fmt, process::Command};

        let Ok(scenario) = std::env::var("TURBO_TELEMETRY_TEST_SCENARIO") else {
            let fixture: OptOutFixture = serde_json::from_str(OPT_OUT_FIXTURE).unwrap();
            let run_scenario =
                |scenario: &str, env: &std::collections::BTreeMap<String, String>| {
                    let (_tmp, dir) = temp_dir();
                    let mut command = Command::new(std::env::current_exe().unwrap());
                    command
                        .args(["--exact", "tests::test_telemetry_state", "--nocapture"])
                        .env_remove("DO_NOT_TRACK")
                        .env_remove("TURBO_TELEMETRY_DISABLED")
                        .env("TURBO_CONFIG_DIR_PATH", dir.as_str())
                        .env("TURBO_TELEMETRY_TEST_SCENARIO", scenario)
                        .envs(env);
                    let output = command.output().unwrap();
                    assert!(output.status.success(), "{scenario}: {output:?}");
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    assert!(
                        !stderr.contains("Attention:")
                            && !stderr.contains("turborepo.dev/docs/telemetry"),
                        "{scenario} unexpectedly printed telemetry notice: {stderr}"
                    );
                };

            for scenario in ["uninitialized", "failed-init", "enabled"] {
                run_scenario(scenario, &std::collections::BTreeMap::new());
            }
            for (index, case) in fixture.cases.iter().enumerate() {
                run_scenario(&format!("opt-out:{index}"), &case.env);
            }
            return;
        };

        let config_path =
            AbsoluteSystemPathBuf::new(std::env::var("TURBO_CONFIG_DIR_PATH").unwrap())
                .unwrap()
                .join_components(&["turborepo", "telemetry.json"]);
        if scenario == "uninitialized" {
            let telemetry = Telemetry::default();
            assert!(!telemetry.is_disabled());
            assert!(!GenericEventBuilder::new(telemetry).get_id().is_empty());
            return;
        }
        if scenario == "failed-init" {
            for _ in 0..2 {
                let result =
                    super::init_with_loader(SlowClient::default(), ColorConfig::new(false), || {
                        Err(crate::config::ConfigError::Message("test failure".into()))
                    });
                assert!(result.is_err());
            }
            return;
        }
        let opt_out_case = scenario.strip_prefix("opt-out:").map(|index| {
            let fixture: OptOutFixture = serde_json::from_str(OPT_OUT_FIXTURE).unwrap();
            fixture
                .cases
                .into_iter()
                .nth(index.parse().unwrap())
                .unwrap()
        });
        if let Some(config) = opt_out_case.as_ref().and_then(|case| case.config) {
            let mut config_file = TelemetryConfig::new(config_path.clone()).unwrap();
            if config.telemetry_enabled {
                config_file.enable().unwrap();
            } else {
                config_file.disable().unwrap();
            }
        }
        let expected_enabled = opt_out_case
            .as_ref()
            .map_or(scenario == "enabled", |case| !case.disabled);
        let runtime = expected_enabled.then(|| tokio::runtime::Runtime::new().unwrap());
        let _guard = runtime.as_ref().map(|runtime| runtime.enter());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = DummyClient {
            events: Default::default(),
            tx,
        };
        let (handle, enabled) = init_telemetry(client.clone(), ColorConfig::new(false)).unwrap();
        assert_eq!(enabled, expected_enabled);
        assert_eq!(matches!(handle.state, HandleState::Open { .. }), enabled);
        assert_eq!(handle.telemetry().is_disabled(), !enabled);
        assert!(init_telemetry(client.clone(), ColorConfig::new(false)).is_err());

        if enabled {
            assert!(matches!(handle.telemetry(), Telemetry::Enabled(_)));
            let parent = GenericEventBuilder::new(handle.telemetry());
            let task = PackageTaskEventBuilder::new("package", "build", handle.telemetry())
                .with_parent(&parent);
            assert!(!task.get_id().is_empty());
            task.track_env_mode("strict");
            task.child().track_env_mode("loose");
            runtime.as_ref().unwrap().block_on(handle.close()).unwrap();
            runtime.as_ref().unwrap().block_on(async {
                tokio::time::timeout(Duration::from_secs(1), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
            });
            let events = client.events();
            assert_eq!(events.len(), 1);
            let [TelemetryEvent::Task(first), TelemetryEvent::Task(child)] = events[0].as_slice()
            else {
                panic!("expected two task events");
            };
            assert_eq!(first.parent_id.as_ref(), Some(parent.get_id()));
            assert_eq!(child.parent_id.as_ref(), Some(task.get_id()));
            assert_eq!(first.package, child.package);
            assert_eq!(first.task, "build");
            assert_eq!(child.task, "build");
            assert_eq!(first.key, "env_mode");
            assert_eq!(first.value, "strict");
            assert_eq!(child.value, "loose");
            let hash = TelemetryConfig::one_way_hash("sensitive");
            config_path.remove_file().unwrap();
            assert_eq!(hash, TelemetryConfig::one_way_hash("sensitive"));
            assert!(!config_path.exists());
            return;
        }

        assert!(matches!(handle.telemetry(), Telemetry::Disabled));
        struct MustNotFormat;
        impl fmt::Display for MustNotFormat {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                panic!("disabled telemetry formatted an event");
            }
        }
        let telemetry = handle.telemetry();
        let generic = GenericEventBuilder::new(telemetry.clone());
        let command = CommandEventBuilder::new("run", telemetry.clone()).with_parent(&generic);
        let repo = RepoEventBuilder::new("private-repo", telemetry.clone()).with_parent(&generic);
        let task =
            PackageTaskEventBuilder::new("private-package", "private-task", telemetry.clone())
                .with_parent(&repo);
        generic.track_arg_value("test", MustNotFormat, EventType::Sensitive);
        command.track_arg_value("test", MustNotFormat, EventType::Sensitive);
        command.track_ui_mode(MustNotFormat);
        repo.track_size(2);
        task.track_env_mode("strict");
        assert!(generic.child().get_id().is_empty());
        assert!(command.child().get_id().is_empty());
        assert!(repo.child().get_id().is_empty());
        assert!(task.child().get_id().is_empty());
        telemetry.send(TelemetryEvent::Generic(TelemetryGenericEvent {
            id: String::new(),
            parent_id: None,
            key: String::new(),
            value: String::new(),
        }));
        futures::executor::block_on(handle.close_with_timeout());
        assert!(client.events().is_empty());
        let label = opt_out_case
            .as_ref()
            .map_or(scenario.as_str(), |case| case.name.as_str());
        match opt_out_case.as_ref().and_then(|case| case.config) {
            Some(config) => {
                let contents = config_path.read_to_string().unwrap();
                let written: serde_json::Value = serde_json::from_str(&contents).unwrap();
                assert_eq!(
                    written["telemetry_enabled"].as_bool(),
                    Some(config.telemetry_enabled),
                    "{label} rewrote the config"
                );
            }
            None => assert!(!config_path.exists(), "{label} touched the config"),
        }
    }

    #[test]
    fn telemetry_values_route_independently() {
        let (enabled_tx, mut enabled_rx) = mpsc::unbounded_channel();
        let enabled = GenericEventBuilder::new(Telemetry::Enabled(enabled_tx));
        let disabled = GenericEventBuilder::new(Telemetry::Disabled);
        assert!(!enabled.get_id().is_empty());
        assert!(disabled.get_id().is_empty());

        enabled.track_platform("linux");
        disabled.track_platform("linux");

        let event = enabled_rx
            .try_recv()
            .expect("the enabled value delivers its events");
        assert!(matches!(event, TelemetryEvent::Generic(_)));
        assert!(enabled_rx.try_recv().is_err(), "one event per track call");
        assert!(disabled.child().get_id().is_empty());
    }

    fn sample_event(value: &str) -> TelemetryEvent {
        TelemetryEvent::Generic(TelemetryGenericEvent {
            id: "id".to_string(),
            key: "key".to_string(),
            value: value.to_string(),
            parent_id: None,
        })
    }

    #[tokio::test]
    async fn test_batching_across_two_batches() {
        let (_tmp, temp_dir) = temp_dir();
        let config =
            TelemetryConfig::new(temp_dir.join_components(&["turborepo", "telemetry.json"]))
                .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let client = DummyClient {
            events: Default::default(),
            tx,
        };

        let result = init(config, client.clone(), ColorConfig::new(false));

        let (telemetry_handle, telemetry_sender, _) = result.unwrap();

        for i in 0..12 {
            telemetry_sender.send(sample_event(&i.to_string())).unwrap();
        }

        expected_immediate_message(&mut rx).await;

        let found = client.events();
        assert_eq!(found.len(), 1);

        let payloads = &found[0];
        assert_eq!(payloads.len(), 10);

        expect_timeout_then_message(&mut rx).await;
        let found = client.events();
        assert_eq!(found.len(), 2);

        let payloads = &found[1];
        assert_eq!(payloads.len(), 2);

        // Closing after the idle flush must not emit a duplicate batch.
        assert_eq!(
            telemetry_handle.close_within(Duration::from_secs(1)).await,
            CloseOutcome::Closed
        );
        tokio::task::yield_now().await;
        assert_eq!(client.events().len(), 2);
    }

    #[derive(Clone, Default)]
    struct SlowClient {
        calls: Arc<Mutex<Vec<Vec<TelemetryEvent>>>>,
        tx: Option<mpsc::UnboundedSender<()>>,
    }

    impl TelemetryClient for SlowClient {
        async fn record_telemetry(
            &self,
            events: Vec<TelemetryEvent>,
            _telemetry_id: &str,
            _session_id: &str,
        ) -> Result<(), turborepo_api_client::Error> {
            self.calls.lock().unwrap().push(events);
            if let Some(tx) = &self.tx {
                let _ = tx.send(());
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_close_does_not_block_on_slow_client() {
        let (_tmp, temp_dir) = temp_dir();
        let config =
            TelemetryConfig::new(temp_dir.join_components(&["turborepo", "telemetry.json"]))
                .unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = SlowClient {
            calls: Default::default(),
            tx: Some(tx),
        };
        let result = init(config, client.clone(), ColorConfig::new(false));
        let (telemetry_handle, telemetry_sender, _) = result.unwrap();

        for i in 0..2 {
            telemetry_sender.send(sample_event(&i.to_string())).unwrap();
        }
        drop(telemetry_sender);

        assert_eq!(
            telemetry_handle
                .close_within(Duration::from_millis(200))
                .await,
            CloseOutcome::Closed,
            "close() blocked waiting for slow HTTP response"
        );
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let batches = client.calls.lock().unwrap().clone();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 2);
    }

    #[tokio::test]
    async fn test_closing() {
        let (_tmp, temp_dir) = temp_dir();
        let config =
            TelemetryConfig::new(temp_dir.join_components(&["turborepo", "telemetry.json"]))
                .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let client = DummyClient {
            events: Default::default(),
            tx,
        };

        let result = init(config, client.clone(), ColorConfig::new(false));

        let (telemetry_handle, telemetry_sender, _) = result.unwrap();

        for i in 0..2 {
            telemetry_sender.send(sample_event(&i.to_string())).unwrap();
        }
        drop(telemetry_sender);

        let found = client.events();
        assert!(found.is_empty());

        assert_eq!(
            telemetry_handle.close_within(Duration::from_secs(1)).await,
            CloseOutcome::Closed
        );
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let found = client.events();
        assert_eq!(found.len(), 1);
        let payloads = &found[0];
        assert_eq!(payloads.len(), 2);
        assert!(rx.try_recv().is_err(), "no duplicate flush on close");
    }

    #[derive(Clone)]
    struct FailingClient {
        events: Arc<Mutex<Vec<Vec<TelemetryEvent>>>>,
        tx: mpsc::UnboundedSender<()>,
    }

    impl TelemetryClient for FailingClient {
        async fn record_telemetry(
            &self,
            events: Vec<TelemetryEvent>,
            _telemetry_id: &str,
            _session_id: &str,
        ) -> Result<(), turborepo_api_client::Error> {
            self.events.lock().unwrap().push(events);
            let _ = self.tx.send(());
            Err(turborepo_api_client::Error::ReadError {
                operation: "record_telemetry",
                source: std::io::Error::other("simulated telemetry failure"),
            })
        }
    }

    #[tokio::test]
    async fn test_close_failure_mode_delivers_once_and_swallows_client_error() {
        let (_tmp, temp_dir) = temp_dir();
        let config =
            TelemetryConfig::new(temp_dir.join_components(&["turborepo", "telemetry.json"]))
                .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = FailingClient {
            events: Default::default(),
            tx,
        };

        let (handle, sender, _) = init(config, client.clone(), ColorConfig::new(false)).unwrap();
        sender.send(sample_event("one")).unwrap();
        sender.send(sample_event("two")).unwrap();

        assert_eq!(
            handle.close_within(Duration::from_secs(1)).await,
            CloseOutcome::Closed
        );
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();

        let batches = client.events.lock().unwrap().clone();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 2);
        assert!(
            rx.try_recv().is_err(),
            "client failure must not duplicate flush"
        );
    }

    #[tokio::test]
    async fn test_close_timeout_reports_timed_out() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let worker = tokio::spawn(std::future::pending::<()>());
        let handle = TelemetryHandle {
            state: HandleState::Open {
                worker: WorkerHandle {
                    exit_ch: cancel_rx,
                    handle: worker,
                },
                sender: tx,
            },
        };

        assert_eq!(
            handle.close_within(Duration::from_millis(10)).await,
            CloseOutcome::TimedOut
        );
    }

    #[tokio::test]
    async fn test_disabled_handle_close_and_drop_emit_no_events() {
        let (_tmp, temp_dir) = temp_dir();
        let config_path = temp_dir.join_components(&["turborepo", "telemetry.json"]);
        let mut config = TelemetryConfig::new(config_path.clone()).unwrap();
        config.disable().unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = DummyClient {
            events: Default::default(),
            tx,
        };

        let (handle, _sender, enabled) =
            init(config, client.clone(), ColorConfig::new(false)).unwrap();
        assert!(!enabled);
        assert!(handle.telemetry().is_disabled());
        handle.telemetry().send(sample_event("ignored"));
        assert_eq!(
            handle.close_within(Duration::from_secs(1)).await,
            CloseOutcome::Disabled
        );
        assert!(client.events().is_empty());
        assert!(rx.try_recv().is_err());

        // Dropping a disabled handle early is also inert.
        let config = TelemetryConfig::new(config_path).unwrap();
        let (handle, _sender, enabled) =
            init(config, client.clone(), ColorConfig::new(false)).unwrap();
        assert!(!enabled);
        handle.telemetry().send(sample_event("ignored-on-drop"));
        drop(handle);
        tokio::task::yield_now().await;
        assert!(client.events().is_empty());
    }

    #[tokio::test]
    async fn test_early_return_drop_flushes_buffered_events_once() {
        let (_tmp, temp_dir) = temp_dir();
        let config =
            TelemetryConfig::new(temp_dir.join_components(&["turborepo", "telemetry.json"]))
                .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = DummyClient {
            events: Default::default(),
            tx,
        };

        let (handle, sender, _) = init(config, client.clone(), ColorConfig::new(false)).unwrap();
        sender.send(sample_event("before-drop")).unwrap();

        // Simulate early return where the handle is dropped without close().
        drop(handle);
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();

        let batches = client.events();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 1);
        assert!(rx.try_recv().is_err(), "early drop must flush once");
        assert!(
            sender.send(sample_event("after-drop")).is_err(),
            "worker channel closes after early drop drain"
        );
    }

    #[tokio::test]
    async fn test_loopback_http_delivery_on_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<(String, String)>();

        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let req_tx = req_tx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        let n = stream.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_length {
                        let n = stream.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body =
                        String::from_utf8_lossy(&buf[header_end..header_end + content_length])
                            .into_owned();
                    let _ = req_tx.send((headers, body));
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });

        let (_tmp, temp_dir) = temp_dir();
        let config =
            TelemetryConfig::new(temp_dir.join_components(&["turborepo", "telemetry.json"]))
                .unwrap();
        let telemetry_id = config.get_id().to_string();

        let http_client = SharedHttpClient::new();
        http_client.activate();
        let client = DeferredTelemetryClient::new(http_client, format!("http://{addr}"), "2.0.0");

        let (handle, _sender, enabled) = init(config, client, ColorConfig::new(false)).unwrap();
        assert!(enabled);
        let root = GenericEventBuilder::new(handle.telemetry());
        root.track_platform("linux");
        let command = CommandEventBuilder::new("bin", handle.telemetry()).with_parent(&root);
        command.track_call();
        root.track_version("2.0.0");

        handle.close_with_timeout().await;

        let (headers, body) = tokio::time::timeout(Duration::from_secs(2), req_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            headers.starts_with("POST /api/turborepo/v1/events HTTP/"),
            "unexpected request line: {headers}"
        );
        assert!(
            headers.to_ascii_lowercase().contains(&format!(
                "x-turbo-telemetry-id: {}",
                telemetry_id.to_ascii_lowercase()
            )),
            "missing telemetry id header: {headers}"
        );
        assert!(
            headers.to_ascii_lowercase().contains("x-turbo-session-id:"),
            "missing session id header: {headers}"
        );

        let events: Vec<TelemetryEvent> = serde_json::from_str(&body).unwrap();
        assert_eq!(events.len(), 3);
        match &events[0] {
            TelemetryEvent::Generic(event) => {
                assert_eq!(event.key, "platform");
                assert_eq!(event.value, "linux");
                assert_eq!(event.parent_id, None);
            }
            other => panic!("expected platform event first, got {other:?}"),
        }
        match &events[1] {
            TelemetryEvent::Command(event) => {
                assert_eq!(event.command, "bin");
                assert_eq!(event.key, "command");
                assert_eq!(event.value, "called");
                assert_eq!(event.parent_id.as_deref(), Some(root.get_id().as_str()));
            }
            other => panic!("expected bin command/called second, got {other:?}"),
        }
        match &events[2] {
            TelemetryEvent::Generic(event) => {
                assert_eq!(event.key, "turbo_version");
                assert_eq!(event.value, "2.0.0");
                assert_eq!(event.parent_id, None);
            }
            other => panic!("expected turbo_version event third, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), req_rx.recv())
                .await
                .is_err(),
            "expected final batch to be sent once over HTTP"
        );
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_close_drains_queued_events_while_sender_remains_open() {
        let (_tmp, temp_dir) = temp_dir();
        let config_path = temp_dir.join_components(&["turborepo", "telemetry.json"]);
        for _ in 0..50 {
            let config = TelemetryConfig::new(config_path.clone()).unwrap();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let client = DummyClient {
                events: Default::default(),
                tx,
            };
            let (telemetry_handle, telemetry_sender, _) =
                init(config, client.clone(), ColorConfig::new(false)).unwrap();
            for value in ["first", "second"] {
                telemetry_sender.send(sample_event(value)).unwrap();
            }
            telemetry_handle.close().await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let total: usize = client.events().iter().map(Vec::len).sum();
            assert_eq!(total, 2);
            drop(telemetry_sender);
        }
    }
}
