use std::io;

use thiserror::Error;
use turbopath::{AbsoluteSystemPathBuf, PathError};

#[derive(Debug, Error)]
pub enum Error {
    #[error("{source}")]
    Io {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    SerdeError(#[from] serde_json::Error),
    #[error(transparent)]
    JsonRewrite(#[from] turborepo_json_rewrite::RewriteError),
    #[error(transparent)]
    APIError(#[from] turborepo_api_client::Error),
    #[error(transparent)]
    ReqwestError(#[from] reqwest::Error),

    #[error(
        "`loginUrl` is configured to \"{value}\", but cannot be a base URL. This happens in \
         situations like using a `data:` URL."
    )]
    LoginUrlCannotBeABase { value: String },
    #[error("login callback listener failed: {0}")]
    CallbackListenerFailed(#[source] io::Error),
    #[error("login callback timed out waiting for browser redirect")]
    CallbackTimeout,
    #[error("login callback task panicked or was cancelled")]
    CallbackTaskFailed,
    #[error("CSRF state parameter mismatch on login callback")]
    CsrfStateMismatch,
    #[error("login callback returned an error from the remote server")]
    LoginCallbackError,
    #[error("login callback redirect did not include a token")]
    TokenMissingFromCallback,
    #[error("token refresh failed with HTTP {status}")]
    TokenRefreshFailed { status: u16 },
    #[error("token exchange failed with HTTP {status}: {message}")]
    TokenExchangeFailed { status: u16, message: String },
    #[error("failed to fetch user: {0}")]
    FailedToFetchUser(#[source] turborepo_api_client::Error),
    #[error("url is invalid: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error(
        "Vercel login requires a trusted Vercel API URL, but `apiUrl` is configured to \
         \"{api_url}\""
    )]
    UntrustedVercelApiUrl { api_url: String },
    #[error(
        "Refusing to open non-Vercel `loginUrl` from {url_source:?}. Re-run with `--login <url>` \
         or set `TURBO_LOGIN` if you trust this remote cache."
    )]
    UntrustedNonVercelLoginUrlSource {
        url_source: Option<turborepo_types::ConfigurationSource>,
    },
    #[error(
        "Refusing non-Vercel login because `apiUrl` is from {url_source:?}. Re-run with `--api \
         <url>` or set `TURBO_API` if you trust this remote cache."
    )]
    UntrustedNonVercelApiUrlSource {
        url_source: Option<turborepo_types::ConfigurationSource>,
    },
    #[error("non-Vercel `loginUrl` must use HTTPS, except for localhost development URLs")]
    UntrustedNonVercelLoginUrlScheme,
    #[error("non-Vercel `loginUrl` must not include a username or password")]
    LoginUrlIncludesCredentials,

    #[error("failed to validate sso token")]
    FailedToValidateSSOToken(#[source] turborepo_api_client::Error),
    #[error("failed to make sso token name")]
    FailedToMakeSSOTokenName(#[source] io::Error),
    #[error("sso team cannot be empty for login")]
    EmptySSOTeam,
    #[error("sso team not found: {0}")]
    SSOTeamNotFound(String),
    #[error("sso token expired for team: {0}")]
    SSOTokenExpired(String),
    #[error("token not found")]
    TokenNotFound,
    #[error("'{path}' is an invalid token file: {source}")]
    InvalidTokenFileFormat {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("config directory not found")]
    ConfigDirNotFound,
    #[error("failed to read auth file path: {path}")]
    FailedToReadAuthFilePath {
        path: AbsoluteSystemPathBuf,
        error: io::Error,
    },

    #[error(transparent)]
    Path(#[from] PathError),

    #[error("OIDC discovery failed: {message}")]
    DiscoveryFailed { message: String },
    #[error("device authorization failed: {message}")]
    DeviceAuthorizationFailed { message: String },
    #[error("authorization timed out — the device code expired")]
    DeviceCodeExpired,
    #[error("authorization denied by user")]
    AuthorizationDenied,
    #[error("OAuth error: {code}{}", description.as_ref().map(|d| format!(": {d}")).unwrap_or_default())]
    OAuthError {
        code: String,
        description: Option<String>,
    },
    #[error("token introspection failed: {message}")]
    IntrospectionFailed { message: String },
}

impl Error {
    /// Whether the remote rejected the credential. This crate holds either an
    /// API error or a bare transport error, so both are asked.
    pub(crate) fn is_auth_rejection(&self) -> bool {
        match self {
            Error::APIError(error) => error.is_auth_rejection(),
            Error::ReqwestError(error) => error
                .status()
                .is_some_and(turborepo_api_client::is_auth_rejection_status),
            _ => false,
        }
    }
}
