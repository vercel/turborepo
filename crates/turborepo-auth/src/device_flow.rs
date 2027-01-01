//! OAuth 2.0 Device Authorization Grant (RFC 8628) implementation.
//!
//! This module handles the "device flow" login for Vercel:
//! 1. [`discover`] — fetch OIDC metadata from the issuer
//! 2. [`device_authorization_request`] — request a device code
//! 3. [`poll_for_token`] — poll until the user completes authentication
use std::{future::Future, sync::LazyLock, time::Duration};

use reqwest::header;
use serde::Deserialize;
use url::Url;

use crate::Error;

const DEFAULT_VERCEL_ISSUER: &str = "https://vercel.com";
pub(crate) const TURBOREPO_CLIENT_ID: &str = "cl_kyUx2zVvA4MGptBohkmtYHJly2XltXzD";
const DEVICE_FLOW_SCOPE: &str = "openid profile email offline_access";
const DEVICE_TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const SLOW_DOWN_INCREMENT: Duration = Duration::from_secs(5);
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// OIDC Authorization Server metadata (RFC 8414).
/// Fetched from the issuer's `.well-known/openid-configuration` endpoint.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) struct AuthorizationServerMetadata {
    pub issuer: String,
    pub device_authorization_endpoint: String,
    pub token_endpoint: String,
    pub revocation_endpoint: String,
    pub introspection_endpoint: String,
}

/// Response from the device authorization endpoint (RFC 8628 §3.2).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) struct DeviceAuthorizationResponse {
    pub device_code: String,
    /// The short code the user must confirm at the verification URI.
    /// Per RFC 8628 §3.3 the user code MUST be displayed so users can verify
    /// it matches what the authorization server shows — this is an
    /// anti-phishing measure.
    pub user_code: String,
    pub verification_uri: String,
    /// Per RFC 8628 §3.2 this is OPTIONAL, but Vercel always provides it.
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    /// Polling interval in seconds. Defaults to 5 per the RFC if absent.
    #[serde(default = "default_poll_interval")]
    pub interval: u64,
}

fn default_poll_interval() -> u64 {
    5
}

/// Token set returned on successful device code exchange (RFC 8628 §3.5).
/// Contains the access token, optional refresh token, and expiration.
///
/// Fields are plain `String`s because `SecretString` does not implement
/// `Deserialize`. Use `into_inner` methods to extract and wrap in
/// `SecretString` at call sites. The custom `Debug` impl redacts secrets.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TokenSet {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: u64,
    pub refresh_token: Option<String>,
    pub scope: Option<String>,
}

impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSet")
            .field("access_token", &"***")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .field("scope", &self.scope)
            .finish()
    }
}

/// OAuth 2.0 error response body (RFC 6749 §5.2).
/// Used to parse error codes during device code polling.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
struct OAuthErrorResponse {
    error: String,
    error_description: Option<String>,
}

static USER_AGENT: LazyLock<String> = LazyLock::new(|| {
    let host = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    format!("{host} @ turbo")
});

fn truncate(s: &str, max: usize) -> &str {
    match s.floor_char_boundary(max) {
        boundary if boundary < s.len() => &s[..boundary],
        _ => s,
    }
}

/// Derive the OIDC issuer URL from a login URL.
/// If the login URL is a trusted Vercel URL, use the default Vercel issuer.
/// Otherwise fall back to `https://` + host of the login URL to support
/// self-hosted/enterprise deployments.
/// Non-HTTPS schemes are rejected to prevent token exchange over plaintext.
fn issuer_from_login_url(login_url: &str) -> Result<String, Error> {
    if turborepo_api_client::is_vercel_url(login_url) {
        return Ok(DEFAULT_VERCEL_ISSUER.to_string());
    }
    if let Ok(parsed) = Url::parse(login_url) {
        if parsed.scheme() != "https" {
            return Err(Error::DiscoveryFailed {
                message: format!("login URL must use https://, got {}://", parsed.scheme()),
            });
        }
        Ok(format!(
            "https://{}",
            parsed.host_str().unwrap_or("vercel.com")
        ))
    } else {
        Ok(DEFAULT_VERCEL_ISSUER.to_string())
    }
}

/// Validate that all endpoint URLs in the metadata are under the issuer's
/// domain (same host or a subdomain) with the same scheme. This prevents
/// a compromised discovery document from redirecting token requests to
/// an attacker-controlled server.
///
/// For example, issuer `https://vercel.com` allows endpoints on
/// `https://api.vercel.com` but not `https://evil.com`.
fn validate_endpoint_origins(metadata: &AuthorizationServerMetadata) -> Result<(), Error> {
    let issuer_url = Url::parse(&metadata.issuer).map_err(|_| Error::DiscoveryFailed {
        message: format!("invalid issuer URL: {}", metadata.issuer),
    })?;
    let issuer_host = issuer_url.host_str().unwrap_or("");
    let issuer_scheme = issuer_url.scheme();
    let vercel_issuer = turborepo_api_client::is_vercel_origin(&issuer_url);

    for (name, endpoint) in [
        (
            "device_authorization_endpoint",
            &metadata.device_authorization_endpoint,
        ),
        ("token_endpoint", &metadata.token_endpoint),
        ("revocation_endpoint", &metadata.revocation_endpoint),
        ("introspection_endpoint", &metadata.introspection_endpoint),
    ] {
        let endpoint_url = Url::parse(endpoint).map_err(|_| Error::DiscoveryFailed {
            message: format!("invalid {name} URL: {endpoint}"),
        })?;
        let origin_ok = if vercel_issuer {
            turborepo_api_client::is_vercel_origin(&endpoint_url)
        } else {
            endpoint_url.scheme() == issuer_scheme
                && endpoint_url.username().is_empty()
                && endpoint_url.password().is_none()
                && endpoint_url.host_str().is_some_and(|ep_host| {
                    ep_host == issuer_host || ep_host.ends_with(&format!(".{issuer_host}"))
                })
        };

        if !origin_ok {
            return Err(Error::DiscoveryFailed {
                message: format!(
                    "{name} origin mismatch: expected {issuer_scheme}://*{issuer_host}, got \
                     {endpoint}"
                ),
            });
        }
    }
    Ok(())
}

/// Fetch OIDC discovery metadata from the issuer.
///
/// The issuer is derived from `login_url`: Vercel-hosted URLs use
/// `https://vercel.com`, other URLs use their own scheme + host.
pub(crate) async fn discover(
    client: &reqwest::Client,
    login_url: &str,
) -> Result<AuthorizationServerMetadata, Error> {
    let issuer = issuer_from_login_url(login_url)?;
    let url = format!("{issuer}/.well-known/openid-configuration");
    let response = client
        .get(&url)
        .header(header::ACCEPT, "application/json")
        .header(header::USER_AGENT, USER_AGENT.as_str())
        .send()
        .await
        .map_err(|e| Error::DiscoveryFailed {
            message: e.to_string(),
        })?;

    if !response.status().is_success() {
        return Err(Error::DiscoveryFailed {
            message: format!("HTTP {}", response.status()),
        });
    }

    let metadata: AuthorizationServerMetadata =
        response.json().await.map_err(|e| Error::DiscoveryFailed {
            message: e.to_string(),
        })?;

    if metadata.issuer != issuer {
        return Err(Error::DiscoveryFailed {
            message: format!(
                "issuer mismatch: expected {issuer}, got {}",
                metadata.issuer
            ),
        });
    }

    validate_endpoint_origins(&metadata)?;

    Ok(metadata)
}

/// Request device authorization (RFC 8628 §3.1).
pub(crate) async fn device_authorization_request(
    client: &reqwest::Client,
    metadata: &AuthorizationServerMetadata,
) -> Result<DeviceAuthorizationResponse, Error> {
    let response = client
        .post(&metadata.device_authorization_endpoint)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::USER_AGENT, USER_AGENT.as_str())
        .form(&[
            ("client_id", TURBOREPO_CLIENT_ID),
            ("scope", DEVICE_FLOW_SCOPE),
        ])
        .send()
        .await
        .map_err(|e| Error::DeviceAuthorizationFailed {
            message: e.to_string(),
        })?;

    if !response.status().is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(Error::DeviceAuthorizationFailed {
            message: format!("server returned: {}", truncate(&text, 512)),
        });
    }

    response
        .json()
        .await
        .map_err(|e| Error::DeviceAuthorizationFailed {
            message: e.to_string(),
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PollState {
    interval: Duration,
    expires_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollPrecheck {
    SleepAndRequest(Duration),
    Expired,
}

#[derive(Debug)]
enum PollResponse {
    Success(TokenSet),
    InvalidTokenPayload(String),
    ErrorBody(String),
    TimedOut,
    TransportError(String),
}

#[derive(Debug)]
enum PollDecision {
    Continue,
    Complete(TokenSet),
    Fail(Error),
}

impl PollState {
    fn new(interval_secs: u64, expires_at: u64) -> Self {
        Self {
            interval: Duration::from_secs(interval_secs),
            expires_at,
        }
    }

    fn before_poll(&self, now_secs: u64) -> PollPrecheck {
        if now_secs >= self.expires_at {
            PollPrecheck::Expired
        } else {
            PollPrecheck::SleepAndRequest(self.interval)
        }
    }

    fn on_response(&mut self, response: PollResponse) -> PollDecision {
        match response {
            PollResponse::Success(tokens) => PollDecision::Complete(tokens),
            PollResponse::InvalidTokenPayload(message) => {
                PollDecision::Fail(Error::DeviceAuthorizationFailed {
                    message: format!("failed to parse token response: {message}"),
                })
            }
            PollResponse::TimedOut => {
                self.interval = self.interval.saturating_mul(2).min(MAX_POLL_INTERVAL);
                PollDecision::Continue
            }
            PollResponse::TransportError(message) => {
                PollDecision::Fail(Error::DeviceAuthorizationFailed { message })
            }
            PollResponse::ErrorBody(error_body) => {
                match serde_json::from_str::<OAuthErrorResponse>(&error_body) {
                    Ok(err) => match err.error.as_str() {
                        "authorization_pending" => PollDecision::Continue,
                        "slow_down" => {
                            // RFC 8628 §3.5: increase polling interval by 5 seconds
                            self.interval = self
                                .interval
                                .saturating_add(SLOW_DOWN_INCREMENT)
                                .min(MAX_POLL_INTERVAL);
                            PollDecision::Continue
                        }
                        "access_denied" => PollDecision::Fail(Error::AuthorizationDenied),
                        "expired_token" => PollDecision::Fail(Error::DeviceCodeExpired),
                        _ => PollDecision::Fail(Error::OAuthError {
                            code: err.error,
                            description: err.error_description,
                        }),
                    },
                    Err(_) => PollDecision::Fail(Error::DeviceAuthorizationFailed {
                        message: format!("unexpected response: {}", truncate(&error_body, 512)),
                    }),
                }
            }
        }
    }
}

async fn poll_for_token_with<Now, Sleep, SleepFut, Request, RequestFut>(
    interval_secs: u64,
    expires_at: u64,
    mut now_secs: Now,
    mut sleep: Sleep,
    mut request: Request,
) -> Result<TokenSet, Error>
where
    Now: FnMut() -> u64,
    Sleep: FnMut(Duration) -> SleepFut,
    SleepFut: Future<Output = ()>,
    Request: FnMut() -> RequestFut,
    RequestFut: Future<Output = PollResponse>,
{
    let mut state = PollState::new(interval_secs, expires_at);

    loop {
        let delay = match state.before_poll(now_secs()) {
            PollPrecheck::Expired => return Err(Error::DeviceCodeExpired),
            PollPrecheck::SleepAndRequest(delay) => delay,
        };

        sleep(delay).await;

        match state.on_response(request().await) {
            PollDecision::Continue => continue,
            PollDecision::Complete(tokens) => return Ok(tokens),
            PollDecision::Fail(err) => return Err(err),
        }
    }
}

/// Poll for token completion (RFC 8628 §3.4 + §3.5).
///
/// This blocks until the user completes authentication, the device code
/// expires, or the user denies access. The polling interval is increased
/// on `slow_down` errors (+5s per RFC) and doubled on connection timeouts,
/// capped at [`MAX_POLL_INTERVAL`].
pub(crate) async fn poll_for_token(
    client: &reqwest::Client,
    metadata: &AuthorizationServerMetadata,
    device_code: &str,
    interval_secs: u64,
    expires_at: u64,
) -> Result<TokenSet, Error> {
    poll_for_token_with(
        interval_secs,
        expires_at,
        crate::current_unix_time_secs,
        tokio::time::sleep,
        || async {
            let result = client
                .post(&metadata.token_endpoint)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::USER_AGENT, USER_AGENT.as_str())
                .timeout(DEVICE_TOKEN_REQUEST_TIMEOUT)
                .form(&[
                    ("client_id", TURBOREPO_CLIENT_ID),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("device_code", device_code),
                ])
                .send()
                .await;

            let response = match result {
                Ok(r) => r,
                Err(e) if e.is_timeout() => return PollResponse::TimedOut,
                Err(e) => return PollResponse::TransportError(e.to_string()),
            };

            if response.status().is_success() {
                match response.json::<TokenSet>().await {
                    Ok(tokens) => PollResponse::Success(tokens),
                    Err(e) => PollResponse::InvalidTokenPayload(e.to_string()),
                }
            } else {
                PollResponse::ErrorBody(response.text().await.unwrap_or_default())
            }
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn device_authorization_sends_user_agent_header() {
        let server = httpmock::MockServer::start_async().await;
        let host = hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "unknown".to_string());
        let expected_user_agent = format!("{host} @ turbo");
        let authorization = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/device")
                    .header("user-agent", expected_user_agent.as_str());
                then.status(200).body(
                    r#"{
                        "device_code": "dc_abc",
                        "user_code": "ABCD-1234",
                        "verification_uri": "https://vercel.com/device",
                        "expires_in": 900
                    }"#,
                );
            })
            .await;
        let metadata = AuthorizationServerMetadata {
            issuer: "https://vercel.com".to_string(),
            device_authorization_endpoint: server.url("/device"),
            token_endpoint: server.url("/token"),
            revocation_endpoint: server.url("/revoke"),
            introspection_endpoint: server.url("/introspect"),
        };

        let response = device_authorization_request(&reqwest::Client::new(), &metadata)
            .await
            .expect("device authorization request should succeed");

        assert_eq!(response.device_code, "dc_abc");
        authorization.assert_async().await;
    }

    #[test]
    fn test_current_unix_time_secs_reasonable() {
        let now = crate::current_unix_time_secs();
        assert!(now > 1_700_000_000);
    }

    #[test]
    fn token_set_debug_redacts_secrets() {
        let ts = TokenSet {
            access_token: "super-secret-access-token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3600,
            refresh_token: Some("super-secret-refresh-token".to_string()),
            scope: Some("offline_access".to_string()),
        };
        let debug = format!("{:?}", ts);
        assert!(
            !debug.contains("super-secret-access-token"),
            "Debug output must not contain the raw access token"
        );
        assert!(
            !debug.contains("super-secret-refresh-token"),
            "Debug output must not contain the raw refresh token"
        );
        assert!(debug.contains("***"));
        assert!(debug.contains("Bearer"));
        assert!(debug.contains("3600"));
    }

    #[test]
    fn test_issuer_from_login_url_vercel() {
        assert_eq!(
            issuer_from_login_url("https://vercel.com/api").unwrap(),
            "https://vercel.com"
        );
        assert_eq!(
            issuer_from_login_url("https://api.vercel.com").unwrap(),
            "https://vercel.com"
        );
    }

    #[test]
    fn test_issuer_from_login_url_self_hosted() {
        assert_eq!(
            issuer_from_login_url("https://my-company.example.com/api").unwrap(),
            "https://my-company.example.com"
        );
        assert_eq!(
            issuer_from_login_url("https://vercel.com.attacker.test/api").unwrap(),
            "https://vercel.com.attacker.test"
        );
        assert_eq!(
            issuer_from_login_url("https://attacker.test/vercel.com").unwrap(),
            "https://attacker.test"
        );
    }

    #[test]
    fn test_issuer_from_login_url_rejects_http() {
        let result = issuer_from_login_url("http://my-company.example.com/api");
        assert!(result.is_err());
    }

    #[test]
    fn test_issuer_from_login_url_fallback() {
        assert_eq!(
            issuer_from_login_url("not-a-url").unwrap(),
            "https://vercel.com"
        );
    }

    #[test]
    fn test_truncate() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 5), "hello");
    }

    #[test]
    fn test_deserialize_token_set() {
        let json = r#"{
            "access_token": "tok_abc",
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": "ref_xyz",
            "scope": "offline_access"
        }"#;
        let ts: TokenSet = serde_json::from_str(json).unwrap();
        assert_eq!(ts.access_token, "tok_abc");
        assert_eq!(ts.token_type, "Bearer");
        assert_eq!(ts.expires_in, 3600);
        assert_eq!(ts.refresh_token.as_deref(), Some("ref_xyz"));
        assert_eq!(ts.scope.as_deref(), Some("offline_access"));
    }

    #[test]
    fn test_deserialize_token_set_minimal() {
        let json = r#"{
            "access_token": "tok",
            "token_type": "Bearer",
            "expires_in": 60
        }"#;
        let ts: TokenSet = serde_json::from_str(json).unwrap();
        assert_eq!(ts.access_token, "tok");
        assert!(ts.refresh_token.is_none());
        assert!(ts.scope.is_none());
    }

    #[test]
    fn test_deserialize_device_auth_response_defaults() {
        let json = r#"{
            "device_code": "dc_abc",
            "user_code": "ABCD-1234",
            "verification_uri": "https://vercel.com/device",
            "expires_in": 900
        }"#;
        let resp: DeviceAuthorizationResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.device_code, "dc_abc");
        assert!(resp.verification_uri_complete.is_none());
        assert_eq!(resp.interval, 5);
    }

    #[test]
    fn test_validate_endpoint_origins_same_host() {
        let metadata = AuthorizationServerMetadata {
            issuer: "https://vercel.com".to_string(),
            device_authorization_endpoint: "https://vercel.com/api/device".to_string(),
            token_endpoint: "https://vercel.com/api/token".to_string(),
            revocation_endpoint: "https://vercel.com/api/revoke".to_string(),
            introspection_endpoint: "https://vercel.com/api/introspect".to_string(),
        };
        assert!(validate_endpoint_origins(&metadata).is_ok());
    }

    #[test]
    fn test_validate_endpoint_origins_subdomain() {
        let metadata = AuthorizationServerMetadata {
            issuer: "https://vercel.com".to_string(),
            device_authorization_endpoint:
                "https://api.vercel.com/login/oauth/device-authorization".to_string(),
            token_endpoint: "https://api.vercel.com/login/oauth/token".to_string(),
            revocation_endpoint: "https://api.vercel.com/login/oauth/token/revoke".to_string(),
            introspection_endpoint: "https://api.vercel.com/login/oauth/token/introspect"
                .to_string(),
        };
        assert!(validate_endpoint_origins(&metadata).is_ok());
    }

    #[test]
    fn test_validate_endpoint_origins_mismatch() {
        let metadata = AuthorizationServerMetadata {
            issuer: "https://vercel.com".to_string(),
            device_authorization_endpoint: "https://evil.com/api/device".to_string(),
            token_endpoint: "https://vercel.com/api/token".to_string(),
            revocation_endpoint: "https://vercel.com/api/revoke".to_string(),
            introspection_endpoint: "https://vercel.com/api/introspect".to_string(),
        };
        assert!(validate_endpoint_origins(&metadata).is_err());
    }

    #[test]
    fn test_validate_endpoint_origins_rejects_suffix_match() {
        let make = |ep_host: &str| AuthorizationServerMetadata {
            issuer: "https://vercel.com".to_string(),
            device_authorization_endpoint: format!("https://{ep_host}/api/device"),
            token_endpoint: "https://vercel.com/api/token".to_string(),
            revocation_endpoint: "https://vercel.com/api/revoke".to_string(),
            introspection_endpoint: "https://vercel.com/api/introspect".to_string(),
        };
        assert!(validate_endpoint_origins(&make("el.com")).is_err());
        assert!(validate_endpoint_origins(&make("notvercel.com")).is_err());
        assert!(validate_endpoint_origins(&make("evil-vercel.com")).is_err());
        assert!(validate_endpoint_origins(&make("api.vercel.com")).is_ok());
    }

    #[test]
    fn test_validate_endpoint_origins_scheme_mismatch() {
        let metadata = AuthorizationServerMetadata {
            issuer: "https://vercel.com".to_string(),
            device_authorization_endpoint: "http://api.vercel.com/api/device".to_string(),
            token_endpoint: "https://vercel.com/api/token".to_string(),
            revocation_endpoint: "https://vercel.com/api/revoke".to_string(),
            introspection_endpoint: "https://vercel.com/api/introspect".to_string(),
        };
        assert!(validate_endpoint_origins(&metadata).is_err());
    }

    #[test]
    fn test_validate_endpoint_origins_applies_the_vercel_origin_policy() {
        let make = |endpoint: &str| AuthorizationServerMetadata {
            issuer: "https://vercel.com".to_string(),
            device_authorization_endpoint: endpoint.to_string(),
            token_endpoint: "https://api.vercel.com/login/oauth/token".to_string(),
            revocation_endpoint: "https://api.vercel.com/login/oauth/token/revoke".to_string(),
            introspection_endpoint: "https://api.vercel.com/login/oauth/token/introspect"
                .to_string(),
        };
        assert!(validate_endpoint_origins(&make("https://api.vercel.com/api/device")).is_ok());
        assert!(
            validate_endpoint_origins(&make("https://token@api.vercel.com/api/device")).is_err()
        );
        assert!(validate_endpoint_origins(&make("https://api.vercel.com:444/api/device")).is_err());
    }

    fn sample_token_set(token: &str) -> TokenSet {
        TokenSet {
            access_token: token.to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3600,
            refresh_token: Some("rt_123".to_string()),
            scope: Some("offline_access".to_string()),
        }
    }

    #[test]
    fn poll_state_transition_table_enforces_backoff_caps_and_terminal_refusals() {
        let mut state = PollState::new(5, 100);
        assert_eq!(
            state.before_poll(99),
            PollPrecheck::SleepAndRequest(Duration::from_secs(5))
        );
        assert_eq!(state.before_poll(100), PollPrecheck::Expired);
        assert_eq!(state.before_poll(101), PollPrecheck::Expired);

        // Pending keeps the current interval unchanged.
        assert!(matches!(
            state.on_response(PollResponse::ErrorBody(
                r#"{"error":"authorization_pending"}"#.to_string()
            )),
            PollDecision::Continue
        ));
        assert_eq!(state.interval, Duration::from_secs(5));

        // slow_down adds 5s, timeout doubles, both capped at MAX_POLL_INTERVAL.
        assert!(matches!(
            state.on_response(PollResponse::ErrorBody(
                r#"{"error":"slow_down"}"#.to_string()
            )),
            PollDecision::Continue
        ));
        assert_eq!(state.interval, Duration::from_secs(10));

        assert!(matches!(
            state.on_response(PollResponse::TimedOut),
            PollDecision::Continue
        ));
        assert_eq!(state.interval, Duration::from_secs(20));

        assert!(matches!(
            state.on_response(PollResponse::TimedOut),
            PollDecision::Continue
        ));
        assert_eq!(state.interval, Duration::from_secs(40));

        assert!(matches!(
            state.on_response(PollResponse::TimedOut),
            PollDecision::Continue
        ));
        assert_eq!(state.interval, MAX_POLL_INTERVAL);

        assert!(matches!(
            state.on_response(PollResponse::ErrorBody(
                r#"{"error":"slow_down"}"#.to_string()
            )),
            PollDecision::Continue
        ));
        assert_eq!(state.interval, MAX_POLL_INTERVAL);

        // Huge server interval saturates safely under backoff.
        let mut huge = PollState::new(u64::MAX, 100);
        assert!(matches!(
            huge.on_response(PollResponse::TimedOut),
            PollDecision::Continue
        ));
        assert_eq!(huge.interval, MAX_POLL_INTERVAL);

        // Terminal OAuth, payload, and transport outcomes refuse further polling.
        assert!(matches!(
            state.on_response(PollResponse::ErrorBody(
                r#"{"error":"access_denied"}"#.to_string()
            )),
            PollDecision::Fail(Error::AuthorizationDenied)
        ));
        assert!(matches!(
            state.on_response(PollResponse::ErrorBody(
                r#"{"error":"expired_token"}"#.to_string()
            )),
            PollDecision::Fail(Error::DeviceCodeExpired)
        ));
        assert!(matches!(
            state.on_response(PollResponse::ErrorBody(
                r#"{"error":"invalid_grant","error_description":"revoked"}"#.to_string()
            )),
            PollDecision::Fail(Error::OAuthError { code, description })
                if code == "invalid_grant" && description.as_deref() == Some("revoked")
        ));
        let long_body = "x".repeat(700);
        assert!(matches!(
            state.on_response(PollResponse::ErrorBody(long_body)),
            PollDecision::Fail(Error::DeviceAuthorizationFailed { message })
                if message.starts_with("unexpected response: ") && message.len() < 560
        ));
        assert!(matches!(
            state.on_response(PollResponse::InvalidTokenPayload("eof".to_string())),
            PollDecision::Fail(Error::DeviceAuthorizationFailed { message })
                if message.contains("failed to parse token response: eof")
        ));
        assert!(matches!(
            state.on_response(PollResponse::TransportError("reset".to_string())),
            PollDecision::Fail(Error::DeviceAuthorizationFailed { message })
                if message == "reset"
        ));
        assert!(matches!(
            state.on_response(PollResponse::Success(sample_token_set("tok_ok"))),
            PollDecision::Complete(tokens) if tokens.access_token == "tok_ok"
        ));
    }

    mod poll_history_properties {
        use proptest::prelude::*;

        use super::*;

        #[derive(Debug, Clone, Copy)]
        enum PollStep {
            AdvanceClock(u64),
            Pending,
            SlowDown,
            TimedOut,
            Success,
            AccessDenied,
            ExpiredToken,
            UnknownOAuth,
            MalformedError,
            TransportError,
            InvalidPayload,
        }

        fn poll_step_strategy() -> impl Strategy<Value = PollStep> {
            prop_oneof![
                3 => (0u64..15).prop_map(PollStep::AdvanceClock),
                4 => Just(PollStep::Pending),
                3 => Just(PollStep::SlowDown),
                3 => Just(PollStep::TimedOut),
                1 => Just(PollStep::Success),
                1 => Just(PollStep::AccessDenied),
                1 => Just(PollStep::ExpiredToken),
                1 => Just(PollStep::UnknownOAuth),
                1 => Just(PollStep::MalformedError),
                1 => Just(PollStep::TransportError),
                1 => Just(PollStep::InvalidPayload),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn poll_histories_match_backoff_and_termination_oracle(
                initial_interval in 0u64..80,
                ttl in 0u64..80,
                steps in proptest::collection::vec(poll_step_strategy(), 1..48),
            ) {
                let start = 1_000u64;
                let expires_at = start + ttl;
                let mut now = start;
                let mut state = PollState::new(initial_interval, expires_at);
                let mut expected_interval = initial_interval;
                let mut terminated = false;

                for step in steps {
                    if let PollStep::AdvanceClock(delta) = step {
                        now = now.saturating_add(delta);
                        continue;
                    }

                    let precheck = state.before_poll(now);
                    if now >= expires_at {
                        prop_assert_eq!(precheck, PollPrecheck::Expired);
                        terminated = true;
                        break;
                    }
                    prop_assert_eq!(
                        precheck,
                        PollPrecheck::SleepAndRequest(Duration::from_secs(expected_interval))
                    );

                    let response = match step {
                        PollStep::AdvanceClock(_) => unreachable!(),
                        PollStep::Pending => {
                            PollResponse::ErrorBody(r#"{"error":"authorization_pending"}"#.into())
                        }
                        PollStep::SlowDown => {
                            PollResponse::ErrorBody(r#"{"error":"slow_down"}"#.into())
                        }
                        PollStep::TimedOut => PollResponse::TimedOut,
                        PollStep::Success => PollResponse::Success(sample_token_set("tok_gen")),
                        PollStep::AccessDenied => {
                            PollResponse::ErrorBody(r#"{"error":"access_denied"}"#.into())
                        }
                        PollStep::ExpiredToken => {
                            PollResponse::ErrorBody(r#"{"error":"expired_token"}"#.into())
                        }
                        PollStep::UnknownOAuth => {
                            PollResponse::ErrorBody(r#"{"error":"server_error"}"#.into())
                        }
                        PollStep::MalformedError => PollResponse::ErrorBody("<html>502</html>".into()),
                        PollStep::TransportError => PollResponse::TransportError("broken pipe".into()),
                        PollStep::InvalidPayload => PollResponse::InvalidTokenPayload("eof".into()),
                    };

                    let decision = state.on_response(response);
                    match step {
                        PollStep::Pending => {
                            prop_assert!(matches!(decision, PollDecision::Continue));
                        }
                        PollStep::SlowDown => {
                            expected_interval = expected_interval.saturating_add(5).min(60);
                            prop_assert!(matches!(decision, PollDecision::Continue));
                            prop_assert!(state.interval <= MAX_POLL_INTERVAL);
                        }
                        PollStep::TimedOut => {
                            expected_interval = expected_interval.saturating_mul(2).min(60);
                            prop_assert!(matches!(decision, PollDecision::Continue));
                            prop_assert!(state.interval <= MAX_POLL_INTERVAL);
                        }
                        PollStep::Success => {
                            prop_assert!(matches!(decision, PollDecision::Complete(_)));
                            terminated = true;
                            break;
                        }
                        PollStep::AccessDenied => {
                            prop_assert!(matches!(
                                decision,
                                PollDecision::Fail(Error::AuthorizationDenied)
                            ));
                            terminated = true;
                            break;
                        }
                        PollStep::ExpiredToken => {
                            prop_assert!(matches!(
                                decision,
                                PollDecision::Fail(Error::DeviceCodeExpired)
                            ));
                            terminated = true;
                            break;
                        }
                        PollStep::UnknownOAuth => {
                            prop_assert!(
                                matches!(decision, PollDecision::Fail(Error::OAuthError { .. })),
                                "expected OAuthError, got {decision:?}"
                            );
                            terminated = true;
                            break;
                        }
                        PollStep::MalformedError
                        | PollStep::TransportError
                        | PollStep::InvalidPayload => {
                            prop_assert!(
                                matches!(
                                    decision,
                                    PollDecision::Fail(Error::DeviceAuthorizationFailed { .. })
                                ),
                                "expected DeviceAuthorizationFailed, got {decision:?}"
                            );
                            terminated = true;
                            break;
                        }
                        PollStep::AdvanceClock(_) => unreachable!(),
                    }

                    prop_assert_eq!(state.interval, Duration::from_secs(expected_interval));
                }

                if !terminated {
                    prop_assert_eq!(state.interval, Duration::from_secs(expected_interval));
                }
            }
        }
    }

    #[tokio::test]
    async fn poll_for_token_with_synthetic_provider_tracks_backoff_and_refusals() {
        use std::{
            collections::VecDeque,
            sync::{
                Arc, Mutex,
                atomic::{AtomicUsize, Ordering},
            },
        };

        // Retries pending, slow_down (+5s), timeout (x2), then completes on attempt 4.
        let sleeps = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(AtomicUsize::new(0));
        let mut responses = VecDeque::from([
            PollResponse::ErrorBody(r#"{"error":"authorization_pending"}"#.to_string()),
            PollResponse::ErrorBody(r#"{"error":"slow_down"}"#.to_string()),
            PollResponse::TimedOut,
            PollResponse::Success(sample_token_set("tok_final")),
        ]);

        let sleeps_ref = sleeps.clone();
        let requests_ref = requests.clone();
        let tokens = poll_for_token_with(
            5,
            1_000,
            || 900,
            move |delay| {
                let sleeps = sleeps_ref.clone();
                async move {
                    sleeps.lock().unwrap().push(delay);
                }
            },
            move || {
                requests_ref.fetch_add(1, Ordering::SeqCst);
                let next = responses.pop_front().expect("scripted response");
                async move { next }
            },
        )
        .await
        .expect("poll succeeds on 4th attempt");

        assert_eq!(tokens.access_token, "tok_final");
        assert_eq!(requests.load(Ordering::SeqCst), 4);
        assert_eq!(
            *sleeps.lock().unwrap(),
            vec![
                Duration::from_secs(5),
                Duration::from_secs(5),
                Duration::from_secs(10),
                Duration::from_secs(20),
            ]
        );

        // Already-expired deadline issues zero sleeps and zero requests.
        let expired_requests = Arc::new(AtomicUsize::new(0));
        let expired_requests_ref = expired_requests.clone();
        let err = poll_for_token_with(
            5,
            1_000,
            || 1_000,
            |_| async { panic!("must not sleep after deadline") },
            move || {
                expired_requests_ref.fetch_add(1, Ordering::SeqCst);
                async { PollResponse::Success(sample_token_set("never")) }
            },
        )
        .await
        .expect_err("expired deadline returns error");
        assert!(matches!(err, Error::DeviceCodeExpired));
        assert_eq!(expired_requests.load(Ordering::SeqCst), 0);

        // Terminal access_denied refuses retry after a single request.
        let denied_requests = Arc::new(AtomicUsize::new(0));
        let denied_requests_ref = denied_requests.clone();
        let err = poll_for_token_with(
            5,
            1_000,
            || 900,
            |_| async {},
            move || {
                denied_requests_ref.fetch_add(1, Ordering::SeqCst);
                async { PollResponse::ErrorBody(r#"{"error":"access_denied"}"#.to_string()) }
            },
        )
        .await
        .expect_err("access_denied stops polling");
        assert!(matches!(err, Error::AuthorizationDenied));
        assert_eq!(denied_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn poll_for_token_cancellation_stops_without_extra_requests() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use tokio::sync::oneshot;

        // Cancel while waiting on sleep before the second request.
        let requests = Arc::new(AtomicUsize::new(0));
        let (sleep_entered_tx, sleep_entered_rx) = oneshot::channel();
        let sleep_gate = Arc::new(std::sync::Mutex::new(Some(sleep_entered_tx)));
        let requests_ref = requests.clone();
        let sleep_count = Arc::new(AtomicUsize::new(0));
        let sleep_count_ref = sleep_count.clone();
        let poll_task = tokio::spawn(async move {
            poll_for_token_with(
                5,
                1_000,
                || 900,
                move |_| {
                    let count = sleep_count_ref.fetch_add(1, Ordering::SeqCst);
                    let gate = sleep_gate.clone();
                    async move {
                        if count == 1 {
                            if let Some(tx) = gate.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            std::future::pending::<()>().await;
                        }
                    }
                },
                move || {
                    requests_ref.fetch_add(1, Ordering::SeqCst);
                    async {
                        PollResponse::ErrorBody(r#"{"error":"authorization_pending"}"#.to_string())
                    }
                },
            )
            .await
        });

        sleep_entered_rx
            .await
            .expect("second sleep entered after first pending response");
        poll_task.abort();
        let _ = poll_task.await;
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Cancel while a poll request is in flight.
        let inflight_requests = Arc::new(AtomicUsize::new(0));
        let (req_entered_tx, req_entered_rx) = oneshot::channel();
        let req_gate = Arc::new(std::sync::Mutex::new(Some(req_entered_tx)));
        let inflight_requests_ref = inflight_requests.clone();
        let inflight_task = tokio::spawn(async move {
            poll_for_token_with(
                5,
                1_000,
                || 900,
                |_| async {},
                move || {
                    inflight_requests_ref.fetch_add(1, Ordering::SeqCst);
                    let gate = req_gate.clone();
                    async move {
                        if let Some(tx) = gate.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        std::future::pending::<PollResponse>().await
                    }
                },
            )
            .await
        });

        req_entered_rx.await.expect("in-flight request started");
        inflight_task.abort();
        let _ = inflight_task.await;
        assert_eq!(inflight_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn poll_for_token_wire_contract_parses_token_set_and_maps_oauth_error() {
        let server = httpmock::MockServer::start_async().await;
        let host = hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "unknown".to_string());
        let expected_user_agent = format!("{host} @ turbo");

        let ok_mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/token-ok")
                    .header("user-agent", expected_user_agent.as_str())
                    .header("content-type", "application/x-www-form-urlencoded")
                    .form_urlencoded_tuple("client_id", TURBOREPO_CLIENT_ID)
                    .form_urlencoded_tuple(
                        "grant_type",
                        "urn:ietf:params:oauth:grant-type:device_code",
                    )
                    .form_urlencoded_tuple("device_code", "dc_wire");
                then.status(200).body(
                    r#"{
                        "access_token": "tok_wire",
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "refresh_token": "rt_wire"
                    }"#,
                );
            })
            .await;

        let denied_mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/token-denied")
                    .header("user-agent", expected_user_agent.as_str())
                    .form_urlencoded_tuple("device_code", "dc_wire");
                then.status(400).body(r#"{"error":"access_denied"}"#);
            })
            .await;

        let base_metadata = AuthorizationServerMetadata {
            issuer: "https://vercel.com".to_string(),
            device_authorization_endpoint: server.url("/device"),
            token_endpoint: server.url("/token-ok"),
            revocation_endpoint: server.url("/revoke"),
            introspection_endpoint: server.url("/introspect"),
        };

        let tokens = poll_for_token(
            &reqwest::Client::new(),
            &base_metadata,
            "dc_wire",
            0,
            crate::current_unix_time_secs() + 60,
        )
        .await
        .expect("token poll succeeds");
        assert_eq!(tokens.access_token, "tok_wire");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt_wire"));
        ok_mock.assert_async().await;

        let denied_metadata = AuthorizationServerMetadata {
            token_endpoint: server.url("/token-denied"),
            ..base_metadata
        };
        let err = poll_for_token(
            &reqwest::Client::new(),
            &denied_metadata,
            "dc_wire",
            0,
            crate::current_unix_time_secs() + 60,
        )
        .await
        .expect_err("access_denied maps to AuthorizationDenied");
        assert!(matches!(err, Error::AuthorizationDenied));
        denied_mock.assert_async().await;
    }
}
