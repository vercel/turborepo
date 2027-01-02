//! Mock server implementation for a subset of the Vercel API.

#![deny(clippy::all)]

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::OpenOptions,
    io::Write,
    net::SocketAddr,
    path::{Component, Path as FsPath, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use axum::{
    Form, Json, Router,
    body::Body,
    extract::Path,
    http::{HeaderMap, HeaderValue, StatusCode, header::CONTENT_LENGTH},
    response::IntoResponse,
    routing::{get, head, options, post, put},
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::{net::TcpListener, sync::Mutex};
use turborepo_vercel_api::{
    AnalyticsEvent, ArtifactHeaders, CachingStatus, CachingStatusResponse, Membership, Role, Team,
    TeamsResponse, User, UserResponse, telemetry::TelemetryEvent,
};

pub const EXPECTED_TOKEN: &str = "expected_token";
pub const EXPECTED_USER_ID: &str = "expected_user_id";
pub const EXPECTED_USERNAME: &str = "expected_username";
pub const EXPECTED_EMAIL: &str = "expected_email";

pub const EXPECTED_TEAM_ID: &str = "expected_team_id";
pub const EXPECTED_TEAM_SLUG: &str = "expected_team_slug";
pub const EXPECTED_TEAM_NAME: &str = "expected_team_name";
pub const EXPECTED_TEAM_CREATED_AT: u64 = 0;

pub const EXPECTED_SSO_TEAM_ID: &str = "expected_sso_team_id";

pub const EXPECTED_CLIENT_ID: &str = "cl_kyUx2zVvA4MGptBohkmtYHJly2XltXzD";

/// Ask the OS for an ephemeral port, then release it for a test server to bind.
/// Like the previous port scanner, this does not reserve the port for the
/// server.
pub fn request_open_port() -> Option<u16> {
    std::net::TcpListener::bind("0.0.0.0:0")
        .ok()?
        .local_addr()
        .ok()
        .map(|addr| addr.port())
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, net::SocketAddr, sync::Arc};

    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };
    use turborepo_vercel_api::{
        AnalyticsEvent, CacheEvent, CacheSource, CachingStatus, CachingStatusResponse,
        TeamsResponse, UserResponse, VerificationResponse,
    };

    use super::*;

    struct TestResponse {
        status: u16,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    impl TestResponse {
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap()
        }

        fn text(&self) -> &str {
            std::str::from_utf8(&self.body).unwrap()
        }
    }

    async fn spawn_local_router() -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(Arc::new(tempfile::tempdir().unwrap()));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    }

    async fn send_raw_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> TestResponse {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        for (name, value) in headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        if !body.is_empty() {
            stream.write_all(body).await.unwrap();
        }
        stream.flush().await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();

        let header_end = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("HTTP response should contain header terminator");
        let head = std::str::from_utf8(&raw[..header_end]).unwrap();
        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("HTTP status line");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .expect("HTTP status code")
            .parse::<u16>()
            .unwrap();

        let mut parsed_headers = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                parsed_headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        assert!(
            !parsed_headers.contains_key("transfer-encoding"),
            "unexpected chunked response on {method} {path}"
        );

        TestResponse {
            status,
            headers: parsed_headers,
            body: raw[header_end + 4..].to_vec(),
        }
    }

    async fn send_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> TestResponse {
        let len_value = body.len().to_string();
        let mut all_headers = headers.to_vec();
        if !body.is_empty()
            && !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        {
            all_headers.push(("content-length", &len_value));
        }
        send_raw_request(addr, method, path, &all_headers, body).await
    }

    #[test]
    fn requests_ephemeral_port() {
        assert_ne!(request_open_port().unwrap(), 0);
    }

    #[test]
    fn expected_fixture_constants_are_stable() {
        assert_eq!(EXPECTED_TOKEN, "expected_token");
        assert_eq!(EXPECTED_USER_ID, "expected_user_id");
        assert_eq!(EXPECTED_USERNAME, "expected_username");
        assert_eq!(EXPECTED_EMAIL, "expected_email");
        assert_eq!(EXPECTED_TEAM_ID, "expected_team_id");
        assert_eq!(EXPECTED_TEAM_SLUG, "expected_team_slug");
        assert_eq!(EXPECTED_TEAM_NAME, "expected_team_name");
        assert_eq!(EXPECTED_TEAM_CREATED_AT, 0);
        assert_eq!(EXPECTED_SSO_TEAM_ID, "expected_sso_team_id");
        assert_eq!(EXPECTED_CLIENT_ID, "cl_kyUx2zVvA4MGptBohkmtYHJly2XltXzD");
    }

    #[test]
    fn artifact_file_path_rejects_traversal() {
        let root = std::path::Path::new("/artifacts");
        assert_eq!(
            artifact_file_path(root, "abc123"),
            Some(std::path::PathBuf::from("/artifacts/abc123"))
        );
        for hash in [
            "",
            ".",
            "..",
            "../secret",
            "/etc/passwd",
            "a/b",
            "a\\b",
            "foo/.",
            "foo/..",
        ] {
            assert_eq!(artifact_file_path(root, hash), None, "{hash:?}");
        }
    }

    #[tokio::test]
    async fn json_api_routes_serialize_expected_wire_records() {
        let (addr, handle) = spawn_local_router().await;

        let user_resp = send_request(
            addr,
            "GET",
            "/v2/user",
            &[("authorization", "Bearer synthetic_legacy_token")],
            b"",
        )
        .await;
        assert_eq!(user_resp.status, 200);
        assert_eq!(
            user_resp.json(),
            json!({
                "user": {
                    "id": "expected_user_id",
                    "username": "expected_username",
                    "email": "expected_email",
                    "name": null,
                }
            })
        );
        let decoded_user: UserResponse = serde_json::from_slice(&user_resp.body).unwrap();
        assert_eq!(decoded_user.user.id, EXPECTED_USER_ID);
        assert_eq!(decoded_user.user.name, None);

        let vca_user = send_request(
            addr,
            "GET",
            "/v2/user",
            &[("authorization", "Bearer vca_synthetic")],
            b"",
        )
        .await;
        assert_eq!(vca_user.status, 404);

        let teams_resp = send_request(addr, "GET", "/v2/teams", &[], b"").await;
        assert_eq!(teams_resp.status, 200);
        assert_eq!(
            teams_resp.json(),
            json!({
                "teams": [{
                    "id": "expected_team_id",
                    "slug": "expected_team_slug",
                    "name": "expected_team_name",
                    "createdAt": 0,
                    "created": "1970-01-01T00:00:00Z",
                    "membership": { "role": "OWNER" },
                }]
            })
        );
        let decoded_teams: TeamsResponse = serde_json::from_slice(&teams_resp.body).unwrap();
        assert_eq!(decoded_teams.teams.len(), 1);
        assert!(decoded_teams.teams[0].is_owner());

        let status_resp = send_request(addr, "GET", "/v8/artifacts/status", &[], b"").await;
        assert_eq!(status_resp.status, 200);
        assert_eq!(
            status_resp.json(),
            json!({ "status": "enabled", "readOnly": false })
        );
        let decoded_status: CachingStatusResponse =
            serde_json::from_slice(&status_resp.body).unwrap();
        assert!(matches!(decoded_status.status, CachingStatus::Enabled));
        assert!(!decoded_status.read_only);

        let verify_resp = send_request(addr, "GET", "/registration/verify", &[], b"").await;
        assert_eq!(verify_resp.status, 200);
        assert_eq!(
            verify_resp.json(),
            json!({
                "token": "expected_token",
                "teamId": "expected_sso_team_id",
            })
        );
        let decoded_verify: VerificationResponse =
            serde_json::from_slice(&verify_resp.body).unwrap();
        assert_eq!(decoded_verify.token.expose(), EXPECTED_TOKEN);
        assert_eq!(
            decoded_verify.team_id.as_deref(),
            Some(EXPECTED_SSO_TEAM_ID)
        );
        assert!(!format!("{decoded_verify:?}").contains(EXPECTED_TOKEN));

        let analytics_payload = serde_json::to_vec(&json!([
            {
                "source": "LOCAL",
                "event": "HIT",
                "hash": "hash-without-session",
                "duration": 10,
            },
            {
                "sessionId": "session-1",
                "source": "REMOTE",
                "event": "MISS",
                "hash": "hash-with-session",
                "duration": 25,
            }
        ]))
        .unwrap();
        let post_events = send_request(
            addr,
            "POST",
            "/v8/artifacts/events",
            &[("content-type", "application/json")],
            &analytics_payload,
        )
        .await;
        assert_eq!(post_events.status, 200);

        let get_events = send_request(addr, "GET", "/v8/artifacts/events", &[], b"").await;
        assert_eq!(get_events.status, 200);
        let events_json = get_events.json();
        assert!(events_json[0].get("sessionId").is_none());
        assert_eq!(events_json[1]["sessionId"], json!("session-1"));
        let decoded_events: Vec<AnalyticsEvent> = serde_json::from_slice(&get_events.body).unwrap();
        assert_eq!(decoded_events.len(), 2);
        assert_eq!(decoded_events[0].session_id, None);
        assert_eq!(decoded_events[0].source, CacheSource::Local);
        assert_eq!(decoded_events[0].event, CacheEvent::Hit);
        assert_eq!(decoded_events[1].session_id.as_deref(), Some("session-1"));
        assert_eq!(decoded_events[1].source, CacheSource::Remote);
        assert_eq!(decoded_events[1].event, CacheEvent::Miss);

        let telemetry_payload = serde_json::to_vec(&json!([
            {
                "task": {
                    "id": "t1",
                    "package": "web",
                    "task": "build",
                    "key": "framework",
                    "value": "nextjs",
                    "parent_id": null
                }
            },
            {
                "command": {
                    "id": "c1",
                    "command": "run",
                    "key": "flag",
                    "value": "filter",
                    "parent_id": null
                }
            },
            {
                "repo": {
                    "id": "r1",
                    "repo": "repo-hash",
                    "key": "pm",
                    "value": "pnpm",
                    "parent_id": null
                }
            },
            {
                "generic": {
                    "id": "g1",
                    "key": "ci",
                    "value": "true",
                    "parent_id": "c1"
                }
            },
            {
                "package": {
                    "id": "p1",
                    "key": "option",
                    "value": "example",
                    "package_name": "create-turbo",
                    "package_version": "1.0.0"
                }
            }
        ]))
        .unwrap();
        let telemetry_ok = send_request(
            addr,
            "POST",
            "/api/turborepo/v1/events",
            &[("content-type", "application/json")],
            &telemetry_payload,
        )
        .await;
        assert_eq!(telemetry_ok.status, 200);

        let telemetry_bad = send_request(
            addr,
            "POST",
            "/api/turborepo/v1/events",
            &[("content-type", "application/json")],
            br#"[{"unknown":{"id":"u1"}}]"#,
        )
        .await;
        assert_eq!(telemetry_bad.status, 422);

        handle.abort();
    }

    #[tokio::test]
    async fn artifact_routes_enforce_wire_headers_omitted_metadata_and_traversal() {
        let (addr, handle) = spawn_local_router().await;

        let missing_duration = send_raw_request(
            addr,
            "PUT",
            "/v8/artifacts/missing-duration",
            &[("x-artifact-duration-v2", "456"), ("content-length", "0")],
            b"",
        )
        .await;
        assert_eq!(missing_duration.status, 400);
        assert_eq!(
            missing_duration.text(),
            "x-artifact-duration header is missing"
        );

        let missing_content_length = send_raw_request(
            addr,
            "PUT",
            "/v8/artifacts/missing-length",
            &[("x-artifact-duration", "12")],
            b"",
        )
        .await;
        assert_eq!(missing_content_length.status, 400);
        assert_eq!(
            missing_content_length.text(),
            "content-length header is missing"
        );

        let plain_put = send_request(
            addr,
            "PUT",
            "/v8/artifacts/plain-hash",
            &[("x-artifact-duration", "42")],
            b"plain-artifact-bytes",
        )
        .await;
        assert_eq!(plain_put.status, 201);
        assert_eq!(plain_put.json(), json!("plain-hash"));

        let plain_head = send_request(addr, "HEAD", "/v8/artifacts/plain-hash", &[], b"").await;
        assert_eq!(plain_head.status, 200);
        assert_eq!(
            plain_head
                .headers
                .get("x-artifact-duration")
                .map(String::as_str),
            Some("42")
        );
        assert!(!plain_head.headers.contains_key("x-artifact-sha"));
        assert!(!plain_head.headers.contains_key("x-artifact-dirty-hash"));

        let plain_get = send_request(addr, "GET", "/v8/artifacts/plain-hash", &[], b"").await;
        assert_eq!(plain_get.status, 302);
        assert_eq!(plain_get.body, b"plain-artifact-bytes");
        assert_eq!(
            plain_get
                .headers
                .get("x-artifact-duration")
                .map(String::as_str),
            Some("42")
        );
        assert!(!plain_get.headers.contains_key("x-artifact-sha"));
        assert!(!plain_get.headers.contains_key("x-artifact-dirty-hash"));

        let scm_put = send_request(
            addr,
            "PUT",
            "/v8/artifacts/scm-hash",
            &[
                ("x-artifact-duration", "99"),
                ("x-artifact-sha", "deadbeef"),
                ("x-artifact-dirty-hash", "cafebabe"),
            ],
            b"scm-artifact-bytes",
        )
        .await;
        assert_eq!(scm_put.status, 201);

        let scm_head = send_request(addr, "HEAD", "/v8/artifacts/scm-hash", &[], b"").await;
        assert_eq!(scm_head.status, 200);
        assert_eq!(
            scm_head
                .headers
                .get("x-artifact-duration")
                .map(String::as_str),
            Some("99")
        );
        assert_eq!(
            scm_head.headers.get("x-artifact-sha").map(String::as_str),
            Some("deadbeef")
        );
        assert_eq!(
            scm_head
                .headers
                .get("x-artifact-dirty-hash")
                .map(String::as_str),
            Some("cafebabe")
        );

        let scm_get = send_request(addr, "GET", "/v8/artifacts/scm-hash", &[], b"").await;
        assert_eq!(scm_get.status, 302);
        assert_eq!(scm_get.body, b"scm-artifact-bytes");
        assert_eq!(
            scm_get.headers.get("x-artifact-sha").map(String::as_str),
            Some("deadbeef")
        );
        assert_eq!(
            scm_get
                .headers
                .get("x-artifact-dirty-hash")
                .map(String::as_str),
            Some("cafebabe")
        );

        let query_body =
            serde_json::to_vec(&json!({ "hashes": ["plain-hash", "scm-hash", "absent-hash"] }))
                .unwrap();
        let query_resp = send_request(
            addr,
            "POST",
            "/v8/artifacts",
            &[("content-type", "application/json")],
            &query_body,
        )
        .await;
        assert_eq!(query_resp.status, 200);
        assert_eq!(
            query_resp.json(),
            json!({
                "plain-hash": {
                    "size": 0,
                    "taskDurationMs": 42,
                    "sha": null,
                    "dirtyHash": null,
                },
                "scm-hash": {
                    "size": 0,
                    "taskDurationMs": 99,
                    "sha": "deadbeef",
                    "dirtyHash": "cafebabe",
                },
                "absent-hash": null,
            })
        );

        assert_eq!(
            send_request(addr, "GET", "/v8/artifacts/absent-hash", &[], b"")
                .await
                .status,
            404
        );
        assert_eq!(
            send_request(addr, "HEAD", "/v8/artifacts/absent-hash", &[], b"")
                .await
                .status,
            404
        );

        for encoded in ["%2Fetc%2Fpasswd", "..%2Fsecret", "a%2Fb"] {
            let path = format!("/v8/artifacts/{encoded}");
            assert_eq!(
                send_request(addr, "GET", &path, &[], b"").await.status,
                400,
                "GET {path}"
            );
            assert_eq!(
                send_raw_request(
                    addr,
                    "PUT",
                    &path,
                    &[("x-artifact-duration", "1"), ("content-length", "0")],
                    b"",
                )
                .await
                .status,
                400,
                "PUT {path}"
            );
        }

        handle.abort();
    }

    #[tokio::test]
    async fn oauth_and_preflight_routes_serialize_wire_contracts() {
        let (addr, handle) = spawn_local_router().await;

        let unauth = send_request(addr, "GET", "/login/oauth/userinfo", &[], b"").await;
        assert_eq!(unauth.status, 401);

        let userinfo = send_request(
            addr,
            "GET",
            "/login/oauth/userinfo",
            &[("authorization", "Bearer vca_synthetic")],
            b"",
        )
        .await;
        assert_eq!(userinfo.status, 200);
        assert_eq!(
            userinfo.json(),
            json!({
                "sub": "expected_user_id",
                "email": "expected_email",
                "preferred_username": "expected_username",
            })
        );

        let missing_email = send_request(
            addr,
            "GET",
            "/login/oauth/userinfo",
            &[("authorization", "Bearer vca_missing_email")],
            b"",
        )
        .await;
        assert_eq!(missing_email.status, 200);
        let missing_email_json = missing_email.json();
        assert_eq!(
            missing_email_json,
            json!({
                "sub": "expected_user_id",
                "preferred_username": "expected_username",
            })
        );
        assert!(missing_email_json.get("email").is_none());

        let active_introspect = send_request(
            addr,
            "POST",
            "/login/oauth/token/introspect",
            &[("content-type", "application/x-www-form-urlencoded")],
            b"token=vca_synthetic",
        )
        .await;
        assert_eq!(active_introspect.status, 200);
        assert_eq!(
            active_introspect.json(),
            json!({
                "active": true,
                "scope": "openid",
                "exp": 1700000000u64,
                "iat": 1690000000u64,
                "client_id": "cl_kyUx2zVvA4MGptBohkmtYHJly2XltXzD",
            })
        );

        let inactive_introspect = send_request(
            addr,
            "POST",
            "/login/oauth/token/introspect",
            &[("content-type", "application/x-www-form-urlencoded")],
            b"token=synthetic_legacy",
        )
        .await;
        assert_eq!(inactive_introspect.status, 200);
        assert_eq!(inactive_introspect.json(), json!({ "active": false }));

        let revoke_ok = send_request(
            addr,
            "POST",
            "/login/oauth/token/revoke",
            &[("content-type", "application/x-www-form-urlencoded")],
            format!("token=vca_synthetic&client_id={EXPECTED_CLIENT_ID}").as_bytes(),
        )
        .await;
        assert_eq!(revoke_ok.status, 200);

        let revoke_bad = send_request(
            addr,
            "POST",
            "/login/oauth/token/revoke",
            &[("content-type", "application/x-www-form-urlencoded")],
            b"token=vca_synthetic&client_id=wrong_client",
        )
        .await;
        assert_eq!(revoke_bad.status, 400);
        assert_eq!(
            revoke_bad.json(),
            json!({ "error": "Client not allowed to revoke the token" })
        );

        for (path, header_name, expected_value) in [
            (
                "/preflight/absolute-location",
                "location",
                "http://example.com/about",
            ),
            ("/preflight/relative-location", "location", "/about/me"),
            (
                "/preflight/allow-auth",
                "access-control-allow-headers",
                "Authorization, Location, Access-Control-Allow-Headers",
            ),
            (
                "/preflight/no-allow-auth",
                "access-control-allow-headers",
                "x-authorization-foo, Location",
            ),
            (
                "/preflight/wildcard-allow-auth",
                "access-control-allow-headers",
                "*",
            ),
        ] {
            let resp = send_request(addr, "OPTIONS", path, &[], b"").await;
            assert_eq!(resp.status, 200, "OPTIONS {path}");
            assert_eq!(
                resp.headers.get(header_name).map(String::as_str),
                Some(expected_value),
                "OPTIONS {path} {header_name}"
            );
        }

        handle.abort();
    }
}

#[derive(Deserialize)]
struct VercelAppTokenIntrospectRequest {
    token: String,
}

#[derive(Deserialize)]
struct VercelAppTokenRevokeRequest {
    #[allow(dead_code)]
    token: String,
    client_id: String,
}

/// Per-artifact SCM metadata: (sha, dirty_hash).
type ArtifactScmMetadata = HashMap<String, (Option<String>, Option<String>)>;

/// Resolve an artifact hash to a file directly inside `root`.
///
/// Hashes must be a single normal path component: absolute paths, parent or
/// current directory references, and separator-containing values are rejected
/// so encoded request paths cannot escape the artifact directory.
fn artifact_file_path(root: &FsPath, hash: &str) -> Option<PathBuf> {
    if hash.is_empty() || hash.contains(['/', '\\']) {
        return None;
    }
    let mut components = FsPath::new(hash).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) if name == OsStr::new(hash) => Some(root.join(name)),
        _ => None,
    }
}

#[derive(Deserialize)]
struct ArtifactQueryRequest {
    hashes: Vec<String>,
}

fn build_router(artifact_root: Arc<tempfile::TempDir>) -> Router {
    let get_durations_ref = Arc::new(Mutex::new(HashMap::new()));
    let head_durations_ref = get_durations_ref.clone();
    let put_durations_ref = get_durations_ref.clone();
    let query_durations_ref = get_durations_ref.clone();

    let get_metadata_ref: Arc<Mutex<ArtifactScmMetadata>> = Arc::new(Mutex::new(HashMap::new()));
    let head_metadata_ref = get_metadata_ref.clone();
    let put_metadata_ref = get_metadata_ref.clone();
    let query_metadata_ref = get_metadata_ref.clone();
    let put_tempdir_ref = artifact_root;
    let get_tempdir_ref = put_tempdir_ref.clone();

    let get_analytics_events_ref = Arc::new(Mutex::new(Vec::new()));
    let post_analytics_events_ref = get_analytics_events_ref.clone();

    let telemetry_events_ref = Arc::new(Mutex::new(Vec::new()));

    Router::new()
        .route(
            "/v2/user",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");

                if auth.starts_with("Bearer vca_") {
                    return StatusCode::NOT_FOUND.into_response();
                }

                Json(UserResponse {
                    user: User {
                        id: EXPECTED_USER_ID.to_string(),
                        username: EXPECTED_USERNAME.to_string(),
                        email: EXPECTED_EMAIL.to_string(),
                        name: None,
                    },
                })
                .into_response()
            }),
        )
        .route(
            "/v2/teams",
            get(|| async move {
                Json(TeamsResponse {
                    teams: vec![Team {
                        id: EXPECTED_TEAM_ID.to_string(),
                        slug: EXPECTED_TEAM_SLUG.to_string(),
                        name: EXPECTED_TEAM_NAME.to_string(),
                        created_at: EXPECTED_TEAM_CREATED_AT,
                        created: Default::default(),
                        membership: Membership::new(Role::Owner),
                    }],
                })
            }),
        )
        .route(
            "/v8/artifacts/status",
            get(|| async {
                Json(CachingStatusResponse {
                    status: CachingStatus::Enabled,
                    read_only: false,
                })
            }),
        )
        .route(
            "/registration/verify",
            get(|| async move {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct MockVerificationResponse {
                    token: String,
                    team_id: Option<String>,
                }
                Json(MockVerificationResponse {
                    token: EXPECTED_TOKEN.to_string(),
                    team_id: Some(EXPECTED_SSO_TEAM_ID.to_string()),
                })
            }),
        )
        .route(
            "/v8/artifacts",
            post(|Json(query): Json<ArtifactQueryRequest>| async move {
                let durations = query_durations_ref.lock().await;
                let metadata = query_metadata_ref.lock().await;
                let entries: HashMap<_, _> = query
                    .hashes
                    .into_iter()
                    .map(|hash| {
                        let hit = durations.get(&hash).map(|duration| {
                            let (sha, dirty_hash) =
                                metadata.get(&hash).cloned().unwrap_or_default();
                            serde_json::json!({
                                "size": 0,
                                "taskDurationMs": duration,
                                "sha": sha,
                                "dirtyHash": dirty_hash,
                            })
                        });
                        (hash, hit)
                    })
                    .collect();
                Json(entries)
            }),
        )
        .route(
            "/v8/artifacts/{hash}",
            put(
                |Path(hash): Path<String>, headers: HeaderMap, body: Body| async move {
                    let root_path = put_tempdir_ref.path();
                    let Some(file_path) = artifact_file_path(root_path, &hash) else {
                        return (StatusCode::BAD_REQUEST, "invalid artifact hash").into_response();
                    };
                    let mut file = match OpenOptions::new()
                        .append(true)
                        .create(true)
                        .open(&file_path)
                    {
                        Ok(file) => file,
                        Err(err) => {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                format!("failed to open artifact file: {err}"),
                            )
                                .into_response();
                        }
                    };

                    let Some(duration) = headers
                        .get(ArtifactHeaders::DURATION_MS)
                        .and_then(|header_value| header_value.to_str().ok())
                        .and_then(|duration| duration.parse::<u32>().ok())
                    else {
                        return (
                            StatusCode::BAD_REQUEST,
                            format!("{} header is missing", ArtifactHeaders::DURATION_MS),
                        )
                            .into_response();
                    };

                    if headers.get(CONTENT_LENGTH).is_none() {
                        return (StatusCode::BAD_REQUEST, "content-length header is missing")
                            .into_response();
                    }

                    let mut durations_map = put_durations_ref.lock().await;
                    durations_map.insert(hash.clone(), duration);

                    let sha = headers
                        .get(ArtifactHeaders::SHA)
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());
                    let dirty_hash = headers
                        .get(ArtifactHeaders::DIRTY_HASH)
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());
                    put_metadata_ref
                        .lock()
                        .await
                        .insert(hash.clone(), (sha, dirty_hash));

                    let mut body_stream = body.into_data_stream();
                    while let Some(item) = body_stream.next().await {
                        let chunk = match item {
                            Ok(chunk) => chunk,
                            Err(err) => {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    format!("failed to read artifact body: {err}"),
                                )
                                    .into_response();
                            }
                        };
                        if let Err(err) = file.write_all(&chunk) {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                format!("failed to write artifact body: {err}"),
                            )
                                .into_response();
                        }
                    }

                    (StatusCode::CREATED, Json(hash)).into_response()
                },
            ),
        )
        .route(
            "/v8/artifacts/{hash}",
            get(|Path(hash): Path<String>| async move {
                let root_path = get_tempdir_ref.path();
                let Some(file_path) = artifact_file_path(root_path, &hash) else {
                    return (StatusCode::BAD_REQUEST, HeaderMap::new(), Vec::new());
                };
                let Ok(buffer) = std::fs::read(file_path) else {
                    return (StatusCode::NOT_FOUND, HeaderMap::new(), Vec::new());
                };
                let duration = get_durations_ref
                    .lock()
                    .await
                    .get(&hash)
                    .cloned()
                    .unwrap_or(0);
                let mut headers = HeaderMap::new();

                headers.insert(ArtifactHeaders::DURATION_MS, HeaderValue::from(duration));

                if let Some((sha, dirty_hash)) = get_metadata_ref.lock().await.get(&hash).cloned() {
                    if let Some(sha) = sha {
                        let Ok(value) = HeaderValue::from_str(&sha) else {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                HeaderMap::new(),
                                Vec::new(),
                            );
                        };
                        headers.insert(ArtifactHeaders::SHA, value);
                    }
                    if let Some(dirty_hash) = dirty_hash {
                        let Ok(value) = HeaderValue::from_str(&dirty_hash) else {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                HeaderMap::new(),
                                Vec::new(),
                            );
                        };
                        headers.insert(ArtifactHeaders::DIRTY_HASH, value);
                    }
                }

                (StatusCode::FOUND, headers, buffer)
            }),
        )
        .route(
            "/v8/artifacts/{hash}",
            head(|Path(hash): Path<String>| async move {
                let mut headers = HeaderMap::new();

                let Some(duration) = head_durations_ref.lock().await.get(&hash).cloned() else {
                    return (StatusCode::NOT_FOUND, headers);
                };

                headers.insert(ArtifactHeaders::DURATION_MS, HeaderValue::from(duration));

                if let Some((sha, dirty_hash)) = head_metadata_ref.lock().await.get(&hash).cloned()
                {
                    if let Some(sha) = sha {
                        let Ok(value) = HeaderValue::from_str(&sha) else {
                            return (StatusCode::INTERNAL_SERVER_ERROR, HeaderMap::new());
                        };
                        headers.insert(ArtifactHeaders::SHA, value);
                    }
                    if let Some(dirty_hash) = dirty_hash {
                        let Ok(value) = HeaderValue::from_str(&dirty_hash) else {
                            return (StatusCode::INTERNAL_SERVER_ERROR, HeaderMap::new());
                        };
                        headers.insert(ArtifactHeaders::DIRTY_HASH, value);
                    }
                }

                (StatusCode::OK, headers)
            }),
        )
        .route(
            "/v8/artifacts/events",
            post(
                |Json(analytics_events): Json<Vec<AnalyticsEvent>>| async move {
                    post_analytics_events_ref
                        .lock()
                        .await
                        .extend(analytics_events);
                },
            ),
        )
        .route(
            "/v8/artifacts/events",
            get(|| async move { Json(get_analytics_events_ref.lock().await.clone()) }),
        )
        .route(
            "/preflight/absolute-location",
            options(|| async {
                let mut headers = HeaderMap::new();
                headers.insert(
                    "Location",
                    HeaderValue::from_static("http://example.com/about"),
                );

                headers
            }),
        )
        .route(
            "/preflight/relative-location",
            options(|| async {
                let mut headers = HeaderMap::new();
                headers.insert("Location", HeaderValue::from_static("/about/me"));

                headers
            }),
        )
        .route(
            "/preflight/allow-auth",
            options(|| async {
                let mut headers = HeaderMap::new();
                headers.insert(
                    "Access-Control-Allow-Headers",
                    HeaderValue::from_static(
                        "Authorization, Location, Access-Control-Allow-Headers",
                    ),
                );

                headers
            }),
        )
        .route(
            "/preflight/no-allow-auth",
            options(|| async {
                let mut headers = HeaderMap::new();
                headers.insert(
                    "Access-Control-Allow-Headers",
                    HeaderValue::from_static("x-authorization-foo, Location"),
                );

                headers
            }),
        )
        .route(
            "/preflight/wildcard-allow-auth",
            options(|| async {
                let mut headers = HeaderMap::new();
                headers.insert(
                    "Access-Control-Allow-Headers",
                    HeaderValue::from_static("*"),
                );

                headers
            }),
        )
        .route(
            "/login/oauth/userinfo",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer vca_missing_email" {
                    Json(serde_json::json!({
                        "sub": EXPECTED_USER_ID,
                        "preferred_username": EXPECTED_USERNAME,
                    }))
                    .into_response()
                } else if auth.starts_with("Bearer vca_") {
                    Json(serde_json::json!({
                        "sub": EXPECTED_USER_ID,
                        "email": EXPECTED_EMAIL,
                        "preferred_username": EXPECTED_USERNAME,
                    }))
                    .into_response()
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }),
        )
        .route(
            "/login/oauth/token/introspect",
            post(
                |Form(form): Form<VercelAppTokenIntrospectRequest>| async move {
                    if form.token.starts_with("vca_") {
                        Json(serde_json::json!({
                            "active": true,
                            "scope": "openid",
                            "exp": 1700000000u64,
                            "iat": 1690000000u64,
                            "client_id": EXPECTED_CLIENT_ID,
                        }))
                    } else {
                        Json(serde_json::json!({ "active": false }))
                    }
                },
            ),
        )
        .route(
            "/login/oauth/token/revoke",
            post(|Form(form): Form<VercelAppTokenRevokeRequest>| async move {
                if form.client_id != EXPECTED_CLIENT_ID {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": "Client not allowed to revoke the token"
                        })),
                    )
                        .into_response();
                }
                StatusCode::OK.into_response()
            }),
        )
        .route(
            "/api/turborepo/v1/events",
            post(
                |Json(telemetry_events): Json<Vec<TelemetryEvent>>| async move {
                    telemetry_events_ref.lock().await.extend(telemetry_events);
                    StatusCode::OK
                },
            ),
        )
}

pub async fn start_test_server(
    port: u16,
    ready_tx: Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<()> {
    let app = build_router(Arc::new(tempfile::tempdir()?));

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;

    if let Some(tx) = ready_tx {
        let _ = tx.send(());
    }

    turborepo_stdio::stdoutln!("{port}");
    axum::serve(listener, app).await?;

    Ok(())
}
