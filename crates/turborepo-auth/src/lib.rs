// miette's derive macro causes false positives for this lint
#![allow(unused_assignments)]
#![deny(clippy::all)]
//! Turborepo's library for authenticating with the Vercel API.
//! Handles logging into Vercel, verifying SSO, and storing the token.
mod auth;
pub(crate) mod device_flow;
mod error;
mod paths;
mod ui;

use std::time::Duration;

pub use auth::*;
pub use device_flow::TokenSet;
pub use error::Error;
pub use paths::{AuthDirs, AuthPaths};
use serde::Deserialize;
use turbopath::AbsoluteSystemPath;
use turborepo_api_client::{CacheClient, Client, TokenClient};
use turborepo_http::{Certificates, ClientConfig, Redirects};
use turborepo_json_rewrite::{set_path, unset_path};
use turborepo_secret::{Credential, CredentialOrigin, SecretString};
use turborepo_vercel_api::{User, token::ResponseTokenMetadata};

pub struct TeamInfo<'a> {
    pub id: &'a str,
    pub slug: &'a str,
}

pub const VERCEL_CONFIG_FILE: &str = "config.json";
pub const VERCEL_DPOP_CREDENTIALS_FILE: &str = "credentials.json";

const VERCEL_OAUTH_TOKEN_URL: &str = "https://api.vercel.com/login/oauth/token";
const VERCEL_OAUTH_INTROSPECT_URL: &str = "https://api.vercel.com/login/oauth/token/introspect";
const DEFAULT_TOKEN_EXPIRY_SECS: u64 = 8 * 60 * 60; // 8 hours
const TOKEN_EXCHANGE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const ACCESS_TOKEN_SUBJECT_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";
const AUTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
pub struct AuthTokens {
    pub token: Option<Credential>,
    pub refresh_token: Option<SecretString>,
    pub expires_at: Option<u64>,
}

#[derive(Debug, serde::Deserialize)]
struct OAuthTokenResponse {
    access_token: SecretString,
    refresh_token: Option<SecretString>,
    expires_in: Option<u64>,
}

fn auth_tokens_from_oauth_response(
    oauth_response: OAuthTokenResponse,
    fallback_refresh_token: Option<SecretString>,
) -> AuthTokens {
    AuthTokens {
        token: Some(Credential::saved_vercel(oauth_response.access_token)),
        refresh_token: oauth_response.refresh_token.or(fallback_refresh_token),
        expires_at: Some(
            current_unix_time_secs()
                + oauth_response
                    .expires_in
                    .unwrap_or(DEFAULT_TOKEN_EXPIRY_SECS),
        ),
    }
}

pub(crate) fn build_auth_http_client() -> Result<reqwest::Client, Error> {
    build_auth_http_client_with_timeout(AUTH_CONNECT_TIMEOUT, AUTH_REQUEST_TIMEOUT)
}

fn build_auth_http_client_with_timeout(
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<reqwest::Client, Error> {
    Ok(ClientConfig {
        // A token request reaches the endpoint its credential was checked
        // against, so a redirect is a different destination, not a hop.
        redirects: Redirects::Refuse,
        connect_timeout: Some(connect_timeout),
        timeout: Some(request_timeout),
        // The same trust as the remote cache: the platform store, falling back
        // to the bundled roots.
        certificates: Certificates::Platform,
        ..ClientConfig::default()
    }
    .build()?)
}

fn credential_request_url(credential: &Credential, endpoint: &str) -> Result<url::Url, Error> {
    let url = url::Url::parse(endpoint).map_err(|err| turborepo_api_client::Error::InvalidUrl {
        url: endpoint.to_owned(),
        err,
    })?;
    turborepo_api_client::validate_credential_destination(credential, &url)?;
    Ok(url)
}

/// Token.
///
/// It's the result of a successful login or an existing token. This acts as
/// a wrapper for a bunch of token operations, like validation. We explicitly do
/// not store any information about the underlying token for a few reasons, like
/// having a token invalidated on the web but not locally.
#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// An existing token on the filesystem
    Existing(Credential),
    /// A token that was just created, but not yet written to the filesystem
    New(Credential),
}

impl Token {
    pub fn new(token: String) -> Self {
        Self::New(Credential::from(token))
    }
    pub fn existing(token: String) -> Self {
        Self::Existing(Credential::from(token))
    }
    pub fn existing_secret(token: Credential) -> Self {
        Self::Existing(token)
    }
    /// Reads a non-empty token from a JSON file.
    ///
    /// ## Errors
    /// * `Error::TokenNotFound` - If the file is missing or has no non-empty
    ///   token.
    /// * `Error::InvalidTokenFileFormat` - If the file is not a valid JSON
    ///   object with an optional string `token` field.
    pub fn from_file(path: &AbsoluteSystemPath) -> Result<Self, Error> {
        #[derive(Deserialize)]
        struct TokenWrapper {
            token: Option<String>,
        }

        match path
            .read_existing_to_string()
            .map_err(|source| crate::error::Error::Io {
                operation: "from_file",
                source,
            })? {
            Some(content) => {
                let wrapper = serde_json::from_str::<TokenWrapper>(&content).map_err(|err| {
                    Error::InvalidTokenFileFormat {
                        path: path.to_string(),
                        source: err,
                    }
                })?;
                if let Some(token) = wrapper.token.filter(|token| !token.is_empty()) {
                    Ok(Self::Existing(Credential::from(token)))
                } else {
                    Err(Error::TokenNotFound)
                }
            }
            None => Err(Error::TokenNotFound),
        }
    }

    /// Reads token, refresh token, and expiration metadata from a JSON file.
    pub fn from_auth_file(path: &AbsoluteSystemPath) -> Result<AuthTokens, Error> {
        match path
            .read_existing_to_string()
            .map_err(|source| crate::error::Error::Io {
                operation: "from_auth_file",
                source,
            })? {
            Some(content) => Self::parse_auth_file_contents(path, &content),
            None => Ok(AuthTokens {
                token: None,
                refresh_token: None,
                expires_at: None,
            }),
        }
    }

    pub(crate) fn parse_auth_file_contents(
        path: &AbsoluteSystemPath,
        content: &str,
    ) -> Result<AuthTokens, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct AuthWrapper {
            token: Option<String>,
            refresh_token: Option<String>,
            expires_at: Option<u64>,
        }

        let wrapper = serde_json::from_str::<AuthWrapper>(content).map_err(|err| {
            Error::InvalidTokenFileFormat {
                path: path.to_string(),
                source: err,
            }
        })?;
        Ok(AuthTokens {
            token: wrapper
                .token
                .filter(|token| !token.is_empty())
                .map(|token| Credential::saved_vercel(token.into())),
            refresh_token: wrapper.refresh_token.map(SecretString::new),
            expires_at: wrapper.expires_at,
        })
    }

    /// Checks if the token is still valid. The checks ran are:
    /// 1. If the token is active.
    /// 2. We are able to fetch the user associated with the token (only when
    ///    `valid_message_fn` is provided).
    ///
    /// This validates token activity and user identity only. It does NOT
    /// verify team or cache access; use `has_cache_access` for that.
    ///
    /// ## Arguments
    /// * `client` - The client to use for API calls.
    /// * `valid_message_fn` - An optional callback that gets called if the
    ///   token is valid. It will be passed the user's email.
    // TODO(voz): This should do a `get_user` or `get_teams` instead of the caller
    // doing it. The reason we don't do it here is because the caller
    // needs to do printing and requires the user struct, which we don't want to
    // return here.
    pub async fn is_valid<T: Client + TokenClient>(
        &self,
        client: &T,
        // Making this optional since there are cases where we don't want to do anything after
        // validation.
        // A callback that gets called if the token is valid. This will be
        // passed in a user's email if the token is valid.
        valid_message_fn: Option<impl FnOnce(&str)>,
    ) -> Result<bool, Error> {
        let is_active = self.is_active(client).await?;
        if !is_active {
            return Ok(false);
        }

        if let Some(message_callback) = valid_message_fn {
            let user = self.user(client).await?;
            message_callback(&user.email);
        }
        Ok(true)
    }

    async fn handle_sso_token_error<T: TokenClient>(
        &self,
        client: &T,
        error: reqwest::Error,
    ) -> Result<bool, Error> {
        if error
            .status()
            .is_some_and(turborepo_api_client::is_auth_rejection_status)
        {
            // If we can successfully fetch metadata, the token is valid but
            // lacks permission for this operation.
            let _metadata = self.fetch_metadata(client).await?;
            return Err(Error::APIError(turborepo_api_client::Error::InvalidToken {
                status: error
                    .status()
                    .unwrap_or(reqwest::StatusCode::FORBIDDEN)
                    .as_u16(),
                url: error
                    .url()
                    .map(|u| u.to_string())
                    .unwrap_or("Unknown url".to_string()),
                message: error.to_string(),
            }));
        }

        Err(Error::APIError(turborepo_api_client::Error::ReqwestError(
            error,
        )))
    }

    /// This is the same as `is_valid`, but also checks if the token is valid
    /// for SSO.
    ///
    /// ## Arguments
    /// * `client` - The client to use for API calls.
    /// * `sso_team` - The team to validate the token against.
    /// * `valid_message_fn` - An optional callback that gets called if the
    ///   token is valid. It will be passed the user's email.
    pub async fn is_valid_sso<T: Client + TokenClient>(
        &self,
        client: &T,
        sso_team: &str,
        // Making this optional since there are cases where we don't want to do anything after
        // validation.
        // A callback that gets called if the token is valid. This will be
        // passed in a user's email if the token is valid.
        valid_message_fn: Option<impl FnOnce(&str)>,
    ) -> Result<bool, Error> {
        let is_active = self.is_active(client).await?;
        let (result_user, result_team) = tokio::join!(
            client.get_user(self.into_inner()),
            client.get_team(self.into_inner(), sso_team)
        );

        match (result_user, result_team) {
            (Ok(response_user), Ok(response_team)) => {
                let team =
                    response_team.ok_or_else(|| Error::SSOTeamNotFound(sso_team.to_owned()))?;
                let info = TeamInfo {
                    id: &team.id,
                    slug: &team.slug,
                };
                if info.slug != sso_team {
                    return Err(Error::SSOTeamNotFound(sso_team.to_owned()));
                }

                if !is_active {
                    return Ok(false);
                }

                if let Some(message_callback) = valid_message_fn {
                    message_callback(&response_user.user.email);
                };

                Ok(true)
            }
            (Err(e), _) | (_, Err(e)) => match e {
                turborepo_api_client::Error::ReqwestError(e) => {
                    self.handle_sso_token_error(client, e).await
                }
                e => Err(Error::APIError(e)),
            },
        }
    }

    /// Checks if the token is active. We do a few checks:
    /// 1. Fetch the token metadata.
    /// 2. From the metadata, check if the token is active.
    /// 3. If the token is a SAML SSO token, check if it's expired.
    pub async fn is_active<T: TokenClient>(&self, client: &T) -> Result<bool, Error> {
        let metadata = self.fetch_metadata(client).await?;
        let current_time = current_unix_time();
        let active = is_token_active(&metadata, current_time);
        Ok(active)
    }

    /// Checks if the token has access to the cache. This is a separate check
    /// from `is_active` because it's possible for a token to be active but not
    /// have access to the cache.
    pub async fn has_cache_access<T: CacheClient>(
        &self,
        client: &T,
        team_id: Option<&str>,
        team_slug: Option<&str>,
    ) -> Result<bool, Error> {
        match client
            .get_caching_status(self.into_inner(), team_id, team_slug)
            .await
        {
            // If we get a successful response, we have cache access and therefore consider it good.
            // TODO: In the future this response should include something that tells us what actions
            // this token can perform.
            Ok(_) => Ok(true),
            // An error can mean that we were unable to fetch the cache status, or that the token is
            // forbidden from accessing the cache. A forbidden means we should return a `false`,
            // otherwise we return an actual error.
            Err(e) if e.is_auth_rejection() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Fetches the user associated with the token.
    pub async fn user(&self, client: &impl Client) -> Result<User, Error> {
        let user_response = client.get_user(self.into_inner()).await?;
        Ok(user_response.user)
    }

    async fn fetch_metadata(
        &self,
        client: &impl TokenClient,
    ) -> Result<ResponseTokenMetadata, Error> {
        client
            .get_metadata(self.into_inner())
            .await
            .map_err(Error::from)
    }

    /// Invalidates the token on the server.
    pub async fn invalidate<T: TokenClient>(&self, client: &T) -> Result<(), Error> {
        client.delete_token(self.into_inner()).await?;
        Ok(())
    }
    /// Returns the underlying token.
    pub fn into_inner(&self) -> &Credential {
        match self {
            Self::Existing(token) | Self::New(token) => token,
        }
    }
}

fn current_unix_time() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

pub(crate) fn current_unix_time_secs() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

// As of the time of writing, this should always be true, since a token that
// isn't active returns an error when fetching metadata for the token.
fn is_token_active(metadata: &ResponseTokenMetadata, current_time: u128) -> bool {
    let active_at = metadata.active_at;

    let earliest_expiration = metadata
        .scopes
        .iter()
        .filter_map(|scope| scope.expires_at)
        .min();

    // Not all scopes have an expiration date, so we need to check if all of them
    // are expired. If there isn't an expiration date, we assume they are infinite
    // and therefore cannot be expired.
    let all_scopes_active = earliest_expiration.is_none_or(|expiration| current_time < expiration);

    all_scopes_active && (active_at <= current_time)
}

impl AuthTokens {
    pub(crate) fn with_token_origin(mut self, origin: CredentialOrigin) -> Self {
        self.token = self.token.map(|token| token.with_origin(origin));
        self
    }

    /// Checks if the access token has expired based on expiresAt field
    pub fn is_expired(&self) -> bool {
        if let Some(expires_at) = self.expires_at {
            let current_time = current_unix_time_secs();
            current_time >= expires_at
        } else {
            false
        }
    }

    /// Persists auth metadata into turborepo/config.json while preserving any
    /// unrelated config fields already stored there.
    pub fn write_to_config_file(&self, path: &AbsoluteSystemPath) -> Result<(), Error> {
        let before = path
            .read_existing_to_string()
            .map_err(|source| crate::error::Error::Io {
                operation: "write_to_config_file",
                source,
            })?
            .unwrap_or_else(|| String::from("{}"));

        let token = self
            .token
            .as_ref()
            .map(|token| serde_json::to_string(token.expose()))
            .transpose()?;
        let refresh_token = self
            .refresh_token
            .as_ref()
            .map(|token| serde_json::to_string(token.expose()))
            .transpose()?;

        let after = match token {
            Some(token) => set_path(&before, &["token"], &token)?,
            None => unset_path(&before, &["token"], false)?.unwrap_or(before),
        };
        let after = match refresh_token {
            Some(refresh_token) => set_path(&after, &["refreshToken"], &refresh_token)?,
            None => unset_path(&after, &["refreshToken"], false)?.unwrap_or(after),
        };
        let after = match self.expires_at {
            Some(expires_at) => set_path(&after, &["expiresAt"], &expires_at.to_string())?,
            None => unset_path(&after, &["expiresAt"], false)?.unwrap_or(after),
        };

        path.ensure_dir()
            .map_err(|source| crate::error::Error::Io {
                operation: "write_to_config_file",
                source,
            })?;
        path.create_with_contents_secret(after)
            .map_err(|source| crate::error::Error::Io {
                operation: "write_to_config_file",
                source,
            })?;
        Ok(())
    }

    pub fn clear_from_config_file(path: &AbsoluteSystemPath) -> Result<(), Error> {
        let Some(before) =
            path.read_existing_to_string()
                .map_err(|source| crate::error::Error::Io {
                    operation: "clear_from_config_file",
                    source,
                })?
        else {
            return Ok(());
        };

        let after = unset_path(&before, &["token"], false)?.unwrap_or(before);
        let after = unset_path(&after, &["refreshToken"], false)?.unwrap_or(after);
        let after = unset_path(&after, &["expiresAt"], false)?.unwrap_or(after);

        path.ensure_dir()
            .map_err(|source| crate::error::Error::Io {
                operation: "clear_from_config_file",
                source,
            })?;
        path.create_with_contents_secret(after)
            .map_err(|source| crate::error::Error::Io {
                operation: "clear_from_config_file",
                source,
            })?;
        Ok(())
    }

    /// Attempts to refresh the access token using the refresh token.
    /// Introspects the refresh token first to discover the correct client_id.
    pub async fn refresh_token(&self) -> Result<AuthTokens, Error> {
        let refresh_token = self
            .refresh_token
            .as_ref()
            .ok_or_else(|| Error::TokenNotFound)?;

        let client = build_auth_http_client()?;

        // Introspect the refresh token to discover its client_id
        let credential = Credential::saved_vercel(refresh_token.clone());
        let client_id = Self::introspect_client_id(&client, &credential).await?;

        let params = [
            ("refresh_token", refresh_token.expose()),
            ("grant_type", "refresh_token"),
            ("client_id", client_id.as_str()),
        ];

        let url = credential_request_url(&credential, VERCEL_OAUTH_TOKEN_URL)?;
        let mut request = client.post(url).form(&params);
        if let Some(agent) = turborepo_ai_agents::get_agent() {
            request = request.header("x-ai-agent", agent);
        }
        let response = request.send().await?;

        let status = response.status();

        if !status.is_success() {
            return Err(Error::TokenRefreshFailed {
                status: status.as_u16(),
            });
        }

        let response_text = response.text().await?;

        let oauth_response: OAuthTokenResponse = serde_json::from_str(&response_text)?;

        Ok(auth_tokens_from_oauth_response(
            oauth_response,
            Some(refresh_token.clone()),
        ))
    }

    pub async fn exchange_legacy_token(&self) -> Result<AuthTokens, Error> {
        self.exchange_token_with_url(VERCEL_OAUTH_TOKEN_URL).await
    }

    async fn exchange_token_with_url(&self, token_url: &str) -> Result<AuthTokens, Error> {
        let subject_token = self.token.as_ref().ok_or(Error::TokenNotFound)?;
        let url = credential_request_url(subject_token, token_url)?;
        let client = build_auth_http_client()?;
        let params = [
            ("grant_type", TOKEN_EXCHANGE_GRANT_TYPE),
            ("client_id", crate::device_flow::TURBOREPO_CLIENT_ID),
            ("subject_token", subject_token.expose()),
            ("subject_token_type", ACCESS_TOKEN_SUBJECT_TYPE),
        ];

        let mut request = client.post(url).form(&params);
        if let Some(agent) = turborepo_ai_agents::get_agent() {
            request = request.header("x-ai-agent", agent);
        }
        let response = request.send().await?;
        let status = response.status();

        if !status.is_success() {
            let message = response.text().await.unwrap_or_default();
            return Err(Error::TokenExchangeFailed {
                status: status.as_u16(),
                message,
            });
        }

        let response_text = response.text().await?;
        let oauth_response: OAuthTokenResponse = serde_json::from_str(&response_text)?;
        Ok(auth_tokens_from_oauth_response(oauth_response, None))
    }

    /// Introspects a token to discover its client_id.
    async fn introspect_client_id(
        client: &reqwest::Client,
        token: &Credential,
    ) -> Result<String, Error> {
        #[derive(Deserialize)]
        struct IntrospectionResponse {
            #[serde(default)]
            client_id: Option<String>,
        }

        let url = credential_request_url(token, VERCEL_OAUTH_INTROSPECT_URL)?;
        let response = client
            .post(url)
            .form(&[("token", token.expose())])
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(Error::IntrospectionFailed {
                message: format!("HTTP {}", response.status()),
            });
        }

        let resp: IntrospectionResponse = response.json().await?;
        resp.client_id.ok_or(Error::IntrospectionFailed {
            message: "missing client_id in introspection response".to_string(),
        })
    }

    /// Writes the auth tokens to the auth.json file
    pub fn write_to_auth_file(&self, path: &AbsoluteSystemPath) -> Result<(), Error> {
        use serde_json::json;

        let content = json!({
            "// Note": "This is your Vercel credentials file. DO NOT SHARE!",
            "// Docs": "https://vercel.com/docs/projects/project-configuration/global-configuration#auth.json",
            "token": self.token.as_ref().map(|t| t.expose()),
            "refreshToken": self.refresh_token.as_ref().map(|t| t.expose()),
            "expiresAt": self.expires_at,
        });

        let json_string = serde_json::to_string_pretty(&content)?;
        path.ensure_dir()
            .map_err(|source| crate::error::Error::Io {
                operation: "write_to_auth_file",
                source,
            })?;
        path.create_with_contents_secret(json_string)
            .map_err(|source| crate::error::Error::Io {
                operation: "write_to_auth_file",
                source,
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{backtrace::Backtrace, time::Duration};

    use httpmock::prelude::*;
    use insta::assert_snapshot;
    use reqwest::{Method, RequestBuilder, Response};
    use tempfile::tempdir;
    use turbopath::AbsoluteSystemPathBuf;
    #[cfg(not(feature = "native-tls"))]
    use turborepo_http::test_support::{Loopback, P521_CA_PATH, assert_passed, run_child};
    use turborepo_vercel_api::{
        CachingStatus, CachingStatusResponse, Team, TeamsResponse, User, UserResponse,
        VerifiedSsoUser, token::Scope,
    };
    use url::Url;

    use super::*;

    #[tokio::test]
    async fn auth_exchange_preserves_protection_and_never_redirects_forms() {
        let server = MockServer::start_async().await;
        let redirected = server
            .mock_async(|when, then| {
                when.path("/redirected");
                then.status(200).body(r#"{"access_token":"unexpected"}"#);
            })
            .await;
        let exchange = server
            .mock_async(|when, then| {
                when.path("/exchange");
                then.status(307)
                    .header("location", server.url("/redirected"));
            })
            .await;
        let protected = AuthTokens {
            token: Some(Credential::saved_vercel(
                "synthetic-protected-sentinel".into(),
            )),
            ..Default::default()
        };
        assert!(matches!(
            protected
                .exchange_token_with_url(&server.url("/exchange"))
                .await,
            Err(Error::APIError(
                turborepo_api_client::Error::SavedVercelCredentialDestination
            ))
        ));
        exchange.assert_calls_async(0).await;
        let generic = AuthTokens {
            token: Some(Credential::generic("synthetic-generic-sentinel".into())),
            ..Default::default()
        };
        assert!(
            generic
                .exchange_token_with_url(&server.url("/exchange"))
                .await
                .is_err()
        );
        exchange.assert_calls_async(1).await;
        redirected.assert_calls_async(0).await;
    }

    #[test]
    fn refreshed_oauth_access_token_is_protected_without_relying_on_prefix() {
        let tokens = auth_tokens_from_oauth_response(
            OAuthTokenResponse {
                access_token: "synthetic-refreshed-sentinel".into(),
                refresh_token: None,
                expires_in: Some(3600),
            },
            Some("synthetic-refresh-sentinel".into()),
        );
        assert!(tokens.token.as_ref().unwrap().is_saved_vercel());
        assert_eq!(
            tokens.refresh_token.as_ref().unwrap().expose(),
            "synthetic-refresh-sentinel"
        );
    }

    #[tokio::test]
    async fn test_auth_http_client_times_out_stalled_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client =
            build_auth_http_client_with_timeout(Duration::from_secs(5), Duration::from_millis(50))
                .unwrap();

        let err = client
            .get(format!("http://{addr}"))
            .send()
            .await
            .expect_err("stalled response should time out");

        server.abort();
        assert!(err.is_timeout(), "expected timeout error, got {err}");
    }

    #[cfg(not(feature = "native-tls"))]
    const EXCHANGE_CHILD: &str = "tests::p521_issuer_token_exchange_child";

    /// Child entry point. The ordinary test run performs no work here.
    #[cfg(not(feature = "native-tls"))]
    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn p521_issuer_token_exchange_child() {
        let Ok(url) = std::env::var("TURBO_AUTH_TEST_TOKEN_URL") else {
            return;
        };
        let tokens = AuthTokens {
            token: Some(Credential::generic("synthetic-exchange-sentinel".into())),
            ..Default::default()
        };
        let exchanged = tokens.exchange_token_with_url(&url).await;
        if std::env::var_os("TURBO_AUTH_TEST_UNTRUSTED").is_some() {
            let error = exchanged.expect_err("a chain with no trust anchor is rejected");
            assert!(
                !format!("{error:?}").contains("UnsupportedSignatureAlgorithm"),
                "the rejection must come from the missing anchor, not the provider: {error:?}"
            );
            return;
        }
        let exchanged =
            exchanged.expect("the token client must trust a chain a P-521 issuer signed");
        assert_eq!(
            exchanged.token.as_ref().map(|token| token.expose()),
            Some("synthetic-factory-sentinel")
        );
    }

    /// The client a token exchange builds trusts the platform store, so a
    /// TLS-inspecting proxy that re-signs with a P-521 issuer no longer fails
    /// the refresh that the remote cache behind it succeeds. It still rejects a
    /// chain it has no anchor for.
    #[cfg(not(feature = "native-tls"))]
    #[test]
    fn token_exchange_trusts_a_p521_issuer_through_the_shared_factory() {
        let fixture = Loopback::serve_p521(
            r#"{"access_token":"synthetic-factory-sentinel","expires_in":3600}"#,
        )
        .expect("loopback fixture");
        let url = fixture.https_url("/oauth/token");
        let trusted = run_child(
            EXCHANGE_CHILD,
            &[
                ("SSL_CERT_FILE", P521_CA_PATH),
                ("TURBO_AUTH_TEST_TOKEN_URL", &url),
            ],
        )
        .expect("child test binary");
        assert_passed(&trusted);
        assert_eq!(fixture.requests(), 1);
        let untrusted = run_child(
            EXCHANGE_CHILD,
            &[
                ("TURBO_AUTH_TEST_TOKEN_URL", &url),
                ("TURBO_AUTH_TEST_UNTRUSTED", "1"),
            ],
        )
        .expect("child test binary");
        assert_passed(&untrusted);
    }

    // Shared mock client that can be reused across tests
    struct MockUserClient {
        should_succeed: bool,
    }

    impl MockUserClient {
        fn new(should_succeed: bool) -> Self {
            Self { should_succeed }
        }
    }

    impl Client for MockUserClient {
        async fn get_user(&self, token: &Credential) -> turborepo_api_client::Result<UserResponse> {
            if !self.should_succeed {
                return Err(turborepo_api_client::Error::UnknownStatus {
                    code: "unauthorized".to_string(),
                    message: "Invalid token".to_string(),
                    backtrace: Backtrace::capture(),
                });
            }

            if token.expose().is_empty() {
                return Err(turborepo_api_client::Error::UnknownStatus {
                    code: "empty_token".to_string(),
                    message: "Token cannot be empty".to_string(),
                    backtrace: Backtrace::capture(),
                });
            }

            Ok(UserResponse {
                user: User {
                    id: "test_user_id".to_string(),
                    username: "test_user".to_string(),
                    email: "test@example.com".to_string(),
                    name: Some("Test User".to_string()),
                },
            })
        }

        async fn get_teams(
            &self,
            _token: &Credential,
        ) -> turborepo_api_client::Result<TeamsResponse> {
            unimplemented!("get_teams")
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
                team_id: None,
            })
        }
        async fn handle_403(_response: Response) -> turborepo_api_client::Error {
            unimplemented!("handle_403")
        }
        fn make_url(&self, _endpoint: &str) -> turborepo_api_client::Result<Url> {
            unimplemented!("make_url")
        }
    }

    #[test]
    fn test_is_token_active() {
        let current_time = current_unix_time();
        let quick_scope = |expiry| Scope {
            expires_at: expiry,
            scope_type: "".to_string(),
            team_id: None,
        };
        let mock_response = |active_at, scopes| ResponseTokenMetadata {
            active_at,
            scopes,
            client_id: None,
        };

        let cases = vec![
            // Case: Token active, no scopes (implicitly infinite)
            (current_time - 100, vec![], true),
            // Case: Token active, one scope without expiration
            (current_time - 100, vec![quick_scope(None)], true),
            // Case: Token active, one scope expired
            (
                current_time - 100,
                vec![quick_scope(Some(current_time - 1))],
                false,
            ),
            // Case: Token active, one scope not expired
            (
                current_time - 100,
                vec![quick_scope(Some(current_time + 11))],
                true,
            ),
            // Case: Token active, all scopes not expired
            (
                current_time - 100,
                vec![
                    quick_scope(Some(current_time + 11)),
                    quick_scope(Some(current_time + 10)),
                ],
                true,
            ),
            // Case: Token inactive (future `active_at`)
            (
                current_time + 1000,
                vec![quick_scope(Some(current_time + 20))],
                false,
            ),
        ];

        for (active_at, scopes, expected) in cases {
            let metadata = mock_response(active_at, scopes);
            assert_eq!(
                is_token_active(&metadata, current_time),
                expected,
                "Test failed for active_at: {active_at}"
            );
        }
    }

    #[test]
    fn test_from_file_with_valid_token() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("valid_token.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");
        file_path
            .create_with_contents(r#"{"token": "valid_token_here"}"#)
            .unwrap();

        let result = Token::from_file(&file_path).expect("Failed to read token from file");

        assert!(matches!(result, Token::Existing(ref t) if t.expose() == "valid_token_here"));
    }

    #[test]
    fn test_from_file_with_invalid_json() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("invalid_token.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");
        file_path.create_with_contents("not a valid json").unwrap();

        let result = Token::from_file(&file_path);
        let mut err = result.unwrap_err();
        if let Error::InvalidTokenFileFormat { path, .. } = &mut err {
            // Overriding temporary path so we can use snapshot for error message
            *path = "/path/to/bad.json".to_owned();
        }
        assert_snapshot!(err, @"'/path/to/bad.json' is an invalid token file: expected ident at line 1 column 2");
    }

    #[test]
    fn test_from_file_with_no_file() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("nonexistent.json"); // No need to create this file

        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");
        let result = Token::from_file(&file_path);

        assert!(matches!(result, Err(Error::TokenNotFound)));
    }

    #[test]
    fn test_auth_tokens_is_expired() {
        let current_time = current_unix_time_secs();

        // Test with no expiry (should not be expired)
        let tokens_no_expiry = AuthTokens {
            token: Some(Credential::from("test_token".to_string())),
            refresh_token: Some(SecretString::new("refresh_token".to_string())),
            expires_at: None,
        };
        assert!(!tokens_no_expiry.is_expired());

        // Test with future expiry (should not be expired)
        let tokens_future_expiry = AuthTokens {
            token: Some(Credential::from("test_token".to_string())),
            refresh_token: Some(SecretString::new("refresh_token".to_string())),
            expires_at: Some(current_time + 3600), // 1 hour in the future
        };
        assert!(!tokens_future_expiry.is_expired());

        // Test with past expiry (should be expired)
        let tokens_past_expiry = AuthTokens {
            token: Some(Credential::from("test_token".to_string())),
            refresh_token: Some(SecretString::new("refresh_token".to_string())),
            expires_at: Some(current_time - 3600), // 1 hour in the past
        };
        assert!(tokens_past_expiry.is_expired());

        // Test edge case: exactly at expiry time (should be expired)
        let tokens_exact_expiry = AuthTokens {
            token: Some(Credential::from("test_token".to_string())),
            refresh_token: Some(SecretString::new("refresh_token".to_string())),
            expires_at: Some(current_time),
        };
        assert!(tokens_exact_expiry.is_expired());
    }

    #[test]
    fn test_from_auth_file_with_valid_data() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("auth.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");

        let auth_content = r#"{
            "token": "vca_test_token_123",
            "refreshToken": "refresh_token_456",
            "expiresAt": 1234567890
        }"#;
        file_path.create_with_contents(auth_content).unwrap();

        let result = Token::from_auth_file(&file_path).expect("Failed to read auth from file");

        assert_eq!(
            result.token.as_ref().map(|t| t.expose()),
            Some("vca_test_token_123")
        );
        assert_eq!(
            result.refresh_token.as_ref().map(|t| t.expose()),
            Some("refresh_token_456")
        );
        assert_eq!(result.expires_at, Some(1234567890));
    }

    #[test]
    fn test_from_auth_file_with_missing_fields() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("auth.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");

        // Test with only token field
        let auth_content = r#"{"token": "legacy_token_123"}"#;
        file_path.create_with_contents(auth_content).unwrap();

        let result = Token::from_auth_file(&file_path).expect("Failed to read auth from file");

        assert_eq!(
            result.token.as_ref().map(|t| t.expose()),
            Some("legacy_token_123")
        );
        assert_eq!(result.refresh_token, None);
        assert_eq!(result.expires_at, None);
    }

    #[test]
    fn test_from_auth_file_empty_file() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("nonexistent_auth.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");

        let result = Token::from_auth_file(&file_path).expect("Should return empty AuthTokens");

        assert!(result.token.is_none());
        assert!(result.refresh_token.is_none());
        assert_eq!(result.expires_at, None);
    }

    #[test]
    fn test_write_to_auth_file() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("test_auth.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");

        let tokens = AuthTokens {
            token: Some(Credential::from("vca_test_token".to_string())),
            refresh_token: Some(SecretString::new("test_refresh_token".to_string())),
            expires_at: Some(1234567890),
        };

        tokens
            .write_to_auth_file(&file_path)
            .expect("Failed to write auth file");

        // Read back and verify
        let content = file_path
            .read_to_string()
            .expect("Failed to read auth file");
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("Invalid JSON");

        assert_eq!(parsed["token"], "vca_test_token");
        assert_eq!(parsed["refreshToken"], "test_refresh_token");
        assert_eq!(parsed["expiresAt"], 1234567890);

        // Verify the JSON structure includes the expected comments
        assert!(content.contains("This is your Vercel credentials file"));
        assert!(content.contains(
            "https://vercel.com/docs/projects/project-configuration/global-configuration#auth.json"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_write_to_auth_file_sets_restricted_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("test_auth_perms.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");

        let tokens = AuthTokens {
            token: Some(Credential::from("vca_test_token".to_string())),
            refresh_token: Some(SecretString::new("test_refresh_token".to_string())),
            expires_at: Some(1234567890),
        };

        tokens
            .write_to_auth_file(&file_path)
            .expect("Failed to write auth file");

        let metadata = std::fs::metadata(file_path.as_path()).expect("Failed to read metadata");
        let mode = metadata.permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "auth file should have owner-only permissions (0o600), got {mode:o}"
        );
    }

    #[tokio::test]
    async fn test_refresh_token_missing_refresh_token() {
        let tokens = AuthTokens {
            token: Some(Credential::from("vca_test_token".to_string())),
            refresh_token: None, // No refresh token
            expires_at: Some(current_unix_time_secs() - 3600),
        };

        let result = tokens.refresh_token().await;
        assert!(matches!(result, Err(Error::TokenNotFound)));
    }

    #[tokio::test]
    async fn test_exchange_legacy_token() {
        let mock = MockServer::start_async().await;
        let exchange = mock
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/login/oauth/token")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(format!(
                        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange&client_id={}&subject_token=legacy-token&subject_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token",
                        crate::device_flow::TURBOREPO_CLIENT_ID
                    ));
                then.status(200).body(
                    r#"{"access_token":"turbo-scoped-token","refresh_token":"turbo-refresh-token","expires_in":1800}"#,
                );
            })
            .await;

        let exchanged = AuthTokens {
            token: Some(Credential::from("legacy-token".to_string())),
            refresh_token: None,
            expires_at: None,
        }
        .exchange_token_with_url(&mock.url("/login/oauth/token"))
        .await
        .expect("Failed to exchange legacy token");

        exchange.assert_async().await;
        assert_eq!(
            exchanged.token.as_ref().map(|token| token.expose()),
            Some("turbo-scoped-token")
        );
        assert_eq!(
            exchanged.refresh_token.as_ref().map(|token| token.expose()),
            Some("turbo-refresh-token")
        );
        assert!(exchanged.expires_at.is_some());
    }

    #[tokio::test]
    async fn test_exchange_legacy_token_without_refresh_token() {
        let mock = MockServer::start_async().await;
        let exchange = mock
            .mock_async(|when, then| {
                when.method(POST).path("/login/oauth/token");
                then.status(200)
                    .body(r#"{"access_token":"turbo-scoped-token","expires_in":1800}"#);
            })
            .await;

        let exchanged = AuthTokens {
            token: Some(Credential::from("legacy-token".to_string())),
            refresh_token: Some(SecretString::new("legacy-refresh-token".to_string())),
            expires_at: None,
        }
        .exchange_token_with_url(&mock.url("/login/oauth/token"))
        .await
        .expect("Failed to exchange legacy token");

        exchange.assert_async().await;
        assert_eq!(
            exchanged.token.as_ref().map(|token| token.expose()),
            Some("turbo-scoped-token")
        );
        assert!(exchanged.refresh_token.is_none());
    }

    #[test]
    fn test_auth_tokens_roundtrip() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("roundtrip_auth.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");

        let original_tokens = AuthTokens {
            token: Some(Credential::from("vca_roundtrip_token".to_string())),
            refresh_token: Some(SecretString::new("roundtrip_refresh_token".to_string())),
            expires_at: Some(1234567890),
        };

        // Write tokens to file
        original_tokens
            .write_to_auth_file(&file_path)
            .expect("Failed to write auth file");

        // Read tokens back from file
        let read_tokens = Token::from_auth_file(&file_path).expect("Failed to read auth file");

        // Verify they match
        assert_eq!(
            original_tokens.token.as_ref().map(|t| t.expose()),
            read_tokens.token.as_ref().map(|t| t.expose())
        );
        assert_eq!(
            original_tokens.refresh_token.as_ref().map(|t| t.expose()),
            read_tokens.refresh_token.as_ref().map(|t| t.expose())
        );
        assert_eq!(original_tokens.expires_at, read_tokens.expires_at);
    }

    #[test]
    fn test_write_to_config_file_preserves_existing_fields() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("config.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path.clone())
            .expect("Failed to create AbsoluteSystemPathBuf");
        file_path
            .create_with_contents(r#"{"apiUrl":"https://example.com","teamSlug":"acme"}"#)
            .expect("Failed to write config file");

        let auth_tokens = AuthTokens {
            token: Some(Credential::from("token-123".to_string())),
            refresh_token: Some(SecretString::new("refresh-456".to_string())),
            expires_at: Some(12345),
        };

        auth_tokens
            .write_to_config_file(&file_path)
            .expect("Failed to update config file");

        let content = std::fs::read_to_string(tmp_path).expect("Failed to read config file");
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("Invalid JSON");

        assert_eq!(parsed["apiUrl"], "https://example.com");
        assert_eq!(parsed["teamSlug"], "acme");
        assert_eq!(parsed["token"], "token-123");
        assert_eq!(parsed["refreshToken"], "refresh-456");
        assert_eq!(parsed["expiresAt"], 12345);
    }

    #[test]
    fn test_write_to_config_file_clears_stale_refresh_metadata() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("config.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path.clone())
            .expect("Failed to create AbsoluteSystemPathBuf");
        file_path
            .create_with_contents(
                r#"{"teamSlug":"acme","token":"old-token","refreshToken":"old-refresh","expiresAt":12345}"#,
            )
            .expect("Failed to write config file");

        let auth_tokens = AuthTokens {
            token: Some(Credential::from("new-token".to_string())),
            refresh_token: None,
            expires_at: None,
        };

        auth_tokens
            .write_to_config_file(&file_path)
            .expect("Failed to update config file");

        let content = std::fs::read_to_string(tmp_path).expect("Failed to read config file");
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("Invalid JSON");

        assert_eq!(parsed["teamSlug"], "acme");
        assert_eq!(parsed["token"], "new-token");
        assert!(parsed.get("refreshToken").is_none());
        assert!(parsed.get("expiresAt").is_none());
    }

    #[test]
    fn test_clear_from_config_file_preserves_non_auth_fields() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("config.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path.clone())
            .expect("Failed to create AbsoluteSystemPathBuf");
        file_path
            .create_with_contents(
                r#"{"teamSlug":"acme","token":"old-token","refreshToken":"old-refresh","expiresAt":12345}"#,
            )
            .expect("Failed to write config file");

        AuthTokens::clear_from_config_file(&file_path).expect("Failed to clear config file");

        let content = std::fs::read_to_string(tmp_path).expect("Failed to read config file");
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("Invalid JSON");

        assert_eq!(parsed["teamSlug"], "acme");
        assert!(parsed.get("token").is_none());
        assert!(parsed.get("refreshToken").is_none());
        assert!(parsed.get("expiresAt").is_none());
    }

    enum MockErrorType {
        Error,
        Forbidden,
        /// A 403 with no body to parse, which the API client reports as a
        /// transport error.
        RejectedResponse,
    }
    enum MockCachingResponse {
        CachingStatus(bool),
        Error(MockErrorType),
    }

    struct MockCacheClient {
        pub response: MockCachingResponse,
    }

    impl CacheClient for MockCacheClient {
        async fn get_artifact(
            &self,
            _hash: &str,
            _token: &Credential,
            _team_id: Option<&str>,
            _team_slug: Option<&str>,
            _method: Method,
        ) -> Result<Option<Response>, turborepo_api_client::Error> {
            unimplemented!()
        }

        async fn fetch_artifact(
            &self,
            _hash: &str,
            _token: &Credential,
            _team_id: Option<&str>,
            _team_slug: Option<&str>,
        ) -> Result<Option<Response>, turborepo_api_client::Error> {
            unimplemented!()
        }

        async fn put_artifact(
            &self,
            _hash: &str,
            _artifact_body: impl turborepo_api_client::Stream<
                Item = Result<turborepo_api_client::Bytes, turborepo_api_client::Error>,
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
        ) -> Result<(), turborepo_api_client::Error> {
            unimplemented!()
        }

        async fn artifact_exists(
            &self,
            _hash: &str,
            _token: &Credential,
            _team_id: Option<&str>,
            _team_slug: Option<&str>,
        ) -> Result<Option<Response>, turborepo_api_client::Error> {
            unimplemented!()
        }

        async fn get_caching_status(
            &self,
            _token: &Credential,
            _team_id: Option<&str>,
            _team_slug: Option<&str>,
        ) -> Result<CachingStatusResponse, turborepo_api_client::Error> {
            match self.response {
                MockCachingResponse::CachingStatus(status) => {
                    let caching_status = if status {
                        CachingStatus::Enabled
                    } else {
                        CachingStatus::Disabled
                    };
                    Ok(CachingStatusResponse {
                        status: caching_status,
                        read_only: false,
                    })
                }
                MockCachingResponse::Error(MockErrorType::Error) => {
                    Err(turborepo_api_client::Error::UnknownStatus {
                        code: "error".to_string(),
                        message: "Error fetching caching status".to_string(),
                        backtrace: Backtrace::capture(),
                    })
                }
                MockCachingResponse::Error(MockErrorType::Forbidden) => {
                    Err(turborepo_api_client::Error::UnknownStatus {
                        code: "forbidden".to_string(),
                        message: "Forbidden from accessing cache".to_string(),
                        backtrace: Backtrace::capture(),
                    })
                }
                MockCachingResponse::Error(MockErrorType::RejectedResponse) => {
                    Err(turborepo_api_client::Error::ReqwestError(
                        reqwest::Response::from(
                            http::Response::builder()
                                .status(reqwest::StatusCode::FORBIDDEN)
                                .body("")
                                .unwrap(),
                        )
                        .error_for_status()
                        .unwrap_err(),
                    ))
                }
            }
        }
    }

    #[tokio::test]
    async fn test_has_cache_access_granted() {
        let mock = MockCacheClient {
            response: MockCachingResponse::CachingStatus(true),
        };

        let token = Token::existing("existing_token".to_string());
        let team_info = TeamInfo {
            id: "team_id",
            slug: "team_slug",
        };

        let result = token
            .has_cache_access(&mock, Some(team_info.id), Some(team_info.slug))
            .await;
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn test_cache_access_denied() {
        let mock = MockCacheClient {
            response: MockCachingResponse::Error(MockErrorType::Forbidden),
        };

        let token = Token::existing("existing_token".to_string());
        let team_info = TeamInfo {
            id: "team_id",
            slug: "team_slug",
        };

        let result = token
            .has_cache_access(&mock, Some(team_info.id), Some(team_info.slug))
            .await;
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn test_cache_access_denied_by_a_bare_403() {
        let mock = MockCacheClient {
            response: MockCachingResponse::Error(MockErrorType::RejectedResponse),
        };

        let token = Token::existing("existing_token".to_string());
        let team_info = TeamInfo {
            id: "team_id",
            slug: "team_slug",
        };

        let result = token
            .has_cache_access(&mock, Some(team_info.id), Some(team_info.slug))
            .await;
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn test_caching_status_errored() {
        let mock = MockCacheClient {
            response: MockCachingResponse::Error(MockErrorType::Error),
        };

        let token = Token::existing("existing_token".to_string());
        let team_info = TeamInfo {
            id: "team_id",
            slug: "team_slug",
        };

        let result = token
            .has_cache_access(&mock, Some(team_info.id), Some(team_info.slug))
            .await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::APIError(_)));
    }

    struct MockTokenClient {
        metadata_response: Option<ResponseTokenMetadata>,
        should_fail: bool,
    }

    impl TokenClient for MockTokenClient {
        async fn get_metadata(
            &self,
            _token: &Credential,
        ) -> turborepo_api_client::Result<ResponseTokenMetadata> {
            if self.should_fail {
                return Err(turborepo_api_client::Error::UnknownStatus {
                    code: "error".to_string(),
                    message: "Failed to get metadata".to_string(),
                    backtrace: Backtrace::capture(),
                });
            }

            if let Some(metadata) = &self.metadata_response {
                Ok(metadata.clone())
            } else {
                Ok(ResponseTokenMetadata {
                    scopes: vec![],
                    active_at: current_unix_time() - 100,
                    client_id: None,
                })
            }
        }

        async fn delete_token(&self, _token: &Credential) -> turborepo_api_client::Result<()> {
            if self.should_fail {
                return Err(turborepo_api_client::Error::UnknownStatus {
                    code: "error".to_string(),
                    message: "Failed to delete token".to_string(),
                    backtrace: Backtrace::capture(),
                });
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_token_invalidate() {
        let token = Token::new("test-token".to_string());

        // Test successful invalidation
        let client = MockTokenClient {
            metadata_response: None,
            should_fail: false,
        };
        assert!(token.invalidate(&client).await.is_ok());

        // Test failed invalidation
        let client = MockTokenClient {
            metadata_response: None,
            should_fail: true,
        };
        assert!(token.invalidate(&client).await.is_err());
    }

    #[tokio::test]
    async fn test_token_is_active() {
        let token = Token::new("test-token".to_string());
        let current_time = current_unix_time();

        // Test active token
        let client = MockTokenClient {
            metadata_response: Some(ResponseTokenMetadata {
                scopes: vec![],
                active_at: current_time - 100,
                client_id: None,
            }),
            should_fail: false,
        };
        assert!(token.is_active(&client).await.unwrap());

        // Test inactive token (future active_at)
        let client = MockTokenClient {
            metadata_response: Some(ResponseTokenMetadata {
                active_at: current_time + 1000,
                scopes: vec![],
                client_id: None,
            }),
            should_fail: false,
        };
        assert!(!token.is_active(&client).await.unwrap());

        // Test failed metadata fetch
        let client = MockTokenClient {
            metadata_response: None,
            should_fail: true,
        };
        assert!(token.is_active(&client).await.is_err());
    }

    #[test]
    fn test_from_file_rejects_empty_token() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("empty_token.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");
        file_path.create_with_contents(r#"{"token": ""}"#).unwrap();

        let result = Token::from_file(&file_path);
        assert!(matches!(result, Err(Error::TokenNotFound)));
    }

    #[test]
    fn test_from_file_with_missing_token_field() {
        let tmp_dir = tempdir().expect("Failed to create temp dir");
        let tmp_path = tmp_dir.path().join("missing_token.json");
        let file_path = AbsoluteSystemPathBuf::try_from(tmp_path)
            .expect("Failed to create AbsoluteSystemPathBuf");
        file_path
            .create_with_contents(r#"{"other_field": "value"}"#)
            .unwrap();

        let result = Token::from_file(&file_path);
        assert!(matches!(result, Err(Error::TokenNotFound)));
    }

    struct MockSSOTokenClient {
        metadata_response: Option<ResponseTokenMetadata>,
    }

    impl TokenClient for MockSSOTokenClient {
        async fn get_metadata(
            &self,
            _token: &Credential,
        ) -> turborepo_api_client::Result<ResponseTokenMetadata> {
            if let Some(metadata) = &self.metadata_response {
                Ok(metadata.clone())
            } else {
                Ok(ResponseTokenMetadata {
                    scopes: vec![],
                    active_at: current_unix_time() - 100,
                    client_id: None,
                })
            }
        }

        async fn delete_token(&self, _token: &Credential) -> turborepo_api_client::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_handle_sso_token_error_forbidden_with_invalid_token_error() {
        let token = Token::new("test-token".to_string());
        let client = MockSSOTokenClient {
            metadata_response: Some(ResponseTokenMetadata {
                scopes: vec![],
                active_at: current_unix_time() - 100,
                client_id: None,
            }),
        };

        let errorful_response = reqwest::Response::from(
            http::Response::builder()
                .status(reqwest::StatusCode::FORBIDDEN)
                .body("")
                .unwrap(),
        );

        let result = token
            .handle_sso_token_error(&client, errorful_response.error_for_status().unwrap_err())
            .await;
        assert!(matches!(
            result,
            Err(Error::APIError(
                turborepo_api_client::Error::InvalidToken { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn test_handle_sso_token_error_non_forbidden() {
        let token = Token::new("test-token".to_string());
        let client = MockSSOTokenClient {
            metadata_response: None,
        };

        let errorful_response = reqwest::Response::from(
            http::Response::builder()
                .status(reqwest::StatusCode::INTERNAL_SERVER_ERROR)
                .body("")
                .unwrap(),
        );

        let result = token
            .handle_sso_token_error(&client, errorful_response.error_for_status().unwrap_err())
            .await;
        assert!(matches!(
            result,
            Err(Error::APIError(turborepo_api_client::Error::ReqwestError(
                _
            )))
        ));
    }

    #[tokio::test]
    async fn test_token_user_fetch() {
        let token = Token::new("valid-token".to_string());

        // Test successful user fetch
        let success_client = MockUserClient::new(true);
        let user_result = token.user(&success_client).await;
        assert!(user_result.is_ok());
        let user = user_result.unwrap();
        assert_eq!(user.id, "test_user_id");
        assert_eq!(user.username, "test_user");
        assert_eq!(user.email, "test@example.com");
        assert_eq!(user.name, Some("Test User".to_string()));
    }

    #[tokio::test]
    async fn test_token_user_fetch_with_empty_token() {
        // Test with empty token
        let empty_token = Token::new("".to_string());
        let user_result = empty_token.user(&MockUserClient::new(true)).await;
        assert!(user_result.is_err());
        assert!(matches!(user_result.unwrap_err(), Error::APIError(_)));
    }

    #[tokio::test]
    async fn test_empty_token_user_fetch_returns_api_error() {
        let empty_token = Token::new("".to_string());
        let user_result = empty_token.user(&MockUserClient::new(true)).await;
        assert!(user_result.is_err());
        assert!(matches!(user_result.unwrap_err(), Error::APIError(_)));
    }

    #[test]
    fn token_debug_redacts_value() {
        let existing = Token::existing("my-secret-existing-token".to_string());
        let new = Token::new("my-secret-new-token".to_string());
        let existing_debug = format!("{:?}", existing);
        let new_debug = format!("{:?}", new);
        assert!(
            !existing_debug.contains("my-secret-existing-token"),
            "Debug output should not contain the raw token"
        );
        assert!(
            !new_debug.contains("my-secret-new-token"),
            "Debug output should not contain the raw token"
        );
        assert!(existing_debug.contains("***"));
        assert!(new_debug.contains("***"));
    }

    #[test]
    fn auth_tokens_debug_redacts_secrets() {
        let tokens = AuthTokens {
            token: Some(Credential::from("access-token-123".to_string())),
            refresh_token: Some(SecretString::new("refresh-456".to_string())),
            expires_at: Some(12345),
        };
        let debug = format!("{:?}", tokens);
        assert!(
            !debug.contains("access-token-123"),
            "Debug output should not contain the access token"
        );
        assert!(
            !debug.contains("refresh-456"),
            "Debug output should not contain the refresh token"
        );
        assert!(debug.contains("***"));
        assert!(debug.contains("12345"));
    }
}
