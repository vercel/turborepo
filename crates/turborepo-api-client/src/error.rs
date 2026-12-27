use std::backtrace::Backtrace;

use reqwest::{StatusCode, header::ToStrError};
use thiserror::Error;

use crate::CachingStatus;

#[derive(Debug, Error)]
pub enum Error {
    #[error("Refusing to send saved Vercel credentials outside https://vercel.com:443 or https://api.vercel.com:443. Use --token or TURBO_TOKEN for a custom cache credential; --api does not authorize saved Vercel credentials.")]
    SavedVercelCredentialDestination,
    #[error("Error reading from disk: {source}")]
    ReadError {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("Error making HTTP request: {0}")]
    ReqwestError(#[from] reqwest::Error),
    #[error("Skipping HTTP Request. Too many failures have occurred.\nLast error: {0}")]
    TooManyFailures(#[from] Box<reqwest::Error>),
    #[error("Skipping artifact request: rate-limit wait exceeded the retry time budget.")]
    RateLimitWaitExceeded,
    #[error("Unable to set up TLS.")]
    TlsError(#[source] reqwest::Error),
    #[error("HTTP client initialization was cancelled (runtime shutting down)")]
    HttpClientCancelled,
    #[error("Error parsing header: {0}")]
    InvalidHeader(#[from] ToStrError),
    #[error("Error parsing '{url}' as URL: {err}")]
    InvalidUrl { url: String, err: url::ParseError },
    #[error("Unknown caching status: {0}")]
    UnknownCachingStatus(String, #[backtrace] Backtrace),
    #[error("Unknown status {code}: {message}")]
    UnknownStatus {
        code: String,
        message: String,
        #[backtrace]
        backtrace: Backtrace,
    },
    #[error("{message}")]
    CacheDisabled {
        status: CachingStatus,
        message: String,
    },
    #[error("unable to parse '{text}' as JSON: {err}")]
    InvalidJson {
        err: serde_json::Error,
        text: String,
    },
    #[error(
        "[HTTP {status}] request to {url} returned \"{message}\" \nTry logging in again with \
         `turbo login`."
    )]
    InvalidToken {
        status: u16,
        url: String,
        message: String,
    },
    #[error("[HTTP 403] token is forbidden from accessing {url}")]
    ForbiddenToken { url: String },
    #[error("[HTTP {status}] {message}")]
    HttpStatus { status: StatusCode, message: String },
}

/// What a failed request means for a caller deciding whether recovering a
/// credential or backing off could help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// The server rejected the credential. A recovered token may be accepted.
    Auth,
    /// The service is unreachable or failing. Retrying after a pause may work.
    Outage,
    /// Anything else. Neither a new token nor a pause changes the answer.
    Other,
}

/// Whether this status means the server rejected the credential. Callers
/// holding a bare transport error ask this instead of building an [`Error`].
///
/// A bare 401 is left out on purpose: the remote cache answers a rejection by
/// disabling the remote cache for the rest of the run, and a 401 from a
/// self-hosted cache does not mean the stored credential is spent.
pub fn is_auth_rejection_status(status: StatusCode) -> bool {
    status == StatusCode::FORBIDDEN
}

impl Error {
    /// Classifies the failure once, so every caller reads the same policy.
    pub fn classify(&self) -> Rejection {
        match self {
            Error::InvalidToken { .. } | Error::ForbiddenToken { .. } => Rejection::Auth,
            // A 403 with a JSON body arrives here carrying the server's error
            // code; `forbidden` is the code the API sends for a rejected
            // credential.
            Error::UnknownStatus { code, .. } if code == "forbidden" => Rejection::Auth,
            Error::HttpStatus { status, .. } if is_auth_rejection_status(*status) => {
                Rejection::Auth
            }
            Error::HttpStatus { status, .. } if status.is_server_error() => Rejection::Outage,
            Error::ReqwestError(err) => match err.status() {
                Some(status) if is_auth_rejection_status(status) => Rejection::Auth,
                Some(status) if status.is_server_error() => Rejection::Outage,
                _ if err.is_connect() || err.is_timeout() => Rejection::Outage,
                _ => Rejection::Other,
            },
            Error::TooManyFailures(err) if err.is_connect() || err.is_timeout() => {
                Rejection::Outage
            }
            _ => Rejection::Other,
        }
    }

    /// Whether the server rejected the credential, so recovering a token may
    /// let the request through.
    pub fn is_auth_rejection(&self) -> bool {
        matches!(self.classify(), Rejection::Auth)
    }

    /// Whether the artifact service is unreachable or failing, so the caller
    /// should back off rather than report a task failure.
    pub fn is_outage(&self) -> bool {
        matches!(self.classify(), Rejection::Outage)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use reqwest::{Response, StatusCode};
    use tokio::net::TcpListener;

    use super::{Error, Rejection};

    fn response_error(status: StatusCode) -> reqwest::Error {
        Response::from(http::Response::builder().status(status).body("").unwrap())
            .error_for_status()
            .unwrap_err()
    }

    /// A request to a port that nothing listens on fails with a transport
    /// error, which is the same shape as a cache that is down.
    async fn connect_error() -> reqwest::Error {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        reqwest::Client::new().get(url).send().await.unwrap_err()
    }

    fn forbidden_status() -> Error {
        Error::UnknownStatus {
            code: "forbidden".into(),
            message: "Not authorized".into(),
            backtrace: std::backtrace::Backtrace::capture(),
        }
    }

    fn status_error(code: &str) -> Error {
        Error::UnknownStatus {
            code: code.into(),
            message: "Unexpected".into(),
            backtrace: std::backtrace::Backtrace::capture(),
        }
    }

    #[test]
    fn rejected_credentials_are_auth_rejections() {
        let rejections = [
            Error::InvalidToken {
                status: 403,
                url: "https://vercel.com/api/v5/user/tokens/current".into(),
                message: "token is not active".into(),
            },
            Error::ForbiddenToken {
                url: "https://vercel.com/api/v8/artifacts/status".into(),
            },
            forbidden_status(),
            Error::ReqwestError(response_error(StatusCode::FORBIDDEN)),
        ];

        for error in &rejections {
            assert_eq!(error.classify(), Rejection::Auth, "{error:?}");
            assert!(error.is_auth_rejection(), "{error:?}");
            assert!(!error.is_outage(), "{error:?}");
        }
    }

    #[test]
    fn failures_that_are_not_rejected_credentials_stay_out_of_auth() {
        let others = [
            // A bare 401 means the request carried no usable credential. The
            // cache and the login flows turn a rejection into permanent
            // disablement, so 401 is left out on purpose.
            Error::ReqwestError(response_error(StatusCode::UNAUTHORIZED)),
            Error::ReqwestError(response_error(StatusCode::NOT_FOUND)),
            Error::ReqwestError(response_error(StatusCode::TOO_MANY_REQUESTS)),
            status_error("unknown"),
            status_error("bad_request"),
            Error::UnknownCachingStatus(
                "unrecognized".into(),
                std::backtrace::Backtrace::capture(),
            ),
            Error::InvalidJson {
                err: serde_json::from_str::<serde_json::Value>("not json").unwrap_err(),
                text: "not json".into(),
            },
            Error::RateLimitWaitExceeded,
        ];

        for error in &others {
            assert!(!error.is_auth_rejection(), "{error:?}");
            assert!(!error.is_outage(), "{error:?}");
        }
    }

    #[test]
    fn server_errors_and_dead_connections_are_outages() {
        let outages = [
            Error::ReqwestError(response_error(StatusCode::INTERNAL_SERVER_ERROR)),
            Error::ReqwestError(response_error(StatusCode::BAD_GATEWAY)),
            Error::ReqwestError(response_error(StatusCode::SERVICE_UNAVAILABLE)),
        ];

        for error in &outages {
            assert_eq!(error.classify(), Rejection::Outage, "{error:?}");
            assert!(error.is_outage(), "{error:?}");
            assert!(!error.is_auth_rejection(), "{error:?}");
        }
    }

    #[tokio::test]
    async fn connectivity_failures_are_outages() {
        let connect = connect_error().await;
        let errors = [
            Error::ReqwestError(connect),
            Error::TooManyFailures(Box::new(connect_error().await)),
        ];

        for error in &errors {
            assert!(error.is_outage(), "{error:?}");
            assert!(!error.is_auth_rejection(), "{error:?}");
        }
    }
}
