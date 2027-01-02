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
    use chrono::{TimeZone, Utc};
    use serde_json::json;
    use turborepo_secret::SecretString;

    use crate::{
        APIError, AnalyticsEvent, ArtifactHeaders, CacheEvent, CacheSource, CachingStatus,
        CachingStatusResponse, Membership, Role, Team, TeamsResponse, User, UserResponse,
        VerificationResponse, VerifiedSsoUser,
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
                "x-artifact-duration",
                "x-artifact-tag",
                "x-artifact-sha",
                "x-artifact-dirty-hash",
            ]
        );
        assert!(!ArtifactHeaders::METADATA.contains(&ArtifactHeaders::CLIENT_CI));
    }

    #[test]
    fn caching_status_response_wire_contract() {
        let statuses = [
            (CachingStatus::Disabled, "disabled"),
            (CachingStatus::Enabled, "enabled"),
            (CachingStatus::OverLimit, "over_limit"),
            (CachingStatus::Paused, "paused"),
        ];

        for (status, wire_status) in statuses {
            for read_only in [false, true] {
                let response = CachingStatusResponse {
                    status: status.clone(),
                    read_only,
                };
                let serialized = serde_json::to_value(&response).unwrap();
                assert_eq!(
                    serialized,
                    json!({
                        "status": wire_status,
                        "readOnly": read_only,
                    })
                );

                let decoded: CachingStatusResponse = serde_json::from_value(serialized).unwrap();
                assert_eq!(
                    serde_json::to_value(&decoded.status).unwrap(),
                    json!(wire_status)
                );
                assert_eq!(decoded.read_only, read_only);
            }
        }

        let older_server: CachingStatusResponse =
            serde_json::from_str(r#"{"status":"enabled"}"#).unwrap();
        assert!(matches!(older_server.status, CachingStatus::Enabled));
        assert!(!older_server.read_only);

        let with_unknown: CachingStatusResponse =
            serde_json::from_str(r#"{"status":"over_limit","readOnly":true,"futureField":1}"#)
                .unwrap();
        assert!(matches!(with_unknown.status, CachingStatus::OverLimit));
        assert!(with_unknown.read_only);

        for invalid in [
            r#"{"status":"ENABLED"}"#,
            r#"{"status":"over-limit"}"#,
            r#"{"status":"unknown"}"#,
            r#"{}"#,
        ] {
            assert!(
                serde_json::from_str::<CachingStatusResponse>(invalid).is_err(),
                "expected {invalid} to fail CachingStatusResponse deserialization"
            );
        }
    }

    #[test]
    fn sso_and_verification_responses_deserialize_and_redact_tokens() {
        let sso_sentinel = "synthetic-sso-token";
        let sso: VerifiedSsoUser = serde_json::from_value(json!({
            "token": sso_sentinel,
            "team_id": "team_123",
            "unknownField": true,
        }))
        .unwrap();
        assert_eq!(sso.token.expose(), sso_sentinel);
        assert_eq!(sso.team_id.as_deref(), Some("team_123"));
        let sso_debug = format!("{sso:?}");
        assert!(!sso_debug.contains(sso_sentinel));
        assert!(!format!("{sso:#?}").contains(sso_sentinel));
        assert!(sso_debug.contains("***"));
        assert!(sso_debug.contains("team_123"));

        let sso_without_team: VerifiedSsoUser = serde_json::from_value(json!({
            "token": sso_sentinel,
            "teamId": "ignored_camel_case",
        }))
        .unwrap();
        assert_eq!(sso_without_team.token.expose(), sso_sentinel);
        assert_eq!(sso_without_team.team_id, None);

        let verify_sentinel = "synthetic-verification-token";
        let verification: VerificationResponse = serde_json::from_value(json!({
            "token": verify_sentinel,
            "teamId": "team_456",
            "unknownField": 1,
        }))
        .unwrap();
        assert_eq!(verification.token.expose(), verify_sentinel);
        assert_eq!(verification.team_id.as_deref(), Some("team_456"));
        let verify_debug = format!("{verification:?}");
        assert!(!verify_debug.contains(verify_sentinel));
        assert!(!format!("{verification:#?}").contains(verify_sentinel));
        assert!(verify_debug.contains("***"));
        assert!(verify_debug.contains("team_456"));

        for omitted in [
            json!({ "token": verify_sentinel }),
            json!({ "token": verify_sentinel, "teamId": null }),
            json!({ "token": verify_sentinel, "team_id": "ignored_snake_case" }),
        ] {
            let decoded: VerificationResponse = serde_json::from_value(omitted).unwrap();
            assert_eq!(decoded.token.expose(), verify_sentinel);
            assert_eq!(decoded.team_id, None);
        }

        let constructed = VerifiedSsoUser {
            token: SecretString::new(sso_sentinel.to_string()),
            team_id: Some("team_789".to_string()),
        };
        assert!(!format!("{constructed:?}").contains(sso_sentinel));
    }

    #[test]
    fn analytics_event_wire_contract_and_session_id_omission() {
        let sources = [
            (CacheSource::Local, "LOCAL"),
            (CacheSource::Remote, "REMOTE"),
        ];
        let events = [(CacheEvent::Hit, "HIT"), (CacheEvent::Miss, "MISS")];

        for (source, wire_source) in &sources {
            for (cache_event, wire_event) in &events {
                let mut event = AnalyticsEvent {
                    session_id: None,
                    source: source.clone(),
                    event: cache_event.clone(),
                    hash: "this-is-my-hash".to_string(),
                    duration: 58,
                };

                let without_session = serde_json::to_value(&event).unwrap();
                assert_eq!(
                    without_session,
                    json!({
                        "source": wire_source,
                        "event": wire_event,
                        "hash": "this-is-my-hash",
                        "duration": 58,
                    })
                );
                assert!(without_session.get("sessionId").is_none());

                let decoded_without: AnalyticsEvent =
                    serde_json::from_value(without_session).unwrap();
                assert_eq!(decoded_without.session_id, None);
                assert_eq!(&decoded_without.source, source);
                assert_eq!(&decoded_without.event, cache_event);
                assert_eq!(decoded_without.hash, "this-is-my-hash");
                assert_eq!(decoded_without.duration, 58);

                event.set_session_id("session-id".to_string());
                let with_session = serde_json::to_value(&event).unwrap();
                assert_eq!(
                    with_session,
                    json!({
                        "sessionId": "session-id",
                        "source": wire_source,
                        "event": wire_event,
                        "hash": "this-is-my-hash",
                        "duration": 58,
                    })
                );

                let decoded_with: AnalyticsEvent = serde_json::from_value(with_session).unwrap();
                assert_eq!(decoded_with.session_id.as_deref(), Some("session-id"));
                assert_eq!(&decoded_with.source, source);
                assert_eq!(&decoded_with.event, cache_event);
            }
        }

        for invalid in [
            json!({ "source": "local", "event": "HIT", "hash": "h", "duration": 1 }),
            json!({ "source": "LOCAL", "event": "miss", "hash": "h", "duration": 1 }),
        ] {
            assert!(
                serde_json::from_value::<AnalyticsEvent>(invalid).is_err(),
                "lowercase cache source/event must be rejected"
            );
        }
    }

    #[test]
    fn team_roles_and_teams_response_wire_contract() {
        let created = Utc.with_ymd_and_hms(2024, 5, 6, 7, 8, 9).unwrap();
        let roles = [
            (Role::Owner, "OWNER", true),
            (Role::Admin, "ADMIN", false),
            (Role::Member, "MEMBER", false),
            (Role::Developer, "DEVELOPER", false),
            (Role::Contributor, "CONTRIBUTOR", false),
            (Role::Billing, "BILLING", false),
            (Role::Viewer, "VIEWER", false),
            (Role::ViewerForPlus, "VIEWER_FOR_PLUS", false),
            (Role::Security, "SECURITY", false),
        ];

        for (role, wire_role, expected_owner) in roles {
            let response = TeamsResponse {
                teams: vec![Team {
                    id: "team_1".to_string(),
                    slug: "acme".to_string(),
                    name: "Acme".to_string(),
                    created_at: 1_714_979_289_000,
                    created,
                    membership: Membership::new(role),
                }],
            };

            let serialized = serde_json::to_value(&response).unwrap();
            assert_eq!(
                serialized,
                json!({
                    "teams": [{
                        "id": "team_1",
                        "slug": "acme",
                        "name": "Acme",
                        "createdAt": 1_714_979_289_000u64,
                        "created": "2024-05-06T07:08:09Z",
                        "membership": { "role": wire_role },
                    }]
                })
            );

            let decoded: TeamsResponse = serde_json::from_value(serialized).unwrap();
            assert_eq!(decoded.teams.len(), 1);
            assert_eq!(decoded.teams[0].is_owner(), expected_owner);
            assert_eq!(decoded.teams[0].created_at, 1_714_979_289_000);
            assert_eq!(decoded.teams[0].created, created);
        }

        for invalid in ["VIEWERFORPLUS", "owner", "SUPERADMIN"] {
            assert!(
                serde_json::from_value::<Role>(json!(invalid)).is_err(),
                "expected {invalid} to fail Role deserialization"
            );
        }
    }

    #[test]
    fn user_response_and_api_error_wire_contract() {
        let user_without_name = UserResponse {
            user: User {
                id: "user_1".to_string(),
                username: "octo".to_string(),
                email: "octo@example.com".to_string(),
                name: None,
            },
        };
        let serialized_none = serde_json::to_value(&user_without_name).unwrap();
        assert_eq!(
            serialized_none,
            json!({
                "user": {
                    "id": "user_1",
                    "username": "octo",
                    "email": "octo@example.com",
                    "name": null,
                }
            })
        );

        let omitted_name: UserResponse = serde_json::from_value(json!({
            "user": {
                "id": "user_1",
                "username": "octo",
                "email": "octo@example.com",
            }
        }))
        .unwrap();
        assert_eq!(omitted_name.user.name, None);

        let with_name: UserResponse = serde_json::from_value(json!({
            "user": {
                "id": "user_1",
                "username": "octo",
                "email": "octo@example.com",
                "name": "Octo Cat",
            }
        }))
        .unwrap();
        assert_eq!(with_name.user.name.as_deref(), Some("Octo Cat"));
        assert_eq!(
            serde_json::to_value(&with_name).unwrap()["user"]["name"],
            json!("Octo Cat")
        );

        let api_error: APIError = serde_json::from_value(json!({
            "code": "forbidden",
            "message": "Not authorized",
            "extra": 123,
        }))
        .unwrap();
        assert_eq!(api_error.code, "forbidden");
        assert_eq!(api_error.message, "Not authorized");
        assert!(serde_json::from_value::<APIError>(json!({ "code": "forbidden" })).is_err());
    }
}
