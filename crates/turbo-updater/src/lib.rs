#![deny(clippy::all)]

//! Turborepo's update notifier. Indicates to the user that there is a new
//! version of `turbo` available.
use std::{fmt, time::Duration};

use console::style;
use semver::Version as SemVerVersion;
use serde::{Deserialize, de::DeserializeOwned};
use thiserror::Error as ThisError;
use turborepo_http::ClientConfig;
use turborepo_repository::package_manager::JsPackageManager;
use update_informer::{
    Check, Package, Registry, Result as UpdateResult, Version,
    http_client::{GenericHttpClient, HeaderMap, HttpClient},
};

mod ui;

// 800ms
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(800);
// 1 day
const DEFAULT_INTERVAL: Duration = Duration::from_secs(60 * 60 * 24);
const VERSION_API_ORIGIN: &str = "https://turborepo.dev";

const NOTIFIER_DISABLE_VARS: [&str; 1] = ["NO_UPDATE_NOTIFIER"];
const ENVIRONMENTAL_DISABLE_VARS: [&str; 1] = ["CI"];

#[derive(ThisError, Debug)]
pub enum UpdateNotifierError {
    #[error("Failed to write to terminal")]
    RenderError(#[from] ui::utils::GetDisplayLengthError),
    #[error("Failed to parse current version")]
    VersionError(#[from] semver::Error),
    #[error("Failed to check for updates")]
    FetchError(#[from] Box<dyn std::error::Error>),
}

#[derive(Deserialize, Debug)]
struct NpmVersionData {
    version: String,
}

#[derive(Debug)]
enum VersionTag {
    Latest,
    Canary,
}

impl fmt::Display for VersionTag {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            VersionTag::Latest => write!(f, "latest"),
            VersionTag::Canary => write!(f, "canary"),
        }
    }
}

struct SharedHttpClient;

fn build_http_client(timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    ClientConfig {
        timeout: Some(timeout),
        ..ClientConfig::default()
    }
    .build()
}

fn fetch_bytes(
    request: reqwest::RequestBuilder,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let run = move || -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(async move {
            let response = request.send().await?.error_for_status()?;
            Ok::<_, reqwest::Error>(response.bytes().await?.to_vec())
        });
        // Release the runtime without joining blocking-pool threads so a
        // stalled DNS lookup (`getaddrinfo`) cannot hold the update check past
        // its timeout.
        runtime.shutdown_background();
        Ok(result?)
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(run)
            .join()
            .map_err(|_| std::io::Error::other("update check runtime thread panicked"))?
    } else {
        run()
    }
}

impl HttpClient for SharedHttpClient {
    fn get<T: DeserializeOwned>(
        url: &str,
        timeout: Duration,
        headers: HeaderMap,
    ) -> UpdateResult<T> {
        let mut request = build_http_client(timeout)?.get(url);
        for (key, value) in headers {
            request = request.header(key, value);
        }

        let body = fetch_bytes(request).map_err(|err| err as Box<dyn std::error::Error>)?;
        Ok(serde_json::from_slice(&body)?)
    }
}

struct NPMRegistry;

fn fetch_latest_version<T: HttpClient>(
    http: GenericHttpClient<T>,
    pkg: &Package,
    origin: &str,
) -> UpdateResult<Option<String>> {
    let tag = get_tag_from_version(&pkg.version().semver().pre);
    // since we're overloading tag within name, we need to split it back out
    let full_name = pkg.to_string();
    let split_name: Vec<&str> = full_name.split('/').collect();
    let name = split_name[1];
    let url = format!("{origin}/api/binaries/version?name={name}&tag={tag}");

    let result: NpmVersionData = http.get(&url)?;
    Ok(Some(result.version))
}

impl Registry for NPMRegistry {
    const NAME: &'static str = "npm-registry";
    fn get_latest_version<T: HttpClient>(
        http: GenericHttpClient<T>,
        pkg: &Package,
    ) -> UpdateResult<Option<String>> {
        fetch_latest_version(http, pkg, VERSION_API_ORIGIN)
    }
}

fn get_tag_from_version(pre: &semver::Prerelease) -> VersionTag {
    match pre {
        t if t.contains("canary") => VersionTag::Canary,
        _ => VersionTag::Latest,
    }
}

#[allow(clippy::disallowed_methods)]
fn should_skip_notification(config_no_update: bool) -> bool {
    if config_no_update {
        return true;
    }

    if NOTIFIER_DISABLE_VARS
        .iter()
        .chain(ENVIRONMENTAL_DISABLE_VARS.iter())
        .any(|var| std::env::var(var).is_ok())
    {
        return true;
    }

    if !turborepo_stdio::stdout().is_terminal() {
        return true;
    }

    false
}

/// Configuration for the update check notification.
#[derive(Debug)]
pub struct UpdateCheckConfig<'a> {
    /// The name of the package to check for updates.
    pub package_name: &'a str,
    /// The GitHub repository URL for the changelog link.
    pub github_repo: &'a str,
    /// Optional footer text to display below the update message.
    pub footer: Option<&'a str>,
    /// The current version of the package.
    pub current_version: &'a str,
    /// Timeout for the update check request. Defaults to 800ms.
    pub timeout: Option<Duration>,
    /// Interval between update checks. Defaults to 24 hours.
    pub interval: Option<Duration>,
    /// The package manager being used.
    pub package_manager: &'a JsPackageManager,
    /// Whether update notifications are disabled via config.
    pub config_no_update: bool,
}

fn update_command(package_manager: &JsPackageManager) -> String {
    package_manager
        .registry_command()
        .command_line("@turbo/codemod@latest update")
}

pub fn display_update_check(config: UpdateCheckConfig) -> Result<(), UpdateNotifierError> {
    // bail early if the user has disabled update notifications
    if should_skip_notification(config.config_no_update) {
        return Ok(());
    }

    let version = check_for_updates(
        config.package_name,
        config.current_version,
        config.timeout,
        config.interval,
    );

    if let Ok(Some(version)) = version {
        let latest_version = version.to_string();

        let update_cmd = style(update_command(config.package_manager)).cyan().bold();

        let msg = format!(
            "
            Update available {version_prefix}{current_version} ≫ {latest_version}
            Changelog: {github_repo}/releases/tag/{latest_version}
            Run \"{update_cmd}\" to update
            ",
            version_prefix = style("v").dim(),
            current_version = style(config.current_version).dim(),
            latest_version = style(latest_version).green().bold(),
            github_repo = config.github_repo,
            update_cmd = update_cmd
        );

        if let Some(footer) = config.footer {
            return ui::message(&format!("{msg}\n{footer}"));
        }

        return ui::message(&msg);
    }

    Ok(())
}

pub fn check_for_updates(
    package_name: &str,
    current_version: &str,
    timeout: Option<Duration>,
    interval: Option<Duration>,
) -> Result<Option<Version>, UpdateNotifierError> {
    check_for_updates_with_registry(
        NPMRegistry,
        package_name,
        current_version,
        timeout,
        interval,
    )
}

fn check_for_updates_with_registry<R: Registry>(
    registry: R,
    package_name: &str,
    current_version: &str,
    timeout: Option<Duration>,
    interval: Option<Duration>,
) -> Result<Option<Version>, UpdateNotifierError> {
    // we want notifications per channel (latest, canary, etc) so we need to ensure
    // we have one cached latest version per channel. UpdateInformer does not
    // support this out of the box, so we hack it into the name by overloading
    // owner (in the supported owner/name format) to be channel/name.
    let parsed_version = SemVerVersion::parse(current_version)?;
    let tag = get_tag_from_version(&parsed_version.pre);
    let package_name = format!("{tag}/{package_name}");

    let timeout = timeout.unwrap_or(DEFAULT_TIMEOUT);
    let interval = interval.unwrap_or(DEFAULT_INTERVAL);
    let informer = update_informer::new(registry, package_name, current_version)
        .timeout(timeout)
        .interval(interval)
        .http_client(SharedHttpClient);

    let data = informer
        .check_version()
        .map_err(UpdateNotifierError::FetchError)?;

    Ok(data)
}

#[cfg(test)]
mod tests {
    #[test]
    fn update_command_uses_the_shared_registry_command() {
        for (manager, expected) in [
            (
                turborepo_repository::package_manager::JsPackageManager::npm(),
                "npx --yes @turbo/codemod@latest update",
            ),
            (
                turborepo_repository::package_manager::JsPackageManager::yarn(),
                "npx --yes @turbo/codemod@latest update",
            ),
            (
                turborepo_repository::package_manager::JsPackageManager::berry(),
                "yarn dlx @turbo/codemod@latest update",
            ),
            (
                turborepo_repository::package_manager::JsPackageManager::pnpm(),
                "pnpm dlx @turbo/codemod@latest update",
            ),
            (
                turborepo_repository::package_manager::JsPackageManager::bun(),
                "bun x @turbo/codemod@latest update",
            ),
            (
                turborepo_repository::package_manager::JsPackageManager::vlt(),
                "vlx --yes -- @turbo/codemod@latest update",
            ),
            (
                turborepo_repository::package_manager::JsPackageManager::nub(
                    turborepo_repository::package_manager::LockfileFormat::Npm,
                ),
                "nubx @turbo/codemod@latest update",
            ),
            (
                turborepo_repository::package_manager::JsPackageManager::aube(
                    turborepo_repository::package_manager::LockfileFormat::Npm,
                ),
                "aubx @turbo/codemod@latest update",
            ),
        ] {
            assert_eq!(update_command(&manager), expected);
        }
    }

    use std::{
        cell::RefCell,
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };

    use httpmock::prelude::*;
    #[cfg(not(feature = "native-tls"))]
    use turborepo_http::test_support::{Loopback, P521_CA_PATH, assert_passed, run_child};

    use super::*;

    thread_local! {
        static TEST_ORIGIN: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    struct OriginGuard(Option<String>);

    impl Drop for OriginGuard {
        fn drop(&mut self) {
            TEST_ORIGIN.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }

    fn with_test_origin<F, R>(origin: &str, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        let previous = TEST_ORIGIN.with(|slot| slot.borrow_mut().replace(origin.to_owned()));
        let _guard = OriginGuard(previous);
        f()
    }

    fn current_test_origin() -> String {
        TEST_ORIGIN.with(|slot| {
            slot.borrow()
                .clone()
                .expect("test registry origin must be set")
        })
    }

    struct LoopbackRegistry;

    impl Registry for LoopbackRegistry {
        const NAME: &'static str = "test-npm-registry";

        fn get_latest_version<T: HttpClient>(
            http: GenericHttpClient<T>,
            pkg: &Package,
        ) -> UpdateResult<Option<String>> {
            fetch_latest_version(http, pkg, &current_test_origin())
        }
    }

    struct HeaderRegistry;

    impl Registry for HeaderRegistry {
        const NAME: &'static str = "test-header-registry";

        fn get_latest_version<T: HttpClient>(
            http: GenericHttpClient<T>,
            _pkg: &Package,
        ) -> UpdateResult<Option<String>> {
            let url = format!("{}/check", current_test_origin());
            let result: NpmVersionData = http
                .add_header("x-updater-test", "synthetic-header-value")
                .get(&url)?;
            Ok(Some(result.version))
        }
    }

    // Mutex to ensure env var tests don't interfere with each other
    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    // Helper to run tests with specific env vars set, then clean up
    #[allow(clippy::disallowed_methods)]
    fn with_env_vars<F, R>(vars: &[(&str, Option<&str>)], f: F) -> R
    where
        F: FnOnce() -> R,
    {
        let _guard = ENV_MUTEX.lock().unwrap();

        // Store original values and set new ones
        let originals: Vec<_> = vars
            .iter()
            .map(|(key, value)| {
                let original = std::env::var(key).ok();
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
                (*key, original)
            })
            .collect();

        let result = f();

        // Restore original values
        for (key, original) in originals {
            unsafe {
                match original {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }

        result
    }

    #[test]
    fn test_skip_notification_when_config_no_update_is_true() {
        with_env_vars(&[("NO_UPDATE_NOTIFIER", None), ("CI", None)], || {
            assert!(
                should_skip_notification(true),
                "should skip when config_no_update is true"
            );
        });
    }

    #[test]
    fn test_skip_notification_when_no_update_notifier_env_set() {
        with_env_vars(&[("NO_UPDATE_NOTIFIER", Some("1")), ("CI", None)], || {
            assert!(
                should_skip_notification(false),
                "should skip when NO_UPDATE_NOTIFIER is set"
            );
        });
    }

    #[test]
    fn test_skip_notification_when_no_update_notifier_env_empty() {
        // Even an empty string means the var is set
        with_env_vars(&[("NO_UPDATE_NOTIFIER", Some("")), ("CI", None)], || {
            assert!(
                should_skip_notification(false),
                "should skip when NO_UPDATE_NOTIFIER is set (even if empty)"
            );
        });
    }

    #[test]
    fn test_skip_notification_when_ci_env_set() {
        with_env_vars(
            &[("NO_UPDATE_NOTIFIER", None), ("CI", Some("true"))],
            || {
                assert!(
                    should_skip_notification(false),
                    "should skip when CI is set"
                );
            },
        );
    }

    #[test]
    fn test_skip_notification_when_ci_env_set_to_any_value() {
        with_env_vars(&[("NO_UPDATE_NOTIFIER", None), ("CI", Some("1"))], || {
            assert!(
                should_skip_notification(false),
                "should skip when CI is set to any value"
            );
        });
    }

    #[test]
    fn test_skip_notification_when_both_env_vars_set() {
        with_env_vars(
            &[("NO_UPDATE_NOTIFIER", Some("1")), ("CI", Some("true"))],
            || {
                assert!(
                    should_skip_notification(false),
                    "should skip when both env vars are set"
                );
            },
        );
    }

    #[test]
    fn test_skip_notification_non_tty() {
        // In test environment, stdout is typically not a TTY, so this tests the
        // non-TTY path. When running in a non-TTY environment with no env vars,
        // should still skip due to non-TTY.
        with_env_vars(&[("NO_UPDATE_NOTIFIER", None), ("CI", None)], || {
            let result = should_skip_notification(false);
            let _ = result;
        });
    }

    #[test]
    fn test_get_tag_canary_prerelease() {
        let pre = semver::Prerelease::new("canary.1").unwrap();
        let tag = get_tag_from_version(&pre);
        assert!(
            matches!(tag, VersionTag::Canary),
            "canary prerelease should return Canary tag"
        );
    }

    #[test]
    fn test_get_tag_canary_prerelease_with_suffix() {
        let pre = semver::Prerelease::new("canary.123.abcdef").unwrap();
        let tag = get_tag_from_version(&pre);
        assert!(
            matches!(tag, VersionTag::Canary),
            "canary prerelease with suffix should return Canary tag"
        );
    }

    #[test]
    fn test_get_tag_empty_prerelease() {
        let pre = semver::Prerelease::EMPTY;
        let tag = get_tag_from_version(&pre);
        assert!(
            matches!(tag, VersionTag::Latest),
            "empty prerelease should return Latest tag"
        );
    }

    #[test]
    fn test_get_tag_alpha_prerelease() {
        let pre = semver::Prerelease::new("alpha.1").unwrap();
        let tag = get_tag_from_version(&pre);
        assert!(
            matches!(tag, VersionTag::Latest),
            "alpha prerelease should return Latest tag"
        );
    }

    #[test]
    fn test_get_tag_beta_prerelease() {
        let pre = semver::Prerelease::new("beta.2").unwrap();
        let tag = get_tag_from_version(&pre);
        assert!(
            matches!(tag, VersionTag::Latest),
            "beta prerelease should return Latest tag"
        );
    }

    #[test]
    fn test_get_tag_rc_prerelease() {
        let pre = semver::Prerelease::new("rc.1").unwrap();
        let tag = get_tag_from_version(&pre);
        assert!(
            matches!(tag, VersionTag::Latest),
            "rc prerelease should return Latest tag"
        );
    }

    #[test]
    fn test_version_tag_display_latest() {
        let tag = VersionTag::Latest;
        assert_eq!(tag.to_string(), "latest");
    }

    #[test]
    fn test_version_tag_display_canary() {
        let tag = VersionTag::Canary;
        assert_eq!(tag.to_string(), "canary");
    }

    #[test]
    fn test_version_parsing_stable() {
        let version = SemVerVersion::parse("2.0.0").unwrap();
        let tag = get_tag_from_version(&version.pre);
        assert!(matches!(tag, VersionTag::Latest));
    }

    #[test]
    fn test_version_parsing_canary() {
        let version = SemVerVersion::parse("2.0.0-canary.1").unwrap();
        let tag = get_tag_from_version(&version.pre);
        assert!(matches!(tag, VersionTag::Canary));
    }

    #[test]
    fn test_version_parsing_complex_canary() {
        let version = SemVerVersion::parse("2.1.0-canary.20231201.abc123").unwrap();
        let tag = get_tag_from_version(&version.pre);
        assert!(matches!(tag, VersionTag::Canary));
    }

    #[test]
    fn test_notifier_disable_vars_contains_no_update_notifier() {
        assert!(
            NOTIFIER_DISABLE_VARS.contains(&"NO_UPDATE_NOTIFIER"),
            "NOTIFIER_DISABLE_VARS should contain NO_UPDATE_NOTIFIER"
        );
    }

    #[test]
    fn test_environmental_disable_vars_contains_ci() {
        assert!(
            ENVIRONMENTAL_DISABLE_VARS.contains(&"CI"),
            "ENVIRONMENTAL_DISABLE_VARS should contain CI"
        );
    }

    #[test]
    fn test_default_timeout_is_reasonable() {
        assert_eq!(DEFAULT_TIMEOUT, Duration::from_millis(800));
    }

    #[test]
    fn test_default_interval_is_one_day() {
        assert_eq!(DEFAULT_INTERVAL, Duration::from_secs(60 * 60 * 24));
    }

    #[test]
    fn update_check_returns_newer_version_for_stable_and_canary_channels() {
        let server = MockServer::start();
        let latest = server.mock(|when, then| {
            when.method(GET)
                .path("/api/binaries/version")
                .query_param("name", "turbo")
                .query_param("tag", "latest");
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"version":"2.1.0"}"#);
        });
        let canary = server.mock(|when, then| {
            when.method(GET)
                .path("/api/binaries/version")
                .query_param("name", "turbo")
                .query_param("tag", "canary");
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"version":"2.0.0-canary.2"}"#);
        });

        with_test_origin(&server.base_url(), || {
            let newer = check_for_updates_with_registry(
                LoopbackRegistry,
                "turbo",
                "2.0.0",
                Some(Duration::from_secs(5)),
                Some(Duration::ZERO),
            )
            .expect("stable update check should succeed");
            assert_eq!(
                newer.as_ref().map(ToString::to_string).as_deref(),
                Some("v2.1.0")
            );
            latest.assert_calls(1);

            let current = check_for_updates_with_registry(
                LoopbackRegistry,
                "turbo",
                "2.1.0",
                Some(Duration::from_secs(5)),
                Some(Duration::ZERO),
            )
            .expect("up-to-date check should succeed");
            assert_eq!(current, None);
            latest.assert_calls(2);

            let canary_update = check_for_updates_with_registry(
                LoopbackRegistry,
                "turbo",
                "2.0.0-canary.1",
                Some(Duration::from_secs(5)),
                Some(Duration::ZERO),
            )
            .expect("canary update check should succeed");
            assert_eq!(
                canary_update.as_ref().map(ToString::to_string).as_deref(),
                Some("v2.0.0-canary.2")
            );
            canary.assert_calls(1);
        });
    }

    #[test]
    fn update_check_rejects_non_success_status_even_with_json_body() {
        let server = MockServer::start();
        let endpoint = server.mock(|when, then| {
            when.method(GET)
                .path("/api/binaries/version")
                .query_param("name", "turbo")
                .query_param("tag", "latest");
            then.status(500)
                .header("content-type", "application/json")
                .body(r#"{"version":"9.9.9"}"#);
        });

        with_test_origin(&server.base_url(), || {
            let err = check_for_updates_with_registry(
                LoopbackRegistry,
                "turbo",
                "2.0.0",
                Some(Duration::from_secs(5)),
                Some(Duration::ZERO),
            )
            .expect_err("500 response must not be accepted as a version update");

            let UpdateNotifierError::FetchError(inner) = err else {
                panic!("expected FetchError, got {err:?}");
            };
            let reqwest_err = inner
                .downcast_ref::<reqwest::Error>()
                .expect("FetchError should carry reqwest::Error");
            assert_eq!(
                reqwest_err.status(),
                Some(reqwest::StatusCode::INTERNAL_SERVER_ERROR)
            );
        });
        endpoint.assert_calls(1);
    }

    #[test]
    fn update_check_enforces_configured_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        let release = Arc::new(AtomicBool::new(false));
        let server_release = release.clone();
        let server_thread = thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept stalled connection");
            while !server_release.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
            }
        });

        let origin = format!("http://{addr}");
        with_test_origin(&origin, || {
            let err = check_for_updates_with_registry(
                LoopbackRegistry,
                "turbo",
                "2.0.0",
                Some(Duration::from_millis(50)),
                Some(Duration::ZERO),
            )
            .expect_err("stalled response must exceed the configured timeout");

            let UpdateNotifierError::FetchError(inner) = err else {
                panic!("expected FetchError, got {err:?}");
            };
            let reqwest_err = inner
                .downcast_ref::<reqwest::Error>()
                .expect("FetchError should carry reqwest::Error");
            assert!(
                reqwest_err.is_timeout(),
                "expected timeout error, got {reqwest_err:?}"
            );
        });

        release.store(true, Ordering::Relaxed);
        server_thread.join().expect("join stalling listener");
    }

    #[test]
    fn shared_http_client_forwards_headers() {
        let server = MockServer::start();
        let endpoint = server.mock(|when, then| {
            when.method(GET)
                .path("/check")
                .header("x-updater-test", "synthetic-header-value");
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"version":"3.0.0"}"#);
        });

        with_test_origin(&server.base_url(), || {
            let version = check_for_updates_with_registry(
                HeaderRegistry,
                "turbo",
                "2.0.0",
                Some(Duration::from_secs(5)),
                Some(Duration::ZERO),
            )
            .expect("header-forwarding check should succeed");
            assert_eq!(
                version.as_ref().map(ToString::to_string).as_deref(),
                Some("v3.0.0")
            );
        });
        endpoint.assert_calls(1);
    }

    #[test]
    fn update_check_works_inside_an_active_tokio_runtime() {
        let server = MockServer::start();
        let endpoint = server.mock(|when, then| {
            when.method(GET)
                .path("/api/binaries/version")
                .query_param("name", "turbo")
                .query_param("tag", "latest");
            then.status(200)
                .header("content-type", "application/json")
                .body(r#"{"version":"2.5.0"}"#);
        });

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build outer tokio runtime");
        let origin = server.base_url();
        let version = runtime.block_on(async move {
            with_test_origin(&origin, || {
                check_for_updates_with_registry(
                    LoopbackRegistry,
                    "turbo",
                    "2.0.0",
                    Some(Duration::from_secs(5)),
                    Some(Duration::ZERO),
                )
            })
        });
        assert_eq!(
            version
                .expect("update check inside tokio runtime should succeed")
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("v2.5.0")
        );
        endpoint.assert_calls(1);
    }

    #[cfg(not(feature = "native-tls"))]
    const P521_CHILD: &str = "tests::p521_issuer_update_check_child";

    /// Child entry point. The ordinary test run performs no work here.
    #[cfg(not(feature = "native-tls"))]
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn p521_issuer_update_check_child() {
        let Ok(origin) = std::env::var("TURBO_UPDATER_TEST_ORIGIN") else {
            return;
        };
        let result = with_test_origin(&origin, || {
            check_for_updates_with_registry(
                LoopbackRegistry,
                "turbo",
                "2.0.0",
                Some(Duration::from_secs(5)),
                Some(Duration::ZERO),
            )
        });
        if std::env::var_os("TURBO_UPDATER_TEST_UNTRUSTED").is_some() {
            let error = result.expect_err("a chain with no trust anchor is rejected");
            assert!(
                !format!("{error:?}").contains("UnsupportedSignatureAlgorithm"),
                "the rejection must come from the missing anchor, not the provider: {error:?}"
            );
            return;
        }
        let version = result
            .expect("the updater client must trust a chain a P-521 issuer signed")
            .expect("expected a newer version from loopback fixture");
        assert_eq!(version.to_string(), "v9.9.9");
    }

    /// The updater client comes from the shared factory, so it installs the
    /// P-521 crypto provider and reads the roots `SSL_CERT_FILE` names while
    /// still rejecting a chain it has no trust anchor for.
    #[cfg(not(feature = "native-tls"))]
    #[test]
    fn update_check_trusts_a_p521_issuer_through_the_shared_factory() {
        let fixture = Loopback::serve_p521(r#"{"version":"9.9.9"}"#).expect("loopback fixture");
        let origin = fixture.origin();
        let trusted = run_child(
            P521_CHILD,
            &[
                ("SSL_CERT_FILE", P521_CA_PATH),
                ("TURBO_UPDATER_TEST_ORIGIN", &origin),
            ],
        )
        .expect("child test binary");
        assert_passed(&trusted);
        assert_eq!(fixture.requests(), 1);

        let untrusted = run_child(
            P521_CHILD,
            &[
                ("TURBO_UPDATER_TEST_ORIGIN", &origin),
                ("TURBO_UPDATER_TEST_UNTRUSTED", "1"),
            ],
        )
        .expect("child test binary");
        assert_passed(&untrusted);
        assert_eq!(fixture.requests(), 2);
    }
}
