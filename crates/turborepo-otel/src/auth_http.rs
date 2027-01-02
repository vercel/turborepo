use std::time::Duration;

use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use turborepo_http::{Certificates, ClientConfig, Redirects};
use turborepo_secret::Credential;

#[derive(Debug)]
pub(crate) struct CredentialHttpClient {
    client: reqwest::Client,
    credential: Option<Credential>,
    timeout: Duration,
}

impl CredentialHttpClient {
    /// Builds the exporter's client through `turborepo-http`, which owns how
    /// Turborepo builds an outbound client: the crypto provider, the platform
    /// certificate store and its fallback to the bundled roots, and the roots
    /// named by `SSL_CERT_FILE` and `SSL_CERT_DIR`. This is the trust the
    /// remote cache asks for.
    ///
    /// The credential is fixed for the life of the client, so the redirect
    /// policy it needs is chosen here. A saved Vercel credential is only ever
    /// sent to a Vercel origin, and a hop would carry it off one, so that
    /// client refuses redirects.
    pub(crate) fn new(
        credential: Option<Credential>,
        timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        let client = ClientConfig {
            certificates: Certificates::Platform,
            redirects: match &credential {
                Some(credential) if credential.is_saved_vercel() => Redirects::Refuse,
                _ => Redirects::Follow,
            },
            connect_timeout: Some(timeout),
            ..ClientConfig::default()
        }
        .build()?;
        Ok(Self {
            client,
            credential,
            timeout,
        })
    }
}

#[async_trait::async_trait]
impl HttpClient for CredentialHttpClient {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let mut request: reqwest::Request = request.try_into()?;
        *request.timeout_mut() = Some(self.timeout);
        if let Some(credential) = &self.credential {
            turborepo_api_client::validate_credential_destination(credential, request.url())?;
            let mut authorization =
                reqwest::header::HeaderValue::from_str(&format!("Bearer {}", credential.expose()))?;
            authorization.set_sensitive(true);
            request
                .headers_mut()
                .insert(reqwest::header::AUTHORIZATION, authorization);
        }
        let mut response = self.client.execute(request).await?.error_for_status()?;
        let headers = std::mem::take(response.headers_mut());
        let mut result = Response::builder()
            .status(response.status())
            .body(response.bytes().await?)?;
        *result.headers_mut() = headers;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use turborepo_http::test_support::{Loopback, P521_CA_PATH, assert_passed, run_child};

    use super::*;

    #[test]
    fn grpc_protected_injection_fails_closed_before_exporter_initialization() {
        let config = crate::Config {
            endpoint: "https://api.vercel.com/v1/metrics".into(),
            protocol: crate::Protocol::Grpc,
            headers: Default::default(),
            timeout: std::time::Duration::from_secs(10),
            interval: std::time::Duration::from_secs(15),
            resource_attributes: Default::default(),
            metrics: Default::default(),
        };
        let error = crate::Handle::try_new_with_credential(
            config,
            Some(Credential::saved_vercel("synthetic-otel-sentinel".into())),
        )
        .unwrap_err();
        assert!(matches!(error, crate::Error::ProtectedGrpcCredential));
        assert!(!error.to_string().contains("synthetic-otel-sentinel"));
    }

    #[tokio::test]
    async fn exporter_checks_actual_destination_and_preserves_generic_credentials() {
        let server = httpmock::MockServer::start_async().await;
        let any_metrics = server
            .mock_async(|when, then| {
                when.path("/v1/metrics");
                then.status(500);
            })
            .await;
        let unauth_with_header = server
            .mock_async(|when, then| {
                when.path("/unauth").header_exists("authorization");
                then.status(500);
            })
            .await;
        let unauth_ok = server
            .mock_async(|when, then| {
                when.path("/unauth");
                then.status(200);
            })
            .await;
        let error_endpoint = server
            .mock_async(|when, then| {
                when.path("/v1/fail")
                    .header("authorization", "Bearer synthetic-otel-sentinel");
                then.status(401);
            })
            .await;
        let request = |path: &str| {
            Request::builder()
                .method("POST")
                .uri(server.url(path))
                .body(Bytes::new())
                .unwrap()
        };
        let protected = CredentialHttpClient::new(
            Some(Credential::saved_vercel("synthetic-otel-sentinel".into())),
            std::time::Duration::from_secs(10),
        )
        .unwrap();
        assert!(!format!("{protected:?}").contains("synthetic-otel-sentinel"));
        let refused = protected
            .send_bytes(request("/v1/metrics"))
            .await
            .unwrap_err();
        assert!(
            matches!(
                refused.downcast_ref::<turborepo_api_client::Error>(),
                Some(turborepo_api_client::Error::SavedVercelCredentialDestination)
            ),
            "the destination rule refuses the request before a transport sees it: {refused}"
        );
        assert!(!refused.to_string().contains("synthetic-otel-sentinel"));
        any_metrics.assert_calls_async(0).await;
        any_metrics.delete_async().await;

        let received = server
            .mock_async(|when, then| {
                when.path("/v1/metrics")
                    .header("authorization", "Bearer synthetic-otel-sentinel");
                then.status(200);
            })
            .await;
        let generic = CredentialHttpClient::new(
            Some(Credential::generic("synthetic-otel-sentinel".into())),
            std::time::Duration::from_secs(10),
        )
        .unwrap();
        assert!(!format!("{generic:?}").contains("synthetic-otel-sentinel"));
        assert!(generic.send_bytes(request("/v1/metrics")).await.is_ok());
        received.assert_calls_async(1).await;

        let status_err = generic.send_bytes(request("/v1/fail")).await.unwrap_err();
        assert!(!status_err.to_string().contains("synthetic-otel-sentinel"));
        assert!(!format!("{status_err:?}").contains("synthetic-otel-sentinel"));
        error_endpoint.assert_calls_async(1).await;

        let unauthenticated =
            CredentialHttpClient::new(None, std::time::Duration::from_secs(10)).unwrap();
        assert!(unauthenticated.send_bytes(request("/unauth")).await.is_ok());
        unauth_with_header.assert_calls_async(0).await;
        unauth_ok.assert_calls_async(1).await;
    }

    #[tokio::test]
    async fn exporter_follows_generic_credential_redirects() {
        let server = httpmock::MockServer::start_async().await;
        let target = server
            .mock_async(|when, then| {
                when.path("/redirected")
                    .header("authorization", "Bearer synthetic-otel-sentinel");
                then.status(200);
            })
            .await;
        server
            .mock_async(|when, then| {
                when.path("/v1/metrics");
                then.status(307)
                    .header("location", server.url("/redirected"));
            })
            .await;
        let client = CredentialHttpClient::new(
            Some(Credential::generic("synthetic-otel-sentinel".into())),
            std::time::Duration::from_secs(10),
        )
        .unwrap();
        let request = Request::builder()
            .method("POST")
            .uri(server.url("/v1/metrics"))
            .body(Bytes::new())
            .unwrap();
        assert_eq!(client.send_bytes(request).await.unwrap().status(), 200);
        target.assert_calls_async(1).await;
    }

    /// The exporter's client holds one credential, so it asks the factory for
    /// one redirect policy: a saved Vercel credential, which may not leave a
    /// Vercel origin, refuses a hop a generic one follows.
    #[tokio::test]
    async fn saved_credential_client_refuses_the_hop_a_generic_one_follows() {
        let server = httpmock::MockServer::start_async().await;
        let destination = server
            .mock_async(|when, then| {
                when.path("/redirected");
                then.status(200);
            })
            .await;
        server
            .mock_async(|when, then| {
                when.path("/v1/metrics");
                then.status(307)
                    .header("location", server.url("/redirected"));
            })
            .await;
        let saved = CredentialHttpClient::new(
            Some(Credential::saved_vercel("synthetic-otel-sentinel".into())),
            Duration::from_secs(10),
        )
        .unwrap();
        let response = saved
            .client
            .post(server.url("/v1/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 307);
        destination.assert_calls_async(0).await;

        let generic = CredentialHttpClient::new(
            Some(Credential::generic("synthetic-otel-sentinel".into())),
            Duration::from_secs(10),
        )
        .unwrap();
        let response = generic
            .client
            .post(server.url("/v1/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        destination.assert_calls_async(1).await;
    }

    const P521_CHILD: &str = "auth_http::tests::p521_issuer_metrics_export_child";

    /// Child entry point. The ordinary test run performs no work here.
    #[allow(clippy::disallowed_methods)]
    #[tokio::test]
    async fn p521_issuer_metrics_export_child() {
        let Ok(url) = std::env::var("TURBO_OTEL_TEST_METRICS_URL") else {
            return;
        };
        let client = CredentialHttpClient::new(None, Duration::from_secs(10)).unwrap();
        let request = Request::builder()
            .method("POST")
            .uri(&url)
            .body(Bytes::new())
            .unwrap();
        let response = client
            .send_bytes(request)
            .await
            .expect("an endpoint behind a P-521 issuer is trusted");
        assert_eq!(response.status(), 200);
    }

    /// Metrics go to an endpoint a TLS-inspecting proxy may have re-signed with
    /// a P-521 issuer. The client the exporter builds comes from the shared
    /// factory, so it installs the provider that verifies that chain and reads
    /// the roots `SSL_CERT_FILE` names. A client built by hand fails here with
    /// `UnsupportedSignatureAlgorithm`.
    #[test]
    fn exporter_trusts_a_p521_issuer_through_the_shared_factory() {
        let fixture = Loopback::serve_p521("{}").expect("loopback fixture");
        let url = fixture.https_url("/v1/metrics");
        let child = run_child(
            P521_CHILD,
            &[
                ("SSL_CERT_FILE", P521_CA_PATH),
                ("TURBO_OTEL_TEST_METRICS_URL", &url),
            ],
        )
        .expect("child test binary");
        assert_passed(&child);
        assert_eq!(fixture.requests(), 1);
    }
}
