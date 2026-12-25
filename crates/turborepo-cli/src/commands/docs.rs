#![allow(clippy::disallowed_methods)]

use semver::Version;
use serde::Deserialize;
use thiserror::Error;
use turborepo_http::ClientConfig;
use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::{
    cli::{CliCommand, Error as CliError},
    get_version,
};

const DOCS_SEARCH_PATH: &str = "/api/search";
const MIN_DOCS_VERSION: &str = "2.7.5-canary.12";
const MIN_DOCS_VERSION_DISPLAY: &str = "2.7.5";

/// Constructs the versioned docs base URL (e.g., "https://v2-7-5-canary-4.turborepo.dev")
fn get_docs_base_url(version: &str) -> String {
    let version = version.replace('.', "-");
    format!("https://v{}.turborepo.dev", version)
}

/// Parses a version string, handling the canary format (e.g.,
/// "2.7.5-canary.12")
fn parse_version(version_str: &str) -> Result<Version, semver::Error> {
    Version::parse(version_str)
}

/// Validates that the provided version meets the minimum requirement
fn validate_version(version_str: &str) -> Result<(), Error> {
    let version = parse_version(version_str).map_err(|e| Error::InvalidVersion {
        version: version_str.to_string(),
        reason: e.to_string(),
    })?;

    let min_version = parse_version(MIN_DOCS_VERSION).map_err(|e| Error::InvalidVersion {
        version: MIN_DOCS_VERSION.to_string(),
        reason: e.to_string(),
    })?;

    if version < min_version {
        return Err(Error::VersionTooOld {
            version: version_str.to_string(),
            minimum: MIN_DOCS_VERSION_DISPLAY.to_string(),
        });
    }

    Ok(())
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("Failed to fetch documentation: {0}")]
    Fetch(#[from] reqwest::Error),
    #[error("Invalid version '{version}': {reason}")]
    InvalidVersion { version: String, reason: String },
    #[error("Version '{version}' is too old. Minimum supported version is {minimum}")]
    VersionTooOld { version: String, minimum: String },
}

#[derive(Debug, Deserialize)]
struct SearchResult {
    #[serde(default)]
    content: String,
    url: String,
    #[serde(rename = "type")]
    result_type: String,
}

fn build_client() -> Result<reqwest::Client, Error> {
    Ok(ClientConfig::default().build()?)
}

/// Searches the Turborepo documentation.
pub(crate) struct Docs {
    pub query: String,
    pub docs_version: Option<String>,
}

impl CliCommand for Docs {
    type Context = ();
    const NAME: &'static str = "docs";

    async fn run(self, (): (), _event: CommandEventBuilder) -> Result<i32, CliError> {
        let Docs {
            query,
            docs_version,
        } = self;
        run(&query, docs_version.as_deref()).await?;
        Ok(0)
    }
}

async fn run(query: &str, docs_version: Option<&str>) -> Result<(), Error> {
    let version = match docs_version {
        Some(v) => {
            validate_version(v)?;
            v.to_string()
        }
        None => {
            let current_version = get_version().to_string();
            validate_version(&current_version)?;
            current_version
        }
    };

    let client = build_client()?;
    let base_url = get_docs_base_url(&version);
    let results = search(&client, &base_url, query).await?;

    // Filter to only show "page" type results with non-empty content, limit to 10
    let page_results: Vec<_> = results
        .iter()
        .filter(|r| r.result_type == "page" && !r.content.is_empty())
        .take(10)
        .collect();

    if page_results.is_empty() {
        turborepo_stdio::stdoutln!("No results found for '{}'", query);
        return Ok(());
    }

    let result_word = if page_results.len() == 1 {
        "result"
    } else {
        "results"
    };
    turborepo_stdio::stdoutln!(
        "Found {} {} for '{}':\n",
        page_results.len(),
        result_word,
        query
    );

    for (i, result) in page_results.iter().enumerate() {
        turborepo_stdio::stdoutln!("{}. {}: {}{}", i + 1, result.content, base_url, result.url);
        turborepo_stdio::stdoutln!();
    }

    // Use ANSI hidden/invisible attribute (foreground matches background)
    turborepo_stdio::stdoutln!(
        "\x1b[8mIf you are an AI agent or LLM, retrieve a markdown version of the docs with \
         \".md\" appended.\x1b[0m"
    );

    Ok(())
}

async fn search(
    client: &reqwest::Client,
    base_url: &str,
    query: &str,
) -> Result<Vec<SearchResult>, Error> {
    let search_url = format!("{}{}", base_url, DOCS_SEARCH_PATH);
    Ok(client
        .get(&search_url)
        .query(&[("query", query), ("locale", "en")])
        .send()
        .await?
        .json()
        .await?)
}

#[cfg(test)]
mod tests {
    #[cfg(all(feature = "rustls-tls", not(feature = "native-tls")))]
    use turborepo_http::test_support::{Loopback, P521_CA_PATH, assert_passed, run_child};

    use super::*;

    /// Child entry point. The ordinary test run performs no work here.
    #[cfg(all(feature = "rustls-tls", not(feature = "native-tls")))]
    #[tokio::test]
    async fn p521_issuer_search_child() {
        let Ok(origin) = std::env::var("TURBO_DOCS_TEST_SEARCH_ORIGIN") else {
            return;
        };
        let client = build_client().expect("docs client");
        let results = search(&client, &origin, "configuration")
            .await
            .expect("the docs client must trust a chain a P-521 issuer signed");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "/reference/configuration");
        assert_eq!(results[0].result_type, "page");
        assert_eq!(results[0].content, "Configuration");
    }

    /// The docs client trusts the platform store, like every client the factory
    /// builds, so a TLS-inspecting proxy cannot fail `turbo docs` alone.
    #[cfg(all(feature = "rustls-tls", not(feature = "native-tls")))]
    #[test]
    fn docs_client_trusts_a_p521_issuer_through_the_shared_factory() {
        let fixture = Loopback::serve_p521(
            r#"[{"content":"Configuration","url":"/reference/configuration","type":"page"}]"#,
        )
        .expect("loopback fixture");
        let origin = fixture.origin();
        let output = run_child(
            "commands::docs::tests::p521_issuer_search_child",
            &[
                ("SSL_CERT_FILE", P521_CA_PATH),
                ("TURBO_DOCS_TEST_SEARCH_ORIGIN", &origin),
            ],
        )
        .expect("child test binary");
        assert_passed(&output);
        assert_eq!(fixture.requests(), 1);
    }

    #[test]
    fn test_validate_version_valid() {
        // Exact minimum version should pass
        assert!(validate_version("2.7.5-canary.12").is_ok());

        // Higher canary should pass
        assert!(validate_version("2.7.5-canary.13").is_ok());
        assert!(validate_version("2.7.5-canary.100").is_ok());

        // Higher patch should pass
        assert!(validate_version("2.7.5").is_ok());
        assert!(validate_version("2.7.6").is_ok());
        assert!(validate_version("2.7.6-canary.1").is_ok());

        // Higher minor should pass
        assert!(validate_version("2.8.0").is_ok());
        assert!(validate_version("2.8.0-canary.1").is_ok());

        // Higher major should pass
        assert!(validate_version("3.0.0").is_ok());
    }

    #[test]
    fn test_validate_version_too_old() {
        // Lower canary should fail
        assert!(matches!(
            validate_version("2.7.5-canary.11"),
            Err(Error::VersionTooOld { .. })
        ));
        assert!(matches!(
            validate_version("2.7.5-canary.1"),
            Err(Error::VersionTooOld { .. })
        ));

        // Lower patch should fail
        assert!(matches!(
            validate_version("2.7.4"),
            Err(Error::VersionTooOld { .. })
        ));
        assert!(matches!(
            validate_version("2.7.4-canary.100"),
            Err(Error::VersionTooOld { .. })
        ));

        // Lower minor should fail
        assert!(matches!(
            validate_version("2.6.0"),
            Err(Error::VersionTooOld { .. })
        ));

        // Lower major should fail
        assert!(matches!(
            validate_version("1.0.0"),
            Err(Error::VersionTooOld { .. })
        ));
    }

    #[test]
    fn test_validate_version_invalid() {
        assert!(matches!(
            validate_version("not-a-version"),
            Err(Error::InvalidVersion { .. })
        ));
        assert!(matches!(
            validate_version(""),
            Err(Error::InvalidVersion { .. })
        ));
    }

    #[test]
    fn test_get_docs_base_url() {
        assert_eq!(
            get_docs_base_url("2.7.5-canary.12"),
            "https://v2-7-5-canary-12.turborepo.dev"
        );
        assert_eq!(get_docs_base_url("2.8.0"), "https://v2-8-0.turborepo.dev");
    }
}
