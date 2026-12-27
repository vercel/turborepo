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
    #[test]
    fn requests_ephemeral_port() {
        assert_ne!(super::request_open_port().unwrap(), 0);
    }

    #[test]
    fn artifact_file_path_rejects_traversal() {
        let root = std::path::Path::new("/artifacts");
        assert_eq!(
            super::artifact_file_path(root, "abc123"),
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
            assert_eq!(super::artifact_file_path(root, hash), None, "{hash:?}");
        }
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

pub async fn start_test_server(
    port: u16,
    ready_tx: Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<()> {
    let get_durations_ref = Arc::new(Mutex::new(HashMap::new()));
    let head_durations_ref = get_durations_ref.clone();
    let put_durations_ref = get_durations_ref.clone();
    let query_durations_ref = get_durations_ref.clone();

    let get_metadata_ref: Arc<Mutex<ArtifactScmMetadata>> = Arc::new(Mutex::new(HashMap::new()));
    let head_metadata_ref = get_metadata_ref.clone();
    let put_metadata_ref = get_metadata_ref.clone();
    let query_metadata_ref = get_metadata_ref.clone();
    let put_tempdir_ref = Arc::new(tempfile::tempdir()?);
    let get_tempdir_ref = put_tempdir_ref.clone();

    let get_analytics_events_ref = Arc::new(Mutex::new(Vec::new()));
    let post_analytics_events_ref = get_analytics_events_ref.clone();

    let telemetry_events_ref = Arc::new(Mutex::new(Vec::new()));

    let app = Router::new()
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
        );

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;

    // Signal that the server is ready to accept connections
    if let Some(tx) = ready_tx {
        let _ = tx.send(());
    }

    // We print the port so integration tests can use it
    turborepo_stdio::stdoutln!("{port}");
    axum::serve(listener, app).await?;

    Ok(())
}
