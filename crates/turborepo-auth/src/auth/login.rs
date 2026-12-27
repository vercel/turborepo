#![allow(clippy::disallowed_methods)]

use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    net::TcpListener,
    time::Duration,
};

pub(crate) use error::Error;
use tracing::warn;
use turborepo_api_client::{
    Attempt, CacheClient, Client, SessionOutcome, TokenClient, is_vercel_url,
};
use turborepo_secret::Credential;
use turborepo_style::{BOLD, ColorConfig, start_spinner};
use url::Url;

use crate::{
    LoginOptions, Token,
    auth::{
        ExistingTokenSource, classify_existing_vercel_token, ensure_non_vercel_redirect_allowed,
        ensure_trusted_vercel_api, generate_csrf_state, should_attempt_vercel_token_refresh,
        should_skip_existing_token_for_login,
    },
    device_flow::{self, TokenSet},
    error,
    ui::{self, RemoteCacheHint},
};

const DEFAULT_HOST_NAME: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 9789;
const LOGIN_REDIRECT_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) fn is_inactive_token_error(error: &Error) -> bool {
    matches!(
        error,
        Error::APIError(turborepo_api_client::Error::InvalidToken { message, .. })
            if message == "token is not active"
    )
}

pub(super) fn valid_token_callback(
    message: &str,
    color_config: &ColorConfig,
    hint: RemoteCacheHint,
) -> impl FnOnce(&str) {
    let message = message.to_string();
    let color_config = *color_config;
    move |user_email: &str| {
        turborepo_stdio::stdoutln!("{}", color_config.apply(BOLD.apply_to(message)));
        ui::print_cli_authorized(user_email, &color_config, hint);
    }
}

async fn reuse_existing_token<T, F>(
    token: Token,
    api_client: &T,
    linked_team_id: Option<&str>,
    linked_team_slug: Option<&str>,
    valid_message_fn: Option<F>,
) -> Result<Option<Token>, Error>
where
    T: Client + TokenClient + CacheClient,
    F: FnOnce(&str),
{
    match token.is_valid(api_client, Option::<fn(&str)>::None).await {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(err) if is_inactive_token_error(&err) => {
            warn!("Stored token is no longer active, proceeding with new login");
            return Ok(None);
        }
        Err(err) => return Err(err),
    }

    // A token can be active at the user level while no longer having access
    // to the linked team, most commonly when the team enforces SAML and the
    // session behind the token has expired. Reusing such a token would leave
    // the user stuck getting 403s from every team-scoped endpoint, so verify
    // team access before deciding the stored token is good.
    if linked_team_id.is_some() || linked_team_slug.is_some() {
        match token
            .has_cache_access(api_client, linked_team_id, linked_team_slug)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                warn!(
                    "Stored token no longer has access to the linked team, proceeding with new \
                     login"
                );
                return Ok(None);
            }
            Err(err) => return Err(err),
        }
    }

    if let Some(message_callback) = valid_message_fn {
        let user = token.user(api_client).await?;
        message_callback(&user.email);
    }

    Ok(Some(token))
}

async fn reuse_existing_token_with_recovery<T>(
    token: Token,
    api_client: &T,
    linked_team_id: Option<&str>,
    linked_team_slug: Option<&str>,
    valid_message: &str,
    color_config: &ColorConfig,
) -> Result<Option<Token>, Error>
where
    T: Client + TokenClient + CacheClient,
{
    let session = crate::auth::api_session_for_token(token.into_inner());
    let outcome = session
        .run(|auth| {
            let token = Token::existing_secret(auth.token);
            async move {
                match reuse_existing_token(
                    token,
                    api_client,
                    linked_team_id,
                    linked_team_slug,
                    Some(valid_token_callback(
                        valid_message,
                        color_config,
                        RemoteCacheHint::for_login(true, linked_team_id, linked_team_slug),
                    )),
                )
                .await
                {
                    Ok(Some(token)) => Attempt::Done(Some(token)),
                    Ok(None) => Attempt::Rejected(crate::auth::TokenAttemptError::Rejected),
                    Err(err) if err.is_auth_rejection() => {
                        Attempt::Rejected(crate::auth::TokenAttemptError::Rejected)
                    }
                    Err(err) => Attempt::Failed(crate::auth::TokenAttemptError::Error(err)),
                }
            }
        })
        .await;

    match outcome {
        SessionOutcome::Done(token) | SessionOutcome::Recovered(token) => Ok(token),
        SessionOutcome::Failed(crate::auth::TokenAttemptError::Error(err)) => Err(err),
        SessionOutcome::Failed(crate::auth::TokenAttemptError::Rejected)
        | SessionOutcome::Rejected(_) => Ok(None),
        SessionOutcome::RecoveryFailed { error, .. } => {
            Err(crate::auth::credential_recovery_error(error))
        }
    }
}

/// Login returns a `(Token, Option<TokenSet>)`. If a token is already present,
/// we do not overwrite it and instead log that we found an existing token.
///
/// First checks if an existing option has been passed in, then if the login is
/// to Vercel, checks if Turbo already has a token on disk.
///
/// For Vercel logins, uses the OAuth 2.0 Device Authorization Grant (RFC 8628).
/// For non-Vercel logins (self-hosted remote caches), opens a browser to the
/// server's token page and waits for a localhost redirect with the token.
///
/// The `TokenSet` is `Some` when login completed via the device authorization
/// flow (Vercel only). It's `None` for non-Vercel logins or when an existing
/// token was reused.
pub async fn login<T: Client + TokenClient + CacheClient>(
    options: &LoginOptions<'_, T>,
) -> Result<(Token, Option<TokenSet>), Error> {
    let LoginOptions {
        api_client,
        color_config,
        login_url: login_url_configuration,
        login_url_source,
        api_url_source,
        existing_token,
        force,
        sso_team: _,
        sso_login_callback_port,
        linked_team_id,
        linked_team_slug,
    } = *options;

    let is_vercel_login = is_vercel_url(login_url_configuration);
    let remote_cache_hint =
        RemoteCacheHint::for_login(is_vercel_login, linked_team_id, linked_team_slug);
    if is_vercel_login {
        ensure_trusted_vercel_api(api_client)?;
    }

    // Check if passed in token exists first.
    // For Vercel logins, --force is silently ignored.
    if !force || is_vercel_login {
        if let Some(token) = existing_token {
            let token_source = classify_existing_vercel_token(token);
            let skip_existing_token = should_skip_existing_token_for_login(
                token_source,
                is_vercel_login,
                login_url_configuration,
            );

            if is_vercel_login && should_attempt_vercel_token_refresh(token_source) {
                match crate::auth::get_token_with_refresh_for_login().await {
                    Ok(Some(token_secret)) => {
                        if classify_existing_vercel_token(&token_secret)
                            != ExistingTokenSource::LegacyAuth
                            && let Some(token) = reuse_existing_token_with_recovery(
                                Token::existing_secret(token_secret),
                                api_client,
                                linked_team_id,
                                linked_team_slug,
                                "Using existing Vercel login.",
                                color_config,
                            )
                            .await?
                        {
                            return Ok((token, None));
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!("Failed to load existing token, proceeding with new login: {e}");
                    }
                }
            } else if !skip_existing_token && token_source != ExistingTokenSource::LegacyAuth {
                let token = Token::existing_secret(token.clone());
                let reused_token = if is_vercel_login {
                    reuse_existing_token_with_recovery(
                        token,
                        api_client,
                        linked_team_id,
                        linked_team_slug,
                        "Using existing Vercel login.",
                        color_config,
                    )
                    .await?
                } else {
                    // Self-hosted remote caches aren't guaranteed to implement
                    // the caching-status endpoint, so skip the linked-team
                    // access check for non-Vercel logins.
                    reuse_existing_token(
                        token,
                        api_client,
                        None,
                        None,
                        Some(valid_token_callback(
                            "Using existing login.",
                            color_config,
                            remote_cache_hint,
                        )),
                    )
                    .await?
                };

                if let Some(token) = reused_token {
                    return Ok((token, None));
                }
            }
        } else if is_vercel_login {
            match crate::auth::get_token_with_refresh_for_login().await {
                Ok(Some(token_secret)) => {
                    if classify_existing_vercel_token(&token_secret)
                        != ExistingTokenSource::LegacyAuth
                        && let Some(token) = reuse_existing_token_with_recovery(
                            Token::existing_secret(token_secret),
                            api_client,
                            linked_team_id,
                            linked_team_slug,
                            "Using existing Vercel login.",
                            color_config,
                        )
                        .await?
                    {
                        return Ok((token, None));
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!("Failed to load existing token, proceeding with new login: {e}");
                }
            }
        }
    }

    if is_vercel_login {
        login_vercel_device_flow(
            api_client,
            color_config,
            login_url_configuration,
            remote_cache_hint,
        )
        .await
    } else {
        let port = sso_login_callback_port.unwrap_or(DEFAULT_PORT);
        login_redirect(
            api_client,
            color_config,
            login_url_configuration,
            login_url_source,
            api_url_source,
            port,
            remote_cache_hint,
        )
        .await
    }
}

/// Vercel login via OAuth 2.0 Device Authorization Grant (RFC 8628).
pub(super) async fn login_vercel_device_flow<T: Client>(
    api_client: &T,
    color_config: &ColorConfig,
    login_url: &str,
    remote_cache_hint: RemoteCacheHint,
) -> Result<(Token, Option<TokenSet>), Error> {
    let http_client = crate::build_auth_http_client()?;

    let metadata = device_flow::discover(&http_client, login_url).await?;
    let device_auth = device_flow::device_authorization_request(&http_client, &metadata).await?;

    let expires_at = crate::current_unix_time_secs() + device_auth.expires_in;

    let verification_url = device_auth
        .verification_uri_complete
        .as_deref()
        .unwrap_or(&device_auth.verification_uri);

    // RFC 8628 §3.3: the user code MUST be displayed so users can verify
    // it matches what the authorization server shows (anti-phishing).
    turborepo_stdio::stdoutln!(
        "\n  Visit {} and confirm code {}",
        color_config.apply(BOLD.apply_to(&device_auth.verification_uri)),
        color_config.apply(BOLD.apply_to(&device_auth.user_code))
    );

    if wait_for_browser_confirmation()? && webbrowser::open(verification_url).is_err() {
        warn!(
            "Failed to open browser. Please visit {} in your browser.",
            device_auth.verification_uri
        );
    }

    let spinner = start_spinner(color_config, "Waiting for authentication...");

    let token_set = device_flow::poll_for_token(
        &http_client,
        &metadata,
        &device_auth.device_code,
        device_auth.interval,
        expires_at,
    )
    .await?;

    spinner.finish_and_clear();

    let secret_token = Credential::saved_vercel(token_set.access_token.clone().into());

    let user_response = api_client
        .get_user(&secret_token)
        .await
        .map_err(Error::FailedToFetchUser)?;

    ui::print_cli_authorized(&user_response.user.email, color_config, remote_cache_hint);

    Ok((Token::New(secret_token), Some(token_set)))
}

fn wait_for_browser_confirmation() -> Result<bool, Error> {
    if cfg!(test) || !io::stdin().is_terminal() {
        return Ok(false);
    }

    turborepo_stdio::stdout!("  Press Enter to open the browser...");
    turborepo_stdio::stdout().flush().map_err(|source| {
        crate::error::Error::Io(turbopath::IoError::new(
            "wait_for_browser_confirmation",
            source,
        ))
    })?;

    let mut input = String::new();
    io::stdin().read_line(&mut input).map_err(|source| {
        crate::error::Error::Io(turbopath::IoError::new(
            "wait_for_browser_confirmation",
            source,
        ))
    })?;

    Ok(true)
}

/// Non-Vercel login via browser redirect to a localhost server.
/// Preserves the original login flow for self-hosted remote cache servers:
/// opens `{login_url}/turborepo/token?redirect_uri=http://127.0.0.1:{port}&state=...`,
/// waits for the server to redirect back with `?token=...&state=...`.
async fn login_redirect<T: Client>(
    api_client: &T,
    color_config: &ColorConfig,
    login_url_configuration: &str,
    login_url_source: Option<turborepo_types::ConfigurationSource>,
    api_url_source: Option<turborepo_types::ConfigurationSource>,
    port: u16,
    remote_cache_hint: RemoteCacheHint,
) -> Result<(Token, Option<TokenSet>), Error> {
    let mut login_url =
        Url::parse(login_url_configuration).map_err(|_| error::Error::LoginUrlCannotBeABase {
            value: login_url_configuration.to_string(),
        })?;

    ensure_non_vercel_redirect_allowed(&login_url, login_url_source, api_client, api_url_source)?;

    let listener = TcpListener::bind(format!("{DEFAULT_HOST_NAME}:{port}"))
        .map_err(error::Error::CallbackListenerFailed)?;
    let port = listener
        .local_addr()
        .map_err(error::Error::CallbackListenerFailed)?
        .port();
    let redirect_url = format!("http://{DEFAULT_HOST_NAME}:{port}");
    let state = generate_csrf_state();

    let mut success_url = login_url.clone();
    success_url
        .path_segments_mut()
        .map_err(|_| error::Error::LoginUrlCannotBeABase {
            value: login_url_configuration.to_string(),
        })?
        .extend(["turborepo", "success"]);

    login_url
        .path_segments_mut()
        .map_err(|_| error::Error::LoginUrlCannotBeABase {
            value: login_url_configuration.to_string(),
        })?
        .extend(["turborepo", "token"]);

    login_url
        .query_pairs_mut()
        .append_pair("redirect_uri", &redirect_url)
        .append_pair("state", &state);

    turborepo_stdio::stdoutln!(">>> Opening browser to {login_url}");
    let spinner = start_spinner(color_config, "Waiting for your authorization...");

    let url = login_url.as_str();
    if !cfg!(test) && webbrowser::open(url).is_err() {
        warn!("Failed to open browser. Please visit {url} in your browser.");
    }

    let success_redirect = success_url.to_string();
    let token_string = tokio::task::spawn_blocking(move || {
        wait_for_login_redirect(listener, &success_redirect, &state)
    })
    .await
    .map_err(|_| Error::CallbackTaskFailed)??;

    spinner.finish_and_clear();

    let secret_token = Credential::from(token_string.clone());

    let user_response = api_client
        .get_user(&secret_token)
        .await
        .map_err(Error::FailedToFetchUser)?;

    ui::print_cli_authorized(&user_response.user.email, color_config, remote_cache_hint);

    Ok((Token::new(token_string), None))
}

/// Accept HTTP requests on the listener until one carries a `token` query
/// parameter. Browsers may send preflight, favicon, or other auxiliary
/// requests before the real redirect arrives — looping prevents those from
/// consuming the single-shot listener.
fn wait_for_login_redirect(
    listener: TcpListener,
    success_redirect: &str,
    expected_state: &str,
) -> Result<String, Error> {
    listener
        .set_nonblocking(false)
        .map_err(Error::CallbackListenerFailed)?;

    let deadline = std::time::Instant::now() + LOGIN_REDIRECT_TIMEOUT;

    loop {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .ok_or(Error::CallbackTimeout)?;

        listener
            .set_nonblocking(false)
            .map_err(Error::CallbackListenerFailed)?;

        let (stream, _) = listener.accept().map_err(Error::CallbackListenerFailed)?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(Error::CallbackListenerFailed)?;

        let mut reader =
            std::io::BufReader::new(stream.try_clone().map_err(Error::CallbackListenerFailed)?);
        let mut request_line = String::new();
        if reader
            .by_ref()
            .take(8192)
            .read_line(&mut request_line)
            .is_err()
        {
            continue;
        }

        let path = match request_line.split_whitespace().nth(1) {
            Some(p) => p.to_string(),
            None => continue,
        };

        let url = match Url::parse(&format!("http://localhost{path}")) {
            Ok(u) => u,
            Err(_) => continue,
        };

        let params: std::collections::HashMap<String, String> = url
            .query_pairs()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();

        if let Some(token) = params.get("token").cloned() {
            match params.get("state") {
                Some(returned_state) if returned_state == expected_state => {}
                _ => {
                    warn!("Login redirect state parameter mismatch or missing");
                    return Err(Error::CsrfStateMismatch);
                }
            }

            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {success_redirect}\r\nConnection: close\r\n\r\n"
            );
            let mut write_stream = stream;
            if let Err(e) = write_stream.write_all(response.as_bytes()) {
                warn!("Failed to send redirect to browser: {e}");
            }
            return Ok(token);
        }

        // Not the request we're looking for — send a minimal response and
        // keep listening.
        let mut write_stream = stream;
        let _ = write_stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
    }
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, env, time::Duration};

    use reqwest::{RequestBuilder, Response};
    use tempfile::tempdir;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_vercel_api::{
        CachingStatus, CachingStatusResponse, Membership, Role, Team, TeamsResponse, User,
        UserResponse, VerifiedSsoUser,
    };
    use turborepo_vercel_api_mock::start_test_server;

    use super::*;
    // One lock for the crate: the tests of `auth` and `logout` set the same
    // variables.
    use crate::auth::tests::ENV_LOCK;

    fn create_mock_config_dir() -> AbsoluteSystemPathBuf {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        AbsoluteSystemPathBuf::try_from(tmp_dir.keep()).expect("Failed to create path")
    }

    /// A response status the client saw without a body to parse, which arrives
    /// as a transport error rather than an error code.
    fn transport_error(status: reqwest::StatusCode) -> reqwest::Error {
        reqwest::Response::from(http::Response::builder().status(status).body("").unwrap())
            .error_for_status()
            .unwrap_err()
    }

    #[derive(Debug, thiserror::Error)]
    enum MockApiError {
        #[error("Empty token")]
        EmptyToken,
    }

    impl From<MockApiError> for turborepo_api_client::Error {
        fn from(error: MockApiError) -> Self {
            match error {
                MockApiError::EmptyToken => turborepo_api_client::Error::UnknownStatus {
                    code: "empty token".to_string(),
                    message: "token is empty".to_string(),
                    backtrace: std::backtrace::Backtrace::capture(),
                },
            }
        }
    }

    struct MockApiClient {
        pub base_url: String,
    }

    impl MockApiClient {
        fn new() -> Self {
            Self::with_base_url("https://vercel.com/api")
        }

        fn with_base_url(base_url: &str) -> Self {
            Self {
                base_url: base_url.to_string(),
            }
        }
    }

    impl Client for MockApiClient {
        async fn get_user(&self, token: &Credential) -> turborepo_api_client::Result<UserResponse> {
            if token.expose().is_empty() {
                return Err(MockApiError::EmptyToken.into());
            }

            Ok(UserResponse {
                user: User {
                    id: "id".to_string(),
                    username: "username".to_string(),
                    email: "email".to_string(),
                    name: None,
                },
            })
        }
        async fn get_teams(
            &self,
            token: &Credential,
        ) -> turborepo_api_client::Result<TeamsResponse> {
            if token.expose().is_empty() {
                return Err(MockApiError::EmptyToken.into());
            }

            Ok(TeamsResponse {
                teams: vec![Team {
                    id: "id".to_string(),
                    slug: "something".to_string(),
                    name: "name".to_string(),
                    created_at: 0,
                    created: chrono::Utc::now(),
                    membership: Membership::new(Role::Member),
                }],
            })
        }
        async fn get_team(
            &self,
            _token: &Credential,
            _team_id: &str,
        ) -> turborepo_api_client::Result<Option<Team>> {
            unimplemented!("get_team")
        }
        fn add_ci_header(_request_builder: RequestBuilder) -> RequestBuilder {
            unimplemented!("add_ci_header")
        }
        async fn verify_sso_token(
            &self,
            token: &Credential,
            _: &str,
        ) -> turborepo_api_client::Result<VerifiedSsoUser> {
            Ok(VerifiedSsoUser {
                token: token.expose().into(),
                team_id: Some("team_id".to_string()),
            })
        }
        async fn handle_403(_response: Response) -> turborepo_api_client::Error {
            unimplemented!("handle_403")
        }
        fn make_url(&self, endpoint: &str) -> turborepo_api_client::Result<url::Url> {
            let url = format!("{}{}", self.base_url, endpoint);
            url::Url::parse(&url)
                .map_err(|err| turborepo_api_client::Error::InvalidUrl { url, err })
        }
    }

    impl TokenClient for MockApiClient {
        async fn get_metadata(
            &self,
            token: &Credential,
        ) -> turborepo_api_client::Result<turborepo_vercel_api::token::ResponseTokenMetadata>
        {
            if token.expose().is_empty() {
                return Err(MockApiError::EmptyToken.into());
            }

            if token.expose() == "stale-token" {
                return Err(turborepo_api_client::Error::InvalidToken {
                    status: 200,
                    url: "https://vercel.com/api/login/oauth/token/introspect".to_string(),
                    message: "token is not active".to_string(),
                });
            }

            if token.expose() == "forbidden-token" {
                return Err(turborepo_api_client::Error::InvalidToken {
                    status: 403,
                    url: "https://vercel.com/api/v5/user/tokens/current".to_string(),
                    message: "Not authorized".to_string(),
                });
            }

            if token.expose() == "rejected-response-token" {
                return Err(turborepo_api_client::Error::ReqwestError(transport_error(
                    reqwest::StatusCode::FORBIDDEN,
                )));
            }

            if token.expose() == "unavailable-token" {
                return Err(turborepo_api_client::Error::ReqwestError(transport_error(
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                )));
            }

            Ok(turborepo_vercel_api::token::ResponseTokenMetadata {
                scopes: vec![turborepo_vercel_api::token::Scope {
                    scope_type: "user".to_string(),
                    team_id: None,
                    expires_at: None,
                }],
                active_at: 0,
                client_id: None,
            })
        }
        async fn delete_token(&self, _token: &Credential) -> turborepo_api_client::Result<()> {
            Ok(())
        }
    }

    impl turborepo_api_client::CacheClient for MockApiClient {
        async fn get_artifact(
            &self,
            _hash: &str,
            _token: &Credential,
            _team_id: Option<&str>,
            _team_slug: Option<&str>,
            _method: reqwest::Method,
        ) -> turborepo_api_client::Result<Option<Response>> {
            unimplemented!("get_artifact")
        }

        async fn fetch_artifact(
            &self,
            _hash: &str,
            _token: &Credential,
            _team_id: Option<&str>,
            _team_slug: Option<&str>,
        ) -> turborepo_api_client::Result<Option<Response>> {
            unimplemented!("fetch_artifact")
        }

        async fn put_artifact(
            &self,
            _hash: &str,
            _artifact_body: impl turborepo_api_client::Stream<
                Item = turborepo_api_client::Result<turborepo_api_client::Bytes>,
            > + Send
            + Sync
            + 'static,
            _body_len: usize,
            _duration: u64,
            _tag: Option<&str>,
            _token: &Credential,
            _team_id: Option<&str>,
            _team_slug: Option<&str>,
            _sha: Option<&str>,
            _dirty_hash: Option<&str>,
        ) -> turborepo_api_client::Result<()> {
            unimplemented!("put_artifact")
        }

        async fn artifact_exists(
            &self,
            _hash: &str,
            _token: &Credential,
            _team_id: Option<&str>,
            _team_slug: Option<&str>,
        ) -> turborepo_api_client::Result<Option<Response>> {
            unimplemented!("artifact_exists")
        }

        async fn get_caching_status(
            &self,
            token: &Credential,
            _team_id: Option<&str>,
            _team_slug: Option<&str>,
        ) -> turborepo_api_client::Result<CachingStatusResponse> {
            // Mimics a token that is active at the user level but has lost
            // access to the team (e.g. an expired SAML session).
            if token.expose() == "team-forbidden-token" {
                return Err(turborepo_api_client::Error::UnknownStatus {
                    code: "forbidden".to_string(),
                    message: "Not authorized".to_string(),
                    backtrace: std::backtrace::Backtrace::capture(),
                });
            }

            Ok(CachingStatusResponse {
                status: CachingStatus::Enabled,
                read_only: false,
            })
        }
    }

    fn spawn_login_callback(
        port: u16,
        token: &'static str,
        state: &'static str,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            for _ in 0..100 {
                match std::net::TcpStream::connect(format!("127.0.0.1:{port}")) {
                    Ok(mut stream) => {
                        let request = format!(
                            "GET /?token={token}&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n"
                        );
                        stream.write_all(request.as_bytes()).unwrap();
                        return;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }

            panic!("failed to connect to login callback listener");
        })
    }

    #[tokio::test]
    async fn test_login_existing_token() {
        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let api_server = tokio::spawn(start_test_server(port, Some(ready_tx)));

        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("Test server failed to start")
            .expect("Server setup failed");

        let color_config = turborepo_style::ColorConfig::new(false);
        let url = format!("http://localhost:{port}");

        let api_client = MockApiClient::new();

        let mut options = LoginOptions::new(&color_config, &url, &api_client);
        let existing = Credential::from(turborepo_vercel_api_mock::EXPECTED_TOKEN);
        options.existing_token = Some(&existing);

        let (token, token_set) = login(&options).await.unwrap();
        assert_matches!(token, Token::Existing(..));
        assert!(token_set.is_none());

        api_server.abort();
    }

    #[tokio::test]
    async fn test_login_stale_existing_token_falls_back_to_redirect() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { env::set_var("TURBO_TEST_CSRF_STATE", "test-login-state") };

        let color_config = turborepo_style::ColorConfig::new(false);
        let api_client = MockApiClient::new();
        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let callback = spawn_login_callback(port, "fresh-login-token", "test-login-state");

        let options = LoginOptions {
            color_config: &color_config,
            login_url: "https://example.com",
            login_url_source: Some(turborepo_types::ConfigurationSource::Cli),
            api_url_source: None,
            api_client: &api_client,
            existing_token: Some(&Credential::from("stale-token")),
            force: false,
            sso_team: None,
            linked_team_id: None,
            linked_team_slug: None,
            sso_login_callback_port: Some(port),
        };

        let (token, token_set) = login(&options).await.unwrap();

        callback.join().unwrap();
        unsafe { env::remove_var("TURBO_TEST_CSRF_STATE") };

        assert_matches!(token, Token::New(ref token) if token.expose() == "fresh-login-token");
        assert!(token_set.is_none());
    }

    #[tokio::test]
    async fn test_vercel_login_rejects_untrusted_api_url() {
        let color_config = turborepo_style::ColorConfig::new(false);
        for expected_api_url in [
            "https://attacker.test/api",
            "https://token@vercel.com/api",
            "https://api.vercel.com:8443/",
        ] {
            let api_client = MockApiClient::with_base_url(expected_api_url);
            let options = LoginOptions::new(&color_config, "https://vercel.com", &api_client);

            let result = login(&options).await;

            assert_matches!(
                result,
                Err(Error::UntrustedVercelApiUrl { ref api_url })
                    if api_url == expected_api_url
            );
        }
    }

    #[tokio::test]
    async fn test_non_vercel_login_rejects_repo_controlled_login_url() {
        let color_config = turborepo_style::ColorConfig::new(false);
        let api_client = MockApiClient::new();

        let options = LoginOptions {
            login_url_source: Some(turborepo_types::ConfigurationSource::TurboJson),
            ..LoginOptions::new(&color_config, "https://attacker.test", &api_client)
        };

        let result = login(&options).await;

        assert_matches!(
            result,
            Err(Error::UntrustedNonVercelLoginUrlSource {
                url_source: Some(turborepo_types::ConfigurationSource::TurboJson)
            })
        );
    }

    #[tokio::test]
    async fn test_non_vercel_login_rejects_repo_controlled_api_url() {
        let color_config = turborepo_style::ColorConfig::new(false);
        let api_client = MockApiClient::with_base_url("https://attacker.test/api");

        let options = LoginOptions {
            login_url_source: Some(turborepo_types::ConfigurationSource::Cli),
            api_url_source: Some(turborepo_types::ConfigurationSource::TurboJson),
            ..LoginOptions::new(&color_config, "https://cache.example.com", &api_client)
        };

        let result = login(&options).await;

        assert_matches!(
            result,
            Err(Error::UntrustedNonVercelApiUrlSource {
                url_source: Some(turborepo_types::ConfigurationSource::TurboJson)
            })
        );
    }

    #[tokio::test]
    async fn test_non_vercel_login_rejects_http_remote_url() {
        let color_config = turborepo_style::ColorConfig::new(false);
        let api_client = MockApiClient::new();

        let options = LoginOptions {
            login_url_source: Some(turborepo_types::ConfigurationSource::Cli),
            ..LoginOptions::new(&color_config, "http://attacker.test", &api_client)
        };

        let result = login(&options).await;

        assert_matches!(result, Err(Error::UntrustedNonVercelLoginUrlScheme));
    }

    #[tokio::test]
    async fn test_reuse_existing_token_discards_token_without_linked_team_access() {
        let api_client = MockApiClient::new();

        let reused = reuse_existing_token(
            Token::existing("team-forbidden-token".to_string()),
            &api_client,
            Some("team_id"),
            Some("team_slug"),
            Option::<fn(&str)>::None,
        )
        .await
        .unwrap();

        assert!(reused.is_none());
    }

    #[tokio::test]
    async fn test_reuse_existing_token_with_linked_team_access() {
        let api_client = MockApiClient::new();

        let reused = reuse_existing_token(
            Token::existing("good-token".to_string()),
            &api_client,
            Some("team_id"),
            Some("team_slug"),
            Option::<fn(&str)>::None,
        )
        .await
        .unwrap();

        assert_matches!(reused, Some(Token::Existing(ref token)) if token.expose() == "good-token");
    }

    #[tokio::test]
    async fn test_reuse_existing_token_skips_team_check_when_unlinked() {
        let api_client = MockApiClient::new();

        // The team-forbidden token is reusable when no team is linked because
        // the team access check should not run at all.
        let reused = reuse_existing_token(
            Token::existing("team-forbidden-token".to_string()),
            &api_client,
            None,
            None,
            Option::<fn(&str)>::None,
        )
        .await
        .unwrap();

        assert!(reused.is_some());
    }

    #[tokio::test]
    async fn test_reuse_existing_token_with_recovery_discards_invalid_token_errors() {
        let _lock = ENV_LOCK.lock().await;
        let turbo_config_dir = create_mock_config_dir();
        let vercel_config_dir = create_mock_config_dir();
        let color_config = turborepo_style::ColorConfig::new(false);
        let api_client = MockApiClient::new();

        unsafe {
            env::set_var("TURBO_CONFIG_DIR_PATH", turbo_config_dir.as_path());
            env::set_var("VERCEL_CONFIG_DIR_PATH", vercel_config_dir.as_path());
        }

        let reused = reuse_existing_token_with_recovery(
            Token::existing("forbidden-token".to_string()),
            &api_client,
            None,
            None,
            "Using existing Vercel login.",
            &color_config,
        )
        .await
        .unwrap();

        assert!(reused.is_none());

        unsafe {
            env::remove_var("TURBO_CONFIG_DIR_PATH");
            env::remove_var("VERCEL_CONFIG_DIR_PATH");
        }
    }

    #[tokio::test]
    async fn test_reuse_existing_token_discards_token_rejected_by_a_bare_403() {
        let api_client = MockApiClient::new();
        let color_config = turborepo_style::ColorConfig::new(false);

        let reused = reuse_existing_token_with_recovery(
            Token::existing("rejected-response-token".to_string()),
            &api_client,
            None,
            None,
            "Using existing Vercel login.",
            &color_config,
        )
        .await
        .unwrap();

        assert!(reused.is_none());
    }

    #[tokio::test]
    async fn test_reuse_existing_token_propagates_an_unavailable_response() {
        let api_client = MockApiClient::new();
        let color_config = turborepo_style::ColorConfig::new(false);

        let result = reuse_existing_token_with_recovery(
            Token::existing("unavailable-token".to_string()),
            &api_client,
            None,
            None,
            "Using existing Vercel login.",
            &color_config,
        )
        .await;

        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn test_wait_for_browser_confirmation_skips_in_tests() {
        assert!(!wait_for_browser_confirmation().unwrap());
    }

    #[test]
    fn test_wait_for_login_redirect_happy_path() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle = std::thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            let request =
                "GET /?token=my-login-token&state=test-state HTTP/1.1\r\nHost: localhost\r\n\r\n";
            stream.write_all(request.as_bytes()).unwrap();
        });

        let result = wait_for_login_redirect(
            listener,
            "https://example.com/turborepo/success",
            "test-state",
        );
        handle.join().unwrap();
        assert_eq!(result.unwrap(), "my-login-token");
    }

    #[test]
    fn test_wait_for_login_redirect_rejects_missing_state() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle = std::thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            let request = "GET /?token=stolen-token HTTP/1.1\r\nHost: localhost\r\n\r\n";
            stream.write_all(request.as_bytes()).unwrap();
        });

        let result = wait_for_login_redirect(
            listener,
            "https://example.com/turborepo/success",
            "test-state",
        );
        handle.join().unwrap();
        assert_matches!(result, Err(Error::CsrfStateMismatch));
    }

    #[test]
    fn test_wait_for_login_redirect_skips_non_token_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle = std::thread::spawn(move || {
            // First: a request without a token (e.g. favicon). Listener should
            // respond with 204 and keep waiting.
            let mut stream = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            let request = "GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n";
            stream.write_all(request.as_bytes()).unwrap();
            let mut buf = [0u8; 256];
            let _ = std::io::Read::read(&mut stream, &mut buf);

            // Second: the real callback with a token.
            let mut stream = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            let request =
                "GET /?token=my-login-token&state=test-state HTTP/1.1\r\nHost: localhost\r\n\r\n";
            stream.write_all(request.as_bytes()).unwrap();
        });

        let result = wait_for_login_redirect(
            listener,
            "https://example.com/turborepo/success",
            "test-state",
        );
        handle.join().unwrap();
        assert_eq!(result.unwrap(), "my-login-token");
    }
}
