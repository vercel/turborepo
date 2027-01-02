//! `@vercel/microfrontends` configuration parsing
//! This crate is only concerned with parsing the minimal amount of information
//! that Turborepo needs to correctly invoke a local proxy. This allows this
//! crate to avoid being kept in lock step with `@vercel/microfrontends`.
//!
//! The information required for the local proxy is the default package and the
//! package names that are a part of microfrontend and their development task
//! names.
//!
//! ## Architecture
//!
//! **Data Flow:**
//! 1. Discovery loads configuration using
//!    `TurborepoMfeConfig::load_from_dir_with_mfe_dep()`
//! 2. `TurborepoMfeConfig` extracts Turborepo-relevant fields and converts to
//!    `Config` via `into_config()`
//! 3. `MicrofrontendsConfigs` retains the parsed `Config`, so the local proxy
//!    starts without rereading the file
//! 4. The proxy (`turborepo-microfrontends-proxy`) receives the full `Config`
//!    and can route requests
//! 5. Vercel-specific fields (asset_prefix, production, vercel config) are
//!    passed through but ignored by Turborepo

#![deny(clippy::all)]
mod configv1;
mod error;
mod port;

pub use configv1::PathGroup;
use configv1::{ConfigV1, Strictness};
pub use error::Error;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
    MAX_CONFIG_FILE_BYTES,
};

/// Currently the default path for a package that provides a configuration.
///
/// This is subject to change at any time.
pub const DEFAULT_MICROFRONTENDS_CONFIG_V1: &str = "microfrontends.json";
pub const DEFAULT_MICROFRONTENDS_CONFIG_V1_ALT: &str = "microfrontends.jsonc";
pub const MICROFRONTENDS_PACKAGE: &str = "@vercel/microfrontends";
pub const SUPPORTED_VERSIONS: &[&str] = ["1"].as_slice();
pub const CUSTOM_CONFIG_ENV_VAR: &str = "VC_MICROFRONTENDS_CONFIG_FILE_NAME";

/// Strict Turborepo-only configuration for the microfrontends proxy.
/// This configuration parser only accepts fields that Turborepo's native proxy
/// actually uses. Provider packages can extend this with additional fields as
/// needed.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct TurborepoMfeConfig {
    config_v1: ConfigV1,
    filename: String,
    path: Option<AnchoredSystemPathBuf>,
}

impl TurborepoMfeConfig {
    /// Validates a custom config filename from environment variable.
    /// Returns error if:
    /// - Path contains ".." (attempting to traverse up)
    /// - Path does not end with ".json" or ".jsonc"
    /// - Path starts with "/" (must be relative)
    /// - Path contains "/" or "\" (no subdirectories allowed)
    fn validate_custom_config_name(filename: &str) -> Result<(), Error> {
        if !filename.ends_with(".json") && !filename.ends_with(".jsonc") {
            return Err(Error::InvalidCustomConfigPath(format!(
                "{filename}: must be a JSON file ending with .json or .jsonc"
            )));
        }

        if filename.contains('/') || filename.contains('\\') {
            return Err(Error::InvalidCustomConfigPath(format!(
                "{filename}: subdirectories not allowed, file must be in package root"
            )));
        }

        if filename.contains("..") {
            return Err(Error::InvalidCustomConfigPath(format!(
                "{filename}: path traversal not allowed"
            )));
        }

        if filename.starts_with('/') {
            return Err(Error::InvalidCustomConfigPath(format!(
                "{filename}: must be relative to package root"
            )));
        }

        Ok(())
    }

    /// Gets the custom config filename from environment variable if set.
    /// Returns None if not set, or Error if invalid.
    #[allow(clippy::disallowed_methods)]
    fn get_custom_config_name() -> Result<Option<String>, Error> {
        match std::env::var(CUSTOM_CONFIG_ENV_VAR) {
            Ok(filename) if !filename.is_empty() => {
                Self::validate_custom_config_name(&filename)?;
                Ok(Some(filename))
            }
            Ok(_) => Ok(None),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(Error::InvalidCustomConfigPath(
                "environment variable contains invalid UTF-8".to_string(),
            )),
        }
    }

    /// Attempts to load a configuration file from the given directory.
    /// `has_mfe_dependency` selects the lenient schema when the workspace
    /// depends on `@vercel/microfrontends`, and the strict Turborepo-only
    /// schema otherwise.
    pub fn load_from_dir_with_mfe_dep(
        repo_root: &AbsoluteSystemPath,
        package_dir: &AnchoredSystemPath,
        has_mfe_dependency: bool,
    ) -> Result<Option<Self>, Error> {
        let absolute_dir = repo_root.resolve(package_dir);

        let Some((contents, path)) = Self::load_v1_dir(&absolute_dir)? else {
            return Ok(None);
        };
        let mut config = Self::from_str_with_mfe_dep(&contents, path.as_str(), has_mfe_dependency)?;
        let Some(file_name) = path.file_name() else {
            return Err(Error::InvalidConfigPath(path.to_string()));
        };
        config.filename = file_name.to_owned();
        config.set_path(package_dir);
        Ok(Some(config))
    }

    pub fn from_str(input: &str, source: &str) -> Result<Self, Error> {
        Self::from_str_with_mfe_dep(input, source, false)
    }

    /// Parses configuration from a string.
    /// `has_mfe_dependency` selects the lenient schema when the workspace
    /// depends on `@vercel/microfrontends`, and the strict Turborepo-only
    /// schema otherwise.
    pub fn from_str_with_mfe_dep(
        input: &str,
        source: &str,
        has_mfe_dependency: bool,
    ) -> Result<Self, Error> {
        let strictness = if has_mfe_dependency {
            Strictness::Lenient
        } else {
            Strictness::Strict
        };
        let config_v1_result = ConfigV1::from_str(input, source, strictness)?;
        match config_v1_result {
            configv1::ParseResult::Actual(config_v1) => Ok(Self {
                config_v1,
                filename: source.to_owned(),
                path: None,
            }),
            configv1::ParseResult::Reference(default_app) => Err(Error::ChildConfig {
                reference: default_app,
            }),
        }
    }

    /// Returns the dev server port for the given application.
    ///
    /// Looks up `name` first as a config map key, then falls back to
    /// scanning by `packageName`. See [`ConfigV1::port`] for details.
    pub fn port(&self, name: &str) -> Option<u16> {
        self.config_v1.port(name)
    }

    pub fn path(&self) -> Option<&AnchoredSystemPath> {
        self.path.as_deref()
    }

    pub fn development_tasks<'a>(&'a self) -> Box<dyn Iterator<Item = DevelopmentTask<'a>> + 'a> {
        Box::new(self.config_v1.development_tasks())
    }

    pub fn version(&self) -> &'static str {
        "1"
    }

    /// Converts this strict Turborepo config to a full Config for use by the
    /// proxy. This is needed because the proxy requires routing information
    /// to function.
    pub fn into_config(self) -> Config {
        Config {
            config_v1: self.config_v1,
            filename: self.filename,
            path: self.path,
        }
    }

    fn load_v1_dir(
        dir: &AbsoluteSystemPath,
    ) -> Result<Option<(String, AbsoluteSystemPathBuf)>, Error> {
        let load_config =
            |filename: &str| -> Option<(Result<String, Error>, AbsoluteSystemPathBuf)> {
                let path = dir.join_component(filename);
                let contents = path
                    .read_existing_to_string_bounded(MAX_CONFIG_FILE_BYTES)
                    .transpose()?
                    .map_err(|source| Error::Io {
                        operation: "load_config",
                        source,
                    });
                Some((contents, path))
            };

        match Self::get_custom_config_name()? {
            Some(custom_name) => {
                let Some((contents, path)) = load_config(&custom_name) else {
                    return Ok(None);
                };
                Ok(Some((contents?, path)))
            }
            None => {
                let Some((contents, path)) = load_config(DEFAULT_MICROFRONTENDS_CONFIG_V1)
                    .or_else(|| load_config(DEFAULT_MICROFRONTENDS_CONFIG_V1_ALT))
                else {
                    return Ok(None);
                };
                Ok(Some((contents?, path)))
            }
        }
    }

    pub fn set_path(&mut self, dir: &AnchoredSystemPath) {
        self.path = Some(dir.join_component(&self.filename));
    }
}

/// The minimal amount of information Turborepo needs to correctly start a local
/// proxy server for microfrontends
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Config {
    config_v1: ConfigV1,
    filename: String,
    path: Option<AnchoredSystemPathBuf>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
pub struct DevelopmentTask<'a> {
    pub application_name: &'a str,
    pub package: &'a str,
    pub task: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
pub struct Application<'a> {
    pub application_name: &'a str,
    pub package: &'a str,
}

impl Config {
    pub fn from_str(input: &str, source: &str) -> Result<Self, Error> {
        let config_v1 = ConfigV1::from_str(input, source, Strictness::Lenient).and_then(
            |result| match result {
                configv1::ParseResult::Actual(config_v1) => Ok(config_v1),
                configv1::ParseResult::Reference(default_app) => Err(Error::ChildConfig {
                    reference: default_app,
                }),
            },
        )?;
        Ok(Self {
            config_v1,
            filename: source.to_owned(),
            path: None,
        })
    }

    pub fn applications<'a>(&'a self) -> Box<dyn Iterator<Item = Application<'a>> + 'a> {
        Box::new(self.config_v1.applications())
    }

    /// Returns the dev server port for the given application.
    ///
    /// Looks up `name` first as a config map key, then falls back to
    /// scanning by `packageName`. See [`ConfigV1::port`] for details.
    pub fn port(&self, name: &str) -> Option<u16> {
        self.config_v1.port(name)
    }

    /// Filename of the loaded configuration
    pub fn filename(&self) -> &str {
        &self.filename
    }

    pub fn path(&self) -> Option<&AnchoredSystemPath> {
        let path = self.path.as_deref()?;
        Some(path)
    }

    pub fn version(&self) -> &'static str {
        "1"
    }

    pub fn local_proxy_port(&self) -> Option<u16> {
        self.config_v1.local_proxy_port()
    }

    pub fn routing(&self, app_name: &str) -> Option<&[PathGroup]> {
        self.config_v1.routing(app_name)
    }

    pub fn fallback(&self, app_name: &str) -> Option<&str> {
        self.config_v1.fallback(app_name)
    }
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../tests/support/config_cases.rs"]
mod config_cases;

#[cfg(test)]
mod test {
    use tempfile::TempDir;
    use test_case::test_case;

    use super::{
        config_cases::{
            CONFIG_CASES, ConfigCase, DIRECT_KEY_PRIORITY_CASE, ExpectedPathGroup, REFERENCE_CASES,
            SchemaMode,
        },
        *,
    };

    fn assert_routing_eq(
        actual: Option<&[PathGroup]>,
        expected: Option<&[ExpectedPathGroup]>,
        context: &str,
    ) {
        let expected_groups = expected.map(|groups| {
            groups
                .iter()
                .map(|group| PathGroup {
                    paths: group.paths.iter().map(|path| (*path).to_owned()).collect(),
                    group: group.group.map(str::to_owned),
                    flag: group.flag.map(str::to_owned),
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            actual,
            expected_groups.as_deref(),
            "routing mismatch for {context}"
        );
    }

    fn assert_resolved_config_case(case: &ConfigCase) {
        let lenient_mfe =
            TurborepoMfeConfig::from_str_with_mfe_dep(case.input, case.filename, true)
                .unwrap_or_else(|err| panic!("{}: lenient parse failed: {err}", case.name));
        let config = Config::from_str(case.input, case.filename)
            .unwrap_or_else(|err| panic!("{}: Config::from_str failed: {err}", case.name));

        match case.schema {
            SchemaMode::StrictAndLenient => {
                let strict_mfe =
                    TurborepoMfeConfig::from_str_with_mfe_dep(case.input, case.filename, false)
                        .unwrap_or_else(|err| panic!("{}: strict parse failed: {err}", case.name));
                assert_eq!(
                    strict_mfe, lenient_mfe,
                    "{}: strict and lenient configs should match",
                    case.name
                );
            }
            SchemaMode::LenientOnly => {
                assert!(
                    matches!(
                        TurborepoMfeConfig::from_str_with_mfe_dep(case.input, case.filename, false),
                        Err(Error::JsonParse(_))
                    ),
                    "{}: strict parser should reject lenient-only fields",
                    case.name
                );
            }
        }

        assert_eq!(lenient_mfe.version(), "1", "{}: mfe version", case.name);
        assert_eq!(config.version(), "1", "{}: config version", case.name);
        assert_eq!(
            config.filename(),
            case.filename,
            "{}: config filename",
            case.name
        );
        assert_eq!(
            config.local_proxy_port(),
            case.local_proxy_port,
            "{}: local_proxy_port",
            case.name
        );

        let expected_apps = case
            .apps
            .iter()
            .map(|app| Application {
                application_name: app.application_name,
                package: app.package,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            config.applications().collect::<Vec<_>>(),
            expected_apps,
            "{}: resolved applications",
            case.name
        );

        let expected_dev_tasks = case
            .apps
            .iter()
            .map(|app| DevelopmentTask {
                application_name: app.application_name,
                package: app.package,
                task: app.development_task,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lenient_mfe.development_tasks().collect::<Vec<_>>(),
            expected_dev_tasks,
            "{}: resolved development_tasks",
            case.name
        );

        for app in case.apps {
            let ctx = format!("{}:{}", case.name, app.application_name);
            assert_eq!(
                lenient_mfe.port(app.application_name),
                Some(app.expected_port),
                "mfe.port({ctx})"
            );
            assert_eq!(
                config.port(app.application_name),
                Some(app.expected_port),
                "config.port({ctx})"
            );
            assert_eq!(
                config.fallback(app.application_name),
                app.fallback,
                "config.fallback({ctx})"
            );
            assert_routing_eq(config.routing(app.application_name), app.routing, &ctx);
        }

        for lookup in case.lookups {
            let ctx = format!("{}[{}]", case.name, lookup.query);
            assert_eq!(
                lenient_mfe.port(lookup.query),
                lookup.expected_port,
                "mfe.port({ctx})"
            );
            assert_eq!(
                config.port(lookup.query),
                lookup.expected_port,
                "config.port({ctx})"
            );
            assert_eq!(
                config.fallback(lookup.query),
                lookup.expected_fallback,
                "config.fallback({ctx})"
            );
            assert_routing_eq(config.routing(lookup.query), lookup.expected_routing, &ctx);
        }

        assert_eq!(
            lenient_mfe.into_config(),
            config,
            "{}: into_config should match Config::from_str",
            case.name
        );
    }

    #[test]
    fn shared_config_cases_resolve_applications_tasks_and_lookups() {
        for case in CONFIG_CASES {
            assert_resolved_config_case(case);
        }
        assert_resolved_config_case(&DIRECT_KEY_PRIORITY_CASE);
    }

    #[test]
    fn shared_reference_cases_return_child_config_in_lenient_and_reject_in_strict() {
        for case in REFERENCE_CASES {
            let lenient_mfe =
                TurborepoMfeConfig::from_str_with_mfe_dep(case.input, "microfrontends.json", true);
            assert!(
                matches!(
                    lenient_mfe,
                    Err(Error::ChildConfig { ref reference }) if reference == case.expected_reference
                ),
                "{}: lenient MfeConfig should return ChildConfig({}), got {lenient_mfe:?}",
                case.name,
                case.expected_reference
            );

            let config = Config::from_str(case.input, "microfrontends.json");
            assert!(
                matches!(
                    config,
                    Err(Error::ChildConfig { ref reference }) if reference == case.expected_reference
                ),
                "{}: Config::from_str should return ChildConfig({}), got {config:?}",
                case.name,
                case.expected_reference
            );

            let strict_mfe =
                TurborepoMfeConfig::from_str_with_mfe_dep(case.input, "microfrontends.json", false);
            let Err(Error::JsonParse(message)) = strict_mfe else {
                panic!(
                    "{}: strict mode should reject partOf, got {strict_mfe:?}",
                    case.name
                );
            };
            assert!(
                message.contains("Found an unknown key `partOf`"),
                "{}: unexpected strict error: {message}",
                case.name
            );
        }
    }

    #[test]
    fn example_fixtures_resolve_expected_applications() {
        let strict_input = include_str!("../fixtures/turborepo-only.jsonc");
        let strict_mfe = TurborepoMfeConfig::from_str(strict_input, "turborepo-only.jsonc")
            .expect("turborepo-only fixture should parse in strict mode");
        assert_eq!(
            strict_mfe.development_tasks().collect::<Vec<_>>(),
            vec![
                DevelopmentTask {
                    application_name: "docs",
                    package: "docs",
                    task: None,
                },
                DevelopmentTask {
                    application_name: "main-site",
                    package: "web",
                    task: None,
                },
                DevelopmentTask {
                    application_name: "marketing",
                    package: "marketing-site",
                    task: None,
                },
            ]
        );
        let strict_cfg = strict_mfe.into_config();
        assert_eq!(strict_cfg.local_proxy_port(), Some(3024));
        assert_eq!(strict_cfg.port("web"), Some(3331));
        assert_eq!(strict_cfg.port("marketing-site"), Some(3332));
        assert_eq!(strict_cfg.port("docs"), Some(3333));
        assert_eq!(
            strict_cfg.fallback("main-site"),
            Some("https://main-preview.vercel.app")
        );
        assert_eq!(
            strict_cfg.fallback("marketing"),
            Some("https://marketing-preview.vercel.app")
        );
        assert_eq!(strict_cfg.fallback("docs"), None);
        assert_eq!(strict_cfg.routing("marketing").map(<[_]>::len), Some(2));
        assert_eq!(strict_cfg.routing("docs").map(<[_]>::len), Some(1));

        let vercel_input = include_str!("../fixtures/vercel-package.jsonc");
        assert!(
            matches!(
                TurborepoMfeConfig::from_str(vercel_input, "vercel-package.jsonc"),
                Err(Error::JsonParse(_))
            ),
            "vercel-package fixture should be rejected in strict mode"
        );
        let vercel_mfe =
            TurborepoMfeConfig::from_str_with_mfe_dep(vercel_input, "vercel-package.jsonc", true)
                .expect("vercel-package fixture should parse in lenient mode");
        assert_eq!(
            vercel_mfe.development_tasks().collect::<Vec<_>>(),
            vec![
                DevelopmentTask {
                    application_name: "docs",
                    package: "docs",
                    task: Some("dev"),
                },
                DevelopmentTask {
                    application_name: "main-site",
                    package: "web",
                    task: Some("dev"),
                },
                DevelopmentTask {
                    application_name: "marketing",
                    package: "marketing-site",
                    task: Some("dev"),
                },
            ]
        );
        let vercel_cfg = Config::from_str(vercel_input, "vercel-package.jsonc")
            .expect("vercel-package fixture should parse via Config::from_str");
        assert_eq!(vercel_mfe.into_config(), vercel_cfg);
        assert_eq!(vercel_cfg.local_proxy_port(), Some(3024));
        assert_eq!(
            vercel_cfg.routing("marketing").unwrap()[0].flag.as_deref(),
            Some("enable_blog")
        );
    }

    #[test]
    fn test_unsupported_version() {
        let input = r#"{"version": "yolo"}"#;
        let config = Config::from_str(input, "something.json").expect("Config should parse");
        assert_eq!(config.filename(), "something.json");
    }

    fn write_dir_config(
        dir: &AbsoluteSystemPath,
        filename: &str,
        contents: &str,
    ) -> Result<(), std::io::Error> {
        let path = dir.join_component(filename);
        path.ensure_dir()?;
        path.create_with_contents(contents)
    }

    struct LoadDirTest {
        pkg_dir: &'static str,
        file: Option<(&'static str, &'static str)>,
        expected_filename: Option<&'static str>,
    }

    impl LoadDirTest {
        const fn new(pkg_dir: &'static str) -> Self {
            Self {
                pkg_dir,
                file: None,
                expected_filename: None,
            }
        }

        const fn with_file(mut self, filename: &'static str, contents: &'static str) -> Self {
            self.file = Some((filename, contents));
            self.expected_filename = Some(filename);
            self
        }

        fn expected_path(&self) -> Option<AnchoredSystemPathBuf> {
            let filename = self.expected_filename?;
            Some(
                AnchoredSystemPath::new(self.pkg_dir)
                    .unwrap()
                    .join_component(filename),
            )
        }
    }

    const V1_CONTENTS: &str = r#"{"version": "1", "applications": {"web": {"development": {"task": "serve"}}, "docs": {}}}"#;
    const VERSIONLESS_CONTENTS: &str =
        r#"{"applications": {"web": {"development": {"task": "serve"}}, "docs": {}}}"#;
    const V2_CONTENTS: &str = r#"{"version": "2", "applications": {"web": {"development": {"task": "serve"}}, "docs": {}}}"#;

    const LOAD_V1: LoadDirTest =
        LoadDirTest::new("web").with_file(DEFAULT_MICROFRONTENDS_CONFIG_V1, V1_CONTENTS);
    const LOAD_V1_ALT: LoadDirTest =
        LoadDirTest::new("web").with_file(DEFAULT_MICROFRONTENDS_CONFIG_V1_ALT, V1_CONTENTS);
    const LOAD_NONE: LoadDirTest = LoadDirTest::new("web");
    const LOAD_VERSIONLESS: LoadDirTest =
        LoadDirTest::new("web").with_file(DEFAULT_MICROFRONTENDS_CONFIG_V1, VERSIONLESS_CONTENTS);
    const LOAD_V2: LoadDirTest =
        LoadDirTest::new("web").with_file(DEFAULT_MICROFRONTENDS_CONFIG_V1, V2_CONTENTS);
    const LOAD_NESTED_PACKAGE: LoadDirTest =
        LoadDirTest::new("packages/web").with_file(DEFAULT_MICROFRONTENDS_CONFIG_V1, V1_CONTENTS);

    #[test_case(LOAD_V1)]
    #[test_case(LOAD_V1_ALT)]
    #[test_case(LOAD_NONE)]
    #[test_case(LOAD_VERSIONLESS)]
    #[test_case(LOAD_V2)]
    #[test_case(LOAD_NESTED_PACKAGE)]
    fn test_load_dir(case: LoadDirTest) {
        let dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPath::new(dir.path().to_str().unwrap()).unwrap();
        let pkg_dir = AnchoredSystemPath::new(case.pkg_dir).unwrap();
        let pkg_path = repo_root.resolve(pkg_dir);
        if let Some((filename, contents)) = case.file {
            write_dir_config(&pkg_path, filename, contents).unwrap();
        }

        let config =
            TurborepoMfeConfig::load_from_dir_with_mfe_dep(repo_root, pkg_dir, true).unwrap();
        assert_eq!(config.is_some(), case.expected_filename.is_some());
        let actual_path = config.as_ref().and_then(|config| config.path());
        assert_eq!(actual_path, case.expected_path().as_deref());
        if let Some(cfg) = config {
            assert_eq!(cfg.version(), "1");
            assert_eq!(cfg.into_config().version(), "1");
        }
    }
}
