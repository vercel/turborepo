use std::collections::BTreeMap;

use biome_deserialize_macros::Deserializable;
use biome_json_parser::JsonParserOptions;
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

impl biome_deserialize::Deserializable for LocalHost {
    fn deserialize(
        value: &impl biome_deserialize::DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<biome_deserialize::DeserializationDiagnostic>,
    ) -> Option<Self> {
        use biome_deserialize::VisitableType;

        match value.visitable_type()? {
            VisitableType::NUMBER => {
                let port_num = u16::deserialize(value, name, diagnostics)?;
                Some(LocalHost {
                    port: Some(port_num),
                })
            }
            VisitableType::STR => {
                let host_str = String::deserialize(value, name, diagnostics)?;
                let port = parse_port_from_host(&host_str);
                Some(LocalHost { port })
            }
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
                    biome_deserialize::DeserializationDiagnostic::new(format!(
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
            return Err(Error::biome_error(errs));
        };
        if !errs.is_empty() {
            return Err(Error::biome_error(errs));
        }
        if strictness == Strictness::Strict {
            let errors = config.strict_errors();
            if !errors.is_empty() {
                return Err(Error::biome_error(errors));
            }
        }
        Ok(ParseResult::Actual(config))
    }

    /// Reports the fields that only the lenient schema accepts as unknown keys.
    fn strict_errors(&self) -> Vec<biome_diagnostics::Error> {
        let mut errors: Vec<biome_diagnostics::Error> = Vec::new();
        let mut push = |key: &str, allowed: &[&str]| {
            errors.push(
                biome_deserialize::DeserializationDiagnostic::new_unknown_key(
                    key,
                    biome_deserialize::TextRange::default(),
                    allowed,
                )
                .into(),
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
    fn test_malformed_and_invalid_schema_inputs_rejected() {
        let cases = [
            (
                "unclosed_bracket",
                r#"{"applications": {"web": {"development": {"local": 3000}}"#,
                None,
            ),
            (
                "syntax_error_in_applications",
                r#"{"applications": {, "web": {}}}"#,
                None,
            ),
            (
                "routing_not_array",
                r#"{"applications": {"docs": {"routing": "invalid"}}}"#,
                None,
            ),
            (
                "paths_not_array",
                r#"{"applications": {"docs": {"routing": [{"group": "docs", "paths": "should_be_array"}]}}}"#,
                None,
            ),
            (
                "local_wrong_type",
                r#"{"applications": {"web": {"development": {"local": true}}}}"#,
                Some("Expected a number, string, or object for 'local'"),
            ),
        ];

        for (name, input, expected_substring) in cases {
            for strictness in [Strictness::Strict, Strictness::Lenient] {
                let Err(error) = ConfigV1::from_str(input, "microfrontends.json", strictness)
                else {
                    panic!("{name} ({strictness:?}): expected parse error");
                };
                if let Some(expected) = expected_substring {
                    assert!(
                        error.to_string().contains(expected),
                        "{name} ({strictness:?}): unexpected error: {error}"
                    );
                }
            }
        }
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
                ParseResult::Actual(config_v1) => {
                    assert_eq!(config_v1.applications().count(), 0);
                }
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
}
