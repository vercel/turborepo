mod login;
mod logout;
mod sso;

pub use login::*;
pub use logout::*;
use rand::distr::{Alphanumeric, SampleString};
pub use sso::*;
use tracing::{debug, warn};
#[cfg(test)]
use turbopath::AbsoluteSystemPathBuf;
use turbopath::{AbsoluteSystemPath, MAX_CONFIG_FILE_BYTES};
use turborepo_api_client::{Client, TokenClient};
use turborepo_secret::{Credential, CredentialOrigin};
use turborepo_style::ColorConfig;
use turborepo_types::ConfigurationSource;
use url::Url;

use crate::AuthPaths;

const CSRF_STATE_LENGTH: usize = 32;

pub(crate) fn ensure_trusted_vercel_api<T: Client>(api_client: &T) -> Result<(), Error> {
    let api_url = api_client.make_url("")?;

    if turborepo_api_client::is_vercel_origin(&api_url) {
        return Ok(());
    }

    Err(Error::UntrustedVercelApiUrl {
        api_url: api_url.to_string(),
    })
}

pub(crate) fn ensure_non_vercel_redirect_allowed<T: Client>(
    login_url: &Url,
    login_url_source: Option<ConfigurationSource>,
    api_client: &T,
    api_url_source: Option<ConfigurationSource>,
) -> Result<(), Error> {
    ensure_non_vercel_login_url_is_safe(login_url)?;

    if !is_user_controlled_url_source(login_url_source) {
        return Err(Error::UntrustedNonVercelLoginUrlSource {
            url_source: login_url_source,
        });
    }

    let api_url = api_client.make_url("")?;
    if !turborepo_api_client::is_vercel_origin(&api_url)
        && !is_user_controlled_url_source(api_url_source)
    {
        return Err(Error::UntrustedNonVercelApiUrlSource {
            url_source: api_url_source,
        });
    }

    Ok(())
}

fn is_user_controlled_url_source(source: Option<ConfigurationSource>) -> bool {
    matches!(
        source,
        Some(ConfigurationSource::Cli)
            | Some(ConfigurationSource::Environment)
            | Some(ConfigurationSource::GlobalConfig)
    )
}

fn ensure_non_vercel_login_url_is_safe(login_url: &Url) -> Result<(), Error> {
    if !login_url.username().is_empty() || login_url.password().is_some() {
        return Err(Error::LoginUrlIncludesCredentials);
    }

    if login_url.scheme() == "https" {
        return Ok(());
    }

    if login_url.scheme() == "http" && login_url.host_str().is_some_and(is_localhost) {
        return Ok(());
    }

    Err(Error::UntrustedNonVercelLoginUrlScheme)
}

fn is_localhost(host: &str) -> bool {
    // `Url::host_str` returns IPv6 addresses wrapped in brackets (e.g. `[::1]`),
    // so match both the bracketed and bare forms to be safe.
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

pub(crate) fn should_attempt_vercel_token_refresh(source: ExistingTokenSource) -> bool {
    matches!(
        source,
        ExistingTokenSource::TurboAuth | ExistingTokenSource::LegacyAuth
    )
}

pub(crate) fn should_skip_existing_token_for_login(
    source: ExistingTokenSource,
    is_vercel_login: bool,
    login_url: &str,
) -> bool {
    if is_vercel_login {
        return false;
    }

    matches!(
        source,
        ExistingTokenSource::TurboAuth | ExistingTokenSource::LegacyAuth
    ) || (looks_like_vercel_substring(login_url) && source == ExistingTokenSource::TurboConfig)
}

fn looks_like_vercel_substring(login_url: &str) -> bool {
    login_url.to_ascii_lowercase().contains("vercel.com")
}

#[allow(clippy::disallowed_methods)]
fn generate_csrf_state() -> String {
    #[cfg(test)]
    if let Ok(state) = std::env::var("TURBO_TEST_CSRF_STATE") {
        return state;
    }

    Alphanumeric.sample_string(&mut rand::rng(), CSRF_STATE_LENGTH)
}

/// Reports whether a Vercel CLI config directory has a device-bound DPoP
/// login (`config.json` has `"dpopLogin": true`, or `credentials.json` exists).
///
/// Never reads `credentials.json` contents; DPoP key material stays private to
/// Vercel CLI.
pub fn has_vercel_dpop_login_in_dir(vercel_cli_dir: &AbsoluteSystemPath) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct VercelConfig {
        #[serde(default)]
        dpop_login: bool,
    }

    let config_path = vercel_cli_dir.join_component(crate::VERCEL_CONFIG_FILE);
    let has_dpop_mark = match config_path.read_existing_to_string_bounded(MAX_CONFIG_FILE_BYTES) {
        Ok(Some(contents)) => serde_json::from_str::<VercelConfig>(&contents)
            .map(|cfg| cfg.dpop_login)
            .unwrap_or_else(|err| {
                debug!("Ignoring malformed Vercel CLI config at {config_path}: {err}");
                false
            }),
        Ok(None) => false,
        Err(err) => {
            debug!("Ignoring unreadable Vercel CLI config at {config_path}: {err}");
            false
        }
    };

    if has_dpop_mark {
        return true;
    }

    let credentials_path = vercel_cli_dir.join_component(crate::VERCEL_DPOP_CREDENTIALS_FILE);
    credentials_path.try_exists().unwrap_or(false)
}

/// Observed state of Turborepo's dedicated `turborepo/auth.json` file.
#[derive(Debug, Clone)]
pub enum AuthFileState {
    /// File is missing, empty, or malformed JSON.
    AbsentOrInvalid,
    /// File is valid JSON with no token (such as `{}` written by `turbo
    /// logout`).
    LoggedOut,
    /// File is valid JSON containing a non-empty token.
    Tokens(crate::AuthTokens),
}

/// Classifies `turborepo/auth.json` in one read so callers distinguish an
/// explicit logout (`{}`) from a missing, truncated, or malformed file.
pub fn read_auth_file_state(path: &AbsoluteSystemPath) -> Result<AuthFileState, Error> {
    let Some(contents) = path.read_existing_to_string().map_err(|source| {
        crate::error::Error::Io(turbopath::IoError::new("read_auth_file_state", source))
    })?
    else {
        return Ok(AuthFileState::AbsentOrInvalid);
    };
    if contents.trim().is_empty() {
        return Ok(AuthFileState::AbsentOrInvalid);
    }

    match crate::Token::parse_auth_file_contents(path, &contents) {
        Ok(tokens) if tokens.token.is_some() => Ok(AuthFileState::Tokens(
            tokens.with_token_origin(CredentialOrigin::TurboAuthFile),
        )),
        Ok(_) => Ok(AuthFileState::LoggedOut),
        Err(Error::InvalidTokenFileFormat { .. }) => {
            warn!("Ignoring malformed Turbo auth file at {path}");
            Ok(AuthFileState::AbsentOrInvalid)
        }
        Err(err) => Err(err),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExistingTokenSource {
    TurboAuth,
    TurboConfig,
    LegacyAuth,
    Other,
}

pub struct LoginOptions<'a, T: Client + TokenClient> {
    pub color_config: &'a ColorConfig,
    pub login_url: &'a str,
    pub login_url_source: Option<ConfigurationSource>,
    pub api_url_source: Option<ConfigurationSource>,
    pub api_client: &'a T,

    pub sso_team: Option<&'a str>,
    pub existing_token: Option<&'a Credential>,
    pub force: bool,
    pub sso_login_callback_port: Option<u16>,
    /// The team currently linked in configuration, if any. When set, reusing
    /// an existing token additionally requires that the token still has
    /// access to this team. This catches tokens that are active at the user
    /// level but have lost team access (e.g. an expired SAML session on an
    /// SSO-enforced team).
    pub linked_team_id: Option<&'a str>,
    pub linked_team_slug: Option<&'a str>,
}
impl<'a, T: Client + TokenClient> LoginOptions<'a, T> {
    pub fn new(color_config: &'a ColorConfig, login_url: &'a str, api_client: &'a T) -> Self {
        Self {
            color_config,
            login_url,
            login_url_source: None,
            api_url_source: None,
            api_client,
            sso_team: None,
            existing_token: None,
            force: false,
            sso_login_callback_port: None,
            linked_team_id: None,
            linked_team_slug: None,
        }
    }
}

/// Options for logging out.
pub struct LogoutOptions<T> {
    pub color_config: ColorConfig,
    pub api_client: T,
    /// If we should invalidate the token on the server.
    pub invalidate: bool,
    /// Path override for testing
    #[cfg(test)]
    pub path: Option<AbsoluteSystemPathBuf>,
}

// Device-flow sessions live in Turbo's auth.json. We still fall back to the
// legacy config.json slot for non-OAuth tokens and older persisted sessions.
fn load_auth_tokens(paths: &AuthPaths) -> Result<crate::AuthTokens, Error> {
    let (tokens, _) = load_auth_tokens_with_logout_state(paths)?;
    Ok(tokens)
}

fn load_auth_tokens_with_logout_state(
    paths: &AuthPaths,
) -> Result<(crate::AuthTokens, bool), Error> {
    let (Some(turbo_auth_path), Some(turbo_config_path)) =
        (paths.turbo_auth_path(), paths.turbo_config_path())
    else {
        return Ok((crate::AuthTokens::default(), false));
    };
    let (turbo_auth_tokens, turbo_auth_logged_out) =
        load_turbo_auth_tokens_from_paths(turbo_auth_path, turbo_config_path)?;
    let Some(turbo_token) = turbo_auth_tokens.token.as_ref() else {
        return Ok((turbo_auth_tokens, turbo_auth_logged_out));
    };

    if turbo_auth_tokens.refresh_token.is_some() && turbo_auth_tokens.expires_at.is_some() {
        return Ok((turbo_auth_tokens, turbo_auth_logged_out));
    }

    if !turbo_token.is_saved_vercel() {
        return Ok((turbo_auth_tokens, turbo_auth_logged_out));
    }
    let vercel_auth_tokens = load_legacy_auth_tokens(Some(turbo_token))?;
    if vercel_auth_tokens.token.is_none() {
        return Ok((turbo_auth_tokens, turbo_auth_logged_out));
    }

    Ok((
        crate::AuthTokens {
            token: turbo_auth_tokens.token,
            refresh_token: turbo_auth_tokens
                .refresh_token
                .or(vercel_auth_tokens.refresh_token),
            expires_at: turbo_auth_tokens
                .expires_at
                .or(vercel_auth_tokens.expires_at),
        },
        turbo_auth_logged_out,
    ))
}

fn load_tokens_from_path(
    path: &AbsoluteSystemPath,
    label: &str,
) -> Result<Option<crate::AuthTokens>, Error> {
    use crate::Token;

    match Token::from_auth_file(path) {
        Ok(tokens) if tokens.token.is_some() => Ok(Some(tokens)),
        Ok(_) | Err(Error::TokenNotFound) => Ok(None),
        Err(Error::InvalidTokenFileFormat { .. }) => {
            warn!("Ignoring malformed {label} at {path}");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn load_turbo_auth_tokens_from_paths(
    turbo_auth_path: &AbsoluteSystemPath,
    turbo_config_path: &AbsoluteSystemPath,
) -> Result<(crate::AuthTokens, bool), Error> {
    let turbo_auth_logged_out = match read_auth_file_state(turbo_auth_path)? {
        AuthFileState::Tokens(tokens) => return Ok((tokens, false)),
        AuthFileState::LoggedOut => true,
        AuthFileState::AbsentOrInvalid => false,
    };

    let mut tokens =
        load_tokens_from_path(turbo_config_path, "Turbo config file")?.unwrap_or_default();
    tokens.token = tokens.token.map(|token| {
        Credential::generic(token.expose().into()).with_origin(CredentialOrigin::TurboConfigFile)
    });
    Ok((tokens, turbo_auth_logged_out))
}

pub(crate) fn classify_existing_vercel_token(token: &Credential) -> ExistingTokenSource {
    if !token.is_saved_vercel() {
        return ExistingTokenSource::Other;
    }

    match token.origin() {
        CredentialOrigin::TurboAuthFile => ExistingTokenSource::TurboAuth,
        CredentialOrigin::TurboConfigFile => ExistingTokenSource::TurboConfig,
        CredentialOrigin::LegacyVercelAuthFile => ExistingTokenSource::LegacyAuth,
        _ => ExistingTokenSource::Other,
    }
}

fn load_legacy_auth_tokens(
    expected_token: Option<&Credential>,
) -> Result<crate::AuthTokens, Error> {
    use crate::Token;

    let paths = AuthPaths::from_environment()?;
    let Some(vercel_auth_path) = paths.legacy_auth_path() else {
        return Ok(crate::AuthTokens::default());
    };
    let legacy_auth_tokens = match Token::from_auth_file(vercel_auth_path) {
        Ok(tokens) => tokens.with_token_origin(CredentialOrigin::LegacyVercelAuthFile),
        Err(Error::InvalidTokenFileFormat { .. }) => {
            warn!("Ignoring malformed legacy Vercel auth file at {vercel_auth_path}");
            return Ok(crate::AuthTokens::default());
        }
        Err(e) => return Err(e),
    };

    if expected_token.is_none()
        && legacy_auth_tokens.token.is_none()
        && vercel_auth_path
            .parent()
            .is_some_and(has_vercel_dpop_login_in_dir)
    {
        debug!("Vercel CLI is using a device-bound DPoP login; skipping legacy auth.json fallback");
    }

    if let Some(expected_token) = expected_token
        && legacy_auth_tokens
            .token
            .as_ref()
            .map(|legacy_token| legacy_token.expose())
            != Some(expected_token.expose())
    {
        return Ok(crate::AuthTokens::default());
    }

    Ok(legacy_auth_tokens)
}

async fn exchange_legacy_auth_token(
    turbo_auth_path: &AbsoluteSystemPath,
    expected_token: Option<&Credential>,
    allow_legacy_token_fallback: bool,
) -> Result<Option<Credential>, Error> {
    let legacy_auth_tokens = load_legacy_auth_tokens(expected_token)?;
    exchange_auth_tokens(
        &legacy_auth_tokens,
        turbo_auth_path,
        allow_legacy_token_fallback,
        "legacy Vercel auth token",
    )
    .await
}

fn can_refresh_token(auth_tokens: &crate::AuthTokens) -> bool {
    // Recovery may run after the access token has been corrupted or rejected,
    // so refreshability has to be derived from the stored refresh token rather
    // than the access-token prefix.
    auth_tokens.refresh_token.is_some()
}

async fn exchange_auth_tokens(
    auth_tokens: &crate::AuthTokens,
    turbo_auth_path: &AbsoluteSystemPath,
    allow_token_fallback: bool,
    source_label: &str,
) -> Result<Option<Credential>, Error> {
    let Some(stored_token) = auth_tokens.token.clone() else {
        return Ok(None);
    };

    let should_refresh_before_exchange =
        can_refresh_token(auth_tokens) && (auth_tokens.is_expired() || !allow_token_fallback);
    let mut refresh_error = None;

    let exchange_source = if should_refresh_before_exchange {
        match auth_tokens.refresh_token().await {
            Ok(refreshed_tokens) => refreshed_tokens,
            Err(e) => {
                refresh_error = Some(e);
                auth_tokens.clone()
            }
        }
    } else {
        auth_tokens.clone()
    };

    match exchange_source.exchange_legacy_token().await {
        Ok(exchanged_tokens) => {
            if let Err(e) = exchanged_tokens.write_to_config_file(turbo_auth_path) {
                warn!("Failed to write exchanged tokens to {turbo_auth_path}: {e}");
            }
            Ok(exchanged_tokens
                .token
                .map(|token| token.with_origin(CredentialOrigin::TurboAuthFile)))
        }
        Err(e) => {
            if allow_token_fallback {
                if let Some(refresh_error) = refresh_error {
                    warn!(
                        "Failed to refresh or exchange {source_label}, using stored token \
                         directly: refresh error: {refresh_error}; exchange error: {e}"
                    );
                } else {
                    warn!("Failed to exchange {source_label}, using stored token directly: {e}");
                }
                if exchange_source.is_expired() {
                    Ok(None)
                } else {
                    Ok(exchange_source.token.or(Some(stored_token)))
                }
            } else {
                if let Some(refresh_error) = refresh_error {
                    warn!(
                        "Failed to refresh or exchange {source_label} after a forbidden response: \
                         refresh error: {refresh_error}; exchange error: {e}. Run `turbo login` \
                         to create a new local session."
                    );
                } else {
                    warn!(
                        "Failed to exchange {source_label} after a forbidden response: {e}. Run \
                         `turbo login` to create a new local session."
                    );
                }
                Ok(None)
            }
        }
    }
}

async fn refresh_and_persist_turbo_token(
    auth_tokens: &crate::AuthTokens,
    turbo_auth_path: &AbsoluteSystemPath,
) -> Option<Credential> {
    if !can_refresh_token(auth_tokens) {
        return None;
    }

    match auth_tokens.refresh_token().await {
        Ok(new_tokens) => {
            if let Err(e) = new_tokens.write_to_config_file(turbo_auth_path) {
                warn!("Failed to write refreshed tokens to {turbo_auth_path}: {e}");
            }
            new_tokens
                .token
                .map(|token| token.with_origin(CredentialOrigin::TurboAuthFile))
        }
        Err(e) => {
            warn!("Failed to refresh stored Vercel auth token: {e}");
            None
        }
    }
}

async fn get_token_with_refresh_inner(
    allow_legacy_token_fallback: bool,
    allow_turbo_config_token_fallback: bool,
) -> Result<Option<Credential>, Error> {
    let paths = AuthPaths::turbo_from_environment()?;
    let Some(turbo_auth_path) = paths.turbo_auth_path() else {
        return Ok(None);
    };
    let (auth_tokens, turbo_auth_logged_out) = load_auth_tokens_with_logout_state(&paths)?;

    if let Some(token) = &auth_tokens.token {
        if !token.is_saved_vercel() {
            return Ok(allow_turbo_config_token_fallback.then(|| token.clone()));
        }
        if classify_existing_vercel_token(token) == ExistingTokenSource::LegacyAuth {
            return exchange_legacy_auth_token(
                turbo_auth_path,
                Some(token),
                allow_legacy_token_fallback,
            )
            .await;
        }

        if auth_tokens.is_expired() {
            if let Some(refreshed_token) =
                refresh_and_persist_turbo_token(&auth_tokens, turbo_auth_path).await
            {
                return Ok(Some(refreshed_token));
            }

            exchange_legacy_auth_token(turbo_auth_path, Some(token), allow_legacy_token_fallback)
                .await
        } else {
            Ok(Some(token.clone()))
        }
    } else if turbo_auth_logged_out {
        Ok(None)
    } else {
        exchange_legacy_auth_token(turbo_auth_path, None, allow_legacy_token_fallback).await
    }
}

/// Attempts to get a valid token with automatic refresh if expired.
pub async fn get_token_with_refresh() -> Result<Option<Credential>, Error> {
    get_token_with_refresh_inner(true, true).await
}

/// Login prefers upgrading legacy Vercel auth tokens into dedicated OAuth
/// sessions. If that upgrade fails, callers should fall through to a fresh
/// login instead of silently reusing the old token.
pub async fn get_token_with_refresh_for_login() -> Result<Option<Credential>, Error> {
    get_token_with_refresh_inner(false, false).await
}

/// Attempts to recover a replacement token after the current token was rejected
/// by the server. Unlike `get_token_with_refresh`, this never falls back to the
/// same stored token.
pub async fn recover_token_after_forbidden(
    current_token: &Credential,
) -> Result<Option<Credential>, Error> {
    if !current_token.is_saved_vercel() {
        return Ok(None);
    }
    let paths = AuthPaths::turbo_from_environment()?;
    let Some(turbo_auth_path) = paths.turbo_auth_path() else {
        return Ok(None);
    };

    match classify_existing_vercel_token(current_token) {
        ExistingTokenSource::LegacyAuth => {
            exchange_legacy_auth_token(turbo_auth_path, Some(current_token), false).await
        }
        ExistingTokenSource::TurboAuth | ExistingTokenSource::TurboConfig => {
            let auth_tokens = load_auth_tokens(&paths)?;
            if auth_tokens.token.as_ref() != Some(current_token) {
                return Ok(None);
            }

            if let Some(refreshed_token) =
                refresh_and_persist_turbo_token(&auth_tokens, turbo_auth_path).await
                && refreshed_token.expose() != current_token.expose()
            {
                return Ok(Some(refreshed_token));
            }

            exchange_legacy_auth_token(turbo_auth_path, Some(current_token), false).await
        }
        ExistingTokenSource::Other => Ok(None),
    }
}

/// Recovers saved Vercel credentials from Turbo's auth files when a remote
/// endpoint rejects the current credential.
#[derive(Debug, Default, Clone, Copy)]
pub struct AuthCredentialProvider;

impl turborepo_api_client::CredentialProvider for AuthCredentialProvider {
    fn recover_after_forbidden<'a>(
        &'a self,
        rejected: &'a Credential,
    ) -> turborepo_api_client::CredentialRecoveryFuture<'a> {
        Box::pin(async move {
            recover_token_after_forbidden(rejected)
                .await
                .map_err(|err| Box::new(err) as Box<dyn std::error::Error + Send + Sync>)
        })
    }

    fn refresh_expired<'a>(
        &'a self,
        current: &'a Credential,
    ) -> turborepo_api_client::CredentialRecoveryFuture<'a> {
        Box::pin(async move {
            if !current.is_saved_vercel() {
                return Ok(None);
            }
            let token = get_token_with_refresh()
                .await
                .map_err(|err| Box::new(err) as Box<dyn std::error::Error + Send + Sync>)?;
            Ok(token.filter(Credential::is_saved_vercel))
        })
    }
}

/// The failure type used while an existing-token login attempt runs through
/// the shared API session.
pub(super) enum TokenAttemptError {
    Rejected,
    Error(Error),
}

pub(super) fn api_session_for_token(token: &Credential) -> turborepo_api_client::ApiSession {
    turborepo_api_client::ApiSession::from_token(
        token.clone(),
        std::sync::Arc::new(AuthCredentialProvider),
    )
}

pub(super) fn credential_recovery_error(
    error: turborepo_api_client::CredentialRecoveryError,
) -> Error {
    match error.downcast::<Error>() {
        Ok(error) => *error,
        Err(error) => Error::Io(turbopath::IoError::new(
            "recover_token_after_forbidden",
            std::io::Error::other(error),
        )),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use std::env;

    use tempfile::tempdir;
    use tokio::sync::Mutex;
    use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
    use turborepo_secret::{Credential, CredentialOrigin, SecretString};

    use super::{
        AuthCredentialProvider, AuthFileState, ExistingTokenSource, can_refresh_token,
        classify_existing_vercel_token, get_token_with_refresh, has_vercel_dpop_login_in_dir,
        load_auth_tokens, load_legacy_auth_tokens, read_auth_file_state,
        recover_token_after_forbidden, should_skip_existing_token_for_login,
    };
    use crate::{AuthDirs, AuthPaths, AuthTokens, Token, current_unix_time_secs};

    /// Held by every test of this crate that sets the config directory
    /// variables: the tests of one binary run as threads of one process.
    pub(super) static ENV_LOCK: Mutex<()> = Mutex::const_new(());

    // Mock the turborepo_dirs functions for testing
    fn create_mock_vercel_config_dir() -> AbsoluteSystemPathBuf {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        AbsoluteSystemPathBuf::try_from(tmp_dir.keep()).expect("Failed to create path")
    }

    fn create_mock_turbo_config_dir() -> AbsoluteSystemPathBuf {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        AbsoluteSystemPathBuf::try_from(tmp_dir.keep()).expect("Failed to create path")
    }

    fn turbo_token_paths(turbo_config_dir: &AbsoluteSystemPath) -> AuthPaths {
        AuthPaths::from_dirs(AuthDirs {
            turbo: Some(turbo_config_dir),
            ..AuthDirs::default()
        })
    }

    fn setup_auth_file(
        vercel_config_dir: &AbsoluteSystemPath,
        token: &str,
        refresh_token: Option<&str>,
        expires_at: Option<u64>,
    ) -> AbsoluteSystemPathBuf {
        let auth_file = AuthPaths::from_dirs(AuthDirs {
            vercel: Some(vercel_config_dir),
            ..AuthDirs::default()
        })
        .legacy_auth_path()
        .expect("a Vercel config dir holds the legacy auth file")
        .to_owned();

        let auth_tokens = AuthTokens {
            token: Some(token.into()),
            refresh_token: refresh_token.map(|s| s.into()),
            expires_at,
        };

        auth_tokens
            .write_to_auth_file(&auth_file)
            .expect("Failed to write auth file");
        auth_file
    }

    fn setup_turbo_config_file(turbo_config_dir: &AbsoluteSystemPath, token: &str) {
        let config_file = turbo_token_paths(turbo_config_dir)
            .turbo_config_path()
            .expect("a Turbo config dir holds the token slot")
            .to_owned();

        config_file
            .ensure_dir()
            .expect("Failed to create turbo dir");
        let content = format!(r#"{{"token": "{token}"}}"#);
        config_file
            .create_with_contents(content)
            .expect("Failed to write turbo config");
    }

    fn setup_turbo_auth_file(
        turbo_config_dir: &AbsoluteSystemPath,
        token: &str,
        refresh_token: Option<&str>,
        expires_at: Option<u64>,
    ) -> AbsoluteSystemPathBuf {
        let auth_file = turbo_token_paths(turbo_config_dir)
            .turbo_auth_path()
            .expect("a Turbo config dir holds the auth file")
            .to_owned();

        let auth_tokens = AuthTokens {
            token: Some(token.into()),
            refresh_token: refresh_token.map(|s| s.into()),
            expires_at,
        };

        auth_tokens
            .write_to_config_file(&auth_file)
            .expect("Failed to write turbo auth file");
        auth_file
    }

    #[test]
    fn auth_paths_follow_the_config_dir_overrides() {
        let _lock = ENV_LOCK.blocking_lock();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let from_environment = AuthPaths::from_environment().unwrap();
        let expected = AuthPaths::from_dirs(AuthDirs {
            turbo: Some(&turbo_config_dir),
            vercel: Some(&vercel_config_dir),
        });

        assert_eq!(
            from_environment.turbo_auth_path(),
            expected.turbo_auth_path()
        );
        assert_eq!(
            from_environment.turbo_config_path(),
            expected.turbo_config_path()
        );
        assert_eq!(
            from_environment.legacy_auth_path(),
            expected.legacy_auth_path()
        );

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[test]
    fn classify_uses_the_loaded_origin_without_rereading_files() {
        let _lock = ENV_LOCK.blocking_lock();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();

        let turbo_auth_path = setup_turbo_auth_file(&turbo_config_dir, "turbo-token", None, None);
        let legacy_auth_path = setup_auth_file(&vercel_config_dir, "legacy-token", None, None);
        let paths = turbo_token_paths(&turbo_config_dir);

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let turbo_auth_tokens = load_auth_tokens(&paths).unwrap();
        let turbo_auth_token = turbo_auth_tokens.token.as_ref().unwrap();
        assert_eq!(turbo_auth_token.origin(), CredentialOrigin::TurboAuthFile);
        assert_eq!(
            classify_existing_vercel_token(turbo_auth_token),
            ExistingTokenSource::TurboAuth
        );

        let legacy_tokens = load_legacy_auth_tokens(None).unwrap();
        let legacy_token = legacy_tokens.token.as_ref().unwrap();
        assert_eq!(
            legacy_token.origin(),
            CredentialOrigin::LegacyVercelAuthFile
        );
        assert_eq!(
            classify_existing_vercel_token(legacy_token),
            ExistingTokenSource::LegacyAuth
        );

        std::fs::remove_file(turbo_auth_path.as_path()).unwrap();
        std::fs::remove_file(legacy_auth_path.as_path()).unwrap();

        assert_eq!(
            classify_existing_vercel_token(turbo_auth_token),
            ExistingTokenSource::TurboAuth
        );
        assert_eq!(
            classify_existing_vercel_token(legacy_token),
            ExistingTokenSource::LegacyAuth
        );

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[test]
    fn classify_turbo_config_origin_requires_a_saved_credential() {
        let _lock = ENV_LOCK.blocking_lock();
        let turbo_config_dir = create_mock_turbo_config_dir();
        setup_turbo_config_file(&turbo_config_dir, "turbo-token");

        let paths = turbo_token_paths(&turbo_config_dir);
        let auth_tokens = load_auth_tokens(&paths).unwrap();
        let loaded = auth_tokens.token.as_ref().unwrap();
        assert_eq!(loaded.origin(), CredentialOrigin::TurboConfigFile);
        assert!(!loaded.is_saved_vercel());
        assert_eq!(
            classify_existing_vercel_token(loaded),
            ExistingTokenSource::Other
        );

        let saved_from_config = Credential::saved_vercel("turbo-token".into())
            .with_origin(CredentialOrigin::TurboConfigFile);
        assert_eq!(
            classify_existing_vercel_token(&saved_from_config),
            ExistingTokenSource::TurboConfig
        );
    }

    #[test]
    fn classify_prefers_the_file_the_loader_selected_when_tokens_are_duplicated() {
        let _lock = ENV_LOCK.blocking_lock();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();

        setup_turbo_auth_file(&turbo_config_dir, "duplicated-token", None, None);
        setup_auth_file(&vercel_config_dir, "duplicated-token", None, None);

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let paths = turbo_token_paths(&turbo_config_dir);
        let auth_tokens = load_auth_tokens(&paths).unwrap();
        let token = auth_tokens.token.as_ref().unwrap();
        assert_eq!(token.origin(), CredentialOrigin::TurboAuthFile);
        assert_eq!(
            classify_existing_vercel_token(token),
            ExistingTokenSource::TurboAuth
        );

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[test]
    fn classify_returns_other_for_untracked_and_generic_credentials() {
        let saved_without_origin = Credential::saved_vercel("explicit-token".into());
        assert_eq!(
            classify_existing_vercel_token(&saved_without_origin),
            ExistingTokenSource::Other
        );

        for origin in [
            CredentialOrigin::Flag("--token"),
            CredentialOrigin::EnvironmentVariable("TURBO_TOKEN"),
            CredentialOrigin::LegacyVercelAuthFile,
        ] {
            let generic = Credential::generic("explicit-token".into()).with_origin(origin);
            assert_eq!(
                classify_existing_vercel_token(&generic),
                ExistingTokenSource::Other
            );
        }
    }

    #[test]
    fn test_generic_config_legacy_token_stays_generic() {
        let _lock = ENV_LOCK.blocking_lock();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();

        setup_turbo_config_file(&turbo_config_dir, "vcp_legacy_token");

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let paths = turbo_token_paths(&turbo_config_dir);
        let auth_tokens = load_auth_tokens(&paths).unwrap();

        assert!(!auth_tokens.token.as_ref().unwrap().is_saved_vercel());

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[tokio::test]
    async fn token_refresh_does_not_resolve_an_unused_legacy_directory() {
        let _lock = ENV_LOCK.lock().await;
        let turbo_config_dir = create_mock_turbo_config_dir();

        setup_turbo_config_file(&turbo_config_dir, "turbo_generic_token");

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", "relative/path");
        }

        assert!(AuthPaths::from_environment().is_err());
        assert!(AuthPaths::turbo_from_environment().is_ok());

        let token = get_token_with_refresh().await.unwrap().unwrap();

        assert_eq!(token.expose(), "turbo_generic_token");
        assert!(!token.is_saved_vercel());

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[test]
    fn test_dedicated_auth_token_stays_protected() {
        let _lock = ENV_LOCK.blocking_lock();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();

        setup_turbo_auth_file(
            &turbo_config_dir,
            "vca_oauth_token",
            Some("refresh_token_123"),
            Some(current_unix_time_secs() + 3600),
        );

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let paths = turbo_token_paths(&turbo_config_dir);
        let auth_tokens = load_auth_tokens(&paths).unwrap();

        assert!(auth_tokens.token.as_ref().unwrap().is_saved_vercel());

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[tokio::test]
    async fn test_get_token_with_refresh_prefers_turbo_auth_file() {
        let _lock = ENV_LOCK.lock().await;
        let vercel_config_dir = create_mock_vercel_config_dir();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let current_time = current_unix_time_secs();

        setup_turbo_auth_file(
            &turbo_config_dir,
            "vca_turbo_auth_token",
            Some("refresh_token_123"),
            Some(current_time + 3600),
        );
        setup_turbo_config_file(&turbo_config_dir, "legacy_config_token");
        setup_auth_file(
            &vercel_config_dir,
            "legacy_auth_token",
            Some("refresh_token_456"),
            Some(current_time + 3600),
        );

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let token = get_token_with_refresh().await.unwrap().unwrap();

        assert_eq!(token.expose(), "vca_turbo_auth_token");
        assert!(token.is_saved_vercel());

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[tokio::test]
    async fn test_get_token_with_refresh_falls_back_to_legacy_config() {
        let _lock = ENV_LOCK.lock().await;
        let vercel_config_dir = create_mock_vercel_config_dir();
        let turbo_config_dir = create_mock_turbo_config_dir();

        setup_turbo_config_file(&turbo_config_dir, "legacy_config_token");

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let token = get_token_with_refresh().await.unwrap().unwrap();

        assert_eq!(token.expose(), "legacy_config_token");
        assert!(!token.is_saved_vercel());

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[tokio::test]
    async fn test_get_token_with_refresh_does_not_resurrect_legacy_after_turbo_logout() {
        let _lock = ENV_LOCK.lock().await;
        let vercel_config_dir = create_mock_vercel_config_dir();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let current_time = current_unix_time_secs();

        let turbo_auth_path = turbo_token_paths(&turbo_config_dir)
            .turbo_auth_path()
            .expect("a Turbo config dir holds the auth file")
            .to_owned();
        turbo_auth_path.ensure_dir().unwrap();
        turbo_auth_path.create_with_contents("{}").unwrap();
        setup_auth_file(
            &vercel_config_dir,
            "legacy_auth_token",
            Some("refresh_token_456"),
            Some(current_time + 3600),
        );

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let token = get_token_with_refresh().await.unwrap();
        assert!(token.is_none());

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[test]
    fn test_read_auth_file_state_distinguishes_logout_from_malformed_and_empty() {
        let dir = create_mock_turbo_config_dir();
        let auth_path = dir.join_component("auth.json");

        assert!(matches!(
            read_auth_file_state(&auth_path).unwrap(),
            AuthFileState::AbsentOrInvalid
        ));

        auth_path.create_with_contents("").unwrap();
        assert!(matches!(
            read_auth_file_state(&auth_path).unwrap(),
            AuthFileState::AbsentOrInvalid
        ));

        auth_path.create_with_contents("{not-json").unwrap();
        assert!(matches!(
            read_auth_file_state(&auth_path).unwrap(),
            AuthFileState::AbsentOrInvalid
        ));

        auth_path.create_with_contents("{}").unwrap();
        assert!(matches!(
            read_auth_file_state(&auth_path).unwrap(),
            AuthFileState::LoggedOut
        ));

        auth_path
            .create_with_contents(r#"{"token":"turbo-token"}"#)
            .unwrap();
        assert!(matches!(
            read_auth_file_state(&auth_path).unwrap(),
            AuthFileState::Tokens(tokens)
                if tokens.token.as_ref().map(Credential::expose) == Some("turbo-token")
        ));
    }

    #[test]
    fn test_load_auth_tokens_backfills_matching_legacy_metadata() {
        let _lock = ENV_LOCK.blocking_lock();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();
        let current_time = current_unix_time_secs();

        setup_turbo_auth_file(&turbo_config_dir, "shared-token", None, None);
        setup_auth_file(
            &vercel_config_dir,
            "shared-token",
            Some("refresh_token_456"),
            Some(current_time + 3600),
        );

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let paths = turbo_token_paths(&turbo_config_dir);
        let auth_tokens = load_auth_tokens(&paths).unwrap();

        assert_eq!(
            auth_tokens.token.as_ref().map(|token| token.expose()),
            Some("shared-token")
        );
        assert_eq!(
            auth_tokens
                .refresh_token
                .as_ref()
                .map(|token| token.expose()),
            Some("refresh_token_456")
        );
        assert_eq!(auth_tokens.expires_at, Some(current_time + 3600));

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[test]
    fn test_load_auth_tokens_ignores_mismatched_legacy_metadata() {
        let _lock = ENV_LOCK.blocking_lock();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();
        let current_time = current_unix_time_secs();

        setup_turbo_auth_file(&turbo_config_dir, "turbo-token", None, None);
        setup_auth_file(
            &vercel_config_dir,
            "other-token",
            Some("refresh_token_456"),
            Some(current_time + 3600),
        );

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let paths = turbo_token_paths(&turbo_config_dir);
        let auth_tokens = load_auth_tokens(&paths).unwrap();

        assert_eq!(
            auth_tokens.token.as_ref().map(|token| token.expose()),
            Some("turbo-token")
        );
        assert!(auth_tokens.refresh_token.is_none());
        assert!(auth_tokens.expires_at.is_none());

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[tokio::test]
    async fn test_recover_token_after_forbidden_ignores_untracked_token() {
        let _lock = ENV_LOCK.lock().await;
        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();
        let current_time = current_unix_time_secs();

        setup_turbo_auth_file(
            &turbo_config_dir,
            "stored-token",
            Some("refresh_token_123"),
            Some(current_time + 3600),
        );

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let generic = Credential::generic("stored-token".into());
        assert!(
            recover_token_after_forbidden(&generic)
                .await
                .unwrap()
                .is_none()
        );
        let recovered =
            recover_token_after_forbidden(&Credential::saved_vercel("other-token".into()))
                .await
                .unwrap();
        assert!(recovered.is_none());

        let unclassified = Credential::saved_vercel("stored-token".into());
        assert!(
            recover_token_after_forbidden(&unclassified)
                .await
                .unwrap()
                .is_none(),
            "recovery must trust the credential origin instead of rereading stored-token"
        );

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[tokio::test]
    async fn test_auth_credential_provider_delegates_recovery_and_errors() {
        use turborepo_api_client::CredentialProvider;

        let _lock = ENV_LOCK.lock().await;
        let provider = AuthCredentialProvider;

        let generic = Credential::generic("stored-token".into());
        assert!(
            provider
                .recover_after_forbidden(&generic)
                .await
                .unwrap()
                .is_none()
        );

        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();
        let current_time = current_unix_time_secs();
        setup_turbo_auth_file(
            &turbo_config_dir,
            "stored-token",
            Some("refresh_token_123"),
            Some(current_time + 3600),
        );
        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }
        let unclassified = Credential::saved_vercel("stored-token".into());
        assert!(
            provider
                .recover_after_forbidden(&unclassified)
                .await
                .unwrap()
                .is_none()
        );

        let broken_turbo_dir = create_mock_turbo_config_dir();
        let broken_auth_path = turbo_token_paths(&broken_turbo_dir)
            .turbo_auth_path()
            .unwrap()
            .to_owned();
        broken_auth_path.create_dir_all().unwrap();
        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", broken_turbo_dir.as_path());
        }
        let saved = Credential::saved_vercel("stored-token".into())
            .with_origin(CredentialOrigin::TurboAuthFile);
        let err = provider
            .recover_after_forbidden(&saved)
            .await
            .expect_err("unreadable auth.json directory must surface as an error");
        assert!(
            err.downcast_ref::<crate::Error>().is_some(),
            "provider must preserve turborepo_auth::Error: {err}"
        );

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[tokio::test]
    async fn test_auth_credential_provider_refreshes_saved_token_before_request() {
        use turborepo_api_client::CredentialProvider;

        let _lock = ENV_LOCK.lock().await;
        let provider = AuthCredentialProvider;

        let generic = Credential::generic("stored-token".into());
        assert!(provider.refresh_expired(&generic).await.unwrap().is_none());

        let turbo_config_dir = create_mock_turbo_config_dir();
        let vercel_config_dir = create_mock_vercel_config_dir();
        let current_time = current_unix_time_secs();
        setup_turbo_auth_file(
            &turbo_config_dir,
            "vca_fresh_token",
            Some("refresh_token_123"),
            Some(current_time + 3600),
        );
        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let saved = Credential::saved_vercel("vca_fresh_token".into())
            .with_origin(CredentialOrigin::TurboAuthFile);
        let refreshed = provider
            .refresh_expired(&saved)
            .await
            .unwrap()
            .expect("a saved Vercel session is refreshed before the first request");
        assert_eq!(refreshed.expose(), "vca_fresh_token");
        assert!(refreshed.is_saved_vercel());

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[tokio::test]
    async fn test_expired_token_with_refresh_token_is_refreshable() {
        // This focuses on the local gating logic. The HTTP refresh itself is
        // covered elsewhere.

        let vercel_config_dir = create_mock_vercel_config_dir();
        let current_time = current_unix_time_secs();

        // Setup expired vca_ token with refresh token
        let auth_path = setup_auth_file(
            &vercel_config_dir,
            "vca_expired_token_123",
            Some("refresh_token_456"),
            Some(current_time - 3600), // Expired 1 hour ago
        );

        // Read the auth tokens to verify the setup
        let auth_tokens = Token::from_auth_file(&auth_path).expect("Failed to read auth file");

        // Any expired token with a refresh token should be refreshable, even if
        // the access token itself is later corrupted.
        assert!(auth_tokens.is_expired());
        assert!(auth_tokens.refresh_token.is_some());
        assert!(can_refresh_token(&auth_tokens));
    }

    #[tokio::test]
    async fn test_non_vca_token_with_refresh_token_is_still_refreshable() {
        let vercel_config_dir = create_mock_vercel_config_dir();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let current_time = current_unix_time_secs();

        // Setup expired non-vca token with refresh token
        let auth_path = setup_auth_file(
            &vercel_config_dir,
            "legacy_token_123",
            Some("refresh_token_456"),
            Some(current_time - 3600), // Expired 1 hour ago
        );

        // Setup fallback turbo config token
        setup_turbo_config_file(&turbo_config_dir, "turbo_fallback_token");

        // Read the auth tokens to verify the setup
        let auth_tokens = Token::from_auth_file(&auth_path).expect("Failed to read auth file");

        // Recovery should use the refresh token rather than relying on the
        // current access-token prefix.
        assert!(auth_tokens.is_expired());
        assert!(
            !auth_tokens
                .token
                .as_ref()
                .unwrap()
                .expose()
                .starts_with("vca_")
        );
        assert!(auth_tokens.refresh_token.is_some());
        assert!(can_refresh_token(&auth_tokens));
    }

    #[tokio::test]
    async fn test_vca_token_without_refresh_token() {
        let vercel_config_dir = create_mock_vercel_config_dir();
        let turbo_config_dir = create_mock_turbo_config_dir();
        let current_time = current_unix_time_secs();

        // Setup expired vca_ token WITHOUT refresh token
        let auth_path = setup_auth_file(
            &vercel_config_dir,
            "vca_expired_token_123",
            None,                      // No refresh token
            Some(current_time - 3600), // Expired 1 hour ago
        );

        // Setup fallback turbo config token
        setup_turbo_config_file(&turbo_config_dir, "turbo_fallback_token");

        // Read the auth tokens to verify the setup
        let auth_tokens = Token::from_auth_file(&auth_path).expect("Failed to read auth file");

        // Verify the token is expired, has vca_ prefix, but no refresh token
        assert!(auth_tokens.is_expired());
        assert!(
            auth_tokens
                .token
                .as_ref()
                .unwrap()
                .expose()
                .starts_with("vca_")
        );
        assert!(auth_tokens.refresh_token.is_none());

        // Even vca_ tokens should fall back to turbo config if they don't have
        // a refresh token
    }

    #[tokio::test]
    async fn test_non_expired_vca_token() {
        let vercel_config_dir = create_mock_vercel_config_dir();
        let current_time = current_unix_time_secs();

        // Setup non-expired vca_ token
        let auth_path = setup_auth_file(
            &vercel_config_dir,
            "vca_valid_token_123",
            Some("refresh_token_456"),
            Some(current_time + 3600), // Expires 1 hour from now
        );

        // Read the auth tokens to verify the setup
        let auth_tokens = Token::from_auth_file(&auth_path).expect("Failed to read auth file");

        // Verify the token is NOT expired
        assert!(!auth_tokens.is_expired());
        assert!(
            auth_tokens
                .token
                .as_ref()
                .unwrap()
                .expose()
                .starts_with("vca_")
        );

        // Non-expired tokens should be returned as-is without any refresh
        // attempt
    }

    #[tokio::test]
    async fn test_non_expired_legacy_token() {
        let vercel_config_dir = create_mock_vercel_config_dir();
        let current_time = current_unix_time_secs();

        // Setup non-expired legacy token
        let auth_path = setup_auth_file(
            &vercel_config_dir,
            "legacy_token_123",
            Some("refresh_token_456"),
            Some(current_time + 3600), // Expires 1 hour from now
        );

        // Read the auth tokens to verify the setup
        let auth_tokens = Token::from_auth_file(&auth_path).expect("Failed to read auth file");

        // Verify the token is NOT expired
        assert!(!auth_tokens.is_expired());
        assert!(
            !auth_tokens
                .token
                .as_ref()
                .unwrap()
                .expose()
                .starts_with("vca_")
        );

        // Non-expired legacy tokens should be returned as-is
    }

    #[tokio::test]
    async fn test_refreshability_depends_on_refresh_token_not_access_token_prefix() {
        for token in ["vca_token", "legacy_token", "corrupted!!!", ""] {
            let auth_tokens = AuthTokens {
                token: Some(Credential::from(token.to_string())),
                refresh_token: Some(SecretString::new("refresh_token".to_string())),
                expires_at: Some(current_unix_time_secs() - 3600),
            };

            assert!(
                can_refresh_token(&auth_tokens),
                "Token '{token}' should be refreshable"
            );
        }

        let auth_tokens = AuthTokens {
            token: Some(Credential::from("vca_token".to_string())),
            refresh_token: None,
            expires_at: Some(current_unix_time_secs() - 3600),
        };

        assert!(!can_refresh_token(&auth_tokens));
    }

    #[test]
    fn test_suspicious_vercel_substring_skips_stored_config_token() {
        assert!(should_skip_existing_token_for_login(
            ExistingTokenSource::TurboConfig,
            false,
            "https://vercel.com.attacker.test"
        ));

        assert!(!should_skip_existing_token_for_login(
            ExistingTokenSource::TurboConfig,
            false,
            "https://cache.example.com"
        ));
    }

    #[test]
    fn test_has_vercel_dpop_login_in_dir() {
        let dir = create_mock_vercel_config_dir();
        let cli_dir = dir.join_component("com.vercel.cli");
        assert!(!has_vercel_dpop_login_in_dir(&cli_dir));

        std::fs::create_dir_all(&cli_dir).unwrap();
        assert!(!has_vercel_dpop_login_in_dir(&cli_dir));

        let config_path = cli_dir.join_component("config.json");
        config_path
            .create_with_contents(r#"{"dpopLogin": false}"#)
            .unwrap();
        assert!(!has_vercel_dpop_login_in_dir(&cli_dir));

        config_path
            .create_with_contents(r#"{"dpopLogin": true}"#)
            .unwrap();
        assert!(has_vercel_dpop_login_in_dir(&cli_dir));

        config_path.create_with_contents("{not-json").unwrap();
        assert!(!has_vercel_dpop_login_in_dir(&cli_dir));

        let credentials_path = cli_dir.join_component("credentials.json");
        credentials_path.create_with_contents("{}").unwrap();
        assert!(has_vercel_dpop_login_in_dir(&cli_dir));

        std::fs::remove_file(&config_path).unwrap();
        assert!(has_vercel_dpop_login_in_dir(&cli_dir));
    }
}
