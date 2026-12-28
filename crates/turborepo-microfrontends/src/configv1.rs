use std::collections::BTreeMap;

use turborepo_spanned::Deserializable;
use turborepo_spanned::json::JsonParserOptions;
use serde::Serialize;

use crate::{
    DevelopmentTask, Error,
    port::{generate_port_from_name, parse_port_from_host},
};

pub(crate) enum ParseResult {
    Actual(ConfigV1),
    Reference(String),
}

/// Which fields the parser accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Strictness {
    /// Accepts only the fields Turborepo's native proxy reads.
    Strict,
    /// Accepts the full schema, including fields owned by
    /// `@vercel/microfrontends`.
    Lenient,
}

const STRICT_OPTIONS_KEYS: &[&str] = &["localProxyPort"];
const STRICT_APPLICATION_KEYS: &[&str] = &["packageName", "development", "routing"];
const STRICT_DEVELOPMENT_KEYS: &[&str] = &["local", "fallback"];
const STRICT_PATH_GROUP_KEYS: &[&str] = &["paths", "group"];

#[derive(Debug, PartialEq, Eq, Serialize, Deserializable, Default, Clone)]
pub(crate) struct ConfigV1 {
    #[serde(rename = "$schema", skip)]
    schema: Option<String>,
    version: Option<String>,
    applications: BTreeMap<String, Application>,
    options: Option<Options>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserializable, Default, Clone)]
struct Options {
    local_proxy_port: Option<u16>,
    disable_overrides: Option<bool>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserializable, Default, Clone)]
struct ChildConfig {
    part_of: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserializable, Default, Clone)]
struct Application {
    package_name: Option<String>,
    development: Option<Development>,
    routing: Option<Vec<PathGroup>>,
    asset_prefix: Option<String>,
    production: Option<ProductionConfig>,
    vercel: Option<VercelConfig>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserializable, Default, Clone)]
pub struct PathGroup {
    pub paths: Vec<String>,
    pub group: Option<String>,
    pub flag: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserializable, Default, Clone)]
struct ProductionConfig {
    protocol: Option<String>,
    host: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserializable, Default, Clone)]
struct VercelConfig {
    #[serde(rename = "projectId")]
    project_id: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserializable, Default, Clone)]
struct Development {
    task: Option<String>,
    local: Option<LocalHost>,
    fallback: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Default, Clone, Copy)]
struct LocalHost {
    port: Option<u16>,
}

impl turborepo_spanned::Deserializable for LocalHost {
    fn deserialize(
        value: &impl turborepo_spanned::DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<turborepo_spanned::DeserializationDiagnostic>,
    ) -> Option<Self> {
        use turborepo_spanned::VisitableType;

        // Check what type we have
        match value.visitable_type()? {
            // Deserialize as a plain number (just the port)
            VisitableType::NUMBER => {
                let port_num = u16::deserialize(value, name, diagnostics)?;
                Some(LocalHost {
                    port: Some(port_num),
                })
            }
            // Deserialize as a string (host with optional port)
            VisitableType::STR => {
                let host_str = String::deserialize(value, name, diagnostics)?;
                let port = parse_port_from_host(&host_str);
                Some(LocalHost { port })
            }
            // Deserialize as an object (with explicit port field)
            VisitableType::MAP => {
                #[derive(Deserializable, Default)]
                struct LocalHostObject {
                    port: Option<u16>,
                }
                let obj = LocalHostObject::deserialize(value, name, diagnostics)?;
                Some(LocalHost { port: obj.port })
            }
            _ => {
                diagnostics.push(
                    turborepo_spanned::DeserializationDiagnostic::new(format!(
                        "Expected a number, string, or object for '{name}'"
                    ))
                    .with_range(value.range()),
                );
                None
            }
        }
    }
}

impl ConfigV1 {
    pub(crate) fn from_str(
        input: &str,
        source: &str,
        strictness: Strictness,
    ) -> Result<ParseResult, Error> {
        let jsonc_options = JsonParserOptions::default()
            .with_allow_comments()
            .with_allow_trailing_commas();

        // Lenient mode recognizes child configs before parsing a full config.
        if strictness == Strictness::Lenient {
            let (config, errs) = turborepo_spanned::json::deserialize_from_json_str::<ChildConfig>(
                input,
                jsonc_options,
                source,
            );
            if errs.is_empty()
                && let Some(ChildConfig {
                    part_of: Some(part_of),
                }) = config
                && !part_of.is_empty()
            {
                return Ok(ParseResult::Reference(part_of));
            }
        }
        let (config, errs) = turborepo_spanned::json::deserialize_from_json_str::<ConfigV1>(
            input,
            jsonc_options,
            source,
        );

        let Some(config) = config else {
            return Err(Error::json_error(errs));
        };
        // Only accept the config if there were no errors during parsing
        if !errs.is_empty() {
            return Err(Error::json_error(errs));
        }
        if strictness == Strictness::Strict {
            let errors = config.strict_errors();
            if !errors.is_empty() {
                return Err(Error::json_error(errors));
            }
        }
        // Accept any version. This allows the Turborepo proxy to work with
        // configurations that have different version numbers than expected,
        // as long as the structure is compatible with what Turborepo needs
        // to route traffic.
        Ok(ParseResult::Actual(config))
    }

    /// Reports the fields that only the lenient schema accepts as unknown keys.
    fn strict_errors(&self) -> Vec<turborepo_spanned::DeserializationDiagnostic> {
        let mut errors: Vec<turborepo_spanned::DeserializationDiagnostic> = Vec::new();
        let mut push = |key: &str, allowed: &[&str]| {
            errors.push(
                turborepo_spanned::DeserializationDiagnostic::new_unknown_key(
                    key,
                    turborepo_spanned::TextRange::default(),
                    allowed,
                ),
            );
        };

        if self
            .options
            .as_ref()
            .is_some_and(|options| options.disable_overrides.is_some())
        {
            push("disableOverrides", STRICT_OPTIONS_KEYS);
        }

        for application in self.applications.values() {
            if application.asset_prefix.is_some() {
                push("assetPrefix", STRICT_APPLICATION_KEYS);
            }
            if application.production.is_some() {
                push("production", STRICT_APPLICATION_KEYS);
            }
            if application.vercel.is_some() {
                push("vercel", STRICT_APPLICATION_KEYS);
            }
            if application
                .development
                .as_ref()
                .is_some_and(|development| development.task.is_some())
            {
                push("task", STRICT_DEVELOPMENT_KEYS);
            }
            if let Some(routing) = &application.routing {
                for group in routing {
                    if group.flag.is_some() {
                        push("flag", STRICT_PATH_GROUP_KEYS);
                    }
                }
            }
        }
        errors
    }

    pub(crate) fn development_tasks(&self) -> impl Iterator<Item = DevelopmentTask<'_>> {
        self.applications
            .iter()
            .map(|(application, config)| DevelopmentTask {
                application_name: application,
                package: config.package_name(application),
                task: config.task(),
            })
    }

    pub(crate) fn applications(&self) -> impl Iterator<Item = crate::Application<'_>> {
        self.applications
            .iter()
            .map(|(application, config)| crate::Application {
                application_name: application,
                package: config.package_name(application),
            })
    }

    /// Resolves an application by name. Tries a direct key match first,
    /// then falls back to scanning by `packageName`. This handles the common
    /// case where the config key (e.g. a Vercel project name) differs from
    /// the local package name.
    fn find_application(&self, name: &str) -> Option<(&String, &Application)> {
        self.applications.get_key_value(name).or_else(|| {
            self.applications
                .iter()
                .find(|(key, app)| app.package_name(key) == name)
        })
    }

    /// Returns the dev server port for the given application.
    ///
    /// Looks up `name` first as a config map key, then falls back to
    /// scanning by `packageName`. When no explicit port is configured,
    /// a deterministic port is generated from the config map key.
    pub(crate) fn port(&self, name: &str) -> Option<u16> {
        let (key, app) = self.find_application(name)?;
        Some(app.port(key))
    }

    pub(crate) fn local_proxy_port(&self) -> Option<u16> {
        self.options.as_ref()?.local_proxy_port
    }

    /// Returns the routing configuration for the given application.
    ///
    /// Looks up `name` first as a config map key, then falls back to
    /// scanning by `packageName`.
    pub(crate) fn routing(&self, app_name: &str) -> Option<&[PathGroup]> {
        let (_, app) = self.find_application(app_name)?;
        app.routing.as_deref()
    }

    /// Returns the fallback URL for the given application.
    ///
    /// Looks up `name` first as a config map key, then falls back to
    /// scanning by `packageName`.
    pub(crate) fn fallback(&self, name: &str) -> Option<&str> {
        let (_, app) = self.find_application(name)?;
        app.fallback()
    }
}

impl Application {
    fn task(&self) -> Option<&str> {
        self.development.as_ref()?.task.as_deref()
    }

    fn user_port(&self) -> Option<u16> {
        self.development.as_ref()?.local.as_ref()?.port
    }

    fn port(&self, name: &str) -> u16 {
        self.user_port()
            .unwrap_or_else(|| generate_port_from_name(name))
    }

    fn package_name<'a>(&'a self, key: &'a str) -> &'a str {
        self.package_name.as_deref().unwrap_or(key)
    }

    fn fallback(&self) -> Option<&str> {
        self.development.as_ref()?.fallback.as_deref()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::port::{MAX_PORT, MIN_PORT};

    #[test]
    fn test_child_config_parse() {
        let input = r#"{"partOf": "web"}"#;
        let config = ConfigV1::from_str(input, "somewhere", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(_config_v2) => panic!("expected to get reference to default app"),
            ParseResult::Reference(default_app) => {
                assert_eq!(default_app, "web");
            }
        }
    }

    // Regression test for https://github.com/vercel/turborepo/issues/13197
    // Unterminated string literals used to panic inside biome during
    // deserialization instead of producing a parse error.
    #[test]
    fn test_unterminated_string_reports_parse_error() {
        let input = "{\"version\": \"\n}";
        assert!(ConfigV1::from_str(input, "somewhere", Strictness::Lenient).is_err());
    }

    #[test]
    fn test_many_unknown_keys_report_omission_notice() {
        let entries: String = (0..60)
            .map(|i| format!(r#""unknown{i}": 1"#))
            .collect::<Vec<_>>()
            .join(",");
        let input = format!("{{{entries}}}");
        let Err(error) = ConfigV1::from_str(&input, "microfrontends.json", Strictness::Lenient)
        else {
            panic!("expected parse error");
        };
        let message = error.to_string();
        assert!(
            message.contains("Additional errors omitted (showing first 50)."),
            "expected omission notice: {message}"
        );
    }

    #[test]
    fn test_root_config_parse() {
        let input = r#"{
        "version": "1",
        "applications": {
          "web": {},
          "docs": {"development": {"task": "serve"}}
        }
    }"#;
        let config = ConfigV1::from_str(input, "somewhere", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.applications.get("web").unwrap().task(), None);
                assert_eq!(
                    config_v1.applications.get("docs").unwrap().task(),
                    Some("serve")
                );
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_no_version_config_parse() {
        let input = r#"{
        "applications": {
          "web": {},
          "docs": {"development": {"task": "serve"}}
        }
    }"#;
        let config = ConfigV1::from_str(input, "somewhere", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.applications.get("web").unwrap().task(), None);
                assert_eq!(
                    config_v1.applications.get("docs").unwrap().task(),
                    Some("serve")
                );
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_package_name_parse() {
        let input = r#"{
        "applications": {
          "web": {
            "packageName": "@acme/web"
          },
          "docs": {"development": {"task": "serve"}}
        }
    }"#;

        let config = ConfigV1::from_str(input, "somewhere", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(
                    config_v1.applications.get("web").unwrap().package_name,
                    Some("@acme/web".into())
                );
                assert_eq!(
                    config_v1.applications.get("docs").unwrap().package_name,
                    None
                );
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_package_name_development_tasks() {
        let input = r#"{
        "applications": {
          "web": {
            "packageName": "@acme/web"
          },
          "docs": {"development": {"task": "serve"}}
        }
    }"#;

        let config = ConfigV1::from_str(input, "somewhere", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                let mut dev_tasks = config_v1.development_tasks().collect::<Vec<_>>();
                dev_tasks.sort();
                assert_eq!(
                    dev_tasks,
                    vec![
                        DevelopmentTask {
                            application_name: "docs",
                            package: "docs",
                            task: Some("serve")
                        },
                        DevelopmentTask {
                            application_name: "web",
                            package: "@acme/web",
                            task: None
                        },
                    ]
                );
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_port_lookup_by_package_name() {
        let input = r#"{
        "applications": {
            "my-vercel-project": {
                "packageName": "my-app",
                "development": {"local": 3001}
            }
        }
    }"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.port("my-app"), Some(3001));
                assert_eq!(config_v1.port("my-vercel-project"), Some(3001));
            }
            ParseResult::Reference(_) => panic!("expected main config"),
        }
    }

    #[test]
    fn test_port_lookup_by_package_name_auto_generated() {
        let input = r#"{
        "applications": {
            "my-vercel-project": {
                "packageName": "my-app"
            }
        }
    }"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                let port_by_pkg = config_v1.port("my-app");
                let port_by_key = config_v1.port("my-vercel-project");
                assert!(port_by_pkg.is_some());
                assert!(port_by_key.is_some());
                assert_eq!(port_by_pkg, port_by_key);
                assert_eq!(
                    port_by_key,
                    Some(generate_port_from_name("my-vercel-project"))
                );
            }
            ParseResult::Reference(_) => panic!("expected main config"),
        }
    }

    #[test]
    fn test_port_returns_none_for_unknown_name() {
        let input = r#"{"applications": {"web": {"development": {"local": 3000}}}}"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.port("nonexistent"), None);
            }
            ParseResult::Reference(_) => panic!("expected main config"),
        }
    }

    #[test]
    fn test_direct_key_takes_priority_over_package_name() {
        let input = r#"{
        "applications": {
            "web": {
                "development": {"local": 3000}
            },
            "vercel-web": {
                "packageName": "web",
                "development": {"local": 4000}
            }
        }
    }"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.port("web"), Some(3000));
                assert_eq!(config_v1.port("vercel-web"), Some(4000));
            }
            ParseResult::Reference(_) => panic!("expected main config"),
        }
    }

    #[test]
    fn test_fallback_lookup_by_package_name() {
        let input = r#"{
        "applications": {
            "my-vercel-project": {
                "packageName": "my-app",
                "development": {
                    "local": 3001,
                    "fallback": "example.com"
                }
            }
        }
    }"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.fallback("my-app"), Some("example.com"));
                assert_eq!(config_v1.fallback("my-vercel-project"), Some("example.com"));
            }
            ParseResult::Reference(_) => panic!("expected main config"),
        }
    }

    #[test]
    fn test_routing_lookup_by_package_name() {
        let input = r#"{
        "applications": {
            "my-vercel-project": {
                "packageName": "my-app",
                "routing": [{"paths": ["/docs"], "group": "docs"}],
                "development": {"local": 3001}
            }
        }
    }"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert!(config_v1.routing("my-app").is_some());
                assert!(config_v1.routing("my-vercel-project").is_some());
            }
            ParseResult::Reference(_) => panic!("expected main config"),
        }
    }

    #[test]
    fn test_generate_port() {
        assert_eq!(generate_port_from_name("test-450"), 7724);
    }

    #[test]
    fn test_local_port_plain_number() {
        let input = r#"{
        "version": "1",
        "applications": {
          "web": {
            "development": {
              "local": 3000
            }
          }
        }
    }"#;
        let config = ConfigV1::from_str(input, "somewhere", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.port("web"), Some(3000));
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_local_port_string_with_port() {
        let input = r#"{
        "version": "1",
        "applications": {
          "web": {
            "development": {
              "local": "localhost:3002"
            }
          }
        }
    }"#;
        let config = ConfigV1::from_str(input, "somewhere", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.port("web"), Some(3002));
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_local_port_string_with_protocol() {
        let input = r#"{
        "version": "1",
        "applications": {
          "web": {
            "development": {
              "local": "http://localhost:3003"
            }
          }
        }
    }"#;
        let config = ConfigV1::from_str(input, "somewhere", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.port("web"), Some(3003));
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_local_port_string_without_port() {
        let input = r#"{
        "version": "1",
        "applications": {
          "web": {
            "development": {
              "local": "localhost"
            }
          }
        }
    }"#;
        let config = ConfigV1::from_str(input, "somewhere", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                // Should fall back to generated port
                assert!(config_v1.port("web").is_some());
                let port = config_v1.port("web").unwrap();
                assert!((MIN_PORT..MAX_PORT).contains(&port));
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_user_config_format() {
        // Test the exact format from the user's issue
        let input = r#"{
        "$schema": "https://openapi.vercel.sh/microfrontends.json",
        "applications": {
          "microfrontends-marketing": {
            "development": {
              "local": 3000,
              "fallback": "microfrontends-marketing.labs.vercel.dev"
            }
          },
          "microfrontends-docs": {
            "development": {
              "local": 3001
            },
            "routing": [
              {
                "group": "docs",
                "paths": ["/docs", "/docs/:path*"]
              }
            ]
          }
        }
      }"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                // Verify the ports are correctly parsed
                assert_eq!(config_v1.port("microfrontends-marketing"), Some(3000));
                assert_eq!(config_v1.port("microfrontends-docs"), Some(3001));
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_fallback_parsing() {
        let input = r#"{
        "applications": {
          "web": {
            "development": {
              "local": 3000,
              "fallback": "example.com"
            }
          },
          "docs": {
            "development": {
              "local": 3001,
              "fallback": "https://docs.example.com"
            }
          },
          "api": {
            "development": {
              "local": 3002
            }
          }
        }
      }"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.fallback("web"), Some("example.com"));
                assert_eq!(config_v1.fallback("docs"), Some("https://docs.example.com"));
                assert_eq!(config_v1.fallback("api"), None);
                assert_eq!(config_v1.fallback("nonexistent"), None);
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_malformed_json_unclosed_bracket() {
        let input = r#"{"applications": {"web": {"development": {"local": 3000}}"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient);
        assert!(
            config.is_err(),
            "Parser should reject JSON with unclosed bracket"
        );
    }

    #[test]
    fn test_jsonc_trailing_commas_accepted() {
        let input = r#"{"applications": {"web": {"development": {"local": 3000,}}}}"#;
        let config = ConfigV1::from_str(input, "microfrontends.jsonc", Strictness::Lenient);
        assert!(
            config.is_ok(),
            "Parser should accept JSONC with trailing commas"
        );
    }

    #[test]
    fn test_jsonc_trailing_commas_fixture() {
        let input = include_str!("../fixtures/trailing-commas.jsonc");
        let config = ConfigV1::from_str(input, "microfrontends.jsonc", Strictness::Lenient);
        assert!(
            config.is_ok(),
            "Parser should accept JSONC fixture with trailing commas"
        );

        let config = config.unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert_eq!(config_v1.port("a"), Some(3000));
                assert_eq!(config_v1.port("b"), Some(3001));
                assert_eq!(config_v1.local_proxy_port(), Some(3000));
                assert!(config_v1.routing("a").is_none());
                assert!(config_v1.routing("b").is_some());
            }
            ParseResult::Reference(_) => panic!("expected to get main config"),
        }
    }

    #[test]
    fn test_missing_required_applications() {
        // Even though applications has defaults, if JSON structure is invalid it should
        // fail
        let input = r#"{"applications": {, "web": {}}}"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient);
        assert!(
            config.is_err(),
            "Parser should reject JSON with syntax errors"
        );
    }

    #[test]
    fn test_invalid_routing_structure() {
        let input = r#"{
        "applications": {
          "docs": {
            "routing": "invalid"
          }
        }
      }"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient);
        assert!(
            config.is_err(),
            "Parser should reject routing that is not an array"
        );
    }

    #[test]
    fn test_invalid_path_group_structure() {
        let input = r#"{
        "applications": {
          "docs": {
            "routing": [
              {
                "group": "docs",
                "paths": "should_be_array"
              }
            ]
          }
        }
      }"#;
        let config = ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient);
        assert!(
            config.is_err(),
            "Parser should reject paths that is not an array"
        );
    }

    #[test]
    fn test_turborepo_strict_config_parse() {
        let input = r#"{
        "version": "1",
        "applications": {
          "web": {},
          "docs": {"routing": [{"paths": ["/docs"]}]}
        }
    }"#;
        let config = ConfigV1::from_str(input, "somewhere", Strictness::Strict).unwrap();
        match config {
            ParseResult::Actual(config_v1) => {
                assert!(config_v1.applications.contains_key("web"));
                assert!(config_v1.applications.contains_key("docs"));
                assert!(config_v1.routing("docs").is_some());
            }
            ParseResult::Reference(_) => panic!("strict mode cannot return a reference"),
        }
    }

    #[test]
    fn test_schema_field_accepted() {
        let input = r#"{
        "$schema": "https://turborepo.dev/microfrontends/schema.json",
        "version": "1",
        "applications": {
          "web": {
            "development": {
              "local": 3000
            }
          },
          "docs": {
            "routing": [
              {
                "paths": ["/docs"],
                "group": "docs"
              }
            ],
            "development": {
              "local": 3001
            }
          }
        }
    }"#;
        let config = ConfigV1::from_str(input, "somewhere", Strictness::Strict);
        assert!(config.is_ok(), "Parser should accept $schema field");
    }

    #[test]
    fn test_strict_rejects_provider_only_fields() {
        let cases = [
            (
                "disableOverrides",
                r#"{"options": {"disableOverrides": false}}"#,
            ),
            (
                "assetPrefix",
                r#"{"applications": {"web": {"assetPrefix": "https://cdn.example.com"}}}"#,
            ),
            (
                "production",
                r#"{"applications": {"web": {"production": {"protocol": "https", "host": "web.example.com"}}}}"#,
            ),
            (
                "vercel",
                r#"{"applications": {"web": {"vercel": {"projectId": "prj_abc123"}}}}"#,
            ),
            (
                "task",
                r#"{"applications": {"web": {"development": {"task": "dev"}}}}"#,
            ),
            (
                "flag",
                r#"{"applications": {"web": {"routing": [{"paths": ["/docs"], "flag": "enable_docs"}]}}}"#,
            ),
        ];

        for (key, input) in cases {
            let Err(error) = ConfigV1::from_str(input, "microfrontends.json", Strictness::Strict)
            else {
                panic!("strict parser should reject `{key}`");
            };
            assert_eq!(
                error.to_string(),
                format!("Unable to parse JSON: Found an unknown key `{key}`.")
            );
            assert!(
                ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).is_ok(),
                "lenient parser should accept `{key}`"
            );
        }
    }

    #[test]
    fn test_empty_config_is_not_a_child_config() {
        for strictness in [Strictness::Strict, Strictness::Lenient] {
            let config = ConfigV1::from_str("{}", "microfrontends.json", strictness)
                .unwrap_or_else(|err| panic!("{strictness:?}: {err}"));
            match config {
                ParseResult::Actual(config_v1) => assert!(config_v1.applications.is_empty()),
                ParseResult::Reference(reference) => {
                    panic!("{strictness:?}: `{{}}` referenced `{reference}`")
                }
            }

            let Err(error) =
                ConfigV1::from_str(r#"{"partOf": ""}"#, "microfrontends.json", strictness)
            else {
                panic!("{strictness:?}: empty partOf should be rejected");
            };
            assert!(
                error.to_string().contains("Found an unknown key `partOf`"),
                "{strictness:?}: unexpected error: {error}"
            );
        }

        let Err(error) = ConfigV1::from_str(
            r#"{"partOf": "web"}"#,
            "microfrontends.json",
            Strictness::Strict,
        ) else {
            panic!("strict mode should reject a child config reference");
        };
        assert!(error.to_string().contains("Found an unknown key `partOf`"));
    }

    #[test]
    fn test_strict_and_lenient_parse_shared_fields_identically() {
        let input = r#"{
        "$schema": "https://turborepo.dev/microfrontends/schema.json",
        "version": "1",
        "options": {"localProxyPort": 3024},
        "applications": {
          "web": {
            "packageName": "@acme/web",
            "development": {"local": 3000, "fallback": "web.example.com"},
            "routing": [{"paths": ["/docs"], "group": "docs"}]
          }
        }
    }"#;
        let strict = ConfigV1::from_str(input, "microfrontends.json", Strictness::Strict).unwrap();
        let lenient =
            ConfigV1::from_str(input, "microfrontends.json", Strictness::Lenient).unwrap();
        let (ParseResult::Actual(strict), ParseResult::Actual(lenient)) = (strict, lenient) else {
            panic!("expected both modes to parse a config");
        };
        assert_eq!(strict, lenient);
        assert_eq!(strict.local_proxy_port(), Some(3024));
        assert_eq!(strict.port("web"), Some(3000));
        assert_eq!(strict.fallback("web"), Some("web.example.com"));
        assert!(strict.routing("web").is_some());
    }

    #[test]
    fn test_local_value_valid_and_invalid_in_both_modes() {
        let valid = r#"{"applications": {"web": {"development": {"local": 3000}}}}"#;
        let invalid = r#"{"applications": {"web": {"development": {"local": true}}}}"#;

        for strictness in [Strictness::Strict, Strictness::Lenient] {
            let parsed = ConfigV1::from_str(valid, "microfrontends.json", strictness)
                .unwrap_or_else(|err| panic!("{strictness:?}: {err}"));
            match parsed {
                ParseResult::Actual(config) => assert_eq!(config.port("web"), Some(3000)),
                ParseResult::Reference(_) => panic!("expected a config"),
            }

            let Err(error) = ConfigV1::from_str(invalid, "microfrontends.json", strictness) else {
                panic!("{strictness:?}: invalid local value should be rejected");
            };
            assert!(
                error
                    .to_string()
                    .contains("Expected a number, string, or object for 'local'"),
                "{strictness:?}: unexpected error: {error}"
            );
        }
    }
}
