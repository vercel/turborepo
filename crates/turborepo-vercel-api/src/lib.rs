//! Types for interacting with the Vercel API. Used for both
//! the client (`turborepo-api-client`) and for the
//! mock server (`turborepo-vercel-api-mock`)
use serde::{Deserialize, Serialize};
use turborepo_secret::SecretString;
use url::Url;
pub mod telemetry;
pub mod token;

#[derive(Debug, Clone, Deserialize)]
pub struct VerifiedSsoUser {
    pub token: SecretString,
    pub team_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationResponse {
    pub token: SecretString,
    pub team_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CachingStatus {
    Disabled,
    Enabled,
    OverLimit,
    Paused,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachingStatusResponse {
    pub status: CachingStatus,
    /// Whether the token can read but not write artifacts. Absent on servers
    /// that predate read-only tokens.
    #[serde(default, rename = "readOnly")]
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactResponse {
    pub duration: u64,
    pub expected_tag: Option<String>,
    pub body: Vec<u8>,
}

/// The `x-artifact-*` header names of the remote cache artifact protocol.
///
/// The API client writes these and the cache reads them, so both take the names
/// from here.
pub struct ArtifactHeaders;

impl ArtifactHeaders {
    pub const DURATION_MS: &'static str = "x-artifact-duration";
    pub const TAG: &'static str = "x-artifact-tag";
    pub const SHA: &'static str = "x-artifact-sha";
    pub const DIRTY_HASH: &'static str = "x-artifact-dirty-hash";
    pub const CLIENT_CI: &'static str = "x-artifact-client-ci";

    /// The metadata headers an upload sends and a download returns.
    pub const METADATA: [&'static str; 4] =
        [Self::DURATION_MS, Self::TAG, Self::SHA, Self::DIRTY_HASH];
}

/// Membership is the relationship between the logged-in user and a particular
/// team
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Membership {
    role: Role,
}

impl Membership {
    #[allow(dead_code)]
    pub fn new(role: Role) -> Self {
        Self { role }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Role {
    // ordered by access-level
    Owner,
    Admin,
    Member,
    Developer,
    Contributor,
    Billing,
    Viewer,
    #[serde(rename = "VIEWER_FOR_PLUS")]
    ViewerForPlus,
    Security,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Team {
    pub id: String,
    pub slug: String,
    pub name: String,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    pub created: chrono::DateTime<chrono::Utc>,
    pub membership: Membership,
}

impl Team {
    pub fn is_owner(&self) -> bool {
        matches!(self.membership.role, Role::Owner)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamsResponse {
    pub teams: Vec<Team>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub username: String,
    pub email: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserResponse {
    pub user: User,
}

#[derive(Debug)]
pub struct PreflightResponse {
    pub location: Url,
    pub allow_authorization_header: bool,
}

#[derive(Deserialize)]
pub struct APIError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "UPPERCASE")]
pub enum CacheSource {
    Local,
    Remote,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "UPPERCASE")]
pub enum CacheEvent {
    Hit,
    Miss,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub source: CacheSource,
    pub event: CacheEvent,
    pub hash: String,
    pub duration: u64,
}

impl AnalyticsEvent {
    pub fn set_session_id(&mut self, id: String) {
        self.session_id = Some(id);
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;
    use turborepo_secret::SecretString;

    use crate::{
        AnalyticsEvent, ArtifactHeaders, CacheEvent, CacheSource, CachingStatus,
        CachingStatusResponse, VerificationResponse, VerifiedSsoUser,
    };

    #[test]
    fn artifact_header_names_are_the_wire_protocol() {
        assert_eq!(ArtifactHeaders::DURATION_MS, "x-artifact-duration");
        assert_eq!(ArtifactHeaders::TAG, "x-artifact-tag");
        assert_eq!(ArtifactHeaders::SHA, "x-artifact-sha");
        assert_eq!(ArtifactHeaders::DIRTY_HASH, "x-artifact-dirty-hash");
        assert_eq!(ArtifactHeaders::CLIENT_CI, "x-artifact-client-ci");
        assert_eq!(
            ArtifactHeaders::METADATA,
            [
                ArtifactHeaders::DURATION_MS,
                ArtifactHeaders::TAG,
                ArtifactHeaders::SHA,
                ArtifactHeaders::DIRTY_HASH
            ]
        );
    }

    #[test_case(r#"{"status":"enabled"}"#, false ; "older server without readOnly")]
    #[test_case(r#"{"status":"enabled","readOnly":false}"#, false ; "writable")]
    #[test_case(r#"{"status":"enabled","readOnly":true}"#, true ; "read only")]
    #[test_case(r#"{"status":"enabled","readOnly":true,"futureField":1}"#, true ; "unknown fields")]
    fn caching_status_response_read_only(json: &str, read_only: bool) {
        let response: CachingStatusResponse = serde_json::from_str(json).unwrap();
        assert!(matches!(response.status, CachingStatus::Enabled));
        assert_eq!(response.read_only, read_only);
    }

    #[test]
    fn verified_sso_user_debug_redacts_token() {
        let user = VerifiedSsoUser {
            token: SecretString::new("super-secret-sso-token".to_string()),
            team_id: Some("team_123".to_string()),
        };
        let debug = format!("{:?}", user);
        assert!(
            !debug.contains("super-secret-sso-token"),
            "Debug output should not contain the raw token"
        );
        assert!(debug.contains("***"));
        assert!(debug.contains("team_123"));
    }

    #[test]
    fn verification_response_debug_redacts_token() {
        let resp = VerificationResponse {
            token: SecretString::new("super-secret-verification-token".to_string()),
            team_id: Some("team_456".to_string()),
        };
        let debug = format!("{:?}", resp);
        assert!(
            !debug.contains("super-secret-verification-token"),
            "Debug output should not contain the raw token"
        );
        assert!(debug.contains("***"));
        assert!(debug.contains("team_456"));
    }

    #[test_case(
      AnalyticsEvent {
        session_id: Some("session-id".to_string()),
        source: CacheSource::Local,
        event: CacheEvent::Hit,
        hash: "this-is-my-hash".to_string(),
        duration: 58,
      },
      "with-id-local-hit"
    )]
    #[test_case(
      AnalyticsEvent {
        session_id: Some("session-id".to_string()),
        source: CacheSource::Remote,
        event: CacheEvent::Miss,
        hash: "this-is-my-hash-2".to_string(),
        duration: 21,
      },
      "with-id-remote-miss"
    )]
    #[test_case(
      AnalyticsEvent {
        session_id: None,
        source: CacheSource::Remote,
        event: CacheEvent::Miss,
        hash: "this-is-my-hash-2".to_string(),
        duration: 21,
      },
      "without-id-remote-miss"
    )]
    fn test_serialize_analytics_event(event: AnalyticsEvent, name: &str) {
        let json = serde_json::to_string(&event).unwrap();
        insta::assert_json_snapshot!(name, json);
    }
}
