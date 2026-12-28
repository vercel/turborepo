use turborepo_spanned::{DeserializationDiagnostic, MAX_PARSE_DIAGNOSTICS, ParseDiagnostic};

use crate::SUPPORTED_VERSIONS;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Unable to read configuration file: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("Unable to parse JSON: {0}")]
    JsonParse(String),
    #[error(
        "Unsupported microfrontends configuration version: {0}. Supported versions: \
         {SUPPORTED_VERSIONS:?}"
    )]
    UnsupportedVersion(String),
    #[error("Configuration references config located in package {reference}.")]
    ChildConfig { reference: String },
    #[error("`{path}`: Cannot parse config with version '{actual}' as version '{expected}'.")]
    InvalidVersion {
        expected: &'static str,
        actual: String,
        path: String,
    },
    #[error(
        "Invalid custom config file name: {0}. Must be a .json or .jsonc file directly in the \
         package root (no subdirectories or path traversal)."
    )]
    InvalidCustomConfigPath(String),
    #[error("Invalid microfrontends configuration path: {0}")]
    InvalidConfigPath(String),
}

impl Error {
    /// Constructs an error message from multiple deserialization diagnostics
    pub fn json_error(errors: Vec<DeserializationDiagnostic>) -> Self {
        let truncated = errors.len() > MAX_PARSE_DIAGNOSTICS;
        let mut error_messages = errors
            .into_iter()
            .take(MAX_PARSE_DIAGNOSTICS)
            .map(|err| ParseDiagnostic::from(err).to_string())
            .collect::<Vec<_>>();
        if truncated {
            error_messages.push(format!(
                "Additional errors omitted (showing first {}).",
                error_messages.len()
            ));
        }
        Self::JsonParse(error_messages.join("\n"))
    }
}
