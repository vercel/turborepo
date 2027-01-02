mod login;
mod logout;
mod sso;

use std::{future::Future, pin::Pin};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshMode {
    Runtime,
    Login,
}

impl RefreshMode {
    fn allows_legacy_fallback(self) -> bool {
        matches!(self, Self::Runtime)
    }

    fn allows_turbo_config_fallback(self) -> bool {
        matches!(self, Self::Runtime)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitialRefreshDecision {
    UseLoadedToken,
    NoToken,
    ExchangeLoadedLegacy { allow_fallback: bool },
    RefreshThenExchangeLegacy { allow_fallback: bool },
    ExchangeAnyLegacy { allow_fallback: bool },
}

fn decide_initial_token_refresh(
    loaded_token: Option<&Credential>,
    is_expired: bool,
    turbo_auth_logged_out: bool,
    mode: RefreshMode,
) -> InitialRefreshDecision {
    match loaded_token {
        Some(token) if !token.is_saved_vercel() => {
            if mode.allows_turbo_config_fallback() {
                InitialRefreshDecision::UseLoadedToken
            } else {
                InitialRefreshDecision::NoToken
            }
        }
        Some(token) if classify_existing_vercel_token(token) == ExistingTokenSource::LegacyAuth => {
            InitialRefreshDecision::ExchangeLoadedLegacy {
                allow_fallback: mode.allows_legacy_fallback(),
            }
        }
        Some(_) if is_expired => InitialRefreshDecision::RefreshThenExchangeLegacy {
            allow_fallback: mode.allows_legacy_fallback(),
        },
        Some(_) => InitialRefreshDecision::UseLoadedToken,
        None if turbo_auth_logged_out => InitialRefreshDecision::NoToken,
        None => InitialRefreshDecision::ExchangeAnyLegacy {
            allow_fallback: mode.allows_legacy_fallback(),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForbiddenRecoveryPlan {
    Refuse,
    ExchangeLegacy,
    RefreshStoredThenExchangeLegacy,
}

fn decide_forbidden_recovery(current_token: &Credential) -> ForbiddenRecoveryPlan {
    if !current_token.is_saved_vercel() {
        return ForbiddenRecoveryPlan::Refuse;
    }

    match classify_existing_vercel_token(current_token) {
        ExistingTokenSource::LegacyAuth => ForbiddenRecoveryPlan::ExchangeLegacy,
        ExistingTokenSource::TurboAuth | ExistingTokenSource::TurboConfig => {
            ForbiddenRecoveryPlan::RefreshStoredThenExchangeLegacy
        }
        ExistingTokenSource::Other => ForbiddenRecoveryPlan::Refuse,
    }
}

fn accept_refreshed_replacement(
    current_token: &Credential,
    candidate: Option<Credential>,
) -> Option<Credential> {
    candidate.filter(|refreshed| refreshed.expose() != current_token.expose())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExchangePreparation {
    NoStoredToken,
    RefreshBeforeExchange,
    ExchangeDirectly,
}

fn decide_exchange_preparation(
    has_stored_token: bool,
    has_refresh_token: bool,
    is_expired: bool,
    allow_token_fallback: bool,
) -> ExchangePreparation {
    if !has_stored_token {
        return ExchangePreparation::NoStoredToken;
    }
    if has_refresh_token && (is_expired || !allow_token_fallback) {
        ExchangePreparation::RefreshBeforeExchange
    } else {
        ExchangePreparation::ExchangeDirectly
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExchangeFailureDisposition {
    FallbackToUnexpiredToken,
    RefuseFallback,
}

fn decide_exchange_failure_disposition(
    allow_token_fallback: bool,
    exchange_source_is_expired: bool,
) -> ExchangeFailureDisposition {
    if allow_token_fallback && !exchange_source_is_expired {
        ExchangeFailureDisposition::FallbackToUnexpiredToken
    } else {
        ExchangeFailureDisposition::RefuseFallback
    }
}

trait TokenRefreshBackend: Sync {
    fn load_legacy_tokens(
        &self,
        expected_token: Option<&Credential>,
    ) -> Result<crate::AuthTokens, Error>;

    fn refresh_token<'a>(
        &'a self,
        auth_tokens: &'a crate::AuthTokens,
    ) -> Pin<Box<dyn Future<Output = Result<crate::AuthTokens, Error>> + Send + 'a>>;

    fn exchange_legacy_token<'a>(
        &'a self,
        auth_tokens: &'a crate::AuthTokens,
    ) -> Pin<Box<dyn Future<Output = Result<crate::AuthTokens, Error>> + Send + 'a>>;

    fn persist_turbo_tokens(
        &self,
        auth_tokens: &crate::AuthTokens,
        turbo_auth_path: &AbsoluteSystemPath,
    ) -> Result<(), Error>;
}

struct LiveTokenRefreshBackend;

impl TokenRefreshBackend for LiveTokenRefreshBackend {
    fn load_legacy_tokens(
        &self,
        expected_token: Option<&Credential>,
    ) -> Result<crate::AuthTokens, Error> {
        load_legacy_auth_tokens(expected_token)
    }

    fn refresh_token<'a>(
        &'a self,
        auth_tokens: &'a crate::AuthTokens,
    ) -> Pin<Box<dyn Future<Output = Result<crate::AuthTokens, Error>> + Send + 'a>> {
        Box::pin(auth_tokens.refresh_token())
    }

    fn exchange_legacy_token<'a>(
        &'a self,
        auth_tokens: &'a crate::AuthTokens,
    ) -> Pin<Box<dyn Future<Output = Result<crate::AuthTokens, Error>> + Send + 'a>> {
        Box::pin(auth_tokens.exchange_legacy_token())
    }

    fn persist_turbo_tokens(
        &self,
        auth_tokens: &crate::AuthTokens,
        turbo_auth_path: &AbsoluteSystemPath,
    ) -> Result<(), Error> {
        auth_tokens.write_to_config_file(turbo_auth_path)
    }
}

async fn exchange_legacy_auth_token_with(
    turbo_auth_path: &AbsoluteSystemPath,
    expected_token: Option<&Credential>,
    allow_legacy_token_fallback: bool,
    backend: &impl TokenRefreshBackend,
) -> Result<Option<Credential>, Error> {
    let legacy_auth_tokens = backend.load_legacy_tokens(expected_token)?;
    exchange_auth_tokens_with(
        &legacy_auth_tokens,
        turbo_auth_path,
        allow_legacy_token_fallback,
        "legacy Vercel auth token",
        backend,
    )
    .await
}

fn can_refresh_token(auth_tokens: &crate::AuthTokens) -> bool {
    auth_tokens.refresh_token.is_some()
}

async fn exchange_auth_tokens_with(
    auth_tokens: &crate::AuthTokens,
    turbo_auth_path: &AbsoluteSystemPath,
    allow_token_fallback: bool,
    source_label: &str,
    backend: &impl TokenRefreshBackend,
) -> Result<Option<Credential>, Error> {
    let preparation = decide_exchange_preparation(
        auth_tokens.token.is_some(),
        can_refresh_token(auth_tokens),
        auth_tokens.is_expired(),
        allow_token_fallback,
    );
    let Some(stored_token) = auth_tokens.token.clone() else {
        return Ok(None);
    };

    let mut refresh_error = None;
    let exchange_source = match preparation {
        ExchangePreparation::NoStoredToken => return Ok(None),
        ExchangePreparation::RefreshBeforeExchange => {
            match backend.refresh_token(auth_tokens).await {
                Ok(refreshed_tokens) => refreshed_tokens,
                Err(e) => {
                    refresh_error = Some(e);
                    auth_tokens.clone()
                }
            }
        }
        ExchangePreparation::ExchangeDirectly => auth_tokens.clone(),
    };

    match backend.exchange_legacy_token(&exchange_source).await {
        Ok(exchanged_tokens) => {
            if let Err(e) = backend.persist_turbo_tokens(&exchanged_tokens, turbo_auth_path) {
                warn!("Failed to write exchanged tokens to {turbo_auth_path}: {e}");
            }
            Ok(exchanged_tokens
                .token
                .map(|token| token.with_origin(CredentialOrigin::TurboAuthFile)))
        }
        Err(e) => {
            match decide_exchange_failure_disposition(
                allow_token_fallback,
                exchange_source.is_expired(),
            ) {
                ExchangeFailureDisposition::FallbackToUnexpiredToken => {
                    if let Some(refresh_error) = refresh_error {
                        warn!(
                            "Failed to refresh or exchange {source_label}, using stored token \
                             directly: refresh error: {refresh_error}; exchange error: {e}"
                        );
                    } else {
                        warn!(
                            "Failed to exchange {source_label}, using stored token directly: {e}"
                        );
                    }
                    Ok(exchange_source.token.or(Some(stored_token)))
                }
                ExchangeFailureDisposition::RefuseFallback => {
                    if allow_token_fallback {
                        if let Some(refresh_error) = refresh_error {
                            warn!(
                                "Failed to refresh or exchange {source_label}, using stored token \
                                 directly: refresh error: {refresh_error}; exchange error: {e}"
                            );
                        } else {
                            warn!(
                                "Failed to exchange {source_label}, using stored token directly: \
                                 {e}"
                            );
                        }
                    } else if let Some(refresh_error) = refresh_error {
                        warn!(
                            "Failed to refresh or exchange {source_label} after a forbidden \
                             response: refresh error: {refresh_error}; exchange error: {e}. Run \
                             `turbo login` to create a new local session."
                        );
                    } else {
                        warn!(
                            "Failed to exchange {source_label} after a forbidden response: {e}. \
                             Run `turbo login` to create a new local session."
                        );
                    }
                    Ok(None)
                }
            }
        }
    }
}

async fn refresh_and_persist_turbo_token_with(
    auth_tokens: &crate::AuthTokens,
    turbo_auth_path: &AbsoluteSystemPath,
    backend: &impl TokenRefreshBackend,
) -> Option<Credential> {
    if !can_refresh_token(auth_tokens) {
        return None;
    }

    match backend.refresh_token(auth_tokens).await {
        Ok(new_tokens) => {
            if let Err(e) = backend.persist_turbo_tokens(&new_tokens, turbo_auth_path) {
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

async fn get_token_with_refresh_from_loaded(
    turbo_auth_path: &AbsoluteSystemPath,
    auth_tokens: &crate::AuthTokens,
    turbo_auth_logged_out: bool,
    mode: RefreshMode,
    backend: &impl TokenRefreshBackend,
) -> Result<Option<Credential>, Error> {
    match decide_initial_token_refresh(
        auth_tokens.token.as_ref(),
        auth_tokens.is_expired(),
        turbo_auth_logged_out,
        mode,
    ) {
        InitialRefreshDecision::UseLoadedToken => Ok(auth_tokens.token.clone()),
        InitialRefreshDecision::NoToken => Ok(None),
        InitialRefreshDecision::ExchangeLoadedLegacy { allow_fallback } => {
            exchange_legacy_auth_token_with(
                turbo_auth_path,
                auth_tokens.token.as_ref(),
                allow_fallback,
                backend,
            )
            .await
        }
        InitialRefreshDecision::RefreshThenExchangeLegacy { allow_fallback } => {
            if let Some(refreshed_token) =
                refresh_and_persist_turbo_token_with(auth_tokens, turbo_auth_path, backend).await
            {
                return Ok(Some(refreshed_token));
            }
            exchange_legacy_auth_token_with(
                turbo_auth_path,
                auth_tokens.token.as_ref(),
                allow_fallback,
                backend,
            )
            .await
        }
        InitialRefreshDecision::ExchangeAnyLegacy { allow_fallback } => {
            exchange_legacy_auth_token_with(turbo_auth_path, None, allow_fallback, backend).await
        }
    }
}

async fn get_token_with_refresh_inner(mode: RefreshMode) -> Result<Option<Credential>, Error> {
    let paths = AuthPaths::turbo_from_environment()?;
    let Some(turbo_auth_path) = paths.turbo_auth_path() else {
        return Ok(None);
    };
    let (auth_tokens, turbo_auth_logged_out) = load_auth_tokens_with_logout_state(&paths)?;

    get_token_with_refresh_from_loaded(
        turbo_auth_path,
        &auth_tokens,
        turbo_auth_logged_out,
        mode,
        &LiveTokenRefreshBackend,
    )
    .await
}

/// Attempts to get a valid token with automatic refresh if expired.
pub async fn get_token_with_refresh() -> Result<Option<Credential>, Error> {
    get_token_with_refresh_inner(RefreshMode::Runtime).await
}

/// Login prefers upgrading legacy Vercel auth tokens into dedicated OAuth
/// sessions. If that upgrade fails, callers should fall through to a fresh
/// login instead of silently reusing the old token.
pub async fn get_token_with_refresh_for_login() -> Result<Option<Credential>, Error> {
    get_token_with_refresh_inner(RefreshMode::Login).await
}

async fn recover_token_after_forbidden_with<LoadStored>(
    turbo_auth_path: &AbsoluteSystemPath,
    current_token: &Credential,
    load_stored: LoadStored,
    backend: &impl TokenRefreshBackend,
) -> Result<Option<Credential>, Error>
where
    LoadStored: FnOnce() -> Result<crate::AuthTokens, Error>,
{
    match decide_forbidden_recovery(current_token) {
        ForbiddenRecoveryPlan::Refuse => Ok(None),
        ForbiddenRecoveryPlan::ExchangeLegacy => {
            exchange_legacy_auth_token_with(turbo_auth_path, Some(current_token), false, backend)
                .await
        }
        ForbiddenRecoveryPlan::RefreshStoredThenExchangeLegacy => {
            let auth_tokens = load_stored()?;
            if auth_tokens.token.as_ref() != Some(current_token) {
                return Ok(None);
            }

            let refreshed =
                refresh_and_persist_turbo_token_with(&auth_tokens, turbo_auth_path, backend).await;
            if let Some(refreshed_token) = accept_refreshed_replacement(current_token, refreshed) {
                return Ok(Some(refreshed_token));
            }

            exchange_legacy_auth_token_with(turbo_auth_path, Some(current_token), false, backend)
                .await
        }
    }
}

/// Attempts to recover a replacement token after the current token was rejected
/// by the server. Unlike `get_token_with_refresh`, this never falls back to the
/// same stored token.
pub async fn recover_token_after_forbidden(
    current_token: &Credential,
) -> Result<Option<Credential>, Error> {
    if decide_forbidden_recovery(current_token) == ForbiddenRecoveryPlan::Refuse {
        return Ok(None);
    }
    let paths = AuthPaths::turbo_from_environment()?;
    let Some(turbo_auth_path) = paths.turbo_auth_path() else {
        return Ok(None);
    };

    recover_token_after_forbidden_with(
        turbo_auth_path,
        current_token,
        || load_auth_tokens(&paths),
        &LiveTokenRefreshBackend,
    )
    .await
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
        AuthCredentialProvider, AuthFileState, ExchangeFailureDisposition, ExchangePreparation,
        ExistingTokenSource, ForbiddenRecoveryPlan, InitialRefreshDecision, RefreshMode,
        TokenRefreshBackend, accept_refreshed_replacement, can_refresh_token,
        classify_existing_vercel_token, decide_exchange_failure_disposition,
        decide_exchange_preparation, decide_forbidden_recovery, decide_initial_token_refresh,
        get_token_with_refresh, get_token_with_refresh_from_loaded, has_vercel_dpop_login_in_dir,
        load_auth_tokens, load_legacy_auth_tokens, read_auth_file_state,
        recover_token_after_forbidden, recover_token_after_forbidden_with,
        should_skip_existing_token_for_login,
    };
    use crate::{AuthDirs, AuthPaths, AuthTokens, current_unix_time_secs};

    /// Held by every test of this crate that sets the config directory
    /// variables: the tests of one binary run as threads of one process.
    pub(super) static ENV_LOCK: Mutex<()> = Mutex::const_new(());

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

    #[test]
    fn test_refreshability_depends_on_refresh_token_not_access_token_prefix() {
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
    fn initial_refresh_decision_table_covers_all_token_states_and_modes() {
        let generic = Credential::generic("generic-tok".into())
            .with_origin(CredentialOrigin::TurboConfigFile);
        let turbo_auth = Credential::saved_vercel("turbo-auth-tok".into())
            .with_origin(CredentialOrigin::TurboAuthFile);
        let turbo_config = Credential::saved_vercel("turbo-config-tok".into())
            .with_origin(CredentialOrigin::TurboConfigFile);
        let legacy = Credential::saved_vercel("legacy-tok".into())
            .with_origin(CredentialOrigin::LegacyVercelAuthFile);
        let saved_other = Credential::saved_vercel("other-tok".into());

        for mode in [RefreshMode::Runtime, RefreshMode::Login] {
            let allow_fallback = matches!(mode, RefreshMode::Runtime);

            for is_expired in [false, true] {
                for logged_out in [false, true] {
                    assert_eq!(
                        decide_initial_token_refresh(Some(&generic), is_expired, logged_out, mode),
                        if allow_fallback {
                            InitialRefreshDecision::UseLoadedToken
                        } else {
                            InitialRefreshDecision::NoToken
                        }
                    );

                    assert_eq!(
                        decide_initial_token_refresh(Some(&legacy), is_expired, logged_out, mode),
                        InitialRefreshDecision::ExchangeLoadedLegacy { allow_fallback }
                    );

                    for saved in [&turbo_auth, &turbo_config, &saved_other] {
                        assert_eq!(
                            decide_initial_token_refresh(Some(saved), is_expired, logged_out, mode),
                            if is_expired {
                                InitialRefreshDecision::RefreshThenExchangeLegacy { allow_fallback }
                            } else {
                                InitialRefreshDecision::UseLoadedToken
                            }
                        );
                    }

                    assert_eq!(
                        decide_initial_token_refresh(None, is_expired, logged_out, mode),
                        if logged_out {
                            InitialRefreshDecision::NoToken
                        } else {
                            InitialRefreshDecision::ExchangeAnyLegacy { allow_fallback }
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn forbidden_recovery_and_exchange_decision_tables_enforce_refusal_and_fallback_rules() {
        let generic_legacy =
            Credential::generic("tok".into()).with_origin(CredentialOrigin::LegacyVercelAuthFile);
        let saved_other = Credential::saved_vercel("tok".into());
        let saved_legacy = Credential::saved_vercel("tok".into())
            .with_origin(CredentialOrigin::LegacyVercelAuthFile);
        let saved_turbo_auth =
            Credential::saved_vercel("tok".into()).with_origin(CredentialOrigin::TurboAuthFile);
        let saved_turbo_config =
            Credential::saved_vercel("tok".into()).with_origin(CredentialOrigin::TurboConfigFile);

        assert_eq!(
            decide_forbidden_recovery(&generic_legacy),
            ForbiddenRecoveryPlan::Refuse
        );
        assert_eq!(
            decide_forbidden_recovery(&saved_other),
            ForbiddenRecoveryPlan::Refuse
        );
        assert_eq!(
            decide_forbidden_recovery(&saved_legacy),
            ForbiddenRecoveryPlan::ExchangeLegacy
        );
        assert_eq!(
            decide_forbidden_recovery(&saved_turbo_auth),
            ForbiddenRecoveryPlan::RefreshStoredThenExchangeLegacy
        );
        assert_eq!(
            decide_forbidden_recovery(&saved_turbo_config),
            ForbiddenRecoveryPlan::RefreshStoredThenExchangeLegacy
        );

        let current =
            Credential::saved_vercel("old".into()).with_origin(CredentialOrigin::TurboAuthFile);
        assert!(accept_refreshed_replacement(&current, None).is_none());
        assert!(
            accept_refreshed_replacement(
                &current,
                Some(
                    Credential::saved_vercel("old".into())
                        .with_origin(CredentialOrigin::TurboAuthFile)
                )
            )
            .is_none()
        );
        let replacement = accept_refreshed_replacement(
            &current,
            Some(
                Credential::saved_vercel("new".into()).with_origin(CredentialOrigin::TurboAuthFile),
            ),
        )
        .expect("different token accepted");
        assert_eq!(replacement.expose(), "new");

        for has_stored_token in [false, true] {
            for has_refresh_token in [false, true] {
                for is_expired in [false, true] {
                    for allow_token_fallback in [false, true] {
                        let expected = if !has_stored_token {
                            ExchangePreparation::NoStoredToken
                        } else if has_refresh_token && (is_expired || !allow_token_fallback) {
                            ExchangePreparation::RefreshBeforeExchange
                        } else {
                            ExchangePreparation::ExchangeDirectly
                        };
                        assert_eq!(
                            decide_exchange_preparation(
                                has_stored_token,
                                has_refresh_token,
                                is_expired,
                                allow_token_fallback,
                            ),
                            expected
                        );
                    }
                }
            }
        }

        for allow_token_fallback in [false, true] {
            for exchange_source_is_expired in [false, true] {
                let expected = if allow_token_fallback && !exchange_source_is_expired {
                    ExchangeFailureDisposition::FallbackToUnexpiredToken
                } else {
                    ExchangeFailureDisposition::RefuseFallback
                };
                assert_eq!(
                    decide_exchange_failure_disposition(
                        allow_token_fallback,
                        exchange_source_is_expired,
                    ),
                    expected
                );
            }
        }
    }

    struct ScriptedRefreshBackend {
        legacy_tokens: std::sync::Mutex<Result<AuthTokens, String>>,
        refresh_responses: std::sync::Mutex<std::collections::VecDeque<Result<AuthTokens, String>>>,
        exchange_responses:
            std::sync::Mutex<std::collections::VecDeque<Result<AuthTokens, String>>>,
        persisted_tokens: std::sync::Mutex<Vec<String>>,
        refresh_calls: std::sync::atomic::AtomicUsize,
        exchange_calls: std::sync::atomic::AtomicUsize,
        legacy_loads: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedRefreshBackend {
        fn new(
            legacy_tokens: AuthTokens,
            refresh_responses: Vec<Result<AuthTokens, String>>,
            exchange_responses: Vec<Result<AuthTokens, String>>,
        ) -> Self {
            Self {
                legacy_tokens: std::sync::Mutex::new(Ok(legacy_tokens)),
                refresh_responses: std::sync::Mutex::new(refresh_responses.into()),
                exchange_responses: std::sync::Mutex::new(exchange_responses.into()),
                persisted_tokens: std::sync::Mutex::new(Vec::new()),
                refresh_calls: std::sync::atomic::AtomicUsize::new(0),
                exchange_calls: std::sync::atomic::AtomicUsize::new(0),
                legacy_loads: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn persisted(&self) -> Vec<String> {
            self.persisted_tokens.lock().unwrap().clone()
        }
    }

    impl TokenRefreshBackend for ScriptedRefreshBackend {
        fn load_legacy_tokens(
            &self,
            expected_token: Option<&Credential>,
        ) -> Result<AuthTokens, crate::Error> {
            self.legacy_loads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let loaded = self
                .legacy_tokens
                .lock()
                .unwrap()
                .clone()
                .map_err(|message| crate::Error::DeviceAuthorizationFailed { message })?;
            if let Some(expected) = expected_token
                && loaded.token.as_ref() != Some(expected)
            {
                return Ok(AuthTokens::default());
            }
            Ok(loaded)
        }

        fn refresh_token<'a>(
            &'a self,
            _auth_tokens: &'a AuthTokens,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<AuthTokens, crate::Error>> + Send + 'a>,
        > {
            self.refresh_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let next = self
                .refresh_responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("unexpected refresh".to_string()));
            Box::pin(async move {
                next.map_err(|message| crate::Error::DeviceAuthorizationFailed { message })
            })
        }

        fn exchange_legacy_token<'a>(
            &'a self,
            _auth_tokens: &'a AuthTokens,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<AuthTokens, crate::Error>> + Send + 'a>,
        > {
            self.exchange_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let next = self
                .exchange_responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("unexpected exchange".to_string()));
            Box::pin(async move {
                next.map_err(|message| crate::Error::DeviceAuthorizationFailed { message })
            })
        }

        fn persist_turbo_tokens(
            &self,
            auth_tokens: &AuthTokens,
            _turbo_auth_path: &AbsoluteSystemPath,
        ) -> Result<(), crate::Error> {
            if let Some(token) = &auth_tokens.token {
                self.persisted_tokens
                    .lock()
                    .unwrap()
                    .push(token.expose().to_string());
            }
            Ok(())
        }
    }

    fn saved_auth_tokens(
        token: &str,
        origin: CredentialOrigin,
        refresh_token: Option<&str>,
        expires_at: Option<u64>,
    ) -> AuthTokens {
        AuthTokens {
            token: Some(Credential::saved_vercel(token.into()).with_origin(origin)),
            refresh_token: refresh_token.map(|s| SecretString::new(s.to_string())),
            expires_at,
        }
    }

    fn synthetic_turbo_auth_path() -> AbsoluteSystemPathBuf {
        AbsoluteSystemPathBuf::try_from(std::env::temp_dir())
            .expect("temp dir is absolute")
            .join_component("synthetic-turbo-auth.json")
    }

    #[tokio::test]
    async fn synthetic_refresh_persists_fresh_token_and_enforces_mode_fallback_rules() {
        let now = current_unix_time_secs();
        let turbo_auth_path = synthetic_turbo_auth_path();

        // Expired TurboAuth token refreshes once, persists, and skips legacy exchange.
        let expired_turbo = saved_auth_tokens(
            "vca_expired",
            CredentialOrigin::TurboAuthFile,
            Some("rt_1"),
            Some(now - 60),
        );
        let refreshed = saved_auth_tokens(
            "vca_refreshed",
            CredentialOrigin::TurboAuthFile,
            Some("rt_2"),
            Some(now + 3600),
        );
        let backend =
            ScriptedRefreshBackend::new(AuthTokens::default(), vec![Ok(refreshed)], vec![]);
        let selected = get_token_with_refresh_from_loaded(
            &turbo_auth_path,
            &expired_turbo,
            false,
            RefreshMode::Runtime,
            &backend,
        )
        .await
        .unwrap()
        .expect("refreshed token returned");
        assert_eq!(selected.expose(), "vca_refreshed");
        assert_eq!(selected.origin(), CredentialOrigin::TurboAuthFile);
        assert_eq!(backend.persisted(), vec!["vca_refreshed"]);
        assert_eq!(
            backend
                .refresh_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            backend
                .legacy_loads
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        // Unexpired legacy token when exchange fails: Runtime falls back, Login
        // refuses.
        let legacy_unexpired = saved_auth_tokens(
            "legacy_valid",
            CredentialOrigin::LegacyVercelAuthFile,
            None,
            Some(now + 3600),
        );
        let runtime_backend = ScriptedRefreshBackend::new(
            legacy_unexpired.clone(),
            vec![],
            vec![Err("exchange failed".to_string())],
        );
        let fallback = get_token_with_refresh_from_loaded(
            &turbo_auth_path,
            &legacy_unexpired,
            false,
            RefreshMode::Runtime,
            &runtime_backend,
        )
        .await
        .unwrap()
        .expect("runtime falls back to unexpired legacy token");
        assert_eq!(fallback.expose(), "legacy_valid");

        let login_backend = ScriptedRefreshBackend::new(
            legacy_unexpired.clone(),
            vec![],
            vec![Err("exchange failed".to_string())],
        );
        let refused = get_token_with_refresh_from_loaded(
            &turbo_auth_path,
            &legacy_unexpired,
            false,
            RefreshMode::Login,
            &login_backend,
        )
        .await
        .unwrap();
        assert!(refused.is_none());

        // Expired legacy token when both refresh and exchange fail: Runtime also
        // refuses.
        let legacy_expired = saved_auth_tokens(
            "legacy_expired",
            CredentialOrigin::LegacyVercelAuthFile,
            Some("rt_legacy"),
            Some(now - 60),
        );
        let expired_backend = ScriptedRefreshBackend::new(
            legacy_expired.clone(),
            vec![Err("refresh failed".to_string())],
            vec![Err("exchange failed".to_string())],
        );
        let expired_result = get_token_with_refresh_from_loaded(
            &turbo_auth_path,
            &legacy_expired,
            false,
            RefreshMode::Runtime,
            &expired_backend,
        )
        .await
        .unwrap();
        assert!(expired_result.is_none());
        assert_eq!(
            expired_backend
                .refresh_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            expired_backend
                .exchange_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn synthetic_forbidden_recovery_enforces_staleness_and_retry_refusal() {
        let now = current_unix_time_secs();
        let turbo_auth_path = synthetic_turbo_auth_path();

        let current = Credential::saved_vercel("vca_rejected".into())
            .with_origin(CredentialOrigin::TurboAuthFile);

        // Stale stored token on disk: refuse without calling refresh or exchange.
        let newer_on_disk = saved_auth_tokens(
            "vca_newer_on_disk",
            CredentialOrigin::TurboAuthFile,
            Some("rt_new"),
            Some(now + 3600),
        );
        let stale_backend = ScriptedRefreshBackend::new(AuthTokens::default(), vec![], vec![]);
        let stale_result = recover_token_after_forbidden_with(
            &turbo_auth_path,
            &current,
            || Ok(newer_on_disk),
            &stale_backend,
        )
        .await
        .unwrap();
        assert!(stale_result.is_none());
        assert_eq!(
            stale_backend
                .refresh_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            stale_backend
                .exchange_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        // Provider returning the identical token is refused and falls through to
        // legacy exchange with fallback disabled.
        let stored_same = saved_auth_tokens(
            "vca_rejected",
            CredentialOrigin::TurboAuthFile,
            Some("rt_1"),
            Some(now + 3600),
        );
        let legacy_matching = saved_auth_tokens(
            "vca_rejected",
            CredentialOrigin::LegacyVercelAuthFile,
            None,
            Some(now + 3600),
        );
        let same_token_backend = ScriptedRefreshBackend::new(
            legacy_matching,
            vec![Ok(stored_same.clone())],
            vec![Err("exchange refused".to_string())],
        );
        let refused = recover_token_after_forbidden_with(
            &turbo_auth_path,
            &current,
            || Ok(stored_same.clone()),
            &same_token_backend,
        )
        .await
        .unwrap();
        assert!(refused.is_none());
        assert_eq!(
            same_token_backend
                .refresh_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            same_token_backend
                .exchange_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        // Rejected unexpired legacy token refreshes before exchange because fallback is
        // disabled.
        let legacy_rejected = Credential::saved_vercel("legacy_rejected".into())
            .with_origin(CredentialOrigin::LegacyVercelAuthFile);
        let legacy_stored = saved_auth_tokens(
            "legacy_rejected",
            CredentialOrigin::LegacyVercelAuthFile,
            Some("rt_legacy"),
            Some(now + 3600),
        );
        let legacy_refreshed = saved_auth_tokens(
            "legacy_refreshed",
            CredentialOrigin::LegacyVercelAuthFile,
            Some("rt_legacy_2"),
            Some(now + 3600),
        );
        let exchanged = saved_auth_tokens(
            "vca_exchanged",
            CredentialOrigin::TurboAuthFile,
            Some("rt_turbo"),
            Some(now + 3600),
        );
        let legacy_backend = ScriptedRefreshBackend::new(
            legacy_stored,
            vec![Ok(legacy_refreshed)],
            vec![Ok(exchanged)],
        );
        let recovered = recover_token_after_forbidden_with(
            &turbo_auth_path,
            &legacy_rejected,
            || unreachable!("legacy recovery does not load turbo auth file"),
            &legacy_backend,
        )
        .await
        .unwrap()
        .expect("exchanged replacement returned");
        assert_eq!(recovered.expose(), "vca_exchanged");
        assert_eq!(recovered.origin(), CredentialOrigin::TurboAuthFile);
        assert_eq!(legacy_backend.persisted(), vec!["vca_exchanged"]);
        assert_eq!(
            legacy_backend
                .refresh_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            legacy_backend
                .exchange_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn api_session_with_synthetic_auth_backend_coalesces_recovery_and_survives_cancellation()
    {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use tokio::sync::{Barrier, oneshot};
        use turborepo_api_client::{
            ApiSession, Attempt, CredentialProvider, CredentialRecoveryFuture, SessionOutcome,
        };

        struct GatedRefreshBackend {
            refresh_calls: AtomicUsize,
            gate: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
            now: u64,
        }

        impl TokenRefreshBackend for GatedRefreshBackend {
            fn load_legacy_tokens(
                &self,
                _expected_token: Option<&Credential>,
            ) -> Result<AuthTokens, crate::Error> {
                Ok(AuthTokens::default())
            }

            fn refresh_token<'a>(
                &'a self,
                _auth_tokens: &'a AuthTokens,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<AuthTokens, crate::Error>> + Send + 'a>,
            > {
                let call = self.refresh_calls.fetch_add(1, Ordering::SeqCst);
                let gate = self.gate.lock().unwrap().take();
                let now = self.now;
                Box::pin(async move {
                    if call == 0
                        && let Some((started, hold)) = gate
                    {
                        let _ = started.send(());
                        let _ = hold.await;
                        return Ok(saved_auth_tokens(
                            "vca_cancelled",
                            CredentialOrigin::TurboAuthFile,
                            Some("rt_cancelled"),
                            Some(now + 3600),
                        ));
                    }
                    Ok(saved_auth_tokens(
                        "vca_recovered",
                        CredentialOrigin::TurboAuthFile,
                        Some("rt_next"),
                        Some(now + 3600),
                    ))
                })
            }

            fn exchange_legacy_token<'a>(
                &'a self,
                _auth_tokens: &'a AuthTokens,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<AuthTokens, crate::Error>> + Send + 'a>,
            > {
                Box::pin(async { Ok(AuthTokens::default()) })
            }

            fn persist_turbo_tokens(
                &self,
                _auth_tokens: &AuthTokens,
                _turbo_auth_path: &AbsoluteSystemPath,
            ) -> Result<(), crate::Error> {
                Ok(())
            }
        }

        struct SyntheticAuthProvider {
            turbo_auth_path: AbsoluteSystemPathBuf,
            stored: AuthTokens,
            backend: Arc<GatedRefreshBackend>,
        }

        impl CredentialProvider for SyntheticAuthProvider {
            fn recover_after_forbidden<'a>(
                &'a self,
                rejected: &'a Credential,
            ) -> CredentialRecoveryFuture<'a> {
                Box::pin(async move {
                    recover_token_after_forbidden_with(
                        &self.turbo_auth_path,
                        rejected,
                        || Ok(self.stored.clone()),
                        self.backend.as_ref(),
                    )
                    .await
                    .map_err(|err| Box::new(err) as Box<dyn std::error::Error + Send + Sync>)
                })
            }
        }

        let now = current_unix_time_secs();
        let turbo_auth_path = synthetic_turbo_auth_path();
        let initial = Credential::saved_vercel("vca_initial".into())
            .with_origin(CredentialOrigin::TurboAuthFile);
        let stored = saved_auth_tokens(
            "vca_initial",
            CredentialOrigin::TurboAuthFile,
            Some("rt_initial"),
            Some(now + 3600),
        );

        let (started_tx, started_rx) = oneshot::channel();
        let (hold_tx, hold_rx) = oneshot::channel::<()>();
        let backend = Arc::new(GatedRefreshBackend {
            refresh_calls: AtomicUsize::new(0),
            gate: std::sync::Mutex::new(Some((started_tx, hold_rx))),
            now,
        });
        let session = ApiSession::from_token(
            initial.clone(),
            Arc::new(SyntheticAuthProvider {
                turbo_auth_path,
                stored,
                backend: backend.clone(),
            }),
        );

        // First caller starts recovery and is cancelled mid-refresh.
        let cancelled_session = session.clone();
        let cancelled_owner = tokio::spawn(async move {
            cancelled_session
                .recover_with_guard(&initial, || true, || {})
                .await
        });
        started_rx.await.expect("first owner entered refresh");

        // Concurrent waiters reject on the initial token and wait on ownership.
        const WAITERS: usize = 4;
        let barrier = Arc::new(Barrier::new(WAITERS));
        let waiters: Vec<_> = (0..WAITERS)
            .map(|_| {
                let session = session.clone();
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    session
                        .run(move |auth| {
                            let barrier = barrier.clone();
                            async move {
                                if auth.token.expose() == "vca_initial" {
                                    barrier.wait().await;
                                    Attempt::Rejected("403")
                                } else {
                                    Attempt::Done(auth.token.expose().to_string())
                                }
                            }
                        })
                        .await
                })
            })
            .collect();

        tokio::task::yield_now().await;
        cancelled_owner.abort();
        let _ = cancelled_owner.await;
        drop(hold_tx);

        for waiter in waiters {
            let outcome = waiter.await.expect("waiter finished");
            assert!(matches!(outcome, SessionOutcome::Recovered(tok) if tok == "vca_recovered"));
        }
        // One cancelled call + one shared recovery call for all 4 waiters.
        assert_eq!(backend.refresh_calls.load(Ordering::SeqCst), 2);
        assert_eq!(session.token().expose(), "vca_recovered");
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
