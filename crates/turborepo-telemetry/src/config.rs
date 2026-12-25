#![allow(clippy::disallowed_methods)]

/// Configuration for telemetry.
///
/// This module is responsible for reading and writing the telemetry
/// configuration file.
///
/// NOTE: There is a port of this crate that is used to instrument node
/// projects. Any changes made here should be reflected there as well.
///
/// https://github.com/vercel/turborepo/blob/main/packages/turbo-telemetry/src/config.ts
use std::env;

pub use config::{Config, ConfigError, File, FileFormat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::trace;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_dirs::config_dir;
use uuid::Uuid;

static DEBUG_ENV_VAR: &str = "TURBO_TELEMETRY_DEBUG";
static DISABLED_ENV_VAR: &str = "TURBO_TELEMETRY_DISABLED";
static DO_NOT_TRACK_ENV_VAR: &str = "DO_NOT_TRACK";

#[derive(Debug, Deserialize, Serialize)]
pub struct TelemetryConfigContents {
    // whether or not telemetry is enabled
    telemetry_enabled: bool,
    // randomized and salted machine id - used for linking events together
    telemetry_id: String,
    // private salt used to anonymize event data (telemetry_id, task names, package names, etc.) -
    // this is generated on first run and never leaves the machine
    telemetry_salt: String,
}

impl Default for TelemetryConfigContents {
    fn default() -> Self {
        let telemetry_salt = Uuid::new_v4().to_string();
        let raw_telemetry_id = Uuid::new_v4().to_string();
        let telemetry_id = one_way_hash_with_salt(&telemetry_salt, &raw_telemetry_id);

        TelemetryConfigContents {
            telemetry_enabled: true,
            telemetry_salt,
            telemetry_id,
        }
    }
}

#[derive(Debug)]
pub struct TelemetryConfig {
    config_path: AbsoluteSystemPathBuf,
    config: TelemetryConfigContents,
}

impl TelemetryConfig {
    pub fn with_default_config_path() -> Result<TelemetryConfig, ConfigError> {
        let config_path = default_config_path()?;
        TelemetryConfig::new(config_path)
    }

    pub fn new(config_path: AbsoluteSystemPathBuf) -> Result<TelemetryConfig, ConfigError> {
        trace!("Telemetry config path: {}", config_path);
        if !config_path.exists() {
            write_new_config(&config_path)?;
        }

        let mut settings = Config::builder();
        settings = settings.add_source(File::new(config_path.as_str(), FileFormat::Json));
        let settings = settings.build();

        // If this is a FileParse error, we assume something corrupted the file or
        // its structure. In this case, because the telemetry config is intentionally
        // isolated from other turborepo config, try to remove the entire config
        // file and write a new one, otherwise return the error
        let config = match settings {
            Ok(settings) => settings.try_deserialize::<TelemetryConfigContents>()?,
            Err(err @ ConfigError::FileParse { .. }) => {
                config_path
                    .remove_file()
                    .map_err(|e| ConfigError::Message(e.to_string()))?;
                write_new_config(&config_path)?;
                return Err(err);
            }
            // Propagate other errors
            Err(err) => return Err(err),
        };

        let config = TelemetryConfig {
            config_path,
            config,
        };

        Ok(config)
    }

    fn write(&self) -> Result<(), ConfigError> {
        let serialized = serde_json::to_string_pretty(&self.config)
            .map_err(|e| ConfigError::Message(e.to_string()))?;
        self.config_path
            .create_with_contents(serialized)
            .map_err(|e| ConfigError::Message(e.to_string()))?;
        Ok(())
    }

    pub fn one_way_hash(input: &str) -> String {
        // The salt is generated once and then never changes for the lifetime
        // of the config file, so read it once per process instead of
        // re-reading and re-parsing the config file on every call — this
        // runs several times per task during a run.
        static CONFIG_SALT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let salt = CONFIG_SALT.get_or_init(|| {
            TelemetryConfig::with_default_config_path()
                .ok()
                .map(|config| config.config.telemetry_salt)
        });
        match salt {
            Some(salt) => one_way_hash_with_salt(salt, input),
            None => TelemetryConfig::one_way_hash_with_tmp_salt(input),
        }
    }

    /// Obfuscate with a temporary salt - this is used as a fallback when the
    /// config salt is not available (e.g. config loading failed etc.)
    ///
    /// This is just as secure as the config salt, but it prevents us from
    /// linking together events that include obfuscated data generated with
    /// this method as each call will generate a new salt.
    fn one_way_hash_with_tmp_salt(input: &str) -> String {
        let tmp_salt = Uuid::new_v4().to_string();
        one_way_hash_with_salt(&tmp_salt, input)
    }

    pub fn is_enabled(&self) -> bool {
        !is_disabled_by_env() && self.config.telemetry_enabled
    }

    pub fn get_id(&self) -> &str {
        &self.config.telemetry_id
    }

    pub fn enable(&mut self) -> Result<&TelemetryConfigContents, ConfigError> {
        self.config.telemetry_enabled = true;
        self.write()?;
        Ok(&self.config)
    }

    pub fn disable(&mut self) -> Result<&TelemetryConfigContents, ConfigError> {
        self.config.telemetry_enabled = false;
        self.write()?;
        Ok(&self.config)
    }
}

fn default_config_path() -> Result<AbsoluteSystemPathBuf, ConfigError> {
    let config_dir = config_dir()
        .map_err(|e| ConfigError::Message(format!("Invalid config directory: {e}")))?
        .ok_or(ConfigError::Message(
            "Unable to find telemetry config directory".to_string(),
        ))?;
    // stored as a sibling to the turbo global config
    Ok(config_dir.join_components(&["turborepo", "telemetry.json"]))
}

fn write_new_config(file_path: &AbsoluteSystemPath) -> Result<(), ConfigError> {
    let serialized = serde_json::to_string_pretty(&TelemetryConfigContents::default())
        .map_err(|e| ConfigError::Message(e.to_string()))?;

    // Create the directory if it doesn't exist
    file_path
        .ensure_dir()
        .map_err(|_| ConfigError::Message("Failed to create directory".to_string()))?;

    // Write the file
    file_path
        .create_with_contents(serialized)
        .map_err(|e| ConfigError::Message(e.to_string()))?;
    Ok(())
}

pub(crate) fn is_disabled_by_env() -> bool {
    [DO_NOT_TRACK_ENV_VAR, DISABLED_ENV_VAR].iter().any(|name| {
        env::var(name).is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    })
}

pub fn is_debug() -> bool {
    let debug = env::var(DEBUG_ENV_VAR).unwrap_or("0".to_string());
    debug == "1" || debug == "true"
}

fn one_way_hash_with_salt(salt: &str, input: &str) -> String {
    let salted = format!("{salt}{input}");
    let mut hasher = Sha256::new();
    hasher.update(salted.as_bytes());
    let generic = hasher.finalize();
    hex::encode(generic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_loads_legacy_config_with_telemetry_alerted() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .join_components(&["turborepo", "telemetry.json"]);
        config_path.ensure_dir().unwrap();
        config_path
            .create_with_contents(
                r#"{
  "telemetry_enabled": true,
  "telemetry_id": "existing-id",
  "telemetry_salt": "existing-salt",
  "telemetry_alerted": "2026-01-01T00:00:00Z"
}"#,
            )
            .unwrap();

        let config = TelemetryConfig::new(config_path).unwrap();
        assert_eq!(config.get_id(), "existing-id");
        assert!(config.config.telemetry_enabled);
    }

    #[test]
    fn test_new_config_omits_telemetry_alerted() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .join_components(&["turborepo", "telemetry.json"]);

        let _config = TelemetryConfig::new(config_path.clone()).unwrap();
        let contents = config_path.read_to_string().unwrap();
        assert!(!contents.contains("telemetry_alerted"));
    }
}
